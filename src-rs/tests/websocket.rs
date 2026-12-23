//! WebSocket pass-through, over raw sockets so that both ends can misbehave on purpose.
//! `GATEWAY_UNDER_TEST=<image>` runs the same cases against that image instead of the binary.

mod common;

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{Running, SCOPES, refusing_port, send, start};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::sync::mpsc;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);
const FLOOD: usize = 8 * 1024 * 1024;

struct Downstream {
    port: u16,
    /// Request heads, in order of arrival.
    seen: Arc<Mutex<Vec<String>>>,
    /// Bytes each opened socket had received when it ended.
    ended: mpsc::UnboundedReceiver<Vec<u8>>,
    /// Where nothing answers.
    refusing: (TcpSocket, u16),
}

async fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.ok()?);
    }
    String::from_utf8(head).ok()
}

async fn answer(mut stream: TcpStream, seen: Arc<Mutex<Vec<String>>>, ended: mpsc::UnboundedSender<Vec<u8>>) {
    let Some(head) = read_head(&mut stream).await else { return };
    seen.lock().unwrap().push(head.clone());
    let path = head
        .split(' ')
        .nth(1)
        .unwrap_or_default()
        .split('?')
        .next()
        .unwrap_or_default()
        .to_string();
    let action = path.trim_start_matches("/ws/");
    let upgrading = head.to_ascii_lowercase().contains("upgrade: websocket");
    let refusal = match action {
        "refuse401" => Some(("401 Unauthorized", "", "internal detail")),
        "refuse503" => Some(("503 Service Unavailable", "", "internal detail")),
        "keyed" => Some(("409 Conflict", "", r#"{"code":"TooManySockets"}"#)),
        "redirect" => Some(("302 Found", "Location: /ws/echo\r\n", "")),
        "version" => Some(("426 Upgrade Required", "Sec-WebSocket-Version: 13\r\n", "")),
        _ if !upgrading => Some(("200 OK", "", "plain")),
        _ => None,
    };
    if let Some((status, headers, body)) = refusal {
        let reply = format!(
            "HTTP/1.1 {status}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        return;
    }
    if action == "silent" {
        tokio::time::sleep(Duration::from_secs(60)).await;
        return;
    }
    let protocol = if action == "otherprotocol" { "h2c" } else { "websocket" };
    let reply = format!(
        "HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: {protocol}\r\nSec-WebSocket-Accept: accepted\r\n\
         Sec-WebSocket-Protocol: v1.prices\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n"
    );
    if stream.write_all(reply.as_bytes()).await.is_err() {
        return;
    }
    let mut received = Vec::new();
    match action {
        "close" => {
            let _ = stream.write_all(b"last words").await;
        }
        "flood" => {
            let block: Vec<u8> = (0..FLOOD).map(|i| i as u8).collect();
            let _ = stream.write_all(&block).await;
        }
        "busy" => {
            while stream.write_all(b".").await.is_ok() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        "drop" => {}
        _ => {
            let mut buffer = [0; 4096];
            while let Ok(n @ 1..) = stream.read(&mut buffer).await {
                received.extend_from_slice(&buffer[..n]);
                if action == "echo" && stream.write_all(&buffer[..n]).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = ended.send(received);
}

async fn downstream() -> Downstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let (send_ended, ended) = mpsc::unbounded_channel();
    let shared = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(answer(stream, shared.clone(), send_ended.clone()));
        }
    });
    Downstream {
        port,
        seen,
        ended,
        refusing: refusing_port(),
    }
}

/// A gateway with a socket route `v1/ws` carrying `route`, and `gateway` as its options.
async fn gateway(downstream: &Downstream, route: Value, gateway: Value) -> Running {
    let mut entry = json!({ "ProxyName": "up", "ApiUrl": "v1/ws", "ProxyUrl": "ws", "AnyScopesPredicate": ["a"], "WebSocket": {} });
    entry.as_object_mut().unwrap().extend(route.as_object().unwrap().clone());
    let table = json!({
        "EndPoints": { "up": format!("http://127.0.0.1:{}/", downstream.port), "down": format!("http://127.0.0.1:{}/", downstream.refusing.1) },
        "gateway": gateway,
        "proxyConfig": [
            entry,
            { "ProxyName": "up", "ApiUrl": "v1/plain", "ProxyUrl": "ws" },
            { "ProxyName": "down", "ApiUrl": "v1/unreachable", "ProxyUrl": "ws", "WebSocket": {} },
        ]
    });
    start(&table, std::env::var("GATEWAY_UNDER_TEST").ok().as_deref()).await
}

fn request(path: &str, extra: &str) -> String {
    format!(
        "GET /{path} HTTP/1.1\r\nHost: gw\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\n\
         Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: a2V5\r\n{extra}"
    )
}

/// Sends a handshake and returns the socket with the response head, lower-cased.
async fn open_with(port: u16, path: &str, extra: &str, body: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    stream
        .write_all(format!("{}\r\n{body}", request(path, extra)).as_bytes())
        .await
        .unwrap();
    let head = timeout(LIMIT, read_head(&mut stream))
        .await
        .expect("a response in time")
        .expect("a response");
    (stream, head.to_ascii_lowercase())
}

async fn open(port: u16, path: &str) -> (TcpStream, String) {
    open_with(port, path, &format!("{SCOPES}: a\r\n"), "").await
}

/// Opens a socket, waiting while the gateway still counts an earlier one against its cap.
async fn opened(port: u16, path: &str) -> TcpStream {
    let until = Instant::now() + LIMIT;
    loop {
        let (stream, head) = open(port, path).await;
        match status(&head) {
            101 => return stream,
            503 if Instant::now() < until => tokio::time::sleep(Duration::from_millis(100)).await,
            _ => panic!("{head}"),
        }
    }
}

/// Everything until the gateway ends the connection, however it ends it.
async fn drain(stream: &mut TcpStream) -> Vec<u8> {
    let mut all = Vec::new();
    let _ = timeout(LIMIT, stream.read_to_end(&mut all)).await.expect("the socket should end");
    all
}

async fn echoes(stream: &mut TcpStream) {
    stream.write_all(b"ping").await.unwrap();
    let mut back = [0; 4];
    timeout(LIMIT, stream.read_exact(&mut back)).await.unwrap().unwrap();
    assert_eq!(&back, b"ping");
}

fn status(head: &str) -> u16 {
    head.split(' ').nth(1).unwrap().parse().unwrap()
}

#[tokio::test]
async fn the_negotiated_protocol_and_extensions_reach_the_caller() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    let (mut socket, head) = open(gw.port, "v1/ws/echo").await;
    assert!(head.contains("sec-websocket-protocol: v1.prices"), "{head}");
    assert!(head.contains("sec-websocket-extensions: permessage-deflate"));
    assert!(head.contains("sec-websocket-accept: accepted"));
    echoes(&mut socket).await;
}

#[tokio::test]
async fn the_downstream_sees_the_same_request_as_over_http() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    let extra = format!("{SCOPES}: a\r\nuserid: u1\r\nbrand: acme\r\nSec-WebSocket-Protocol: v2.prices\r\nx-custom: kept\r\n");
    open_with(gw.port, "v1/ws/echo?since=1&userId=evil", &extra, "").await;
    let head = down.seen.lock().unwrap()[0].to_ascii_lowercase();
    assert!(head.starts_with("get /ws/echo?since=1&brand=acme&userid=u1 "), "{head}");
    for expected in [
        "x-custom: kept",
        "userid: u1",
        "sec-websocket-protocol: v2.prices",
        "sec-websocket-key: a2v5",
        "upgrade: websocket",
    ] {
        assert!(head.contains(expected), "{expected} missing from {head}");
    }
}

#[tokio::test]
async fn a_refused_handshake_never_reaches_the_downstream() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    let scopes = format!("{SCOPES}: other\r\n");
    assert_eq!(status(&open_with(gw.port, "v1/ws/echo", &scopes, "").await.1), 403);
    assert_eq!(status(&open_with(gw.port, "v1/ws/echo", "", "").await.1), 403);
    assert_eq!(status(&open(gw.port, "v1/unknown").await.1), 404);
    assert!(down.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_route_without_the_setting_proxies_the_handshake_as_a_plain_request() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    assert_eq!(status(&open(gw.port, "v1/plain/echo").await.1), 200);
    assert!(!down.seen.lock().unwrap()[0].to_ascii_lowercase().contains("upgrade"));
}

#[tokio::test]
async fn other_requests_on_a_socket_route_are_proxied_as_usual() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    let answer = send(gw.port, "GET", "/v1/ws/echo", &[(SCOPES, "a")], "").await;
    assert_eq!((answer.status, answer.body.as_str()), (200, "plain"));
    let other = send(gw.port, "GET", "/v1/ws/echo", &[(SCOPES, "a"), ("Upgrade", "h2c")], "").await;
    assert_eq!(other.body, "plain");
    assert!(!down.seen.lock().unwrap()[1].to_ascii_lowercase().contains("h2c"));
}

