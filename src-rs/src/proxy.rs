//! One request: match, authorize, rewrite, forward, relay.

use std::io::Read;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Full, combinators::UnsyncBoxBody};
use hyper::body::{Body as _, Incoming};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_rustls::HttpsConnector;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use opentelemetry::Context;
use opentelemetry::trace::TraceContextExt;
use serde_json::{Value, json};

use crate::routes::{self, Identity, Route, Selected};
use crate::server::{Gateway, Table};
use crate::telemetry;
use crate::url;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Body = UnsyncBoxBody<Bytes, BoxError>;
pub type HttpClient = Client<HttpsConnector<HttpConnector>, Body>;

const JSON: &str = "application/json; charset=utf-8";
const PROBLEM_JSON: &str = "application/problem+json";
const MAX_REDIRECTS: usize = 50;

pub fn empty() -> Body {
    Empty::new().map_err(|never| match never {}).boxed_unsync()
}

pub fn full(bytes: impl Into<Bytes>) -> Body {
    Full::new(bytes.into()).map_err(|never| match never {}).boxed_unsync()
}

pub fn response(status: StatusCode, content_type: Option<&str>, body: impl Into<Bytes>) -> Response<Body> {
    let mut out = Response::new(full(body));
    *out.status_mut() = status;
    if let Some(value) = content_type.and_then(|c| HeaderValue::from_str(c).ok()) {
        out.headers_mut().insert(header::CONTENT_TYPE, value);
    }
    out
}

pub fn json_response(status: StatusCode, value: &Value) -> Response<Body> {
    response(status, Some(JSON), value.to_string())
}

fn rfc_section(status: u16) -> Option<&'static str> {
    Some(match status {
        400 => "rfc9110#section-15.5.1",
        401 => "rfc9110#section-15.5.2",
        403 => "rfc9110#section-15.5.4",
        404 => "rfc9110#section-15.5.5",
        405 => "rfc9110#section-15.5.6",
        406 => "rfc9110#section-15.5.7",
        408 => "rfc9110#section-15.5.9",
        409 => "rfc9110#section-15.5.10",
        412 => "rfc9110#section-15.5.13",
        415 => "rfc9110#section-15.5.16",
        422 => "rfc4918#section-11.2",
        426 => "rfc9110#section-15.5.22",
        500 => "rfc9110#section-15.6.1",
        502 => "rfc9110#section-15.6.3",
        503 => "rfc9110#section-15.6.4",
        504 => "rfc9110#section-15.6.5",
        _ => return None,
    })
}

pub fn standard_error(status: StatusCode, trace_id: &str) -> Response<Body> {
    let code = status.as_u16();
    let mut problem = serde_json::Map::new();
    if let Some(section) = rfc_section(code) {
        problem.insert("type".into(), json!(format!("https://tools.ietf.org/html/{section}")));
    }
    problem.insert("title".into(), json!(status.canonical_reason().unwrap_or("")));
    problem.insert("status".into(), json!(code));
    problem.insert(
        "code".into(),
        json!(if code >= 500 { "Http5xx".into() } else { format!("Http{code}") }),
    );
    problem.insert("traceId".into(), json!(trace_id));
    response(status, Some(PROBLEM_JSON), Value::Object(problem).to_string())
}

fn header_text(headers: &HeaderMap, name: &str) -> Option<String> {
    let mut values = headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned());
    let first = values.next()?;
    Some(values.fold(first, |all, v| all + "," + &v))
}

fn trace_parent(headers: &mut HeaderMap) -> String {
    let span = Context::current().span().span_context().clone();
    if span.is_valid() {
        return span.trace_id().to_string();
    }
    let existing = headers
        .get("traceparent")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split('-').nth(1))
        .filter(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
    if let Some(id) = existing {
        return id.to_string();
    }
    let trace = uuid::Uuid::new_v4().simple().to_string();
    let span = &uuid::Uuid::new_v4().simple().to_string()[..16];
    if let Ok(value) = HeaderValue::from_str(&format!("00-{trace}-{span}-00")) {
        headers.insert("traceparent", value);
    }
    trace
}

