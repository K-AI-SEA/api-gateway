//! The route table: binding, load-time checks, matching and scope predicates.

use std::collections::HashSet;

use crate::config::Node;
use crate::url::{self, placeholder, replace_ignore_case, segments};

#[derive(Debug, Clone)]
pub struct Cache {
    pub vars: Vec<String>,
    pub headers: Vec<String>,
    pub ttl_seconds: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct Async {
    pub max_wait_seconds: i64,
    pub timeout_seconds: Option<i64>,
    pub result_ttl_seconds: i64,
}

#[derive(Debug, Clone)]
pub struct WebSocket {
    pub idle_timeout_seconds: u64,
    pub max_lifetime_seconds: u64,
}

#[derive(Debug, Clone)]
pub struct ResourceAuth {
    pub service: String,
    pub url: String,
    pub property: String,
}

#[derive(Debug, Clone)]
pub struct Route {
    pub proxy_name: String,
    pub proxy_url: String,
    pub api_url: String,
    pub method: Option<String>,
    pub any: Vec<String>,
    pub all: Vec<String>,
    pub response_path: Option<String>,
    pub resource_auth: Option<ResourceAuth>,
    pub cache: Option<Cache>,
    pub translate: bool,
    pub run_async: Option<Async>,
    pub websocket: Option<WebSocket>,
}

const WAIT_CEILING_SECONDS: i64 = 50;
const MAX_RESULT_TTL_SECONDS: i64 = 86400;
const LIFETIME_CEILING_SECONDS: i64 = 7 * 86400;

pub fn load(root: &Node) -> Result<Vec<Route>, String> {
    let global = root.strings("globalRequiredScopes").unwrap_or_default();
    let max_timeout = root.int("gateway:async:maxTimeoutSeconds", 30)?;
    let has_scheduler = root.str("EndPoints:scheduler").is_some_and(|s| !s.is_empty());
    let entries = root.get("proxyConfig").map(Node::children).unwrap_or_default();
    let mut errors = Vec::new();
    let mut routes = Vec::with_capacity(entries.len());
    for (_, node) in entries {
        let text = |key: &str| node.str(key).map(str::to_string);
        let api_url = text("ApiUrl").unwrap_or_default();
        let strings = |key: &str| node.strings(key).unwrap_or_default();
        let translate = node.bool("Translate", false)?;
        // As the .NET binder: a section with nothing in it does not make a Cache.
        let cache = match node.get("Cache").filter(|c| !c.children().is_empty()) {
            None => None,
            Some(c) => {
                let mut vars = c.strings("CacheVars").unwrap_or_default();
                if translate && !vars.iter().any(|v| v == "lang") {
                    vars.push("lang".into());
                }
                let ttl_seconds = match c.str("TtlSeconds") {
                    None | Some("") => None,
                    Some(_) => Some(c.int("TtlSeconds", 0)?),
                };
                Some(Cache {
                    vars,
                    headers: c.strings("CacheHeaders").unwrap_or_default(),
                    ttl_seconds,
                })
            }
        };
        let run_async = match node.get("Async") {
            None => None,
            Some(a) => Some(Async {
                max_wait_seconds: a.int("MaxWaitSeconds", 25)?,
                timeout_seconds: match a.str("TimeoutSeconds") {
                    None | Some("") => None,
                    Some(_) => Some(a.int("TimeoutSeconds", 0)?),
                },
                result_ttl_seconds: a.int("ResultTtlSeconds", 3600)?,
            }),
        };
        let mut all = strings("AllScopesPredicate");
        if !global.is_empty() {
            all.extend(global.iter().cloned());
            let mut seen = HashSet::new();
            all.retain(|s| seen.insert(s.clone()));
        }
        let any = strings("AnyScopesPredicate");
        let method = text("Method");
        let response_path = text("ResponsePath").filter(|s| !s.is_empty());

        let websocket = match node.get("WebSocket") {
            None => None,
            Some(w) => {
                let idle = w.int("IdleTimeoutSeconds", 300)?;
                let lifetime = w.int("MaxLifetimeSeconds", 86400)?;
                let mut fail = |why: String| errors.push(format!("WebSocket route '{api_url}' {why}"));
                if w.value.as_deref().is_some_and(|v| !v.is_empty()) {
                    fail("must be an object such as {}; leave it out to turn it off".into());
                }
                if method.as_deref().is_some_and(|m| !m.eq_ignore_ascii_case("GET")) {
                    fail("cannot set a Method other than GET (a handshake is a GET)".into());
                }
                for (set, name) in [(cache.is_some(), "Cache"), (translate, "Translate"), (run_async.is_some(), "Async")] {
                    if set {
                        fail(format!("cannot also set {name}"));
                    }
                }
                if response_path.is_some() {
                    fail("cannot also set ResponsePath".into());
                }
                for (value, name) in [(idle, "IdleTimeoutSeconds"), (lifetime, "MaxLifetimeSeconds")] {
                    if !(1..=LIFETIME_CEILING_SECONDS).contains(&value) {
                        fail(format!("{name} must be 1-{LIFETIME_CEILING_SECONDS}"));
                    }
                }
                Some(WebSocket {
                    idle_timeout_seconds: idle.max(1) as u64,
                    max_lifetime_seconds: lifetime.max(1) as u64,
                })
            }
        };

        if let Some(a) = &run_async {
            let mut fail = |why: String| errors.push(format!("Async route '{api_url}' {why}"));
            if any.is_empty() && all.is_empty() {
                fail("needs a scope predicate (the caller owns the job)".into());
            }
            if cache.is_some() {
                fail("cannot also set Cache".into());
            }
            if translate {
                fail("cannot also set Translate".into());
            }
            if response_path.is_some() {
                fail("cannot also set ResponsePath".into());
            }
            if !has_scheduler {
                fail("needs an EndPoints:scheduler entry".into());
            }
            if !(0..=WAIT_CEILING_SECONDS).contains(&a.max_wait_seconds) {
                fail(format!("MaxWaitSeconds must be 0-{WAIT_CEILING_SECONDS}"));
            }
            if a.timeout_seconds.is_some_and(|t| t < 1 || t > max_timeout) {
                fail(format!(
                    "TimeoutSeconds must be 1-{max_timeout} (gateway:async:maxTimeoutSeconds, which mirrors the scheduler's limit)"
                ));
            }
            if !(1..=MAX_RESULT_TTL_SECONDS).contains(&a.result_ttl_seconds) {
                fail(format!("ResultTtlSeconds must be 1-{MAX_RESULT_TTL_SECONDS}"));
            }
        }

        routes.push(Route {
            proxy_name: text("ProxyName").unwrap_or_default(),
            proxy_url: text("ProxyUrl").unwrap_or_default(),
            resource_auth: node.get("ResourceAuth").filter(|r| !r.children().is_empty()).map(|r| ResourceAuth {
                service: r.str("Service").unwrap_or_default().into(),
                url: r.str("Url").unwrap_or_default().into(),
                property: r.str("Property").unwrap_or("Brand").into(),
            }),
            api_url,
            method,
            any,
            all,
            response_path,
            cache,
            translate,
            run_async,
            websocket,
        });
    }
    if errors.is_empty() { Ok(routes) } else { Err(errors.join("; ")) }
}

fn matches(path: &str, api_url: &str) -> bool {
    let (path, template) = (segments(path), segments(api_url));
    path.len() >= template.len()
        && template
            .iter()
            .zip(&path)
            .all(|(t, p)| placeholder(t).is_some() || t.to_lowercase() == p.to_lowercase())
}

/// More segments first, then literals before placeholders, read left to right.
fn specificity(api_url: &str) -> (usize, String) {
    let literals = segments(api_url)
        .iter()
        .map(|t| if placeholder(t).is_some() { '0' } else { '1' })
        .collect();
    (api_url.matches('/').count(), literals)
}

pub enum Selected<'a> {
    Route(&'a Route),
    NoPath,
    NoMethod,
}

pub fn select<'a>(routes: &'a [Route], path: &str, method: &str) -> Selected<'a> {
    let mut ranked: Vec<_> = routes
        .iter()
        .filter(|r| matches(path, &r.api_url))
        .map(|r| (specificity(&r.api_url), r))
        .collect();
    if ranked.is_empty() {
        return Selected::NoPath;
    }
    ranked.sort_by(|a, b| b.0.cmp(&a.0)); // stable: equal specificity keeps file order
    for level in ranked.chunk_by(|a, b| a.0 == b.0) {
        let mut any_method = None;
        for (_, route) in level {
            match &route.method {
                None => any_method = any_method.or(Some(*route)),
                Some(m) if m.eq_ignore_ascii_case(method) => return Selected::Route(route),
                Some(_) => {}
            }
        }
        if let Some(route) = any_method {
            return Selected::Route(route);
        }
    }
    Selected::NoMethod
}

