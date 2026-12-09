using Microsoft.AspNetCore.Http;

namespace ApiGateway.Tests;

/// <summary>
/// The query as forwarded: each value means what the client's form encoding meant ("+" a space, "%2B" a plus), the same
/// as ASP.NET's <c>Request.Query</c> that the <c>{query:name}</c> scope check reads, so the value checked is the value sent.
/// </summary>
public class QueryStringsTests
{
    [Theory]
    [InlineData("?project=Tide+notes", "Tide notes")]
    [InlineData("?project=Tide%20notes", "Tide notes")]
    [InlineData("?project=a%2Bb", "a+b")]
    [InlineData("?project=a%2bb", "a+b")]
    [InlineData("?project=x", "x")]
    public void A_value_is_form_decoded(string query, string expected)
    {
        var forwarded = Forwarded(query);
        Assert.Contains(("project", (string?)expected), forwarded);
        Assert.Equal(new DefaultHttpContext { Request = { QueryString = new QueryString(query) } }.Request.Query["project"].ToString(), expected);
    }

    [Theory]
    [InlineData("?project=Tide+notes", "?project=Tide%20notes")]
    [InlineData("?project=a%2Bb", "?project=a%2Bb")]
    public void A_value_is_sent_on_with_its_meaning(string query, string sent)
        => Assert.StartsWith(sent + "&", QueryStrings.AddQueryParams("", Forwarded(query)));

    [Fact]
    public void A_key_is_form_decoded_too()
        => Assert.Contains(("my key", (string?)"v"), Forwarded("?my+key=v"));

    [Fact]
    public void A_comma_still_explodes_a_value()
        => Assert.Equal([("ids", "1"), ("ids", "2")], Forwarded("?ids=1,2").Where(p => p.Key == "ids").Select(p => (p.Key, p.Value)));

    private static (string Key, string? Value)[] Forwarded(string query)
    {
        var http = new DefaultHttpContext();
        http.Request.QueryString = new QueryString(query);
        return QueryStrings.GetQueryString(http.Request, "acme", "u1");
    }
}
