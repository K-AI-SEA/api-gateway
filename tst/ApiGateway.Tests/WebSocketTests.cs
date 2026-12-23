using System.Collections.Concurrent;
using System.Diagnostics;
using System.Diagnostics.Metrics;
using System.Net;
using System.Net.Http.Json;
using System.Net.Sockets;
using System.Net.WebSockets;
using System.Text;
using System.Text.Json;

using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.Configuration;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;
using Microsoft.Extensions.Logging;
using Microsoft.Extensions.Options;

namespace ApiGateway.Tests;

/// <summary>
/// WebSocket pass-through, over real sockets: the gateway as the container runs it, in front of a Kestrel or raw TCP
/// downstream in this process. No Docker needed.
/// </summary>
public sealed class WebSocketTests : IAsyncLifetime
{
    private readonly ConcurrentQueue<Seen> seen = new();
    private readonly TaskCompletionSource<Exception?> downstreamEnded = new(TaskCreationOptions.RunContinuationsAsynchronously);
    private readonly List<IAsyncDisposable> disposables = [];
    private readonly string? routeFile = Environment.GetEnvironmentVariable("GATEWAY_ROUTE_FILE");
    private WebApplication downstream = null!;

    private static CancellationToken Ct => TestContext.Current.CancellationToken;

    private sealed record Seen(string Method, string PathAndQuery, Dictionary<string, string> Headers);

    public async ValueTask InitializeAsync()
    {
        // The compose stack mounts a route table where the gateway looks for one; it would override the one set here.
        Environment.SetEnvironmentVariable("GATEWAY_ROUTE_FILE", "/nonexistent/routes.json");
        var builder = WebApplication.CreateSlimBuilder();
        builder.Logging.ClearProviders();
        downstream = builder.Build();
        downstream.Urls.Add("http://127.0.0.1:0");
        downstream.UseWebSockets();
        downstream.Run(Downstream);
        await downstream.StartAsync(Ct);
        disposables.Add(downstream);
    }

    public async ValueTask DisposeAsync()
    {
        disposables.Reverse();
        foreach (var d in disposables)
            await d.DisposeAsync();
        Environment.SetEnvironmentVariable("GATEWAY_ROUTE_FILE", routeFile);
    }

    // ---- Handshake ----

    [Fact]
    public async Task Messages_pass_both_ways_with_the_negotiated_subprotocol_and_compression()
    {
        var gateway = await Gateway();
        using var socket = new ClientWebSocket();
        socket.Options.AddSubProtocol("v2.prices");
        socket.Options.AddSubProtocol("v1.prices");
        socket.Options.DangerousDeflateOptions = new WebSocketDeflateOptions();
        socket.Options.CollectHttpResponseDetails = true;
        await Connect(socket, gateway, "v1/ws/echo");

        Assert.Equal("v1.prices", socket.SubProtocol);
        Assert.Contains("permessage-deflate", socket.HttpResponseHeaders!["Sec-WebSocket-Extensions"].Single());

        await Send(socket, "hello");
        Assert.Equal("hello", await Receive(socket));

        var large = string.Create(1_000_000, 0, (span, _) => { for (var i = 0; i < span.Length; i++) span[i] = (char)('a' + Random.Shared.Next(26)); });
        var receiving = Receive(socket);
        await Send(socket, large);
        Assert.Equal(large, await receiving);
    }

    [Fact]
    public async Task The_downstream_sees_the_same_request_as_over_http()
    {
        var gateway = await Gateway();
        const string query = "?userId=victim&brand=other&cursor=a%2Bb";

        using var http = new HttpClient();
        using var request = new HttpRequestMessage(HttpMethod.Get, $"{gateway.Http}v1/ws/echo{query}");
        Identity((name, value) => request.Headers.TryAddWithoutValidation(name, value));
        (await http.SendAsync(request, Ct)).Dispose();

        using var socket = new ClientWebSocket();
        await Connect(socket, gateway, "v1/ws/echo" + query);

        var (overHttp, overSocket) = (seen.First(), seen.Last());
        Assert.Equal("/internal/ws/echo?cursor=a%2Bb&brand=acme&userId=u1", overSocket.PathAndQuery);
        Assert.Equal(overHttp.PathAndQuery, overSocket.PathAndQuery);
        Assert.Equal("u1", overSocket.Headers["userid"]);
        Assert.Equal("prices-r,other", overSocket.Headers["auth-claim-scopes"]);
        Assert.Equal("https://site.example", overSocket.Headers["Origin"]);

        string[] handshakeOnly = ["Connection", "Upgrade", "Sec-WebSocket-Key", "Sec-WebSocket-Version"];
        Assert.Equal(
            overHttp.Headers.Where(h => h.Key != "traceparent").OrderBy(h => h.Key, StringComparer.Ordinal),
            overSocket.Headers.Where(h => h.Key != "traceparent" && !handshakeOnly.Contains(h.Key)).OrderBy(h => h.Key, StringComparer.Ordinal));
    }