const NOT_FORWARDED: [&str; 15] = [
    "connection",
    "proxy-connection",
    "keep-alive",
    "transfer-encoding",
    "te",
    "trailer",
    "upgrade",
    "content-type",
    "content-length",
    "content-language",
    "content-location",
    "content-md5",
    "content-range",
    "content-disposition",
    "content-encoding",
];

/// The caller's headers as the downstream gets them.
pub fn forwarded_headers(source: &HeaderMap, identity: &[&str]) -> HeaderMap {
    let mut out = HeaderMap::new();
    for (name, value) in source {
        if !NOT_FORWARDED.contains(&name.as_str()) && !identity.contains(&name.as_str()) {
            out.append(name.clone(), value.clone());
        }
    }
    for name in identity {
        if let (Ok(header), Some(value)) = (HeaderName::from_bytes(name.as_bytes()), source.get(*name))
            && !value.is_empty()
        {
            out.insert(header, value.clone());
        }
    }
    out
}

pub struct Outgoing {
    pub method: Method,
    pub uri: Uri,
    pub headers: HeaderMap,
    pub body: Option<Body>,
}

fn allows_body(method: &Method) -> bool {
    matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::DELETE)
}

fn build(method: &Method, uri: &Uri, headers: &HeaderMap, body: Body) -> Request<Body> {
    let mut request = Request::new(body);
    *request.method_mut() = method.clone();
    *request.uri_mut() = uri.clone();
    *request.headers_mut() = headers.clone();
    request
}

pub enum SendError {
    Unreachable(BoxError),
    TimedOut,
}

/// Sends and follows redirects as `HttpClient` does. A body is streamed once, so 307/308 with one are relayed.
pub async fn send(client: &HttpClient, out: Outgoing, timeout: Duration) -> Result<Response<Incoming>, SendError> {
    let Outgoing {
        mut method,
        mut uri,
        mut headers,
        body,
    } = out;
    let had_body = body.as_ref().is_some_and(|b| !b.is_end_stream());
    let mut body = body.unwrap_or_else(|| {
        if allows_body(&method) {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from_static("0"));
        }
        empty()
    });
    let call = telemetry::calling(method.as_str(), uri.host().unwrap_or_default(), &mut headers);
    let exchange = async {
        for redirects in 0.. {
            let reply = client
                .request(build(&method, &uri, &headers, body))
                .await
                .map_err(|e| SendError::Unreachable(e.into()))?;
            let status = reply.status().as_u16();
            let target = reply
                .headers()
                .get(header::LOCATION)
                .filter(|_| matches!(status, 301 | 302 | 303 | 307 | 308) && redirects < MAX_REDIRECTS)
                .and_then(|l| l.to_str().ok())
                .and_then(|l| resolve(&uri, l));
            let becomes_get = (status == 303 && method != Method::HEAD) || (matches!(status, 301 | 302) && method == Method::POST);
            let Some(target) = target.filter(|_| becomes_get || !had_body) else {
                return Ok(reply);
            };
            if becomes_get {
                method = Method::GET;
                headers.remove(header::CONTENT_TYPE);
                headers.remove(header::CONTENT_LENGTH);
            }
            headers.remove(header::AUTHORIZATION);
            uri = target;
            body = empty();
        }
        unreachable!("the redirect cap returns the reply")
    };
    let result = tokio::time::timeout(timeout, exchange).await.unwrap_or(Err(SendError::TimedOut));
    call.finish(result.as_ref().ok().map(|r| r.status().as_u16()));
    result
}

fn resolve(from: &Uri, location: &str) -> Option<Uri> {
    let target = if location.contains("://") {
        location.parse::<Uri>().ok()?
    } else {
        url::join(&from.to_string(), location)?
    };
    let downgrade = from.scheme_str() == Some("https") && target.scheme_str() == Some("http");
    (!downgrade).then_some(target)
}

