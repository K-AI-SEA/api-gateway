//! The URL rules of the C# gateway, reproduced byte for byte: cache keys depend on them.

use std::fmt::Write;

/// `Uri.EscapeDataString`: everything but RFC 3986 unreserved characters.
pub fn escape_data(value: &str) -> String {
    escape(value, |b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

fn escape(value: &str, keep: impl Fn(u8) -> bool) -> String {
    let mut out = String::with_capacity(value.len());
    for &b in value.as_bytes() {
        if keep(b) {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn hex_at(bytes: &[u8], i: usize) -> Option<u8> {
    let digit = |b: &u8| (*b as char).to_digit(16);
    Some((digit(bytes.get(i)?)? * 16 + digit(bytes.get(i + 1)?)?) as u8)
}

fn decode(value: &str, keep_encoded: impl Fn(u8) -> bool) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i] == b'%').then(|| hex_at(bytes, i + 1)).flatten() {
            Some(b) if !keep_encoded(b) => {
                out.push(b);
                i += 3;
            }
            _ => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| value.to_string())
}

/// `Uri.UnescapeDataString`.
pub fn unescape_data(value: &str) -> String {
    decode(value, |_| false)
}

/// A request path as ASP.NET exposes it: decoded except `%2F`, dot segments removed.
/// Without the second step `/a/../b` would be authorized as one route and served as another.
pub fn request_path(raw: &str) -> String {
    let decoded = decode(raw, |b| b == b'/' || b == 0);
    let mut segments: Vec<&str> = Vec::new();
    let mut parts = decoded.trim_start_matches('/').split('/').peekable();
    while let Some(part) = parts.next() {
        match part {
            "." | ".." => {
                if part == ".." {
                    segments.pop();
                }
                if parts.peek().is_none() {
                    segments.push("");
                }
            }
            other => segments.push(other),
        }
    }
    format!("/{}", segments.join("/"))
}

/// Encodes a path and query for the request line, leaving what is already a valid escape.
pub fn encode_for_wire(url: &str) -> String {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    let encode = |part: &str, is_query: bool| {
        let bytes = part.as_bytes();
        let mut out = String::with_capacity(part.len());
        for (i, &b) in bytes.iter().enumerate() {
            let keep = b.is_ascii_alphanumeric()
                || b"-._~!$&'()*+,;=:@/[]".contains(&b)
                || (is_query && b == b'?')
                || (b == b'%' && hex_at(bytes, i + 1).is_some());
            if keep {
                out.push(b as char);
            } else {
                let _ = write!(out, "%{b:02X}");
            }
        }
        out
    };
    match query {
        Some(q) => format!("{}?{}", encode(path, false), encode(q, true)),
        None => encode(path, false),
    }
}

pub type Query = Vec<(String, Option<String>)>;

pub fn form_decode(raw: &str) -> String {
    unescape_data(&raw.replace('+', " "))
}

/// Parsed query pairs, duplicates kept, nothing split on commas.
pub fn parse_query(raw: &str) -> Query {
    raw.trim_start_matches('?')
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| match p.split_once('=') {
            Some((k, v)) => (form_decode(k), Some(form_decode(v))),
            None => (form_decode(p), None),
        })
        .collect()
}

/// The query to forward: comma lists become repeated keys, and identity comes only from headers.
pub fn forwarded_query(raw: &str, brand: Option<&str>, user_id: Option<&str>, overwrite_brand: bool) -> Query {
    let mut out: Query = Vec::new();
    for (key, value) in parse_query(raw) {
        match value {
            Some(v) if v.contains(',') => out.extend(
                v.split(',')
                    .filter(|p| !p.is_empty())
                    .map(|p| (key.clone(), Some(p.trim().to_string()))),
            ),
            value => out.push((key, value)),
        }
    }
    out.retain(|(k, _)| !(k.eq_ignore_ascii_case("userId") || (overwrite_brand && k.eq_ignore_ascii_case("brand"))));
    if let (Some(brand), true) = (brand, overwrite_brand) {
        out.push(("brand".into(), Some(brand.into())));
    }
    if let Some(user_id) = user_id {
        out.push(("userId".into(), Some(user_id.into())));
    }
    out
}

pub fn add_query(url: &str, params: &Query) -> String {
    let mut out = url.to_string();
    let has_query = url.contains('?');
    let mut ends_with_separator = url.ends_with('?') || url.ends_with('&');
    let mut added = false;
    for (name, value) in params {
        let Some(value) = value else { continue };
        if !ends_with_separator {
            out.push(if added || has_query { '&' } else { '?' });
        }
        let _ = write!(out, "{}={}", escape_data(name), escape_data(value));
        ends_with_separator = false;
        added = true;
    }
    out
}

pub fn segments(path: &str) -> Vec<&str> {
    path.trim_start_matches('/').split('/').collect()
}

pub fn placeholder(segment: &str) -> Option<&str> {
    segment.strip_prefix('{')?.strip_suffix('}')
}

pub fn replace_ignore_case(text: &str, from: &str, to: &str) -> String {
    let (haystack, needle) = (text.to_ascii_lowercase(), from.to_ascii_lowercase());
    if needle.is_empty() {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (at, _) in haystack.match_indices(&needle) {
        out.push_str(&text[last..at]);
        out.push_str(to);
        last = at + needle.len();
    }
    out.push_str(&text[last..]);
    out
}

/// Maps the caller's path onto the route's ProxyUrl; the query part is carried over untouched.
pub fn rewrite(url: &str, api_url: &str, proxy_url: &str, user_id: Option<&str>, brand: Option<&str>) -> String {
    let (path, query) = url.split_at(url.find('?').unwrap_or(url.len()));
    let path_segments = segments(path);
    let template = segments(api_url);
    let replacements: Vec<(String, &str)> = template
        .iter()
        .zip(&path_segments)
        .filter_map(|(t, p)| placeholder(t).map(|name| (name.to_ascii_lowercase(), *p)))
        .collect();
    let mut out = segments(proxy_url)
        .into_iter()
        .map(|s| {
            placeholder(s)
                .and_then(|name| replacements.iter().rev().find(|(n, _)| n.eq_ignore_ascii_case(name)))
                .map_or(s, |(_, v)| v)
        })
        .collect::<Vec<_>>()
        .join("/");
    if path_segments.len() > template.len() {
        out.push('/');
        out.push_str(&path_segments[template.len()..].join("/"));
    }
    if let Some(user_id) = user_id.filter(|v| !v.is_empty()) {
        out = out.replace("{userId}", &escape_data(user_id));
    }
    if let Some(brand) = brand.filter(|v| !v.is_empty()) {
        out = replace_ignore_case(&out, "{brand}", &escape_data(brand));
    }
    out + query
}

pub fn cache_url(upstream_base: &str, rewritten: &str, vars: &[String], headers: &[String], ttl: Option<i64>) -> String {
    let full = format!("{}/{}", upstream_base.trim_end_matches('/'), rewritten.trim_start_matches('/'));
    let mut out = String::from("cache?");
    for v in vars {
        let _ = write!(out, "cacheVar={}&", escape_data(v));
    }
    for h in headers {
        let _ = write!(out, "cacheHeader={}&", escape_data(h));
    }
    let _ = write!(out, "url={}", escape_data(&full));
    if let Some(ttl) = ttl {
        let _ = write!(out, "&ttl={ttl}");
    }
    out
}

pub fn translate_url(upstream_base: &str, rewritten: &str) -> String {
    let path = rewritten.trim_start_matches('/');
    let separator = if path.contains('?') { '&' } else { '?' };
    format!(
        "translate/{path}{separator}translateUpstream={}",
        escape_data(upstream_base.trim_end_matches('/'))
    )
}

/// Joins a relative URL onto an endpoint base, as `HttpClient.BaseAddress` does.
pub fn join(base: &str, relative: &str) -> Option<hyper::Uri> {
    let base: hyper::Uri = base.parse().ok()?;
    let (scheme, authority) = (base.scheme_str()?, base.authority()?.as_str());
    let relative = encode_for_wire(relative);
    let path = if let Some(absolute) = relative.strip_prefix('/') {
        format!("/{absolute}")
    } else {
        let directory = &base.path()[..base.path().rfind('/').map_or(0, |i| i + 1)];
        let directory = if directory.is_empty() { "/" } else { directory };
        format!("{directory}{relative}")
    };
    format!("{scheme}://{authority}{path}").parse().ok()
}
