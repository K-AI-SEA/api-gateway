//! Matching, rewriting and URL building: the cases of the .NET suite, on the library.

use api_gateway::config::{self, Node};
use api_gateway::routes::{self, Route, Selected};
use api_gateway::url::{self, cache_url, rewrite, translate_url};
use serde_json::{Value, json};

fn table(routes_json: Value) -> Vec<Route> {
    routes::load(&config::build(Some(&json!({ "proxyConfig": routes_json })), &[])).unwrap()
}

fn selected(routes: &[Route], path: &str, method: &str) -> String {
    match routes::select(routes, path, method) {
        Selected::Route(route) => route.proxy_name.clone(),
        Selected::NoPath => "no path".into(),
        Selected::NoMethod => "no method".into(),
    }
}

fn route(name: &str, api_url: &str, method: Option<&str>) -> Value {
    let mut out = json!({ "ProxyName": name, "ApiUrl": api_url });
    if let Some(method) = method {
        out["Method"] = json!(method);
    }
    out
}

#[test]
fn templates_match_by_segment_as_a_case_insensitive_prefix() {
    for (path, template, expected) in [
        ("/v1/me/wallet", "v1/me/wallet", true),
        ("/v1/me/wallet/withdraw", "v1/me/wallet", true),
        ("/v1/me", "v1/me/wallet", false),
        ("/V1/ME/WALLET", "v1/me/wallet", true),
        ("/v1/bet/abc/cancel", "v1/bet/{betId}/cancel", true),
        ("/v1/bet/abc/settle", "v1/bet/{betId}/cancel", false),
    ] {
        let routes = table(json!([route("r", template, None)]));
        assert_eq!(selected(&routes, path, "GET") == "r", expected, "{path} {template}");
    }
}

#[test]
fn literal_and_longer_templates_win_whatever_the_file_order() {
    let all = route("all", "v1/admin/result/all/{eventType}/{eventId}", None);
    let param = route("param", "v1/admin/result/{eventType}/{eventId}/{marketId}", None);
    for routes in [table(json!([all, param])), table(json!([param, all]))] {
        assert_eq!(selected(&routes, "/v1/admin/result/all/B/E", "GET"), "all");
        assert_eq!(selected(&routes, "/v1/admin/result/B/E/M", "GET"), "param");
    }
    let routes = table(json!([route("short", "v1/me", None), route("long", "v1/me/{x}/withdraw", None)]));
    assert_eq!(selected(&routes, "/v1/me/a/withdraw/more", "GET"), "long");
}

#[test]
fn method_selection_prefers_specificity_then_a_named_method() {
    let brand = "v1/admin/brand/{brand}";
    let routes = table(json!([
        route("get", brand, Some("GET")),
        route("put", brand, Some("PUT")),
        route("icon", "v1/admin/brand/{brand}/icon/{iconName}", None),
    ]));
    for method in ["GET", "POST"] {
        assert_eq!(selected(&routes, "/v1/admin/brand/acme/icon/a.svg", method), "icon");
    }
    assert_eq!(selected(&routes, "/v1/admin/brand/acme", "DELETE"), "no method");

    let routes = table(json!([route("any", brand, None), route("get", brand, Some("GET"))]));
    assert_eq!(selected(&routes, "/v1/admin/brand/acme", "GET"), "get");
    assert_eq!(selected(&routes, "/v1/admin/brand/acme", "POST"), "any");

    let routes = table(json!([
        route("get", brand, Some("GET")),
        route("post", "v1/admin/brand/{brand}/icon/{n}", Some("POST"))
    ]));
    assert_eq!(selected(&routes, "/v1/admin/brand/acme/icon/a.svg", "GET"), "get");
}

#[test]
fn urls_are_rewritten() {
    assert_eq!(
        rewrite(
            "v1/bet/abc/cancel?q=1",
            "v1/bet/{betId}/cancel",
            "v1/bet/{betId}/cancel",
            None,
            None
        ),
        "v1/bet/abc/cancel?q=1"
    );
    assert_eq!(
        rewrite("v1/sport/soccer/epl", "v1/sport", "v1/sport", None, None),
        "v1/sport/soccer/epl"
    );
    assert_eq!(
        rewrite("v1/settings", "v1/settings", "v1/user/{userId}/settings", Some("user 42"), None),
        "v1/user/user%2042/settings"
    );
    assert_eq!(
        rewrite("v3/event/nav?brand=x&cats=a&cats=b", "v3/event/nav", "v3/event/nav", None, None),
        "v3/event/nav?brand=x&cats=a&cats=b"
    );
    assert_eq!(
        rewrite("v1/brandui", "v1/brandui", "v1/brand/{brand}", None, Some("acme co")),
        "v1/brand/acme%20co"
    );
    assert_eq!(
        rewrite(
            "v1/admin/brand/other",
            "v1/admin/brand/{brand}",
            "v1/brand/{brand}",
            None,
            Some("acme")
        ),
        "v1/brand/other"
    );
    assert_eq!(
        rewrite(
            "v1/me/addresses",
            "v1/me/addresses",
            "v1/crypto/{brand}/{userId}",
            Some("u1"),
            Some("acme")
        ),
        "v1/crypto/acme/u1"
    );
}

