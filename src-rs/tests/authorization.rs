//! Scope predicates and the checks a route table must pass to load.

use api_gateway::config::{self, Options};
use api_gateway::routes::{self, Identity, Route};
use api_gateway::server::preferred_wait;
use api_gateway::url;
use serde_json::{Value, json};

fn load(file: Value) -> Result<Vec<Route>, String> {
    routes::load(&config::build(Some(&file), &[]))
}

fn route(entry: Value) -> Route {
    load(json!({ "proxyConfig": [entry] })).unwrap().remove(0)
}

fn allows(route: &Route, scopes: &str, path: &str, query: &str, brand: Option<&str>) -> bool {
    let query = url::parse_query(query);
    let id = Identity {
        user_id: Some("u1"),
        brand,
        resource: None,
        path,
        query: &query,
    };
    routes::authorized(route, Some(scopes), &id)
}

fn simple(route: &Route, scopes: &str) -> bool {
    allows(route, scopes, "/v1", "", Some("acme"))
}

#[test]
fn any_and_all() {
    let any = route(json!({ "AnyScopesPredicate": ["events-w", "events-r"] }));
    assert!(simple(&any, "events-r"));
    assert!(!simple(&any, "admin"));
    assert!(!simple(&any, ""));
    assert!(!simple(&any, "Events-R"), "scopes are case sensitive");

    let all = route(json!({ "AllScopesPredicate": ["customers-r|customers-w", "admin"] }));
    assert!(simple(&all, "customers-r, admin"));
    assert!(simple(&all, "customers-w,admin"));
    assert!(!simple(&all, "customers-w"));
    assert!(!simple(&all, "customers-x,admin"));

    let pipe_in_any = route(json!({ "AnyScopesPredicate": ["a|b"] }));
    assert!(!simple(&pipe_in_any, "a"));
    assert!(simple(&route(json!({})), ""));
}

#[test]
fn brand_and_user_placeholders() {
    let by_brand = route(json!({ "AnyScopesPredicate": ["bet-w:b={brand}"] }));
    assert!(simple(&by_brand, "bet-w:b=acme"));
    assert!(!simple(&by_brand, "bet-w:b=other"));
    assert!(!allows(&by_brand, "bet-w:b=acme", "/v1", "", None));
    for pattern in ["user:{userId}", "user:{0}"] {
        assert!(simple(&route(json!({ "AnyScopesPredicate": [pattern] })), "user:u1"));
    }
}

#[test]
fn path_placeholders() {
    let entry = json!({ "ApiUrl": "v1/admin/brand/{brand}", "AnyScopesPredicate": ["brand-r:{path:brand}", "brand-r:*"] });
    let route = route(entry);
    assert!(allows(&route, "brand-r:acme", "/v1/admin/brand/acme", "", None));
    assert!(!allows(&route, "brand-r:acme", "/v1/admin/brand/other", "", None));
    assert!(allows(&route, "brand-r:*", "/v1/admin/brand/other", "", None));
}

#[test]
fn query_placeholders_resolve_only_when_unambiguous() {
    let route = route(json!({ "AnyScopesPredicate": ["brand-r:{query:brand}"] }));
    let allowed = |scope: &str, query: &str| allows(&route, scope, "/v1", query, None);
    assert!(allowed("brand-r:acme", "brand=acme&email=a@b.c"));
    assert!(allowed("brand-r:acme", "Brand=acme"));
    assert!(allowed("brand-r:acme co", "brand=acme%20co"));
    for query in ["", "brand=", "email=a", "brand=acme&brand=other", "brand=other&brand=acme"] {
        assert!(!allowed("brand-r:acme", query), "{query}");
        assert!(!allowed("brand-r:", query), "{query}");
    }
}

#[test]
fn a_resource_lookup_needs_the_placeholder_and_the_block() {
    let auth = json!({ "Service": "s", "Url": "r/{id}" });
    assert!(
        route(json!({ "AllScopesPredicate": ["o:{resource:Brand}"], "ResourceAuth": auth }))
            .resource_lookup()
            .is_some()
    );
    assert!(
        route(json!({ "AllScopesPredicate": ["o:{resource:Brand}"] }))
            .resource_lookup()
            .is_none()
    );
    assert!(
        route(json!({ "AllScopesPredicate": ["o"], "ResourceAuth": auth }))
            .resource_lookup()
            .is_none()
    );
}

#[test]
fn global_scopes_are_added_once_to_every_route() {
    let routes = load(json!({
        "globalRequiredScopes": ["admin"],
        "proxyConfig": [{}, { "AllScopesPredicate": ["audit-r"] }, { "AllScopesPredicate": ["admin"] }]
    }))
    .unwrap();
    assert_eq!(routes[0].all, ["admin"]);
    assert_eq!(routes[1].all, ["audit-r", "admin"]);
    assert_eq!(routes[2].all, ["admin"]);
    assert!(routes[0].has_predicates());
}