#[tokio::test]
async fn a_downstream_refusal_is_mapped_like_an_http_error() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    for (path, expected, code) in [
        ("refuse401", 401, "Http401"),
        ("refuse503", 503, "Http5xx"),
        ("keyed", 409, "TooManySockets"),
    ] {
        let answer = send(
            gw.port,
            "GET",
            &format!("/v1/ws/{path}"),
            &[(SCOPES, "a"), ("Connection", "Upgrade"), ("Upgrade", "websocket")],
            "",
        )
        .await;
        assert_eq!(answer.status, expected, "{path}");
        assert!(answer.body.contains(code), "{}", answer.body);
        assert!(!answer.body.contains("internal detail"), "{}", answer.body);
    }
}

#[tokio::test]
async fn a_redirect_is_not_followed_and_the_wanted_version_is_passed_on() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    assert_eq!(status(&open(gw.port, "v1/ws/redirect").await.1), 302);
    assert_eq!(down.seen.lock().unwrap().len(), 1);
    let (_, head) = open(gw.port, "v1/ws/version").await;
    assert_eq!(status(&head), 426);
    assert!(head.contains("sec-websocket-version: 13"), "{head}");
}

#[tokio::test]
async fn a_downstream_that_cannot_make_the_socket_gives_a_gateway_error() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({ "webSocket": { "handshakeTimeoutSeconds": 1 } })).await;
    assert_eq!(status(&open(gw.port, "v1/unreachable/echo").await.1), 502);
    assert_eq!(status(&open(gw.port, "v1/ws/otherprotocol").await.1), 502);
    assert_eq!(status(&open(gw.port, "v1/ws/silent").await.1), 504);
}