    [Theory]
    [InlineData("v1/ws/echo", "other", 403)]
    [InlineData("v1/ws/echo", null, 403)]
    [InlineData("v1/unknown", "prices-r", 404)]
    public async Task A_handshake_the_gateway_refuses_never_reaches_the_downstream(string path, string? scopes, int status)
    {
        var gateway = await Gateway();

        Assert.Equal(status, (await Refused(gateway, path, scopes)).Status);
        Assert.Empty(seen);
    }

    [Fact]
    public async Task A_route_that_did_not_opt_in_proxies_the_handshake_as_a_plain_request()
    {
        var gateway = await Gateway();

        Assert.Equal(200, (await Refused(gateway, "v1/plain/echo")).Status);
        var request = Assert.Single(seen);
        Assert.DoesNotContain("Upgrade", request.Headers.Keys);
        Assert.DoesNotContain("Connection", request.Headers.Keys);
    }

    [Fact]
    public async Task Plain_requests_on_an_opted_in_route_are_proxied_as_usual()
    {
        var gateway = await Gateway();
        using var http = new HttpClient();
        http.DefaultRequestHeaders.Add("auth-claim-scopes", "prices-r");

        Assert.Equal("plain GET", await http.GetStringAsync($"{gateway.Http}v1/ws/echo", Ct));
        using var posted = await http.PostAsJsonAsync($"{gateway.Http}v1/ws/echo", new { a = 1 }, Ct);
        Assert.Equal("plain POST", await posted.Content.ReadAsStringAsync(Ct));
    }

    [Fact]
    public async Task Another_upgrade_protocol_is_not_passed_through()
    {
        var gateway = await Gateway();
        using var caller = await RawCaller.Open(gateway, "v1/ws/echo", upgrade: "h2c");

        Assert.StartsWith("HTTP/1.1 200", caller.ResponseHead);
        Assert.DoesNotContain("Upgrade", Assert.Single(seen).Headers.Keys);
    }

    [Theory]
    [InlineData("v1/ws/refuse/401", 401, "Http401")]
    [InlineData("v1/ws/refuse/503", 503, "Http5xx")]
    [InlineData("v1/ws/keyed", 409, "TooManySockets")]
    public async Task A_downstream_refusal_is_mapped_like_an_http_error(string path, int status, string code)
    {
        var refusal = await Refused(await Gateway(), path);

        Assert.Equal(status, refusal.Status);
        Assert.Equal(code, JsonDocument.Parse(refusal.Body).RootElement.GetProperty("code").GetString());
    }

    [Fact]
    public async Task A_downstream_redirect_is_not_followed()
    {
        Assert.Equal(302, (await Refused(await Gateway(), "v1/ws/redirect")).Status);
        Assert.Single(seen);
    }

    [Fact]
    public async Task An_unsupported_version_tells_the_caller_which_one_to_use()
    {
        using var caller = await RawCaller.Open(await Gateway(), "v1/ws/version");

        Assert.StartsWith("HTTP/1.1 426", caller.ResponseHead);
        Assert.Contains("Sec-WebSocket-Version: 13", caller.ResponseHead);
    }

    [Fact]
    public async Task An_unreachable_downstream_is_a_502()
    {
        using var refusing = new RefusingEndpoint();
        var refusal = await Refused(await Gateway(downstreamUrl: refusing.Url), "v1/ws/echo");

        Assert.Equal(502, refusal.Status);
        Assert.DoesNotContain("127.0.0.1", refusal.Body);
    }

    [Fact]
    public async Task A_switch_to_another_protocol_is_a_502()
    {
        using var raw = new RawDownstream(upgrade: "h2c");
        Assert.Equal(502, (await Refused(await Gateway(downstreamUrl: raw.Url), "v1/ws/echo")).Status);
    }

    [Fact]
    public async Task An_http2_handshake_is_refused_with_405()
    {
        var gateway = await Gateway(http2: true);
        using var socket = new ClientWebSocket();
        socket.Options.HttpVersion = HttpVersion.Version20;
        socket.Options.HttpVersionPolicy = HttpVersionPolicy.RequestVersionExact;
        socket.Options.CollectHttpResponseDetails = true;
        Identity(socket.Options.SetRequestHeader);
        using var invoker = new HttpMessageInvoker(new SocketsHttpHandler());

        await Assert.ThrowsAsync<WebSocketException>(() => socket.ConnectAsync(new Uri($"{gateway.Socket}v1/ws/echo"), invoker, Ct));

        Assert.Equal(HttpStatusCode.MethodNotAllowed, socket.HttpStatusCode);
        Assert.Empty(seen);
    }

    [Fact]
    public async Task A_downstream_that_does_not_answer_the_handshake_is_a_504()
    {
        using var silent = new TcpListener(IPAddress.Loopback, 0);
        silent.Start();
        var gateway = await Gateway(new() { ["gateway:webSocket:handshakeTimeoutSeconds"] = "1" }, $"http://{silent.LocalEndpoint}/");

        var refusal = await Refused(gateway, "v1/ws/echo");

        Assert.Equal(504, refusal.Status);
        Assert.Equal("Http5xx", JsonDocument.Parse(refusal.Body).RootElement.GetProperty("code").GetString());
    }