#[test]
fn cache_and_translate_urls_are_built() {
    let none: [String; 0] = [];
    assert_eq!(
        cache_url("http://offer-offerings:8080", "v3/event/nav?brand=x", &none, &none, None),
        "cache?url=http%3A%2F%2Foffer-offerings%3A8080%2Fv3%2Fevent%2Fnav%3Fbrand%3Dx"
    );
    let full = cache_url(
        "http://svc:8080/",
        "/v1/nav",
        &["brand".into(), "categories".into()],
        &["userid".into()],
        Some(30),
    );
    assert_eq!(
        full,
        "cache?cacheVar=brand&cacheVar=categories&cacheHeader=userid&url=http%3A%2F%2Fsvc%3A8080%2Fv1%2Fnav&ttl=30"
    );
    assert_eq!(
        translate_url("http://offer-offering:8080/", "v3/nav?brand=x&lang=zh"),
        "translate/v3/nav?brand=x&lang=zh&translateUpstream=http%3A%2F%2Foffer-offering%3A8080"
    );
    assert_eq!(
        translate_url("http://svc:8080", "/v1/nav"),
        "translate/v1/nav?translateUpstream=http%3A%2F%2Fsvc%3A8080"
    );
}

#[test]
fn a_translated_cached_route_keys_on_lang_and_only_then() {
    let routes = table(json!([
        { "ApiUrl": "v1/a", "Translate": true, "Cache": { "CacheVars": ["brand"] } },
        { "ApiUrl": "v1/b", "Cache": { "CacheVars": ["brand"] } },
    ]));
    assert_eq!(routes[0].cache.as_ref().unwrap().vars, ["brand", "lang"]);
    assert_eq!(routes[1].cache.as_ref().unwrap().vars, ["brand"]);
    assert!(!routes[1].translate);
}

#[test]
fn queries_are_form_decoded_and_identity_comes_from_headers() {
    let forwarded = |raw: &str| url::forwarded_query(raw, None, None, true);
    for (raw, expected) in [
        ("project=Tide+notes", "Tide notes"),
        ("project=Tide%20notes", "Tide notes"),
        ("project=a%2bb", "a+b"),
    ] {
        assert_eq!(forwarded(raw), [("project".into(), Some(expected.into()))]);
    }
    assert_eq!(url::add_query("", &forwarded("project=Tide+notes")), "?project=Tide%20notes");
    assert_eq!(forwarded("my+key=v"), [("my key".into(), Some("v".into()))]);
    assert_eq!(
        forwarded("ids=1,2"),
        [("ids".into(), Some("1".into())), ("ids".into(), Some("2".into()))]
    );
    assert_eq!(
        url::add_query("a", &url::forwarded_query("UserId=x&Brand=y", Some("acme"), Some("u1"), true)),
        "a?brand=acme&userId=u1"
    );
}

#[test]
fn dot_segments_and_encoded_slashes() {
    assert_eq!(url::request_path("/a/b/../c"), "/a/c");
    assert_eq!(url::request_path("/a/%2e%2e/%2E/c"), "/c");
    assert_eq!(url::request_path("/../.."), "/");
    assert_eq!(url::request_path("/a%2Fb/c%20d"), "/a%2Fb/c d");
}

fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
}

#[test]
fn configuration_layers_as_in_dotnet() {
    let file = json!({ "Precedence": { "File": "file", "Dotnet": "file" } });
    let vars = env(&[
        ("GLOBAL_Precedence__Alone", "global"),
        ("GLOBAL_Precedence__File", "global"),
        ("GLOBAL_Logging__LogLevel__Default", "global"),
        ("DOTNET_precedence__dotnet", "dotnet"),
    ]);
    let root: Node = config::build(Some(&file), &vars);
    assert_eq!(root.str("Precedence:Alone"), Some("global"));
    assert_eq!(root.str("precedence:file"), Some("file"));
    assert_eq!(root.str("Precedence:Dotnet"), Some("dotnet"));
    assert_eq!(
        root.str("Logging:LogLevel:Default"),
        Some("Information"),
        "built-in settings beat GLOBAL_"
    );
}

#[test]
fn route_files_may_hold_comments_and_trailing_commas() {
    let parsed = config::parse_lenient_json("\u{feff}{ // a\n \"a\": [1, /* b */ ], \"b\": \"//, ]\", }").unwrap();
    assert_eq!(parsed, json!({ "a": [1], "b": "//, ]" }));
    assert!(config::parse_lenient_json("{ nope").is_err());
}
