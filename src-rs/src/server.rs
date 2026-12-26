//! Listening, reloading, and the handlers that are not a straight proxy.

use std::collections::HashSet;
use std::convert::Infallible;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use bytes::Bytes;
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use opentelemetry::trace::FutureExt;
use serde_json::{Map, Value, json};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, Semaphore, watch};
use tokio::task::JoinSet;

use crate::config::{self, Node, Options};
use crate::endpoints::{self, Endpoints};
use crate::proxy::{self, Body, HttpClient, Outgoing, SendError};
use crate::routes::{self, Async, Route};
use crate::{openapi, telemetry, url};

const ROUTE_FILE_POLL: Duration = Duration::from_secs(4);
/// Where a backend may serve its document: the second is read when the first answers 404.
const OPENAPI_PATHS: [&str; 2] = ["swagger/v1/swagger.json", "openapi/v1.json"];
const OPENAPI_CACHE: Duration = Duration::from_secs(60);
const SHUTDOWN_LIMIT: Duration = Duration::from_secs(30);

pub struct Table {
    pub routes: Vec<Route>,
    pub endpoints: Endpoints,
}

pub struct Gateway {
    pub options: Options,
    pub table: ArcSwap<Table>,
    pub client: HttpClient,
    pub sockets: Arc<Semaphore>,
    pub stopping: watch::Receiver<bool>,
    env: Vec<(String, String)>,
    route_file: PathBuf,
    openapi: Mutex<Option<(Instant, Value)>>,
    /// Why each endpoint's document could not be read, so an unchanged failure is logged once.
    openapi_failures: Mutex<openapi::Failures>,
}

enum RouteFile {
    Missing,
    Parsed(Value),
    Broken(String),
}

fn read_route_file(path: &PathBuf) -> (Vec<u8>, RouteFile) {
    match std::fs::read(path) {
        Err(_) => (Vec::new(), RouteFile::Missing),
        Ok(bytes) => {
            let parsed = match config::parse_lenient_json(&String::from_utf8_lossy(&bytes)) {
                Ok(value) => RouteFile::Parsed(value),
                Err(error) => RouteFile::Broken(error.to_string()),
            };
            (bytes, parsed)
        }
    }
}

fn warn_open_sockets(routes: &[Route]) {
    for route in routes.iter().filter(|r| r.websocket.is_some() && !r.has_predicates()) {
        tracing::warn!(
            "WebSocket route '{}' has no scope predicate: any caller can open sockets on it",
            route.api_url
        );
    }
}

pub fn client() -> Result<HttpClient, std::io::Error> {
    let connector = hyper_rustls::HttpsConnectorBuilder::new()
        .with_provider_and_native_roots(rustls::crypto::aws_lc_rs::default_provider())?
        .https_or_http()
        .enable_http1()
        .build();
    Ok(Client::builder(TokioExecutor::new())
        .pool_timer(TokioTimer::new())
        .pool_idle_timeout(Duration::from_secs(90))
        .build(connector))
}

impl Gateway {
    /// Loads the configuration. A route file that does not parse is ignored; one that fails a check is fatal.
    pub fn new(env: Vec<(String, String)>, route_file: PathBuf, stopping: watch::Receiver<bool>) -> Result<Arc<Gateway>, String> {
        let file = match read_route_file(&route_file).1 {
            RouteFile::Parsed(value) => Some(value),
            RouteFile::Missing => None,
            RouteFile::Broken(error) => {
                tracing::error!("Route file {} could not be parsed and was ignored: {error}", route_file.display());
                None
            }
        };
        let root: Node = config::build(file.as_ref(), &env);
        let options = Options::bind(&root)?;
        let routes = routes::load(&root)?;
        let endpoints = endpoints::configured(&root);
        tracing::info!("Route table loaded with {} routes and {} endpoints", routes.len(), endpoints.len());
        warn_open_sockets(&routes);
        Ok(Arc::new(Gateway {
            sockets: Arc::new(Semaphore::new(options.websocket_max_connections as usize)),
            client: client().map_err(|e| format!("TLS roots: {e}"))?,
            table: ArcSwap::from_pointee(Table { routes, endpoints }),
            openapi: Mutex::new(None),
            openapi_failures: Mutex::default(),
            options,
            stopping,
            env,
            route_file,
        }))
    }

