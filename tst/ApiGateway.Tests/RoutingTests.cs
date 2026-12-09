namespace ApiGateway.Tests;

/// <summary>Path matching and URL rewriting — the pure routing core, no host required.</summary>
public class RoutingTests
{
    [Theory]
    [InlineData("/v1/me/wallet", "v1/me/wallet", true)]
    [InlineData("/v1/me/wallet/withdraw", "v1/me/wallet", true)]   // template matches a prefix
    [InlineData("/v1/me", "v1/me/wallet", false)]                  // path shorter than template
    [InlineData("/V1/ME/WALLET", "v1/me/wallet", true)]            // case-insensitive
    [InlineData("/v1/bet/abc/cancel", "v1/bet/{betId}/cancel", true)]
    [InlineData("/v1/bet/abc/settle", "v1/bet/{betId}/cancel", false)]
    public void PathMatchesTemplate_matches_by_segment(string path, string template, bool expected) =>
        Assert.Equal(expected, HttpMessageLogic.PathMatchesTemplate(path, template));

    private const string AllRoute = "v1/admin/result/all/{brand}/{eventId}";
    private const string ParamRoute = "v1/admin/result/{brand}/{eventId}/{marketType}";

    [Theory]
    [InlineData("/v1/admin/result/all/B/E", AllRoute)]
    [InlineData("/v1/admin/result/B/E/M", ParamRoute)]
    public void RankMatches_prefers_literal_segments_regardless_of_file_order(string path, string expected)
    {
        Assert.Equal(expected, HttpMessageLogic.RankMatches(path, [AllRoute, ParamRoute], t => t)[0]);
        Assert.Equal(expected, HttpMessageLogic.RankMatches(path, [ParamRoute, AllRoute], t => t)[0]);
    }

    [Fact]
    public void RankMatches_still_prefers_longer_templates_over_prefix_matches()
    {
        var ranked = HttpMessageLogic.RankMatches("/v1/me/wallet/withdraw/balance", ["v1/me/wallet", "v1/me/{x}/withdraw/balance"], t => t);
        Assert.Equal("v1/me/{x}/withdraw/balance", ranked[0]);
    }

    private sealed record Route(string ApiUrl, string? Method);

    private static readonly Route BrandGet = new("v1/admin/brand/{brand}", "GET");
    private static readonly Route BrandPut = new("v1/admin/brand/{brand}", "PUT");
    private static readonly Route IconAnyMethod = new("v1/admin/brand/{brand}/icon/{iconName}", null);

    private static Route? Select(string path, string method, params Route[] routes) =>
        HttpMessageLogic.SelectForMethod(HttpMessageLogic.RankMatches(path, routes, r => r.ApiUrl), method, r => r.ApiUrl, r => r.Method);

    [Theory]
    [InlineData("GET")]
    [InlineData("POST")]
    public void A_more_specific_method_agnostic_route_beats_a_shorter_route_naming_the_method(string method)
        => Assert.Same(IconAnyMethod, Select("/v1/admin/brand/acme/icon/mainIcon.svg", method, BrandGet, BrandPut, IconAnyMethod));

    [Fact]
    public void At_the_same_specificity_a_route_naming_the_method_beats_a_method_agnostic_one()
    {
        var any = new Route("v1/admin/brand/{brand}", null);
        Assert.Same(BrandGet, Select("/v1/admin/brand/acme", "GET", any, BrandGet));
        Assert.Same(any, Select("/v1/admin/brand/acme", "POST", any, BrandGet));
    }

    [Fact]
    public void A_less_specific_route_is_used_when_no_more_specific_one_accepts_the_method()
    {
        var iconPostOnly = new Route("v1/admin/brand/{brand}/icon/{iconName}", "POST");
        Assert.Same(BrandGet, Select("/v1/admin/brand/acme/icon/mainIcon.svg", "GET", BrandGet, iconPostOnly));
    }

    [Fact]
    public void No_route_accepting_the_method_selects_nothing()
        => Assert.Null(Select("/v1/admin/brand/acme", "DELETE", BrandGet, BrandPut));

    [Fact]
    public void RewriteUrl_substitutes_path_parameters()
    {
        var result = HttpMessageLogic.RewriteUrl("v1/admin/bet/abc/cancel?q=1", "v1/admin/bet/{betId}/cancel", "v1/bet/{betId}/cancel");
        Assert.Equal("v1/bet/abc/cancel?q=1", result);
    }

    [Fact]
    public void RewriteUrl_preserves_trailing_segments_beyond_the_template()
    {
        var result = HttpMessageLogic.RewriteUrl("v2/event/sports/soccer/epl", "v2/event/sports", "v1/sport");
        Assert.Equal("v1/sport/soccer/epl", result);
    }

    [Fact]
    public void RewriteUrl_substitutes_userId_from_the_identity_header()
    {
        var result = HttpMessageLogic.RewriteUrl("v1/me/settings", "v1/me/settings", "v1/user/{userId}/settings", "user 42");
        Assert.Equal("v1/user/user%2042/settings", result);
    }

    [Fact]
    public void RewriteUrl_keeps_the_query_string_untouched()
    {
        var result = HttpMessageLogic.RewriteUrl("v3/nav?brand=x&cats=a&cats=b", "v3/nav", "v3/event/nav");
        Assert.Equal("v3/event/nav?brand=x&cats=a&cats=b", result);
    }
}