    [Theory]
    [InlineData("Content-Length: 5\r\n", "hello")]
    [InlineData("Transfer-Encoding: chunked\r\n", "5\r\nhello\r\n0\r\n\r\n")]
    public async Task A_handshake_with_a_body_is_proxied_as_a_plain_request(string header, string body)
    {
        using var caller = await RawCaller.Open(await Gateway(), "v1/ws/echo", extraHeaders: header, body: body);

        Assert.StartsWith("HTTP/1.1 200", caller.ResponseHead);
        var headers = Assert.Single(seen).Headers;
        Assert.DoesNotContain("Upgrade", headers.Keys);
        Assert.DoesNotContain("Content-Length", headers.Keys);
        Assert.DoesNotContain("Transfer-Encoding", headers.Keys);
    }

    [Fact]
    public async Task Duplicate_headers_are_left_to_the_downstream_to_judge_as_over_http()
    {
        var gateway = await Gateway();
        const string duplicates = "Sec-WebSocket-Key: AAAAAAAAAAAAAAAAAAAAAA==\r\nSec-WebSocket-Version: 8\r\nUpgrade: h2c, websocket\r\n"
            + "Connection: close, userid\r\nuserid: u2\r\nauth-claim-scopes: admin\r\n";

        using var overSocket = await RawCaller.Open(gateway, "v1/ws/echo", extraHeaders: duplicates);
        using var overHttp = await RawCaller.Open(gateway, "v1/plain/echo", extraHeaders: duplicates);

        // ASP.NET Core does not accept two keys, so this downstream sees no handshake; what matters is that it was asked.
        Assert.StartsWith("HTTP/1.1 200", overSocket.ResponseHead);
        var (socketSeen, httpSeen) = (seen.First().Headers, seen.Last().Headers);
        Assert.Equal("Upgrade", socketSeen["Connection"]);
        Assert.Equal("websocket", socketSeen["Upgrade"]);
        Assert.Equal("dGhlIHNhbXBsZSBub25jZQ==, AAAAAAAAAAAAAAAAAAAAAA==", string.Join(", ", socketSeen["Sec-WebSocket-Key"].Split(',', StringSplitOptions.TrimEntries)));
        Assert.Equal("u1,u2", socketSeen["userid"]);
        foreach (var name in (string[])["userid", "auth-claim-scopes", "brand", "Sec-WebSocket-Key", "Sec-WebSocket-Version"])
            Assert.Equal(httpSeen[name], socketSeen[name]);
    }

    // ---- Connection cap ----

    [Fact]
    public async Task Simultaneous_handshakes_open_exactly_as_many_sockets_as_the_cap()
    {
        var gateway = await Gateway(new() { ["gateway:webSocket:maxConnections"] = "5" });
        var sockets = Enumerable.Range(0, 40).Select(_ => new ClientWebSocket()).ToArray();
        try
        {
            var statuses = await Task.WhenAll(sockets.Select(async socket =>
            {
                socket.Options.CollectHttpResponseDetails = true;
                try { await Connect(socket, gateway, "v1/ws/echo"); }
                catch (WebSocketException) { }
                return socket.HttpStatusCode;
            }));

            Assert.Equal(5, statuses.Count(s => s == HttpStatusCode.SwitchingProtocols));
            Assert.Equal(35, statuses.Count(s => s == HttpStatusCode.ServiceUnavailable));
            Assert.Equal(5, seen.Count);
        }
        finally
        {
            foreach (var socket in sockets)
                socket.Dispose();
        }
    }

    [Theory]
    [InlineData("v1/ws/refuse/401")]
    [InlineData("v1/ws/close")]
    [InlineData("v1/ws/abort")]
    [InlineData("v1/ws/echo", "close")]
    [InlineData("v1/ws/echo", "abort")]
    [InlineData("v1/ws/echo", "idle")]
    public async Task A_socket_gives_its_place_back_however_it_ends(string path, string? ending = null)
    {
        var gateway = await Gateway(new()
        {
            ["gateway:webSocket:maxConnections"] = "1",
            ["proxyConfig:0:WebSocket:IdleTimeoutSeconds"] = ending == "idle" ? "1" : "60",
        });

        // Twice: a place given back twice would let two sockets in at the end.
        for (var i = 0; i < 2; i++)
        {
            var socket = new ClientWebSocket();
            try
            {
                await Connect(socket, gateway, path);
                if (ending == "close")
                    await socket.CloseAsync(WebSocketCloseStatus.NormalClosure, null, Ct);
                else if (ending == "abort")
                    socket.Abort();
                else
                    while (socket.State == WebSocketState.Open)
                        await socket.ReceiveAsync(new byte[100], Ct);
            }
            catch (WebSocketException) { }
            // A caller that leaves a close unanswered still holds its socket.
            socket.Dispose();
            await PlaceIsFree(gateway);
        }

        using var last = new ClientWebSocket();
        await Connect(last, gateway, "v1/ws/echo");
        Assert.Equal(503, (await Refused(gateway, "v1/ws/echo")).Status);
    }