    async fn reload(&self, file: Option<Value>) {
        let root = config::build(file.as_ref(), &self.env);
        let current = self.table.load_full();
        let routes = match routes::load(&root) {
            Ok(routes) => routes,
            Err(error) => {
                tracing::error!(
                    "Route table reload failed; keeping the previous {} routes: {error}",
                    current.routes.len()
                );
                return;
            }
        };
        let timeout = proxy::seconds(self.options.endpoint_resolve_timeout_seconds);
        let endpoints = endpoints::refresh(&current.endpoints, endpoints::configured(&root), timeout).await;
        if routes.len() != current.routes.len() {
            tracing::info!("Route table reloaded: {} -> {} routes", current.routes.len(), routes.len());
        }
        warn_open_sockets(&routes);
        self.table.store(Arc::new(Table { routes, endpoints }));
        *self.openapi.lock().await = None;
    }

    /// Picks up a changed route file, and retries endpoints that did not resolve.
    pub async fn watch_route_file(self: Arc<Self>) {
        let mut seen = read_route_file(&self.route_file).0;
        let mut refreshed = Instant::now();
        let refresh_every = Duration::from_secs(self.options.endpoint_refresh_minutes.max(0) as u64 * 60);
        loop {
            tokio::time::sleep(ROUTE_FILE_POLL).await;
            let (bytes, parsed) = read_route_file(&self.route_file);
            let due = !refresh_every.is_zero() && refreshed.elapsed() >= refresh_every;
            if bytes == seen && !due {
                continue;
            }
            seen = bytes;
            refreshed = Instant::now();
            match parsed {
                RouteFile::Parsed(value) => self.reload(Some(value)).await,
                RouteFile::Missing => self.reload(None).await,
                RouteFile::Broken(error) => tracing::error!(
                    "Route file {} is not valid JSON ({error}); keeping the previous {} routes",
                    self.route_file.display(),
                    self.table.load().routes.len()
                ),
            }
        }
    }