impl Route {
    pub fn has_predicates(&self) -> bool {
        !self.any.is_empty() || !self.all.is_empty()
    }

    pub fn has_placeholders(&self) -> bool {
        self.any.iter().chain(&self.all).any(|p| p.contains('{'))
    }

    /// The lookup to make before the predicates can be filled in.
    pub fn resource_lookup(&self) -> Option<&ResourceAuth> {
        self.resource_auth
            .as_ref()
            .filter(|_| self.any.iter().chain(&self.all).any(|p| p.contains("{resource:")))
    }

    pub fn resource_url(&self, template: &str, path: &str) -> String {
        segments(&self.api_url)
            .iter()
            .zip(segments(path))
            .fold(template.to_string(), |url, (t, p)| match placeholder(t) {
                Some(name) => url.replace(&format!("{{{name}}}"), p),
                None => url,
            })
    }
}

pub struct Identity<'a> {
    pub user_id: Option<&'a str>,
    pub brand: Option<&'a str>,
    pub resource: Option<&'a str>,
    pub path: &'a str,
    pub query: &'a url::Query,
}

fn substitute(pattern: &str, route: &Route, id: &Identity) -> String {
    let mut out = pattern.to_string();
    if let Some(user_id) = id.user_id {
        out = replace_ignore_case(&out, "{userId}", user_id).replace("{0}", user_id);
    }
    if let Some(brand) = id.brand.filter(|b| !b.is_empty()) {
        out = replace_ignore_case(&out, "{brand}", brand);
    }
    if let (Some(auth), Some(value)) = (&route.resource_auth, id.resource.filter(|v| !v.is_empty())) {
        out = replace_ignore_case(&out, &format!("{{resource:{}}}", auth.property), value);
    }
    for (template, segment) in segments(&route.api_url).iter().zip(segments(id.path)) {
        if let Some(name) = placeholder(template) {
            out = replace_ignore_case(&out, &format!("{{path:{name}}}"), &url::unescape_data(segment));
        }
    }
    let mut from = 0;
    while let Some(start) = out.to_ascii_lowercase()[from..].find("{query:").map(|i| i + from) {
        let name_start = start + "{query:".len();
        let Some(end) = out[name_start..].find('}').map(|i| i + name_start) else {
            break;
        };
        let mut values = id.query.iter().filter(|(k, _)| k.eq_ignore_ascii_case(&out[name_start..end]));
        match (values.next(), values.next()) {
            (Some((_, Some(value))), None) if !value.is_empty() => {
                let token = out[start..=end].to_string();
                out = replace_ignore_case(&out, &token, value);
                from = start + value.len();
            }
            _ => from = end + 1,
        }
    }
    out
}

/// `Any` needs one of its patterns; `All` needs each, where `a|b` is satisfied by either.
pub fn authorized(route: &Route, scopes_header: Option<&str>, id: &Identity) -> bool {
    if !route.has_predicates() {
        return true;
    }
    let scopes: HashSet<&str> = scopes_header
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let fill = |pattern: &String| {
        if route.has_placeholders() {
            substitute(pattern, route, id)
        } else {
            pattern.clone()
        }
    };
    let any = route.any.is_empty() || route.any.iter().any(|p| scopes.contains(fill(p).as_str()));
    any && route.all.iter().all(|p| {
        let requirement = fill(p);
        if requirement.contains('|') {
            requirement
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .any(|s| scopes.contains(s))
        } else {
            scopes.contains(requirement.as_str())
        }
    })
}