    [Fact]
    public async Task A_failed_handshake_gives_its_place_back()
    {
        var cap = new Dictionary<string, string?> { ["gateway:webSocket:maxConnections"] = "1", ["gateway:webSocket:handshakeTimeoutSeconds"] = "3" };

        using var refusing = new RefusingEndpoint();
        var unreachable = await Gateway(cap, refusing.Url);
        Assert.Equal(502, (await Refused(unreachable, "v1/ws/echo")).Status);
        Assert.Equal(502, (await Refused(unreachable, "v1/ws/echo")).Status);

        using var silent = new TcpListener(IPAddress.Loopback, 0);
        silent.Start();
        var unanswered = await Gateway(cap, $"http://{silent.LocalEndpoint}/");
        var first = Refused(unanswered, "v1/ws/echo");
        using (await silent.AcceptTcpClientAsync(Ct))
        {
            // A handshake in progress counts.
            Assert.Equal(503, (await Refused(unanswered, "v1/ws/echo")).Status);
            Assert.Equal(504, (await first).Status);
        }

        // A caller that leaves during the handshake.
        using (var leaving = new ClientWebSocket())
        {
            var connecting = Connect(leaving, unanswered, "v1/ws/echo");
            using var accepted = await silent.AcceptTcpClientAsync(Ct);
            leaving.Abort();
            await Assert.ThrowsAnyAsync<Exception>(() => connecting);
            await Until(async () => (await Refused(unanswered, "v1/ws/echo")).Status == 504);
        }
    }

    private async Task PlaceIsFree(GatewayUnderTest gateway) =>
        await Until(async () => (await Refused(gateway, "v1/ws/refuse/401")).Status == 401);

    // ---- Ending ----

    [Fact]
    public async Task The_callers_close_reaches_the_downstream_and_is_answered()
    {
        using var socket = new ClientWebSocket();
        await Connect(socket, await Gateway(), "v1/ws/echo");

        await socket.CloseAsync((WebSocketCloseStatus)4001, "bye", Ct);

        Assert.Equal((WebSocketCloseStatus)4001, socket.CloseStatus);
        Assert.Equal("echo bye", socket.CloseStatusDescription);
        Assert.Null(await downstreamEnded.Task.WaitAsync(TimeSpan.FromSeconds(5), Ct));
    }

    [Fact]
    public async Task The_downstreams_close_reaches_the_caller()
    {
        using var socket = new ClientWebSocket();
        await Connect(socket, await Gateway(), "v1/ws/close");

        Assert.Equal(WebSocketMessageType.Close, (await socket.ReceiveAsync(new byte[100], Ct)).MessageType);
        Assert.Equal((WebSocketCloseStatus)4002, socket.CloseStatus);
        Assert.Equal("resync", socket.CloseStatusDescription);
    }

    [Fact]
    public async Task Everything_sent_before_the_downstream_closes_is_delivered()
    {
        using var raw = new RawDownstream();
        using var caller = await RawCaller.Open(await Gateway(downstreamUrl: raw.Url), "v1/ws/x");
        using var accepted = await raw.Accepted;

        var payload = new byte[3_000_000];
        Random.Shared.NextBytes(payload);
        await accepted.GetStream().WriteAsync(payload, Ct);
        accepted.Close();

        Assert.Equal(payload, await ReadToEnd(caller.Stream));
    }

    [Fact]
    public async Task Everything_the_caller_sent_before_it_closes_is_delivered()
    {
        using var raw = new RawDownstream();
        using var caller = await RawCaller.Open(await Gateway(downstreamUrl: raw.Url), "v1/ws/x");
        using var accepted = await raw.Accepted;

        var payload = new byte[300_000];
        Random.Shared.NextBytes(payload);
        await caller.Stream.WriteAsync(payload, Ct);
        caller.Client.Client.Shutdown(SocketShutdown.Send);

        Assert.Equal(payload, await ReadToEnd(accepted.GetStream()));
    }

    [Fact]
    public async Task A_caller_that_disappears_ends_the_downstream_socket()
    {
        var socket = new ClientWebSocket();
        await Connect(socket, await Gateway(), "v1/ws/echo");

        socket.Abort();

        Assert.NotNull(await downstreamEnded.Task.WaitAsync(TimeSpan.FromSeconds(15), Ct));
    }

    [Fact]
    public async Task A_downstream_that_disappears_ends_the_callers_socket()
    {
        using var socket = new ClientWebSocket();
        await Connect(socket, await Gateway(), "v1/ws/abort");

        Assert.Equal("last", await Receive(socket));
        await Assert.ThrowsAsync<WebSocketException>(() => socket.ReceiveAsync(new byte[100], Ct).WaitAsync(TimeSpan.FromSeconds(5), Ct));
    }

    // ---- Limits ----

    [Fact]
    public async Task An_idle_socket_is_dropped_and_traffic_keeps_it_open()
    {
        using var socket = new ClientWebSocket();
        await Connect(socket, await Gateway(new() { ["proxyConfig:0:WebSocket:IdleTimeoutSeconds"] = "2" }), "v1/ws/echo");

        // Three seconds of traffic, each gap shorter than the timeout.
        for (var i = 0; i < 6; i++)
        {
            await Task.Delay(500, Ct);
            await Send(socket, "tick");
            Assert.Equal("tick", await Receive(socket));
        }

        var quiet = Stopwatch.StartNew();
        await Assert.ThrowsAsync<WebSocketException>(() => Receive(socket).WaitAsync(TimeSpan.FromSeconds(10), Ct));
        Assert.InRange(quiet.Elapsed.TotalSeconds, 1.5, 6);
        Assert.NotNull(await downstreamEnded.Task.WaitAsync(TimeSpan.FromSeconds(5), Ct));
    }

