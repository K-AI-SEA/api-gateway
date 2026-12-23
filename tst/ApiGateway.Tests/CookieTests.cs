using Microsoft.AspNetCore.Builder;
using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;
using Microsoft.AspNetCore.Http;
using Microsoft.Extensions.DependencyInjection;
using Microsoft.Extensions.Hosting;

namespace ApiGateway.Tests;

/// <summary>A cookie belongs to the caller: the gateway passes theirs on and keeps none of its own.</summary>
public class CookieTests
{
    private static CancellationToken Ct => TestContext.Current.CancellationToken;

    [Fact]
    public async Task A_downstream_cookie_is_not_sent_with_a_later_request()
    {
        var cookies = new List<string>();
        var builder = WebApplication.CreateSlimBuilder(["--urls=http://127.0.0.1:0", "--Logging:LogLevel:Default=None"]);
        await using var downstream = builder.Build();
        downstream.Run(context =>
        {
            cookies.Add(context.Request.Headers.Cookie.ToString());
            context.Response.Headers.SetCookie = "session=first-caller; Path=/";
            return Task.CompletedTask;
        });
        await downstream.StartAsync(Ct);

        // The compose stack mounts a route file that would override these routes.
        var routeFile = Environment.GetEnvironmentVariable("GATEWAY_ROUTE_FILE");
        Environment.SetEnvironmentVariable("GATEWAY_ROUTE_FILE", "/nonexistent/routes.json");
        await using var gateway = GatewayHost.Build([
            "--urls=http://127.0.0.1:0",
            "--Logging:LogLevel:Default=None",
            $"--EndPoints:svc={Address(downstream)}",
            "--proxyConfig:0:ProxyName=svc",
            "--proxyConfig:0:ApiUrl=v1/a",
            "--proxyConfig:0:ProxyUrl=v1/a",
        ]);
        Environment.SetEnvironmentVariable("GATEWAY_ROUTE_FILE", routeFile);
        await gateway.StartAsync(Ct);
        using var caller = new HttpClient(new SocketsHttpHandler { UseCookies = false }) { BaseAddress = new Uri(Address(gateway)) };

        (await caller.GetAsync("v1/a", Ct)).EnsureSuccessStatusCode();
        (await caller.GetAsync("v1/a", Ct)).EnsureSuccessStatusCode();
        using var own = new HttpRequestMessage(HttpMethod.Get, "v1/a");
        own.Headers.Add("Cookie", "mine=1");
        (await caller.SendAsync(own, Ct)).EnsureSuccessStatusCode();

        Assert.Equal(["", "", "mine=1"], cookies);
    }

    private static string Address(WebApplication app) =>
        app.Services.GetRequiredService<IServer>().Features.Get<IServerAddressesFeature>()!.Addresses.First();
}