fn async_table(change: impl FnOnce(&mut Value)) -> Result<Vec<Route>, String> {
    let mut file = json!({
        "EndPoints": { "scheduler": "http://scheduler/" },
        "proxyConfig": [{ "ApiUrl": "v1/reports/{id}", "AnyScopesPredicate": ["a"], "Async": {} }]
    });
    change(&mut file);
    load(file)
}

#[test]
fn an_empty_async_block_takes_the_defaults() {
    let settings = async_table(|_| {}).unwrap().remove(0).run_async.unwrap();
    assert_eq!(
        (settings.max_wait_seconds, settings.timeout_seconds, settings.result_ttl_seconds),
        (25, None, 3600)
    );
    let raised = async_table(|f| {
        f["gateway"] = json!({ "async": { "maxTimeoutSeconds": 100 } });
        f["proxyConfig"][0]["Async"] = json!({ "TimeoutSeconds": 100 });
    });
    assert!(raised.is_ok());
}

#[test]
fn an_async_route_breaking_a_rule_fails_the_load() {
    for (key, value, message) in [
        ("AnyScopesPredicate", json!([]), "needs a scope predicate"),
        ("Cache", json!({ "TtlSeconds": 60 }), "cannot also set Cache"),
        ("Translate", json!(true), "cannot also set Translate"),
        ("ResponsePath", json!("data"), "cannot also set ResponsePath"),
        ("Async", json!({ "MaxWaitSeconds": 51 }), "MaxWaitSeconds must be 0-50"),
        ("Async", json!({ "TimeoutSeconds": 31 }), "TimeoutSeconds must be 1-30"),
        ("Async", json!({ "TimeoutSeconds": 0 }), "TimeoutSeconds must be 1-30"),
        ("Async", json!({ "ResultTtlSeconds": 86401 }), "ResultTtlSeconds must be 1-86400"),
    ] {
        let error = async_table(|f| f["proxyConfig"][0][key] = value).unwrap_err();
        assert!(error.contains(&format!("Async route 'v1/reports/{{id}}' {message}")), "{error}");
    }
    let error = async_table(|f| f["EndPoints"] = json!({ "scheduler": "" })).unwrap_err();
    assert!(error.contains("needs an EndPoints:scheduler entry"), "{error}");
}

#[test]
fn websocket_settings_are_checked_when_the_table_loads() {
    for (entry, error) in [
        (json!({ "WebSocket": {} }), None),
        (json!({ "WebSocket": {}, "Method": "get" }), None),
        (
            json!({ "WebSocket": { "IdleTimeoutSeconds": 60, "MaxLifetimeSeconds": 604800 } }),
            None,
        ),
        (json!({ "WebSocket": null }), None),
        (json!({ "WebSocket": false }), Some("must be an object")),
        (json!({ "WebSocket": true }), Some("must be an object")),
        (json!({ "WebSocket": {}, "Method": "POST" }), Some("Method")),
        (json!({ "WebSocket": {}, "Cache": { "TtlSeconds": 5 } }), Some("Cache")),
        (json!({ "WebSocket": {}, "Translate": true }), Some("Translate")),
        (json!({ "WebSocket": {}, "ResponsePath": "data" }), Some("ResponsePath")),
        (json!({ "WebSocket": {}, "Async": {}, "AnyScopesPredicate": ["a"] }), Some("Async")),
        (json!({ "WebSocket": { "IdleTimeoutSeconds": 0 } }), Some("IdleTimeoutSeconds")),
        (json!({ "WebSocket": { "MaxLifetimeSeconds": 604801 } }), Some("MaxLifetimeSeconds")),
    ] {
        let result = load(json!({ "EndPoints": { "scheduler": "http://s/" }, "proxyConfig": [entry] }));
        match error {
            None => assert!(result.is_ok(), "{entry}: {:?}", result.err()),
            Some(expected) => assert!(result.unwrap_err().contains(expected), "{entry}"),
        }
    }
}

#[test]
fn the_wait_preference_is_read_and_capped() {
    for (header, expected) in [
        ("wait=10", Some(10)),
        ("respond-async, wait=5", Some(5)),
        ("handling=lenient; wait=\"7\"", Some(7)),
        ("WAIT = 3", Some(3)),
        ("wait=600", Some(50)),
        ("respond-async", None),
        ("wait=-1", None),
        ("wait=soon", None),
    ] {
        assert_eq!(preferred_wait(&[header.to_string()]), expected, "{header}");
    }
}

#[test]
fn gateway_options_bind_with_defaults() {
    let file = json!({ "gateway": { "headers": { "scopes": "X-Scopes", "userId": "x-user" }, "enableDebugEndpoint": true } });
    let options = Options::bind(&config::build(Some(&file), &[])).unwrap();
    assert_eq!(
        (options.scopes_header.as_str(), options.user_id_header.as_str()),
        ("x-scopes", "x-user")
    );
    assert_eq!(options.brand_header, "brand");
    assert!(options.enable_debug_endpoint);
    assert!(!Options::bind(&config::build(None, &[])).unwrap().enable_debug_endpoint);
    let bad = json!({ "gateway": { "webSocket": { "maxConnections": 0 } } });
    assert!(Options::bind(&config::build(Some(&bad), &[])).is_err());
}