    [Fact]
    public async Task A_busy_socket_is_dropped_at_its_maximum_lifetime()
    {
        using var socket = new ClientWebSocket();
        await Connect(socket, await Gateway(new() { ["proxyConfig:0:WebSocket:MaxLifetimeSeconds"] = "2" }), "v1/ws/echo");

        var open = Stopwatch.StartNew();
        await Assert.ThrowsAnyAsync<WebSocketException>(async () =>
        {
            while (open.Elapsed < TimeSpan.FromSeconds(10))
            {
                await Send(socket, "tick");
                await Receive(socket);
                await Task.Delay(50, Ct);
            }
        });
        Assert.InRange(open.Elapsed.TotalSeconds, 1.5, 6);
    }

    [Fact]
    public async Task A_caller_that_does_not_read_holds_the_downstream_back_and_loses_nothing()
    {
        using var raw = new RawDownstream();
        using var caller = await RawCaller.Open(await Gateway(downstreamUrl: raw.Url), "v1/ws/x");
        using var accepted = await raw.Accepted;

        const int total = 200_000_000;
        long sent = 0;
        var sending = Task.Run(async () =>
        {
            var chunk = new byte[100_000];
            while (sent < total)
            {
                for (var i = 0; i < chunk.Length; i++)
                    chunk[i] = (byte)((sent + i) % 251);
                await accepted.GetStream().WriteAsync(chunk, Ct);
                Interlocked.Add(ref sent, chunk.Length);
            }
            accepted.Client.Shutdown(SocketShutdown.Send);
        }, Ct);

        // Wait until the sender stops, however long the buffers take to fill on a busy machine.
        var stalledAt = 0L;
        await Until(async () =>
        {
            stalledAt = Interlocked.Read(ref sent);
            await Task.Delay(1000, Ct);
            return stalledAt > 0 && stalledAt == Interlocked.Read(ref sent);
        });
        Assert.True(stalledAt < total, "the downstream was never held back");

        long received = 0;
        var buffer = new byte[256 * 1024];
        int read;
        while ((read = await caller.Stream.ReadAsync(buffer, Ct)) > 0)
        {
            for (var i = 0; i < read; i++)
            {
                if (buffer[i] != (byte)((received + i) % 251))
                    Assert.Fail($"wrong byte at {received + i}");
            }
            received += read;
        }
        await sending;
        Assert.Equal(total, received);
    }

    [Fact]
    public async Task A_limit_also_ends_a_socket_that_is_stuck_on_a_caller_that_does_not_read()
    {
        using var raw = new RawDownstream();
        using var caller = await RawCaller.Open(
            await Gateway(new() { ["proxyConfig:0:WebSocket:IdleTimeoutSeconds"] = "2" }, raw.Url), "v1/ws/x");
        using var accepted = await raw.Accepted;

        var chunk = new byte[1_000_000];
        await Assert.ThrowsAsync<IOException>(async () =>
        {
            using var timeout = new CancellationTokenSource(TimeSpan.FromSeconds(15));
            while (true)
                await accepted.GetStream().WriteAsync(chunk, timeout.Token);
        });
    }

    [Fact]
    public async Task Shutdown_drops_open_sockets_within_the_drain_time()
    {
        var gateway = await Gateway(new() { ["gateway:webSocket:drainSeconds"] = "1" });
        using var first = new ClientWebSocket();
        using var second = new ClientWebSocket();
        await Connect(first, gateway, "v1/ws/echo");
        await Connect(second, gateway, "v1/ws/echo");

        var stopping = Stopwatch.StartNew();
        var receives = Task.WhenAll(Dropped(first), Dropped(second));
        await gateway.App.StopAsync(Ct);

        Assert.InRange(stopping.Elapsed.TotalSeconds, 0, 10);
        await receives.WaitAsync(TimeSpan.FromSeconds(5), Ct);

        static async Task Dropped(ClientWebSocket socket) => await Assert.ThrowsAsync<WebSocketException>(() => Receive(socket));
    }

    // ---- Logs and metrics ----

