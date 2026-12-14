using System.Buffers;
using System.Diagnostics;
using System.Diagnostics.Metrics;
using System.Net;

using Microsoft.AspNetCore.Http;
using Microsoft.AspNetCore.Http.Features;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;
using Microsoft.Extensions.Logging;
using Microsoft.Extensions.Options;
using Microsoft.Net.Http.Headers;

namespace ApiGateway;

/// <summary>
/// Passes a WebSocket through for routes that set <see cref="ProxyConfig.WebSocket"/>. The handshake is sent to the
/// downstream like any other request; only when that answers <c>101</c> is the caller's connection upgraded, and from
/// then on bytes are copied both ways without being read. Frames, pings, the close handshake, the subprotocol and the
/// extensions are therefore agreed between the caller and the downstream, not with the gateway.
/// </summary>
public sealed class WebSocketForwarder
{
    /// <summary>
    /// The <see cref="IHttpClientFactory"/> client the handshake is sent with. Separate from the per-endpoint clients
    /// because their handlers are replaced every two minutes, follow redirects and keep cookies.
    /// </summary>
    public const string HttpClientName = "api-gateway-websocket";

    /// <summary>Meter for <c>gateway.websocket.active</c> and <c>gateway.websocket.duration</c>.</summary>
    public const string MeterName = "ApiGateway.WebSocket";

    private const string WebSocketProtocol = "websocket";
    private const int BufferSize = 8 * 1024;

    /// <summary>Once the caller has stopped sending, how long the downstream has to finish (normally its close frame).</summary>
    private static readonly TimeSpan CloseGrace = TimeSpan.FromSeconds(5);

    private readonly IHttpClientFactory _httpClientFactory;
    private readonly IHostApplicationLifetime _lifetime;
    private readonly GatewayWebSocketOptions _options;
    private readonly ILogger _logger;
    private readonly SemaphoreSlim _slots;
    private readonly UpDownCounter<long> _active;
    private readonly Histogram<double> _duration;

    public WebSocketForwarder(IHttpClientFactory httpClientFactory, IHostApplicationLifetime lifetime,
        IOptions<GatewayOptions> options, IMeterFactory meterFactory, ILogger<WebSocketForwarder> logger)
    {
        _httpClientFactory = httpClientFactory;
        _lifetime = lifetime;
        _options = options.Value.WebSocket;
        _slots = new SemaphoreSlim(_options.MaxConnections, _options.MaxConnections);
        _logger = logger;

        var meter = meterFactory.Create(MeterName);
        _active = meter.CreateUpDownCounter<long>("gateway.websocket.active", "{connection}", "WebSockets open through the gateway.");
        _duration = meter.CreateHistogram("gateway.websocket.duration", "s", "How long a WebSocket was open, by the reason it ended.",
            advice: new InstrumentAdvice<double> { HistogramBucketBoundaries = [1, 10, 60, 300, 1800, 3600, 14400, 43200, 86400] });
    }

    /// <summary>
    /// True for an HTTP/1.1 WebSocket handshake. Any other upgrade token is not one, so it is proxied as the plain
    /// request it also is. An HTTP/2 handshake is a CONNECT, which the gateway does not map: it is answered 405.
    /// </summary>
    internal static bool IsHandshake(HttpRequest request) =>
        HttpMethods.IsGet(request.Method)
        && request.HttpContext.Features.Get<IHttpUpgradeFeature>() is { IsUpgradableRequest: true }
        && request.Headers.GetCommaSeparatedValues(HeaderNames.Upgrade).Contains(WebSocketProtocol, StringComparer.OrdinalIgnoreCase);

    /// <summary>
    /// Sends <paramref name="handshake"/> (the request as it would be proxied over HTTP) to <paramref name="endpointUrl"/>
    /// and, if it is accepted, relays the socket until it ends. Anything but a <c>101</c> goes to
    /// <paramref name="relayRefusal"/>, so a refusal is mapped exactly as an HTTP response is.
    /// </summary>
    internal async Task<IResult> ForwardAsync(HttpContext context, ProxyConfig route, WebSocketConfig config, string endpointUrl,
        HttpRequestMessage handshake, Func<HttpResponseMessage, Task<IResult>> relayRefusal)
    {
        // The listener is closing; the caller's next attempt reaches an instance that will stay.
        if (_lifetime.ApplicationStopping.IsCancellationRequested)
            return HttpMessageLogic.StandardError(StatusCodes.Status503ServiceUnavailable);

        // Taken before the downstream is called and held until the socket has ended, so handshakes in progress count too.
        if (!_slots.Wait(0))
        {
            _logger.LogWarning("WebSocket refused for {Path}: {MaxConnections} are open (gateway:webSocket:maxConnections)",
                context.Request.Path, _options.MaxConnections);
            return HttpMessageLogic.StandardError(StatusCodes.Status503ServiceUnavailable);
        }

        try
        {
            return await ConnectAsync(context, route, config, endpointUrl, handshake, relayRefusal);
        }
        finally
        {
            _slots.Release();
        }
    }

