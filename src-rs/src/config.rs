//! Layered configuration with .NET semantics, so route files and env overrides mean what they did in the C# gateway:
//! a tree of case-insensitive keys, arrays keyed by index, every value a string.

use std::collections::BTreeMap;

use serde_json::Value;

#[derive(Debug, Default, Clone)]
pub struct Node {
    pub value: Option<String>,
    children: BTreeMap<String, (String, Node)>,
}

impl Node {
    pub fn get(&self, path: &str) -> Option<&Node> {
        path.split(':')
            .try_fold(self, |node, key| node.children.get(&key.to_ascii_lowercase()).map(|c| &c.1))
    }

    pub fn str(&self, path: &str) -> Option<&str> {
        self.get(path).and_then(|n| n.value.as_deref())
    }

    fn child_mut(&mut self, key: &str) -> &mut Node {
        &mut self
            .children
            .entry(key.to_ascii_lowercase())
            .or_insert_with(|| (key.to_string(), Node::default()))
            .1
    }

    pub fn set(&mut self, path: &[&str], value: String) {
        path.iter().fold(self, |node, key| node.child_mut(key)).value = Some(value);
    }

    pub fn merge_json(&mut self, json: &Value) {
        match json {
            Value::Object(map) => map.iter().for_each(|(k, v)| self.child_mut(k).merge_json(v)),
            Value::Array(items) => {
                if items.is_empty() {
                    self.value = Some(String::new());
                }
                items
                    .iter()
                    .enumerate()
                    .for_each(|(i, v)| self.child_mut(&i.to_string()).merge_json(v))
            }
            Value::Null => self.value = None,
            Value::String(s) => self.value = Some(s.clone()),
            other => self.value = Some(other.to_string()),
        }
    }

    /// Children as (key, node), numeric keys in numeric order.
    pub fn children(&self) -> Vec<(&str, &Node)> {
        let mut all: Vec<_> = self.children.values().map(|(k, n)| (k.as_str(), n)).collect();
        all.sort_by_key(|(k, _)| (k.parse::<u64>().unwrap_or(u64::MAX), k.to_ascii_lowercase()));
        all
    }

    pub fn strings(&self, path: &str) -> Option<Vec<String>> {
        self.get(path)
            .map(|n| n.children().iter().filter_map(|(_, c)| c.value.clone()).collect())
    }

    pub fn int(&self, path: &str, default: i64) -> Result<i64, String> {
        match self.str(path) {
            None | Some("") => Ok(default),
            Some(v) => v.trim().parse().map_err(|_| format!("'{path}' is not a number: '{v}'")),
        }
    }

    pub fn bool(&self, path: &str, default: bool) -> Result<bool, String> {
        match self.str(path).map(str::trim) {
            None | Some("") => Ok(default),
            Some(v) if v.eq_ignore_ascii_case("true") => Ok(true),
            Some(v) if v.eq_ignore_ascii_case("false") => Ok(false),
            Some(v) => Err(format!("'{path}' is not true or false: '{v}'")),
        }
    }
}