pub async fn read_decoded(reply: Response<Incoming>) -> Result<Vec<u8>, BoxError> {
    let encodings: Vec<String> = reply
        .headers()
        .get_all(header::CONTENT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().to_ascii_lowercase())
        .collect();
    let mut body = reply.into_body().collect().await?.to_bytes().to_vec();
    for encoding in encodings.iter().rev() {
        let mut decoded = Vec::new();
        match encoding.as_str() {
            "br" => brotli::Decompressor::new(body.as_slice(), 4096).read_to_end(&mut decoded)?,
            "gzip" => flate2::read::GzDecoder::new(body.as_slice()).read_to_end(&mut decoded)?,
            "deflate" => flate2::read::ZlibDecoder::new(body.as_slice()).read_to_end(&mut decoded)?,
            _ => continue,
        };
        body = decoded;
    }
    Ok(body)
}

/// A success as it is; a 3xx or coded 4xx as it is; anything else replaced by the standard error.
pub async fn relay(reply: Response<Incoming>, route: &Route, path: &str, trace_id: &str) -> Response<Body> {
    let status = reply.status();
    let content_type = header_text(reply.headers(), "content-type").unwrap_or_else(|| "text/plain".into());
    let mut passed = HeaderMap::new();
    for name in [
        header::CONTENT_DISPOSITION,
        header::ETAG,
        header::LAST_MODIFIED,
        header::RETRY_AFTER,
    ] {
        if let Some(value) = reply.headers().get(&name) {
            passed.insert(name, value.clone());
        }
    }
    let mut out = if status.is_success() {
        match &route.response_path {
            Some(property) => match read_decoded(reply).await {
                Ok(body) => pick(body, property, &content_type, trace_id),
                Err(error) => failed(route, path, &error.to_string(), trace_id),
            },
            None => {
                let encodings: Vec<_> = reply.headers().get_all(header::CONTENT_ENCODING).iter().cloned().collect();
                // Async and scheduler routes keep the scheduler's 2xx; every other success is a 200.
                let keep = route.run_async.is_some() || route.proxy_name == "scheduler";
                let mut out = Response::new(reply.into_body().map_err(BoxError::from).boxed_unsync());
                *out.status_mut() = if keep { status } else { StatusCode::OK };
                if let Ok(value) = HeaderValue::from_str(&content_type) {
                    out.headers_mut().insert(header::CONTENT_TYPE, value);
                }
                if !encodings.is_empty() {
                    let joined = encodings.iter().filter_map(|v| v.to_str().ok()).collect::<Vec<_>>().join(", ");
                    if let Ok(value) = HeaderValue::from_str(&joined) {
                        out.headers_mut().insert(header::CONTENT_ENCODING, value);
                        out.headers_mut().append(header::VARY, HeaderValue::from_static("Accept-Encoding"));
                    }
                }
                out
            }
        }
    } else {
        match read_decoded(reply).await {
            Ok(body) => {
                if status.as_u16() < 400 || (status.is_client_error() && has_error_code(&body)) {
                    response(status, Some(&content_type), body)
                } else {
                    tracing::warn!(
                        "Downstream {} returned {status} for {path}, replaced with the standard error: {}",
                        route.proxy_name,
                        String::from_utf8_lossy(&body)
                    );
                    standard_error(status, trace_id)
                }
            }
            Err(error) => failed(route, path, &error.to_string(), trace_id),
        }
    };
    out.headers_mut().extend(passed);
    out
}

fn failed(route: &Route, path: &str, error: &str, trace_id: &str) -> Response<Body> {
    tracing::error!("Reading the reply from {} for {path} failed: {error}", route.proxy_name);
    standard_error(StatusCode::INTERNAL_SERVER_ERROR, trace_id)
}