    private async Task<IResult> ConnectAsync(HttpContext context, ProxyConfig route, WebSocketConfig config, string endpointUrl,
        HttpRequestMessage handshake, Func<HttpResponseMessage, Task<IResult>> relayRefusal)
    {
        handshake.Version = HttpVersion.Version11;
        handshake.VersionPolicy = HttpVersionPolicy.RequestVersionExact;
        handshake.Headers.TryAddWithoutValidation(HeaderNames.Connection, HeaderNames.Upgrade);
        handshake.Headers.TryAddWithoutValidation(HeaderNames.Upgrade, WebSocketProtocol);

        var client = _httpClientFactory.CreateClient(HttpClientName);
        client.BaseAddress = new Uri(endpointUrl);

        HttpResponseMessage response;
        try
        {
            response = await client.SendAsync(handshake, HttpCompletionOption.ResponseHeadersRead, context.RequestAborted);
        }
        catch (HttpRequestException ex)
        {
            _logger.LogError(ex, "Downstream {ProxyName} unreachable for WebSocket {Path}", route.ProxyName, context.Request.Path);
            return HttpMessageLogic.StandardError(StatusCodes.Status502BadGateway);
        }
        catch (OperationCanceledException ex) when (!context.RequestAborted.IsCancellationRequested)
        {
            _logger.LogError(ex, "Downstream {ProxyName} did not answer the WebSocket handshake for {Path}", route.ProxyName, context.Request.Path);
            return HttpMessageLogic.StandardError(StatusCodes.Status504GatewayTimeout);
        }

        if (response.StatusCode != HttpStatusCode.SwitchingProtocols)
            return await relayRefusal(response);

        using (response)
        {
            if (!response.Headers.Upgrade.Any(p => p.Name.Equals(WebSocketProtocol, StringComparison.OrdinalIgnoreCase)))
            {
                _logger.LogError("Downstream {ProxyName} switched {Path} to a protocol other than WebSocket", route.ProxyName, context.Request.Path);
                return HttpMessageLogic.StandardError(StatusCodes.Status502BadGateway);
            }

            // The rest of the handshake answer. Other downstream headers are dropped, as they are on an HTTP response.
            foreach (var name in (string[])[HeaderNames.SecWebSocketAccept, HeaderNames.SecWebSocketProtocol, HeaderNames.SecWebSocketExtensions])
            {
                if (response.Headers.TryGetValues(name, out var values))
                    context.Response.Headers[name] = values.ToArray();
            }
            context.Response.Headers.Upgrade = WebSocketProtocol;

            // A socket open for hours would otherwise be recorded as a request that took hours.
            if (context.Features.Get<IHttpMetricsTagsFeature>() is { } metrics)
                metrics.MetricsDisabled = true;

            await using var downstream = await response.Content.ReadAsStreamAsync(context.RequestAborted);
            await using var caller = await context.Features.GetRequiredFeature<IHttpUpgradeFeature>().UpgradeAsync();
            await RelayAsync(context, route, config, caller, downstream);
        }

        return Results.Empty;
    }