    async fn openapi_document(&self) -> Value {
        let mut cached = self.openapi.lock().await;
        if let Some((_, document)) = cached.as_ref().filter(|(at, _)| at.elapsed() < OPENAPI_CACHE) {
            return document.clone();
        }
        let table = self.table.load_full();
        let names: HashSet<&str> = table.routes.iter().map(|r| r.proxy_name.as_str()).collect();
        let mut sources: Vec<_> = table.endpoints.iter().filter(|(n, _)| names.contains(n.as_str())).collect();
        sources.sort();
        let limit = proxy::seconds(self.options.openapi_fetch_timeout_seconds);
        let fetches = sources.into_iter().map(|(name, base)| async move {
            let fetch = async {
                let get = async |path| {
                    let uri = url::join(base, path).ok_or("invalid URL".to_string())?;
                    let outgoing = Outgoing {
                        method: Method::GET,
                        uri,
                        headers: HeaderMap::new(),
                        body: None,
                    };
                    let reply = proxy::send(&self.client, outgoing, limit).await;
                    reply.map_err(|_| "unreachable".to_string())
                };
                let mut reply = get(OPENAPI_PATHS[0]).await?;
                if reply.status() == StatusCode::NOT_FOUND {
                    reply = get(OPENAPI_PATHS[1]).await?;
                }
                if !reply.status().is_success() {
                    return Err(format!("status {}", reply.status().as_u16()));
                }
                let body = proxy::read_decoded(reply).await.map_err(|_| "body not read".to_string())?;
                serde_json::from_slice::<Value>(&body).map_err(|_| "not JSON".to_string())
            };
            let result = tokio::time::timeout(limit, fetch).await;
            (name, result.unwrap_or_else(|_| Err("timed out".to_string())))
        });
        let results = futures_util::future::join_all(fetches).await;
        let mut failures = self.openapi_failures.lock().await;
        let mut documents = Vec::new();
        for (name, result) in results {
            let changed = failures.changed(name, result.as_ref().err());
            match result {
                Ok(document) => {
                    if changed {
                        tracing::info!("OpenAPI document from {name} is available again");
                    }
                    documents.push(document);
                }
                Err(error) if changed => tracing::warn!("Error getting OpenAPI document from {name}: {error}"),
                Err(_) => {}
            }
        }
        let merged = openapi::merge(documents, &table.routes);
        *cached = Some((Instant::now(), merged.clone()));
        merged
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_async(
    gateway: &Gateway,
    table: &Table,
    route: &Route,
    settings: &Async,
    request: Request<Incoming>,
    path: &str,
    target: &str,
    user_id: Option<&str>,
    trace_id: &str,
) -> Response<Body> {
    let Some(user_id) = user_id.filter(|u| !u.is_empty()) else {
        tracing::warn!("Async route {path} called without a user id");
        return proxy::response(StatusCode::FORBIDDEN, None, Bytes::new());
    };
    let bad_gateway = || proxy::standard_error(StatusCode::BAD_GATEWAY, trace_id);
    let (Some(downstream), Some(scheduler)) = (table.endpoints.get(&route.proxy_name), table.endpoints.get("scheduler")) else {
        tracing::error!("No EndPoint registered for '{}' or 'scheduler'", route.proxy_name);
        return proxy::response(StatusCode::INTERNAL_SERVER_ERROR, None, Bytes::new());
    };
    let destination = format!("{}/{}", downstream.trim_end_matches('/'), target.trim_start_matches('/'));
    let handle = uuid::Uuid::new_v4().to_string();
    let mut enqueue = format!(
        "v1/jobs/http/enqueue?destinationUrl={}&method={}&jobKey={handle}&owner={}&keepResult=true&resultTtl={}&queue=async",
        url::escape_data(&url::escape_data(&destination)),
        url::escape_data(request.method().as_str()),
        url::escape_data(user_id),
        settings.result_ttl_seconds
    );
    if let Some(timeout) = settings.timeout_seconds {
        enqueue += &format!("&timeout={timeout}");
    }
    let prefer: Vec<String> = request
        .headers()
        .get_all("prefer")
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    let Some(uri) = url::join(scheduler, &enqueue) else {
        return bad_gateway();
    };
    let mut headers = proxy::forwarded_headers(request.headers(), &gateway.options.identity_headers());
    headers.remove("prefer");
    headers.remove(header::ACCEPT_ENCODING);
    if let Ok(value) = HeaderValue::from_str(&handle) {
        headers.insert("idempotency-key", value);
    }
    let content_type = request.headers().get(header::CONTENT_TYPE).filter(|v| !v.is_empty()).cloned();
    let mut outgoing = proxy::outgoing(request.method().clone(), uri, headers, content_type, request.into_body());
    outgoing.method = Method::POST;
    let limit = proxy::seconds(gateway.options.upstream_timeout_seconds);
    match proxy::send(&gateway.client, outgoing, limit).await {
        Ok(reply) if reply.status().is_success() => {
            let _ = reply.into_body().collect().await;
        }
        Ok(reply) => {
            let status = reply.status();
            let body = reply.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
            tracing::error!(
                "Scheduler refused async job for {path}: {status} {}",
                String::from_utf8_lossy(&body)
            );
            return bad_gateway();
        }
        Err(_) => {
            tracing::error!("Scheduler unreachable for async {path}");
            return bad_gateway();
        }
    }

    let accepted = |state: &str| {
        let mut out = proxy::json_response(StatusCode::ACCEPTED, &json!({ "handle": handle, "state": state }));
        out.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from_static("1"));
        out
    };
    let wait = preferred_wait(&prefer).unwrap_or(0).min(settings.max_wait_seconds);
    if wait <= 0 {
        return accepted("Enqueued");
    }
    let result_url = format!("v1/jobs/{handle}/result?userId={}&wait={wait}", url::escape_data(user_id));
    let Some(uri) = url::join(scheduler, &result_url) else {
        return accepted("Enqueued");
    };
    let outgoing = Outgoing {
        method: Method::GET,
        uri,
        headers: HeaderMap::new(),
        body: None,
    };
    let result = match proxy::send(&gateway.client, outgoing, limit).await {
        Ok(result) => result,
        Err(SendError::Unreachable(error)) => {
            tracing::warn!("Scheduler result read failed for async {path}; returning the handle: {error}");
            return accepted("Enqueued");
        }
        Err(SendError::TimedOut) => return accepted("Enqueued"),
    };
    let state = result
        .headers()
        .get("x-job-state")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    if state.as_deref() == Some("Completed") {
        return proxy::relay(result, route, path, trace_id).await;
    }
    let status = result.status();
    let body = result.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
    if status == StatusCode::ACCEPTED {
        let reported = serde_json::from_slice::<Value>(&body)
            .ok()
            .and_then(|v| v["state"].as_str().map(str::to_string));
        return accepted(reported.as_deref().unwrap_or("Enqueued"));
    }
    tracing::warn!(
        "Async job {handle} for {path} ended {state:?} ({status}): {}",
        String::from_utf8_lossy(&body)
    );
    bad_gateway()
}

/// `Prefer: wait=N`, capped at what the gateway will hold a connection for.
pub fn preferred_wait(values: &[String]) -> Option<i64> {
    values.iter().flat_map(|v| v.split([',', ';'])).find_map(|preference| {
        let (name, value) = preference.split_once('=')?;
        let value = value.trim().trim_matches('"');
        let digits = !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit());
        (name.trim().eq_ignore_ascii_case("wait") && digits)
            .then(|| value.parse::<i32>().ok())
            .flatten()
            .map(|v| i64::from(v).min(50))
    })
}