fn pick(body: Vec<u8>, property: &str, content_type: &str, trace_id: &str) -> Response<Body> {
    match serde_json::from_slice::<Value>(&body) {
        Ok(Value::Object(map)) => match map.get(property) {
            Some(value) => json_response(StatusCode::OK, value),
            None => response(StatusCode::OK, Some(content_type), body),
        },
        _ => standard_error(StatusCode::INTERNAL_SERVER_ERROR, trace_id),
    }
}

fn has_error_code(body: &[u8]) -> bool {
    body.first() == Some(&b'{') && serde_json::from_slice::<Value>(body).is_ok_and(|v| v["code"].as_str().is_some_and(|c| !c.is_empty()))
}

pub async fn handle(gateway: Arc<Gateway>, mut request: Request<Incoming>, path: String) -> Response<Body> {
    let options = &gateway.options;
    let table = gateway.table.load_full();
    let trace_id = trace_parent(request.headers_mut());
    let identity_headers = options.identity_headers();
    if let Some(name) = identity_headers
        .iter()
        .find(|n| request.headers().get_all(**n).iter().nth(1).is_some())
    {
        tracing::warn!("Duplicate identity header {name} on {path}");
        return standard_error(StatusCode::BAD_REQUEST, &trace_id);
    }

    let method = request.method().clone();
    let route = match routes::select(&table.routes, &path, method.as_str()) {
        Selected::Route(route) => {
            telemetry::routed(method.as_str(), &route.api_url);
            route
        }
        Selected::NoPath => {
            tracing::warn!("No config entry found for path {path}");
            return json_response(StatusCode::NOT_FOUND, &json!("not found"));
        }
        Selected::NoMethod => {
            tracing::warn!("Method {method} not allowed for path {path}");
            return json_response(
                StatusCode::BAD_REQUEST,
                &json!(format!("Method {method} not allowed for path {path}")),
            );
        }
    };

    let scopes = header_text(request.headers(), &options.scopes_header);
    let user_id = header_text(request.headers(), &options.user_id_header);
    let brand = header_text(request.headers(), &options.brand_header);
    let raw_query = request.uri().query().unwrap_or_default().to_string();
    if route.has_predicates() {
        let auth_brand = brand.clone().filter(|b| !b.is_empty()).or_else(|| {
            options
                .brand_alternates
                .iter()
                .find_map(|n| header_text(request.headers(), n).filter(|b| !b.is_empty()))
        });
        let resource = match route.resource_lookup() {
            Some(_) => resource_attribute(&gateway, &table, route, &path).await,
            None => None,
        };
        let id = Identity {
            user_id: user_id.as_deref(),
            brand: auth_brand.as_deref(),
            resource: resource.as_deref(),
            path: &path,
            query: &url::parse_query(&raw_query),
        };
        if !routes::authorized(route, scopes.as_deref(), &id) {
            tracing::warn!(
                "Auth failed {path} {} {}",
                scopes.as_deref().unwrap_or(""),
                user_id.as_deref().unwrap_or("")
            );
            return response(StatusCode::FORBIDDEN, None, Bytes::new());
        }
    }

    let routable = match &route.method {
        Some(m) => m.eq_ignore_ascii_case(method.as_str()),
        None => method == Method::GET,
    };
    let cache = route.cache.as_ref().filter(|_| routable);
    let translate = route.translate && routable;
    let client_name = if cache.is_some() {
        "cache"
    } else if translate {
        "translate"
    } else {
        &route.proxy_name
    };

    let query = url::forwarded_query(
        &raw_query,
        brand.as_deref(),
        user_id.as_deref(),
        options.overwrite_brand_query_param,
    );
    let slug = path[1..].replace('?', "%3F").replace('#', "%23");
    let mut target = url::rewrite(
        &url::add_query(&slug, &query),
        &route.api_url,
        &route.proxy_url,
        user_id.as_deref(),
        brand.as_deref(),
    );

    let endpoint = |name: &str| table.endpoints.get(name).map(String::as_str);
    let misconfigured = |name: &str| {
        tracing::error!("No EndPoint registered for '{name}' (route '{}')", route.api_url);
        response(StatusCode::INTERNAL_SERVER_ERROR, None, Bytes::new())
    };
    if cache.is_some() || translate {
        let Some(mut upstream) = endpoint(&route.proxy_name) else {
            return misconfigured(&route.proxy_name);
        };
        if translate {
            target = url::translate_url(upstream, &target);
            let Some(translator) = endpoint("translate") else {
                return misconfigured("translate");
            };
            upstream = translator;
        }
        if let Some(cache) = cache {
            target = url::cache_url(upstream, &target, &cache.vars, &cache.headers, cache.ttl_seconds);
        }
    }

    if let Some(settings) = &route.run_async {
        return crate::server::run_async(
            &gateway,
            &table,
            route,
            settings,
            request,
            &path,
            &target,
            user_id.as_deref(),
            &trace_id,
        )
        .await;
    }

    let Some(uri) = endpoint(client_name).and_then(|base| url::join(base, &target)) else {
        return misconfigured(client_name);
    };
    let headers = forwarded_headers(request.headers(), &identity_headers);
    if let Some(settings) = route.websocket.as_ref().filter(|_| crate::websocket::is_handshake(&request)) {
        let Some(uri) = endpoint(&route.proxy_name).and_then(|base| url::join(base, &target)) else {
            return misconfigured(&route.proxy_name);
        };
        return crate::websocket::forward(gateway.clone(), route, settings, request, uri, headers, &path, &trace_id).await;
    }

    let content_type = request.headers().get(header::CONTENT_TYPE).filter(|v| !v.is_empty()).cloned();
    let outgoing = outgoing(method, uri, headers, content_type, request.into_body());
    match send(&gateway.client, outgoing, seconds(options.upstream_timeout_seconds)).await {
        Ok(reply) => relay(reply, route, &path, &trace_id).await,
        Err(SendError::Unreachable(error)) => {
            tracing::error!("Downstream {} unreachable for {path}: {error}", route.proxy_name);
            standard_error(StatusCode::BAD_GATEWAY, &trace_id)
        }
        Err(SendError::TimedOut) => {
            tracing::error!("Downstream {} timed out for {path}", route.proxy_name);
            standard_error(StatusCode::INTERNAL_SERVER_ERROR, &trace_id)
        }
    }
}