    private async Task RelayAsync(HttpContext context, ProxyConfig route, WebSocketConfig config, Stream caller, Stream downstream)
    {
        var routeTag = new KeyValuePair<string, object?>("route", route.ApiUrl);
        var started = Stopwatch.GetTimestamp();
        var reason = "error";
        Pump? toDownstream = null, toCaller = null;
        _active.Add(1, routeTag);
        try
        {
            _logger.LogInformation("WebSocket opened {Path}", context.Request.Path);

            var idleTimeout = TimeSpan.FromSeconds(config.IdleTimeoutSeconds);
            using var idle = new CancellationTokenSource(idleTimeout);
            using var maxAge = new CancellationTokenSource(TimeSpan.FromSeconds(config.MaxLifetimeSeconds));
            using var shutdown = new CancellationTokenSource();
            using var stop = CancellationTokenSource.CreateLinkedTokenSource(idle.Token, maxAge.Token, shutdown.Token);

            // Spread over the drain time, so the callers of a stopping instance do not all reconnect in the same instant.
            using var onStopping = _lifetime.ApplicationStopping.Register(
                () => shutdown.CancelAfter(TimeSpan.FromSeconds(Random.Shared.NextDouble() * _options.DrainSeconds)));
            // Not linked to stop directly: what the caller sent just before it disconnected is still to be delivered. The
            // timer covers a copy that is blocked writing to the downstream and so would never see the disconnect.
            using var onAborted = context.RequestAborted.Register(() => stop.CancelAfter(CloseGrace));

            toDownstream = new Pump(caller, downstream, idle, idleTimeout);
            toCaller = new Pump(downstream, caller, idle, idleTimeout);
            var sending = toDownstream.RunAsync(stop.Token);
            var receiving = toCaller.RunAsync(stop.Token);

            var first = await Task.WhenAny(sending, receiving) == sending ? toDownstream : toCaller;
            reason = idle.IsCancellationRequested ? "idle-timeout"
                : maxAge.IsCancellationRequested ? "max-lifetime"
                : shutdown.IsCancellationRequested ? "shutdown"
                : (first == toDownstream, first.End) switch
                {
                    (true, PumpEnd.WriteFailed) or (false, PumpEnd.ReadFailed) => "downstream-aborted",
                    (false, PumpEnd.Completed) => "downstream-closed",
                    (true, PumpEnd.Completed) => "caller-closed",
                    _ => "caller-aborted",
                };

            // The caller has finished, or the downstream takes no more: what the downstream already sent may still be on
            // its way. In every other case there is nothing left to deliver, or nobody to deliver it to.
            if (first == toDownstream && (first.End is PumpEnd.Completed or PumpEnd.WriteFailed))
                stop.CancelAfter(CloseGrace);
            else
                await stop.CancelAsync();
            await Task.WhenAll(sending, receiving);
        }
        finally
        {
            // Only a downstream that closed by itself lets the caller's connection close in order. Otherwise output may be
            // stuck behind a caller that does not read, and waiting for it would hold the connection open.
            if (toCaller?.End != PumpEnd.Completed)
                context.Abort();

            var elapsed = Stopwatch.GetElapsedTime(started);
            _active.Add(-1, routeTag);
            _duration.Record(elapsed.TotalSeconds, routeTag, new("reason", reason));
            if ((toDownstream?.Error ?? toCaller?.Error) is { } error)
                _logger.LogDebug(error, "WebSocket copy ended with an error {Path}", context.Request.Path);
            _logger.LogInformation("WebSocket closed {Path} {Reason} after {DurationSeconds:F0}s, {BytesFromCaller} bytes from and {BytesToCaller} bytes to the caller",
                context.Request.Path, reason, elapsed.TotalSeconds, toDownstream?.Bytes ?? 0, toCaller?.Bytes ?? 0);
        }
    }

    private enum PumpEnd { Stopped, Completed, ReadFailed, WriteFailed }

    /// <summary>
    /// Copies one direction. It reads again only once the previous bytes are written, so a slow receiver slows the
    /// sender down through TCP, and the gateway holds no more than this buffer and the server's own bounded ones.
    /// </summary>
    private sealed class Pump(Stream from, Stream to, CancellationTokenSource idle, TimeSpan idleTimeout)
    {
        public PumpEnd End { get; private set; }
        public Exception? Error { get; private set; }
        public long Bytes { get; private set; }

        /// <summary>Never throws: how it ended is in <see cref="End"/>.</summary>
        public async Task RunAsync(CancellationToken ct)
        {
            var buffer = ArrayPool<byte>.Shared.Rent(BufferSize);
            var reading = true;
            try
            {
                while (true)
                {
                    reading = true;
                    var read = await from.ReadAsync(buffer, ct);
                    if (read == 0)
                    {
                        End = PumpEnd.Completed;
                        return;
                    }
                    reading = false;
                    await to.WriteAsync(buffer.AsMemory(0, read), ct);
                    await to.FlushAsync(ct);
                    Bytes += read;
                    idle.CancelAfter(idleTimeout);
                }
            }
            catch (Exception ex)
            {
                End = ct.IsCancellationRequested ? PumpEnd.Stopped : reading ? PumpEnd.ReadFailed : PumpEnd.WriteFailed;
                Error = End == PumpEnd.Stopped ? null : ex;
            }
            finally
            {
                ArrayPool<byte>.Shared.Return(buffer);
            }
        }
    }
}