fn healthy() -> Response<Body> {
    let mut out = proxy::response(StatusCode::OK, Some("text/plain"), "Healthy");
    let headers = out.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store, no-cache"));
    headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    headers.insert(header::EXPIRES, HeaderValue::from_static("Thu, 01 Jan 1970 00:00:00 GMT"));
    out
}

async fn swagger(gateway: &Gateway, headers: &HeaderMap) -> Response<Body> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let host = text("host").unwrap_or_default();
    let forwarded = text("x-forwarded-host").unwrap_or_else(|| host.clone());
    let scheme = if forwarded.contains("localhost") { "http" } else { "https" };
    let mut document = gateway.openapi_document().await;
    document["servers"] = json!([
        { "url": format!("http://{host}") },
        { "url": format!("{scheme}://{forwarded}/{}", text("x-forwarded-prefix").unwrap_or_default()) },
    ]);
    proxy::json_response(StatusCode::OK, &document)
}

/// Probes are neither traced nor counted.
async fn traced(gateway: Arc<Gateway>, request: Request<Incoming>) -> Response<Body> {
    if request.uri().path().to_ascii_lowercase().starts_with("/health") {
        return route(gateway, request).await;
    }
    let call = telemetry::serving(request.method().as_str(), request.uri().path(), request.headers());
    let out = route(gateway, request).with_context(call.context.clone()).await;
    call.finish(Some(out.status().as_u16()));
    out
}

async fn route(gateway: Arc<Gateway>, request: Request<Incoming>) -> Response<Body> {
    let path = url::request_path(request.uri().path());
    let lower = path.to_ascii_lowercase();
    let fixed = lower.strip_suffix('/').unwrap_or(&lower);
    if matches!(fixed, "/health" | "/health/live" | "/health/ready") {
        return healthy();
    }
    if fixed == "/swagger/v1/swagger.json" && request.method() == Method::GET {
        return swagger(&gateway, request.headers()).await;
    }
    if gateway.options.enable_debug_endpoint && fixed == "/debug" && request.method() == Method::GET {
        let options = &gateway.options;
        let mut echo = Map::new();
        for name in [&options.scopes_header, &options.brand_header, &options.user_id_header] {
            let value = request.headers().get(name).and_then(|v| v.to_str().ok());
            echo.insert(name.clone(), json!(value));
        }
        return proxy::json_response(StatusCode::OK, &Value::Object(echo));
    }
    if ![Method::GET, Method::PUT, Method::POST, Method::PATCH, Method::DELETE].contains(request.method()) {
        let mut out = proxy::response(StatusCode::METHOD_NOT_ALLOWED, None, Bytes::new());
        out.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("DELETE, GET, PATCH, POST, PUT"));
        return out;
    }
    // The C# catch-all binds the path without its leading slash, and refuses an empty one.
    if path == "/" {
        return proxy::response(StatusCode::BAD_REQUEST, None, Bytes::new());
    }
    proxy::handle(gateway, request, path).await
}

/// Serves until `stop` turns true, then drains requests and sockets.
pub async fn serve(gateway: Arc<Gateway>, listener: TcpListener) {
    let mut connections = JoinSet::new();
    let mut stopping = gateway.stopping.clone();
    let mut server = hyper::server::conn::http1::Builder::new();
    server.timer(TokioTimer::new());
    loop {
        let stream = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) => stream,
                Err(error) => {
                    tracing::warn!("Accept failed: {error}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
            _ = stopping.wait_for(|s| *s) => break,
        };
        let _ = stream.set_nodelay(true);
        let gateway = gateway.clone();
        let service = service_fn(move |request| {
            let gateway = gateway.clone();
            async move { Ok::<_, Infallible>(traced(gateway, request).await) }
        });
        let connection = server.serve_connection(TokioIo::new(stream), service).with_upgrades();
        let mut stopping = stopping.clone();
        connections.spawn(async move {
            tokio::pin!(connection);
            let ended = tokio::select! {
                ended = connection.as_mut() => ended,
                _ = async { let _ = stopping.wait_for(|s| *s).await; } => {
                    connection.as_mut().graceful_shutdown();
                    connection.await
                }
            };
            if let Err(error) = ended {
                tracing::debug!("Connection ended with an error: {error}");
            }
        });
        while connections.try_join_next().is_some() {}
    }
    let sockets = gateway.options.websocket_max_connections as u32;
    let drained = async {
        while connections.join_next().await.is_some() {}
        let _ = gateway.sockets.acquire_many(sockets).await;
    };
    if tokio::time::timeout(SHUTDOWN_LIMIT, drained).await.is_err() {
        tracing::warn!("Shutdown timed out with work still in flight");
    }
}