    [Fact]
    public async Task Logs_and_metrics_describe_the_socket_without_its_query()
    {
        var gateway = await Gateway(new() { ["Logging:LogLevel:Default"] = "Trace", ["Logging:LogLevel:Microsoft.AspNetCore"] = "Warning" });
        var log = new LogCollector();
        gateway.App.Services.GetRequiredService<ILoggerFactory>().AddProvider(log);

        long active = 0;
        var measurements = new ConcurrentQueue<string>();
        using var listener = new MeterListener();
        var factory = gateway.App.Services.GetRequiredService<IMeterFactory>();
        listener.InstrumentPublished = (instrument, l) =>
        {
            if (instrument.Meter.Scope == factory)
                l.EnableMeasurementEvents(instrument);
        };
        listener.SetMeasurementEventCallback<long>((instrument, value, _, _) =>
        {
            if (instrument.Name == "gateway.websocket.active")
                Interlocked.Add(ref active, value);
        });
        listener.SetMeasurementEventCallback<double>((instrument, _, tags, _) =>
            measurements.Enqueue($"{instrument.Name} {string.Join(' ', tags.ToArray().Where(t => t.Key is "route" or "reason").Select(t => $"{t.Key}={t.Value}"))}"));
        listener.Start();

        using (var socket = new ClientWebSocket())
        {
            await Connect(socket, gateway, "v1/ws/echo?token=s3cret");
            await Send(socket, "hello");
            await Receive(socket);
            Assert.Equal(1, Interlocked.Read(ref active));
            await socket.CloseAsync(WebSocketCloseStatus.NormalClosure, null, Ct);
        }

        await Until(() => log.Lines.Any(l => l.Contains("WebSocket closed /v1/ws/echo")));
        Assert.Equal(0, Interlocked.Read(ref active));
        Assert.Contains(measurements, m => m.StartsWith("gateway.websocket.duration ") && m.Contains("route=v1/ws"));
        Assert.DoesNotContain(measurements, m => m.StartsWith("http.server.request.duration"));
        Assert.DoesNotContain(log.Lines, l => l.Contains("s3cret"));
    }

    // ---- Configuration ----

    [Theory]
    [InlineData("""{ "WebSocket": {} }""", null)]
    [InlineData("""{ "WebSocket": {}, "Method": "get" }""", null)]
    [InlineData("""{ "WebSocket": { "IdleTimeoutSeconds": 60, "MaxLifetimeSeconds": 604800 } }""", null)]
    [InlineData("""{ "WebSocket": null }""", null)]
    [InlineData("""{ "WebSocket": false }""", "must be an object")]
    [InlineData("""{ "WebSocket": true }""", "must be an object")]
    [InlineData("""{ "WebSocket": {}, "Method": "POST" }""", "Method")]
    [InlineData("""{ "WebSocket": {}, "Cache": { "TtlSeconds": 5 } }""", "Cache")]
    [InlineData("""{ "WebSocket": {}, "Translate": true }""", "Translate")]
    [InlineData("""{ "WebSocket": {}, "ResponsePath": "data" }""", "ResponsePath")]
    [InlineData("""{ "WebSocket": {}, "Async": {}, "AnyScopesPredicate": [ "a" ] }""", "Async")]
    [InlineData("""{ "WebSocket": { "IdleTimeoutSeconds": 0 } }""", "IdleTimeoutSeconds")]
    [InlineData("""{ "WebSocket": { "MaxLifetimeSeconds": 604801 } }""", "MaxLifetimeSeconds")]
    public void Route_settings_are_checked_when_the_table_loads(string route, string? error)
    {
        var json = $$"""{ "EndPoints": { "scheduler": "http://s/" }, "proxyConfig": [ {{route.Insert(1, " \"ApiUrl\": \"v1/ws\", ")}} ] }""";
        var config = new ConfigurationBuilder().AddJsonStream(new MemoryStream(Encoding.UTF8.GetBytes(json))).Build();

        if (error == null)
            Assert.NotNull(HttpMessageLogic.LoadProxyConfig(config)[0].WebSocket);
        else
            Assert.Contains(error, Assert.Throws<InvalidOperationException>(() => HttpMessageLogic.LoadProxyConfig(config)).Message);
    }

    [Fact]
    public void A_route_without_the_setting_has_no_pass_through()
    {
        var config = new ConfigurationBuilder().AddInMemoryCollection(new Dictionary<string, string?> { ["proxyConfig:0:ApiUrl"] = "v1/a" }).Build();
        Assert.Null(HttpMessageLogic.LoadProxyConfig(config)[0].WebSocket);
    }

    [Theory]
    [InlineData("""{ "WebSocket": {} }""", "", true)]
    [InlineData("""{ "WebSocket": {}, "AllScopesPredicate": [ "a" ] }""", "", false)]
    [InlineData("""{ "WebSocket": {} }""", "\"globalRequiredScopes\": [ \"a\" ],", false)]
    [InlineData("""{ "ProxyUrl": "v1/x" }""", "", false)]
    public void A_socket_route_anyone_may_open_is_warned_about(string route, string global, bool warned)
    {
        var json = $$"""{ {{global}} "proxyConfig": [ {{route.Insert(1, " \"ApiUrl\": \"v1/ws\", ")}} ] }""";
        var config = new ConfigurationBuilder().AddJsonStream(new MemoryStream(Encoding.UTF8.GetBytes(json))).Build();
        var log = new LogCollector();

        using var loggers = LoggerFactory.Create(b => b.AddProvider(log));
        using var routes = new RouteTableProvider(config, Options.Create(new GatewayOptions()), loggers);

        Assert.Equal(warned, log.Lines.Any(l => l.Contains("'v1/ws' has no scope predicate")));
    }

    // ---- Plumbing ----

    private sealed record GatewayUnderTest(WebApplication App)
    {
        public string Http => App.Urls.First().TrimEnd('/') + "/";
        public string Socket => Http.Replace("http://", "ws://");
    }