/// Parses JSON that may hold `//` and `/* */` comments and trailing commas.
pub fn parse_lenient_json(text: &str) -> Result<Value, serde_json::Error> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    let mut in_string = false;
    // Byte position in `out` of a comma not yet followed by another value.
    let mut pending_comma: Option<usize> = None;
    while let Some(c) = chars.next() {
        if in_string {
            out.push(c);
            match c {
                '\\' => out.extend(chars.next()),
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match c {
            '/' if chars.peek() == Some(&'/') => {
                while chars.peek().is_some_and(|&n| n != '\n') {
                    chars.next();
                }
            }
            '/' if chars.peek() == Some(&'*') => {
                chars.next();
                let mut last = ' ';
                for n in chars.by_ref() {
                    if last == '*' && n == '/' {
                        break;
                    }
                    last = n;
                }
                out.push(' ');
            }
            c => {
                if matches!(c, '}' | ']')
                    && let Some(at) = pending_comma
                {
                    out.replace_range(at..at + 1, " ");
                }
                if !c.is_whitespace() {
                    pending_comma = (c == ',').then_some(out.len());
                    in_string = c == '"';
                }
                out.push(c);
            }
        }
    }
    serde_json::from_str(&out)
}

/// The settings baked into the C# image's appsettings.json.
const DEFAULTS: &str = r#"{"Logging":{"LogLevel":{"Default":"Information"}},"EndPoints":{},"proxyConfig":[]}"#;

/// Lowest to highest: GLOBAL_ env, built-in defaults, env, route file, DOTNET_ env.
pub fn build(route_file: Option<&Value>, env: &[(String, String)]) -> Node {
    let mut root = Node::default();
    let apply = |root: &mut Node, prefix: &str| {
        for (name, value) in env {
            if let Some(rest) = name.strip_prefix(prefix) {
                root.set(&rest.split("__").collect::<Vec<_>>(), value.clone());
            }
        }
    };
    apply(&mut root, "GLOBAL_");
    root.merge_json(&serde_json::from_str(DEFAULTS).expect("built-in defaults"));
    apply(&mut root, "");
    if let Some(file) = route_file {
        root.merge_json(file);
    }
    apply(&mut root, "DOTNET_");
    root
}

#[derive(Debug, Clone)]
pub struct Options {
    pub scopes_header: String,
    pub user_id_header: String,
    pub brand_header: String,
    pub brand_alternates: Vec<String>,
    pub forwarded_identity_headers: Vec<String>,
    pub config_reload_minutes: i64,
    pub endpoint_refresh_minutes: i64,
    pub endpoint_resolve_timeout_seconds: i64,
    pub resource_auth_timeout_seconds: i64,
    pub openapi_fetch_timeout_seconds: i64,
    pub upstream_timeout_seconds: i64,
    pub enable_debug_endpoint: bool,
    pub overwrite_brand_query_param: bool,
    pub websocket_max_connections: i64,
    pub websocket_handshake_timeout_seconds: i64,
    pub websocket_drain_seconds: i64,
}

impl Options {
    pub fn bind(root: &Node) -> Result<Options, String> {
        let text = |path: &str, default: &str| root.str(path).unwrap_or(default).to_ascii_lowercase();
        let list = |path: &str, default: &[&str]| {
            root.strings(path)
                .unwrap_or_else(|| default.iter().map(|s| s.to_string()).collect())
                .iter()
                .map(|s| s.to_ascii_lowercase())
                .collect::<Vec<_>>()
        };
        let version = root.str("gateway:openApi:outputVersion").unwrap_or("3.1").trim().to_string();
        if version != "3.1" {
            return Err(format!("gateway:openApi:outputVersion must be 3.1, not '{version}'."));
        }
        let options = Options {
            scopes_header: text("gateway:headers:scopes", "auth-claim-scopes"),
            user_id_header: text("gateway:headers:userId", "userid"),
            brand_header: text("gateway:headers:brand", "brand"),
            brand_alternates: list("gateway:headers:brandAlternates", &[]),
            forwarded_identity_headers: list("gateway:headers:forwardedIdentityHeaders", &["usertype", "auth-claim-brand"]),
            config_reload_minutes: root.int("gateway:configReloadMinutes", 10)?,
            endpoint_refresh_minutes: root.int("gateway:endpointRefreshMinutes", 5)?,
            endpoint_resolve_timeout_seconds: root.int("gateway:endpointResolveTimeoutSeconds", 2)?,
            resource_auth_timeout_seconds: root.int("gateway:resourceAuthTimeoutSeconds", 5)?,
            openapi_fetch_timeout_seconds: root.int("gateway:openApiFetchTimeoutSeconds", 3)?,
            upstream_timeout_seconds: root.int("gateway:upstreamTimeoutSeconds", 100)?,
            enable_debug_endpoint: root.bool("gateway:enableDebugEndpoint", false)?,
            overwrite_brand_query_param: root.bool("gateway:overwriteBrandQueryParam", true)?,
            websocket_max_connections: root.int("gateway:webSocket:maxConnections", 1000)?,
            websocket_handshake_timeout_seconds: root.int("gateway:webSocket:handshakeTimeoutSeconds", 30)?,
            websocket_drain_seconds: root.int("gateway:webSocket:drainSeconds", 10)?,
        };
        if !(0..=3600).contains(&options.websocket_drain_seconds) {
            return Err("gateway:webSocket:drainSeconds must be 0-3600.".into());
        }
        if options.websocket_max_connections < 1 {
            return Err("gateway:webSocket:maxConnections must be at least 1.".into());
        }
        if !(1..=300).contains(&options.websocket_handshake_timeout_seconds) {
            return Err("gateway:webSocket:handshakeTimeoutSeconds must be 1-300.".into());
        }
        Ok(options)
    }

    pub fn identity_headers(&self) -> Vec<&str> {
        let mut all: Vec<&str> = self
            .forwarded_identity_headers
            .iter()
            .chain([&self.scopes_header, &self.user_id_header, &self.brand_header])
            .chain(&self.brand_alternates)
            .map(String::as_str)
            .collect();
        all.sort_unstable();
        all.dedup();
        all
    }
}