pub fn outgoing(method: Method, uri: Uri, mut headers: HeaderMap, content_type: Option<HeaderValue>, body: Incoming) -> Outgoing {
    let body = allows_body(&method)
        .then(|| body.map_err(BoxError::from).boxed_unsync())
        .filter(|b| !b.is_end_stream());
    if let Some(value) = content_type.filter(|_| allows_body(&method)) {
        headers.insert(header::CONTENT_TYPE, value);
    }
    Outgoing {
        method,
        uri,
        headers,
        body,
    }
}

pub fn seconds(value: i64) -> Duration {
    Duration::from_secs(value.max(0) as u64)
}

async fn resource_attribute(gateway: &Gateway, table: &Table, route: &Route, path: &str) -> Option<String> {
    let auth = route.resource_lookup()?;
    let uri = url::join(table.endpoints.get(&auth.service)?, &route.resource_url(&auth.url, path))?;
    let outgoing = Outgoing {
        method: Method::GET,
        uri,
        headers: HeaderMap::new(),
        body: None,
    };
    let timeout = seconds(gateway.options.resource_auth_timeout_seconds);
    let lookup = async {
        let reply = send(&gateway.client, outgoing, timeout).await.ok()?;
        if !reply.status().is_success() {
            return None;
        }
        let body = reply.into_body().collect().await.ok()?.to_bytes();
        serde_json::from_slice::<Value>(&body)
            .ok()?
            .get(&auth.property)?
            .as_str()
            .map(str::to_string)
    };
    let found = tokio::time::timeout(timeout, lookup).await;
    if found.is_err() {
        tracing::error!("Error during ResourceAuth fetch for {path}: timed out");
    }
    found.ok().flatten()
}