    private async Task<GatewayUnderTest> Gateway(Dictionary<string, string?>? settings = null, string? downstreamUrl = null, bool http2 = false)
    {
        var all = new Dictionary<string, string?>
        {
            ["Logging:LogLevel:Default"] = "None",
            ["EndPoints:svc"] = downstreamUrl ?? downstream.Urls.First(),
            ["proxyConfig:0:ProxyName"] = "svc",
            ["proxyConfig:0:ApiUrl"] = "v1/ws",
            ["proxyConfig:0:ProxyUrl"] = "internal/ws",
            ["proxyConfig:0:AnyScopesPredicate:0"] = "prices-r",
            ["proxyConfig:0:WebSocket:IdleTimeoutSeconds"] = "60",
            ["proxyConfig:1:ProxyName"] = "svc",
            ["proxyConfig:1:ApiUrl"] = "v1/plain",
            ["proxyConfig:1:ProxyUrl"] = "internal/ws",
        };
        if (http2)
        {
            all["Kestrel:Endpoints:h2:Url"] = "http://127.0.0.1:0";
            all["Kestrel:Endpoints:h2:Protocols"] = "Http2";
        }
        else
        {
            all["urls"] = "http://127.0.0.1:0";
        }
        foreach (var (key, value) in settings ?? [])
            all[key] = value;

        var app = GatewayHost.Build([.. all.Select(s => $"--{s.Key}={s.Value}")]);
        await app.StartAsync(Ct);
        disposables.Add(app);
        return new GatewayUnderTest(app);
    }

    private static void Identity(Action<string, string> header, string? scopes = "prices-r,other")
    {
        if (scopes != null)
            header("auth-claim-scopes", scopes);
        header("userid", "u1");
        header("brand", "acme");
        header("usertype", "customer");
        header("Origin", "https://site.example");
    }

    private static async Task Connect(ClientWebSocket socket, GatewayUnderTest gateway, string path, string? scopes = "prices-r,other")
    {
        Identity(socket.Options.SetRequestHeader, scopes);
        await socket.ConnectAsync(new Uri(gateway.Socket + path), Ct);
    }

    /// <summary>Sends a handshake that is expected to get an ordinary HTTP answer, and returns that.</summary>
    private static async Task<(int Status, string Body)> Refused(GatewayUnderTest gateway, string path, string? scopes = "prices-r,other")
    {
        using var http = new HttpClient(new SocketsHttpHandler { AllowAutoRedirect = false });
        using var handshake = new HttpRequestMessage(HttpMethod.Get, gateway.Http + path);
        Identity((name, value) => handshake.Headers.TryAddWithoutValidation(name, value), scopes);
        handshake.Headers.Add("Connection", "Upgrade");
        handshake.Headers.Add("Upgrade", "websocket");
        handshake.Headers.Add("Sec-WebSocket-Version", "13");
        handshake.Headers.Add("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==");
        using var response = await http.SendAsync(handshake, HttpCompletionOption.ResponseHeadersRead, Ct);
        return ((int)response.StatusCode,
            response.StatusCode == HttpStatusCode.SwitchingProtocols ? "" : await response.Content.ReadAsStringAsync(Ct));
    }

    private static Task Send(ClientWebSocket socket, string text) =>
        socket.SendAsync(Encoding.UTF8.GetBytes(text), WebSocketMessageType.Text, endOfMessage: true, Ct);

    private static async Task<string> Receive(ClientWebSocket socket)
    {
        using var message = new MemoryStream();
        var buffer = new byte[16 * 1024];
        while (true)
        {
            var result = await socket.ReceiveAsync(buffer, Ct);
            message.Write(buffer, 0, result.Count);
            if (result.EndOfMessage)
                return Encoding.UTF8.GetString(message.ToArray());
        }
    }

