//! WebSocket pass-through for routes that opt in: the handshake is authorized like any request, then bytes are copied.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use hyper::body::{Body as _, Incoming};
use hyper::header::{self, HeaderMap, HeaderValue};
use hyper::upgrade::OnUpgrade;
use hyper::{Method, Request, Response, StatusCode, Uri, Version};
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::{Instant, sleep_until, timeout};

use crate::proxy::{self, Body};
use crate::routes::{Route, WebSocket};
use crate::server::Gateway;
use crate::telemetry;

const CLOSE_GRACE: Duration = Duration::from_secs(5);
const BUFFER: usize = 8 * 1024;

fn lists(headers: &HeaderMap, name: header::HeaderName, token: &str) -> bool {
    headers
        .get_all(name)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|v| v.trim().eq_ignore_ascii_case(token))
}

/// A handshake with a body is not one: it is proxied as a plain request.
pub fn is_handshake(request: &Request<Incoming>) -> bool {
    request.method() == Method::GET
        && request.version() == Version::HTTP_11
        && request.body().is_end_stream()
        && lists(request.headers(), header::CONNECTION, "upgrade")
        && lists(request.headers(), header::UPGRADE, "websocket")
}

#[allow(clippy::too_many_arguments)]
pub async fn forward(
    gateway: Arc<Gateway>,
    route: &Route,
    settings: &WebSocket,
    mut request: Request<Incoming>,
    uri: Uri,
    mut headers: HeaderMap,
    path: &str,
    trace_id: &str,
) -> Response<Body> {
    if *gateway.stopping.borrow() {
        return proxy::standard_error(StatusCode::SERVICE_UNAVAILABLE, trace_id);
    }
    let Ok(permit) = gateway.sockets.clone().try_acquire_owned() else {
        tracing::warn!(
            "WebSocket refused for {path}: {} are open (gateway:webSocket:maxConnections)",
            gateway.options.websocket_max_connections
        );
        return proxy::standard_error(StatusCode::SERVICE_UNAVAILABLE, trace_id);
    };
    headers.insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    let limit = proxy::seconds(gateway.options.websocket_handshake_timeout_seconds);
    // Redirects are not followed for a handshake.
    let mut handshake = Request::new(proxy::empty());
    *handshake.uri_mut() = uri;
    *handshake.headers_mut() = headers;
    let mut reply = match timeout(limit, gateway.client.request(handshake)).await {
        Ok(Ok(reply)) => reply,
        Ok(Err(error)) => {
            tracing::error!("Downstream {} unreachable for WebSocket {path}: {error}", route.proxy_name);
            return proxy::standard_error(StatusCode::BAD_GATEWAY, trace_id);
        }
        Err(_) => {
            tracing::error!("Downstream {} did not answer the WebSocket handshake for {path}", route.proxy_name);
            return proxy::standard_error(StatusCode::GATEWAY_TIMEOUT, trace_id);
        }
    };
    if reply.status() != StatusCode::SWITCHING_PROTOCOLS {
        let version = reply.headers().get(header::SEC_WEBSOCKET_VERSION).cloned();
        let mut out = proxy::relay(reply, route, path, trace_id).await;
        if let Some(version) = version {
            out.headers_mut().insert(header::SEC_WEBSOCKET_VERSION, version);
        }
        return out;
    }
    if !lists(reply.headers(), header::UPGRADE, "websocket") {
        tracing::error!("Downstream {} switched {path} to a protocol other than WebSocket", route.proxy_name);
        return proxy::standard_error(StatusCode::BAD_GATEWAY, trace_id);
    }
    let mut out = Response::new(proxy::empty());
    *out.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    for name in [
        header::SEC_WEBSOCKET_ACCEPT,
        header::SEC_WEBSOCKET_PROTOCOL,
        header::SEC_WEBSOCKET_EXTENSIONS,
    ] {
        if let Some(value) = reply.headers().get(&name) {
            out.headers_mut().insert(name, value.clone());
        }
    }
    out.headers_mut().insert(header::CONNECTION, HeaderValue::from_static("Upgrade"));
    out.headers_mut().insert(header::UPGRADE, HeaderValue::from_static("websocket"));
    let downstream = hyper::upgrade::on(&mut reply);
    let caller = hyper::upgrade::on(&mut request);
    let settings = settings.clone();
    tokio::spawn(relay(
        gateway,
        settings,
        caller,
        downstream,
        route.api_url.clone(),
        path.to_string(),
        permit,
    ));
    out
}