#[tokio::test]
async fn a_handshake_with_a_body_is_proxied_as_a_plain_request() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    for (header, body) in [
        ("Content-Length: 5\r\n", "hello"),
        ("Transfer-Encoding: chunked\r\n", "5\r\nhello\r\n0\r\n\r\n"),
    ] {
        let extra = format!("{SCOPES}: a\r\n{header}");
        assert_eq!(status(&open_with(gw.port, "v1/ws/echo", &extra, body).await.1), 200, "{header}");
    }
}

#[tokio::test]
async fn exactly_as_many_sockets_as_the_cap_open_at_once() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({ "webSocket": { "maxConnections": 3 } })).await;
    let port = gw.port;
    let attempts: Vec<_> = (0..10)
        .map(|_| tokio::spawn(async move { open(port, "v1/ws/echo").await }))
        .collect();
    let (mut open_sockets, mut refused) = (Vec::new(), 0);
    for attempt in attempts {
        let (socket, head) = attempt.await.unwrap();
        match status(&head) {
            101 => open_sockets.push(socket),
            503 => refused += 1,
            other => panic!("{other}"),
        }
    }
    assert_eq!((open_sockets.len(), refused), (3, 7));
}

/// Uses the one place, which only works once it has been given back.
async fn takes_the_place(port: u16) {
    echoes(&mut opened(port, "v1/ws/echo").await).await;
}