    private static async Task<byte[]> ReadToEnd(Stream stream)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(Ct);
        timeout.CancelAfter(TimeSpan.FromSeconds(15));
        using var all = new MemoryStream();
        await stream.CopyToAsync(all, timeout.Token);
        return all.ToArray();
    }

    private static Task Until(Func<bool> condition) => Until(() => Task.FromResult(condition()));

    private static async Task Until(Func<Task<bool>> condition)
    {
        var waited = Stopwatch.StartNew();
        while (!await condition())
        {
            Assert.True(waited.Elapsed < TimeSpan.FromSeconds(20), "the condition was not met in time");
            await Task.Delay(50, Ct);
        }
    }

    private async Task Downstream(HttpContext context)
    {
        seen.Enqueue(new Seen(context.Request.Method, context.Request.Path + context.Request.QueryString.ToString(),
            context.Request.Headers.ToDictionary(h => h.Key, h => h.Value.ToString(), StringComparer.OrdinalIgnoreCase)));

        var action = context.Request.Path.Value!["/internal/ws/".Length..];
        switch (action)
        {
            case "refuse/401" or "refuse/503":
                context.Response.StatusCode = int.Parse(action[^3..]);
                await context.Response.WriteAsync("internal detail", Ct);
                return;
            case "keyed":
                context.Response.StatusCode = 409;
                await context.Response.WriteAsync("""{"code":"TooManySockets"}""", Ct);
                return;
            case "redirect":
                context.Response.Redirect("/internal/ws/echo");
                return;
            case "version":
                context.Response.StatusCode = 426;
                context.Response.Headers.SecWebSocketVersion = "13";
                return;
        }

        if (!context.WebSockets.IsWebSocketRequest)
        {
            await context.Response.WriteAsync($"plain {context.Request.Method}", Ct);
            return;
        }

        using var socket = await context.WebSockets.AcceptWebSocketAsync(new WebSocketAcceptContext
        {
            SubProtocol = context.WebSockets.WebSocketRequestedProtocols.LastOrDefault(),
            DangerousEnableCompression = true,
        });
        if (action == "abort")
        {
            await socket.SendAsync("last"u8.ToArray(), WebSocketMessageType.Text, endOfMessage: true, CancellationToken.None);
            await Task.Delay(200, CancellationToken.None);
            context.Abort();
            return;
        }
        if (action == "close")
        {
            await socket.CloseAsync((WebSocketCloseStatus)4002, "resync", CancellationToken.None);
            return;
        }

        try
        {
            var buffer = new byte[16 * 1024];
            while (true)
            {
                var result = await socket.ReceiveAsync(buffer, CancellationToken.None);
                if (result.MessageType == WebSocketMessageType.Close)
                {
                    await socket.CloseAsync(result.CloseStatus!.Value, "echo " + result.CloseStatusDescription, CancellationToken.None);
                    downstreamEnded.TrySetResult(null);
                    return;
                }
                await socket.SendAsync(buffer.AsMemory(0, result.Count), result.MessageType, result.EndOfMessage, CancellationToken.None);
            }
        }
        catch (Exception ex)
        {
            downstreamEnded.TrySetResult(ex);
        }
    }

    /// <summary>A caller that speaks the handshake by hand, for what ClientWebSocket hides.</summary>
    /// <summary>
    /// A port that refuses connections: bound, so nothing else can take it, and never listening. A fixed low
    /// port is not enough, since some hosts (WSL mirrored networking) let a connect to one hang instead.
    /// </summary>
    private sealed class RefusingEndpoint : IDisposable
    {
        private readonly Socket _socket = new(AddressFamily.InterNetwork, SocketType.Stream, ProtocolType.Tcp);

        public RefusingEndpoint() => _socket.Bind(new IPEndPoint(IPAddress.Loopback, 0));

        public string Url => $"http://{_socket.LocalEndPoint}/";

        public void Dispose() => _socket.Dispose();
    }

    private sealed class RawCaller : IDisposable
    {
        public required TcpClient Client { get; init; }
        public required string ResponseHead { get; init; }
        public NetworkStream Stream => Client.GetStream();

        public static async Task<RawCaller> Open(GatewayUnderTest gateway, string path, string upgrade = "websocket",
            string extraHeaders = "", string body = "")
        {
            var url = new Uri(gateway.Http);
            var client = new TcpClient();
            await client.ConnectAsync(url.Host, url.Port, Ct);
            var request = new StringBuilder($"GET /{path} HTTP/1.1\r\nHost: {url.Authority}\r\nConnection: keep-alive, Upgrade\r\nUpgrade: {upgrade}\r\n");
            request.Append("Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n");
            Identity((name, value) => request.Append($"{name}: {value}\r\n"));
            await client.GetStream().WriteAsync(Encoding.ASCII.GetBytes($"{request}{extraHeaders}\r\n{body}"), Ct);
            return new RawCaller { Client = client, ResponseHead = await ReadHead(client.GetStream()) };
        }

        public void Dispose() => Client.Dispose();
    }

    /// <summary>A downstream that accepts one handshake and then hands over the connection.</summary>
    private sealed class RawDownstream : IDisposable
    {
        private readonly TcpListener listener = new(IPAddress.Loopback, 0);

        public RawDownstream(string upgrade = "websocket")
        {
            listener.Start();
            Accepted = Accept(upgrade);
        }

        public string Url => $"http://{listener.LocalEndpoint}/";
        public Task<TcpClient> Accepted { get; }

        private async Task<TcpClient> Accept(string upgrade)
        {
            var client = await listener.AcceptTcpClientAsync(Ct);
            await ReadHead(client.GetStream());
            await client.GetStream().WriteAsync(Encoding.ASCII.GetBytes(
                $"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {upgrade}\r\nSec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n"), Ct);
            return client;
        }

        public void Dispose() => listener.Dispose();
    }

    private static async Task<string> ReadHead(NetworkStream stream)
    {
        var head = new StringBuilder();
        var one = new byte[1];
        while (!head.ToString().EndsWith("\r\n\r\n", StringComparison.Ordinal))
        {
            if (await stream.ReadAsync(one, Ct) == 0)
                break;
            head.Append((char)one[0]);
        }
        return head.ToString();
    }

    private sealed class LogCollector : ILoggerProvider, ILogger
    {
        public ConcurrentQueue<string> Lines { get; } = new();
        public ILogger CreateLogger(string categoryName) => this;
        public IDisposable? BeginScope<TState>(TState state) where TState : notnull => null;
        public bool IsEnabled(LogLevel logLevel) => true;
        public void Log<TState>(LogLevel logLevel, EventId eventId, TState state, Exception? exception, Func<TState, Exception?, string> formatter) =>
            Lines.Enqueue(formatter(state, exception) + exception);
        public void Dispose() { }
    }
}