#[derive(Debug, PartialEq)]
enum End {
    Completed,
    ReadFailed,
    WriteFailed,
}

async fn pump(
    mut from: impl AsyncRead + Unpin,
    to: &mut (impl AsyncWrite + Unpin),
    bytes: &AtomicU64,
    active: &AtomicU64,
    start: Instant,
) -> End {
    let mut buffer = vec![0; BUFFER];
    loop {
        let read = match from.read(&mut buffer).await {
            Ok(0) => return End::Completed,
            Ok(n) => n,
            Err(_) => return End::ReadFailed,
        };
        if to.write_all(&buffer[..read]).await.is_err() || to.flush().await.is_err() {
            return End::WriteFailed;
        }
        bytes.fetch_add(read as u64, Ordering::Relaxed);
        active.store(start.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
}

#[allow(clippy::too_many_arguments)]
async fn relay(
    gateway: Arc<Gateway>,
    settings: WebSocket,
    caller: OnUpgrade,
    downstream: OnUpgrade,
    api_url: String,
    path: String,
    _permit: OwnedSemaphorePermit,
) {
    let (Ok(caller), Ok(downstream)) = tokio::join!(caller, downstream) else {
        tracing::warn!("WebSocket upgrade did not complete {path}");
        return;
    };
    tracing::info!("WebSocket opened {path}");
    telemetry::socket_opened(&api_url);
    let (caller_read, mut caller_write) = tokio::io::split(TokioIo::new(caller));
    let (downstream_read, mut downstream_write) = tokio::io::split(TokioIo::new(downstream));
    let (from_caller, to_caller, active) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
    let start = Instant::now();
    let idle = Duration::from_secs(settings.idle_timeout_seconds);

    // Resolves to the reason once a limit is reached, whatever the copies are doing.
    let limit = async {
        let max_age = sleep_until(start + Duration::from_secs(settings.max_lifetime_seconds));
        let mut stopping = gateway.stopping.clone();
        let drain = Duration::from_secs(gateway.options.websocket_drain_seconds.max(0) as u64);
        let shutdown = async {
            let _ = stopping.wait_for(|s| *s).await;
            // Spread reconnects over the drain window.
            let fraction = f64::from(uuid::Uuid::new_v4().as_bytes()[0]) / 256.0;
            tokio::time::sleep(drain.mul_f64(fraction)).await;
        };
        let quiet = async {
            loop {
                let last = start + Duration::from_millis(active.load(Ordering::Relaxed));
                if Instant::now() >= last + idle {
                    return;
                }
                sleep_until(last + idle).await;
            }
        };
        tokio::select! {
            _ = max_age => "max-lifetime",
            _ = shutdown => "shutdown",
            _ = quiet => "idle-timeout",
        }
    };
    tokio::pin!(limit);

    let mut close_caller = false;
    let reason = {
        let sending = pump(caller_read, &mut downstream_write, &from_caller, &active, start);
        let receiving = pump(downstream_read, &mut caller_write, &to_caller, &active, start);
        tokio::pin!(sending, receiving);
        tokio::select! {
            reason = &mut limit => reason,
            end = &mut receiving => {
                close_caller = end == End::Completed;
                match end {
                    End::Completed => "downstream-closed",
                    End::ReadFailed => "downstream-aborted",
                    End::WriteFailed => "caller-aborted",
                }
            }
            end = &mut sending => {
                let reason = match end {
                    End::Completed => "caller-closed",
                    End::WriteFailed => "downstream-aborted",
                    End::ReadFailed => "caller-aborted",
                };
                if end != End::ReadFailed {
                    // Let what the downstream still has to say reach the caller.
                    tokio::select! {
                        _ = &mut limit => {}
                        rest = timeout(CLOSE_GRACE, &mut receiving) => close_caller = matches!(rest, Ok(End::Completed)),
                    }
                }
                reason
            }
        }
    };
    telemetry::socket_closed(&api_url, reason, start.elapsed().as_secs_f64());
    if close_caller {
        let _ = timeout(CLOSE_GRACE, caller_write.shutdown()).await;
    }
    tracing::info!(
        "WebSocket closed {path} {reason} after {}s, {} bytes from and {} bytes to the caller",
        start.elapsed().as_secs(),
        from_caller.load(Ordering::Relaxed),
        to_caller.load(Ordering::Relaxed)
    );
}