#[tokio::test]
async fn a_socket_gives_its_place_back_however_it_ends() {
    let down = downstream().await;
    let gw = gateway(
        &down,
        json!({ "WebSocket": { "IdleTimeoutSeconds": 1 } }),
        json!({ "webSocket": { "maxConnections": 1 } }),
    )
    .await;
    for path in ["refuse401", "otherprotocol"] {
        open(gw.port, &format!("v1/ws/{path}")).await;
        takes_the_place(gw.port).await;
    }
    // The caller goes, the downstream goes, then neither says anything.
    drop(opened(gw.port, "v1/ws/echo").await);
    takes_the_place(gw.port).await;
    drain(&mut opened(gw.port, "v1/ws/drop").await).await;
    takes_the_place(gw.port).await;
    let _idle = opened(gw.port, "v1/ws/record").await;
    takes_the_place(gw.port).await;
}

#[tokio::test]
async fn everything_sent_before_the_downstream_closes_is_delivered() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    assert_eq!(drain(&mut opened(gw.port, "v1/ws/close").await).await, b"last words");
}

#[tokio::test]
async fn everything_the_caller_sent_before_it_closes_is_delivered() {
    let mut down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    let mut socket = opened(gw.port, "v1/ws/record").await;
    let block: Vec<u8> = (0..1_000_000).map(|i| i as u8).collect();
    socket.write_all(&block).await.unwrap();
    socket.shutdown().await.unwrap();
    let received = timeout(LIMIT, down.ended.recv())
        .await
        .expect("the downstream socket ends")
        .unwrap();
    assert!(received == block, "{} of {} bytes", received.len(), block.len());
}

#[tokio::test]
async fn a_caller_that_disappears_ends_the_downstream_socket() {
    let mut down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    drop(opened(gw.port, "v1/ws/record").await);
    timeout(LIMIT, down.ended.recv()).await.expect("the downstream socket ends");
}

#[tokio::test]
async fn an_idle_socket_is_dropped_and_traffic_keeps_it_open() {
    let down = downstream().await;
    let gw = gateway(&down, json!({ "WebSocket": { "IdleTimeoutSeconds": 2 } }), json!({})).await;
    let mut socket = opened(gw.port, "v1/ws/echo").await;
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        echoes(&mut socket).await;
    }
    let quiet = Instant::now();
    drain(&mut socket).await;
    assert!(quiet.elapsed() >= Duration::from_millis(1500), "{:?}", quiet.elapsed());
}

#[tokio::test]
async fn a_busy_socket_is_dropped_at_its_maximum_lifetime() {
    let down = downstream().await;
    let gw = gateway(&down, json!({ "WebSocket": { "MaxLifetimeSeconds": 2 } }), json!({})).await;
    let mut socket = opened(gw.port, "v1/ws/busy").await;
    let started = Instant::now();
    assert!(!drain(&mut socket).await.is_empty());
    assert!((1500..8000).contains(&started.elapsed().as_millis()), "{:?}", started.elapsed());
}

#[tokio::test]
async fn a_caller_that_does_not_read_loses_nothing() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({})).await;
    let mut socket = opened(gw.port, "v1/ws/flood").await;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let received = drain(&mut socket).await;
    assert_eq!(received.len(), FLOOD);
    assert!(received.iter().enumerate().all(|(i, b)| *b == i as u8));
}

#[tokio::test]
async fn a_limit_also_ends_a_socket_stuck_on_a_caller_that_does_not_read() {
    let down = downstream().await;
    let route = json!({ "WebSocket": { "MaxLifetimeSeconds": 2 } });
    let gw = gateway(&down, route, json!({ "webSocket": { "maxConnections": 1 } })).await;
    let _stuck = opened(gw.port, "v1/ws/flood").await;
    takes_the_place(gw.port).await;
}

#[tokio::test]
async fn shutdown_drops_open_sockets_within_the_drain_time() {
    let down = downstream().await;
    let gw = gateway(&down, json!({}), json!({ "webSocket": { "drainSeconds": 1 } })).await;
    let mut socket = opened(gw.port, "v1/ws/echo").await;
    echoes(&mut socket).await;
    let started = Instant::now();
    gw.terminate();
    drain(&mut socket).await;
    assert!(started.elapsed() < Duration::from_secs(8), "{:?}", started.elapsed());
}
