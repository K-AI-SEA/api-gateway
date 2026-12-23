//! Black-box tests over HTTP, with the upstream inside the test process.
//!
//! `GATEWAY_BIN` overrides the binary under test. With `GATEWAY_IMAGE` set, `matches_the_reference_image`
//! also runs that image on the host network and requires both gateways to answer every case alike.

use std::convert::Infallible;
use std::net::TcpStream as StdStream;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::service::service_fn;
use hyper::{Request, Response, body::Incoming};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

type Seen = Arc<Mutex<Vec<Value>>>;

fn reply(status: u16, headers: &[(&str, &str)], body: impl Into<Bytes>) -> Response<Full<Bytes>> {
    let mut out = Response::builder().status(status);
    for (k, v) in headers {
        out = out.header(*k, *v);
    }
    out.body(Full::new(body.into())).unwrap()
}

async fn upstream_reply(mut request: Request<Incoming>, seen: Seen) -> Result<Response<Full<Bytes>>, Infallible> {
    if request.headers().contains_key("upgrade") && request.uri().path().starts_with("/api/ws") {
        let upgrade = hyper::upgrade::on(&mut request);
        tokio::spawn(async move {
            let Ok(socket) = upgrade.await else { return };
            let (mut from, mut to) = tokio::io::split(TokioIo::new(socket));
            let _ = tokio::io::copy(&mut from, &mut to).await;
        });
        return Ok(reply(
            101,
            &[
                ("connection", "Upgrade"),
                ("upgrade", "websocket"),
                ("sec-websocket-accept", "accepted"),
            ],
            "",
        ));
    }
    let method = request.method().to_string();
    let target = request.uri().to_string();
    let path = request.uri().path().to_string();
    let mut headers: Vec<String> = request
        .headers()
        .iter()
        .filter(|(k, _)| !["traceparent", "connection", "idempotency-key"].contains(&k.as_str()))
        .map(|(k, v)| format!("{k}: {}", String::from_utf8_lossy(v.as_bytes())))
        .collect();
    headers.sort();
    let body = request.into_body().collect().await.map(|b| b.to_bytes()).unwrap_or_default();
    let record = json!({ "method": method, "target": target, "headers": headers, "body": String::from_utf8_lossy(&body) });
    seen.lock().unwrap().push(record.clone());
    let json_type = ("content-type", "application/json");
    // A stand-in scheduler. The user id decides what the result read says.
    if path == "/api/v1/jobs/http/enqueue" {
        let owner = target.split("owner=").nth(1).unwrap_or_default();
        return Ok(reply(if owner.starts_with("refused") { 500 } else { 200 }, &[json_type], "{}"));
    }
    if path.starts_with("/api/v1/jobs/") {
        return Ok(match () {
            _ if target.contains("userId=done") => reply(201, &[json_type, ("x-job-state", "Completed")], r#"{"ok":1}"#),
            _ if target.contains("userId=failed4") => reply(422, &[json_type, ("x-job-state", "Completed")], r#"{"code":"Bad"}"#),
            _ if target.contains("userId=slow") => reply(202, &[json_type], r#"{"state":"Processing"}"#),
            _ => reply(502, &[("x-job-state", "Failed")], "boom"),
        });
    }
    if let Some(status) = path.strip_prefix("/api/s/st/") {
        return Ok(reply(status.parse().unwrap(), &[("content-type", "text/html")], "x"));
    }
    Ok(match path.as_str() {
        "/api/s/404" => reply(404, &[("content-type", "text/plain")], "no such thing"),
        "/api/s/coded" => reply(409, &[json_type], r#"{"code":"Taken"}"#),
        "/api/s/500" => reply(500, &[json_type], r#"{"code":"Secret"}"#),
        "/api/s/304" => reply(304, &[("etag", "\"v1\"")], ""),
        "/api/s/201" => reply(
            201,
            &[json_type, ("location", "/x"), ("set-cookie", "s=1"), ("x-private", "1")],
            "{}",
        ),
        "/api/s/204" => reply(204, &[], ""),
        "/api/s/moved" => reply(302, &[("location", "/api/s/201")], ""),
        "/api/s/file" => reply(
            200,
            &[
                ("content-disposition", "attachment; filename=a.csv"),
                ("etag", "\"v2\""),
                ("retry-after", "3"),
            ],
            "a,b",
        ),
        "/api/s/pick" => reply(200, &[json_type], r#"{"items": [1, 2.50, "x"], "other": true}"#),
        "/api/res/r1" => reply(200, &[json_type], r#"{"Brand":"acme"}"#),
        "/api/swagger/v1/swagger.json" => reply(
            200,
            &[json_type],
            json!({
                "openapi": "3.0.1", "info": { "title": "up", "version": "1" },
                "paths": { "/v1/pets": { "get": { "tags": ["Pets"], "parameters": [
                    { "name": "ids", "in": "query", "required": true, "schema": { "type": "array", "items": { "type": "string" } } }
                ], "responses": { "200": { "description": "ok" } } } } },
                "components": { "schemas": { "Pet": { "type": "object" } } }
            })
            .to_string(),
        ),
        _ => reply(200, &[json_type], record.to_string()),
    })
}

struct Upstream {
    port: u16,
    seen: Seen,
}

async fn upstream() -> Upstream {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let seen: Seen = Arc::default();
    let shared = seen.clone();
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            let seen = shared.clone();
            tokio::spawn(async move {
                let service = service_fn(move |r| upstream_reply(r, seen.clone()));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .with_upgrades()
                    .await;
            });
        }
    });
    Upstream { port, seen }
}

/// A free port, never the same one twice. Kept below the range the system hands out to `:0` binds.
fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 20000 + (std::process::id() as u16 % 100) * 100 + offset;
        if std::net::TcpListener::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
}

fn routes(upstream: u16) -> Value {
    let base = format!("http://127.0.0.1:{upstream}/api/");
    let route = |api: &str, proxy: &str, extra: Value| {
        let mut out = json!({ "ProxyName": "up", "ApiUrl": api, "ProxyUrl": proxy });
        out.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        out
    };
    json!({
        "EndPoints": { "up": base, "cache": base, "translate": base, "scheduler": base, "down": format!("http://127.0.0.1:{}/", free_port()) },
        "proxyConfig": [
            route("v1/open", "v1/open", json!({})),
            route("v1/pets", "v1/pets", json!({})),
            route("v1/items/{id}", "v2/things/{id}", json!({})),
            route("v1/items/special", "v2/special", json!({ "Method": "GET" })),
            route("v1/only", "v1/only", json!({ "Method": "POST" })),
            route("v1/s", "s", json!({})),
            route("v1/any", "v1/any", json!({ "AnyScopesPredicate": ["a", "b"] })),
            route("v1/all", "v1/all", json!({ "AllScopesPredicate": ["a", "b|c"] })),
            route("v1/u/{who}", "v1/u/{who}", json!({ "AllScopesPredicate": ["r:{userId}:{brand}:{path:who}:{query:q}"] })),
            route("v1/res/{rid}", "v1/r/{rid}", json!({ "AllScopesPredicate": ["o:{resource:Brand}"],
                "ResourceAuth": { "Service": "up", "Url": "res/{rid}" } })),
            route("v1/me", "v1/users/{userId}/{brand}", json!({})),
            route("v1/pick", "s/pick", json!({ "ResponsePath": "items" })),
            route("v1/cached", "v1/cached", json!({ "Cache": { "CacheVars": ["brand"], "CacheHeaders": ["h 1"], "TtlSeconds": 30 } })),
            route("v1/translated", "v1/translated", json!({ "Translate": true })),
            route("v1/both", "v1/both", json!({ "Translate": true, "Cache": { "TtlSeconds": 5 } })),
            route("v1/empty-cache", "v1/empty-cache", json!({ "Cache": {} })),
            route("v1/ws", "ws", json!({ "AnyScopesPredicate": ["a"], "WebSocket": {} })),
            route("v1/job", "v1/job", json!({ "AnyScopesPredicate": ["a"], "Async": {} })),
            route("v1/job2", "v1/job2", json!({ "AnyScopesPredicate": ["a"], "Async": { "TimeoutSeconds": 7, "ResultTtlSeconds": 60, "MaxWaitSeconds": 3 } })),
            { "ProxyName": "down", "ApiUrl": "v1/down", "ProxyUrl": "v1/down" },
        ]
    })
}

enum Gateway {
    Process(Child),
    Container(String),
}

impl Drop for Gateway {
    fn drop(&mut self) {
        match self {
            Gateway::Process(child) => {
                let _ = child.kill();
                let _ = child.wait();
            }
            Gateway::Container(name) => {
                let _ = Command::new("docker").args(["rm", "-f", name]).stdout(Stdio::null()).status();
            }
        }
    }
}

struct Running {
    _gateway: Gateway,
    port: u16,
    dir: PathBuf,
}

async fn start(table: &Value, image: Option<&str>) -> Running {
    let port = free_port();
    let dir = std::env::temp_dir().join(format!("gateway-parity-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("routes.json"), table.to_string()).unwrap();
    let gateway = match image {
        Some(image) => {
            let name = format!("gateway-parity-{port}");
            let status = Command::new("docker")
                .args(["run", "-d", "--name", &name, "--network", "host", "--read-only", "-v"])
                .arg(format!("{}:/config:ro", dir.display()))
                .args(["-e", &format!("ASPNETCORE_HTTP_PORTS={port}"), image])
                .stdout(Stdio::null())
                .status()
                .expect("docker");
            assert!(status.success(), "docker run {image} failed");
            Gateway::Container(name)
        }
        None => {
            let binary = std::env::var("GATEWAY_BIN").unwrap_or_else(|_| env!("CARGO_BIN_EXE_api-gateway").into());
            let child = Command::new(binary)
                .env("GATEWAY_ROUTE_FILE", dir.join("routes.json"))
                .env("ASPNETCORE_HTTP_PORTS", port.to_string())
                .stdout(Stdio::null())
                .spawn()
                .expect("gateway binary");
            Gateway::Process(child)
        }
    };
    for _ in 0..200 {
        if StdStream::connect(("127.0.0.1", port)).is_ok() && send(port, "GET", "/health/ready", &[], "").await.status == 200 {
            return Running {
                _gateway: gateway,
                port,
                dir,
            };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("gateway did not become ready");
}

#[derive(Debug, PartialEq, Clone)]
struct Answer {
    status: u16,
    headers: Vec<String>,
    body: String,
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(end) = raw.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(std::str::from_utf8(&raw[..end]).unwrap().trim(), 16).unwrap();
        if size == 0 {
            break;
        }
        out.extend_from_slice(&raw[end + 2..end + 2 + size]);
        raw = &raw[end + 4 + size..];
    }
    out
}

/// Written by hand so that the path reaches the gateway exactly as given.
async fn send(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut request = format!("{method} {path} HTTP/1.1\r\nHost: gw\r\nConnection: close\r\n");
    for (k, v) in headers {
        request += &format!("{k}: {v}\r\n");
    }
    if !body.is_empty() {
        request += &format!("Content-Length: {}\r\n", body.len());
    }
    request += &format!("\r\n{body}");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut raw = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(20), stream.read_to_end(&mut raw)).await;
    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("no response to {method} {path} {headers:?} from port {port}"));
    let head = String::from_utf8_lossy(&raw[..split]).to_string();
    let mut lines = head.lines();
    let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
    let mut headers: Vec<String> = lines.map(|l| l.to_string()).collect();
    let chunked = headers.iter().any(|h| h.eq_ignore_ascii_case("transfer-encoding: chunked"));
    let payload = if chunked {
        dechunk(&raw[split + 4..])
    } else {
        raw[split + 4..].to_vec()
    };
    headers.retain(|h| {
        let name = h.split(':').next().unwrap().to_ascii_lowercase();
        !["date", "server", "content-length", "transfer-encoding", "connection"].contains(&name.as_str())
    });
    let mut headers: Vec<String> = headers
        .iter()
        .map(|h| {
            h.split_once(": ")
                .map_or(h.clone(), |(k, v)| format!("{}: {v}", k.to_ascii_lowercase()))
        })
        .collect();
    headers.sort();
    Answer {
        status,
        headers,
        body: String::from_utf8_lossy(&payload).into_owned(),
    }
}

const SCOPES: &str = "auth-claim-scopes";

type Case = (&'static str, &'static str, Vec<(&'static str, &'static str)>, &'static str);

fn cases() -> Vec<Case> {
    let get = |path| ("GET", path, vec![], "");
    let with = |path, headers| ("GET", path, headers, "");
    vec![
        get("/v1/open"),
        get("/v1/open/"),
        get("/V1/Open/More/bits?x=1"),
        get("/v1/open?a=1,2,3&a=4&flag&e=&sp=a+b%20c&userId=evil&brand=evil&u=%C3%A9"),
        with(
            "/v1/open?q=1",
            vec![("userid", "u 1"), ("brand", "acme co"), ("usertype", "vip"), ("x-custom", "kept")],
        ),
        with("/v1/open", vec![("userid", ""), ("accept-encoding", "gzip"), ("cookie", "c=1")]),
        get("/v1/open/a%20b/c%2Fd/%C3%A9"),
        get("/v1/items/7"),
        get("/v1/items/special"),
        ("DELETE", "/v1/items/special", vec![], ""),
        get("/v1/only"),
        (
            "POST",
            "/v1/only",
            vec![("content-type", "application/json"), ("content-encoding", "identity")],
            r#"{"a":1}"#,
        ),
        ("POST", "/v1/open", vec![], ""),
        ("PUT", "/v1/open", vec![("content-type", "text/plain")], "hello"),
        ("HEAD", "/v1/open", vec![], ""),
        get("/nothing"),
        get("/"),
        get("/v1/any"),
        with("/v1/any", vec![(SCOPES, "x, b")]),
        with("/v1/all", vec![(SCOPES, "a")]),
        with("/v1/all", vec![(SCOPES, "a,c")]),
        with(
            "/v1/u/bob?q=z",
            vec![(SCOPES, "r:u1:acme:bob:z"), ("userid", "u1"), ("brand", "acme")],
        ),
        with(
            "/v1/u/bob?q=z&q=y",
            vec![(SCOPES, "r:u1:acme:bob:z"), ("userid", "u1"), ("brand", "acme")],
        ),
        with("/v1/res/r1", vec![(SCOPES, "o:acme")]),
        with("/v1/res/r1", vec![(SCOPES, "o:other")]),
        with("/v1/me", vec![("userid", "a/b"), ("brand", "x y")]),
        get("/v1/s/404"),
        get("/v1/s/coded"),
        get("/v1/s/500"),
        get("/v1/s/304"),
        get("/v1/s/201"),
        get("/v1/s/204"),
        get("/v1/s/moved"),
        get("/v1/s/file"),
        get("/v1/pick"),
        with("/v1/cached?b=2", vec![("brand", "acme")]),
        with("/v1/translated?lang=fr", vec![("brand", "acme")]),
        ("POST", "/v1/cached", vec![], ""),
        with("/v1/both?lang=fr", vec![("brand", "acme")]),
        get("/v1/empty-cache"),
        get("/v1/down"),
        get("/health"),
        get("/health/live"),
        with("/v1/job", vec![(SCOPES, "a")]),
        with("/v1/job", vec![(SCOPES, "a"), ("userid", "u1")]),
        (
            "POST",
            "/v1/job2?x=1",
            vec![
                (SCOPES, "a"),
                ("userid", "u 1"),
                ("content-type", "application/json"),
                ("prefer", "respond-async"),
                ("accept-encoding", "br"),
            ],
            "{}",
        ),
        with("/v1/job", vec![(SCOPES, "a"), ("userid", "done"), ("prefer", "wait=5")]),
        with("/v1/job", vec![(SCOPES, "a"), ("userid", "failed4"), ("prefer", "wait=\"5\"")]),
        with("/v1/job", vec![(SCOPES, "a"), ("userid", "slow"), ("prefer", "wait=99")]),
        with("/v1/job", vec![(SCOPES, "a"), ("userid", "other"), ("prefer", "a=b; wait=1")]),
        with("/v1/job", vec![(SCOPES, "a"), ("userid", "refused"), ("prefer", "wait=1")]),
        get("/v1/s/st/400"),
        get("/v1/s/st/401"),
        get("/v1/s/st/403"),
        get("/v1/s/st/415"),
        get("/v1/s/st/429"),
        get("/v1/s/st/503"),
        get("/v1/s/st/202"),
        ("PATCH", "/v1/open", vec![("content-type", "application/json")], "{}"),
        ("DELETE", "/v1/open", vec![], ""),
        ("OPTIONS", "/v1/open", vec![], ""),
        get("/v1/open/x?q=%2F%26%3D%23"),
        get("/v1/open//double"),
        get("/v1/open/a;b=c,d:e@f"),
    ]
}

fn blank_handles(text: &str) -> String {
    let mut out = text.to_string();
    let is_uuid = |s: &[u8]| {
        s.iter().enumerate().all(|(i, b)| {
            if [8, 13, 18, 23].contains(&i) {
                *b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
    };
    let mut i = 0;
    while i + 36 <= out.len() {
        if is_uuid(&out.as_bytes()[i..i + 36]) {
            out.replace_range(i..i + 36, "HANDLE");
        }
        i += 1;
    }
    out
}

/// Blanks what differs on every call.
fn normalise(mut answer: Answer) -> Answer {
    answer.body = blank_handles(&answer.body);
    if let Some(at) = answer.body.find("\"traceId\":\"") {
        let start = at + 11;
        let end = start + answer.body[start..].find('"').unwrap();
        answer.body.replace_range(start..end, "");
    }
    answer
}

async fn outcomes(gateway: &Running, upstream: &Upstream) -> Vec<(String, Answer, Vec<Value>)> {
    let mut out = Vec::new();
    for (method, path, headers, body) in cases() {
        upstream.seen.lock().unwrap().clear();
        let answer = normalise(send(gateway.port, method, path, &headers, body).await);
        let mut seen = std::mem::take(&mut *upstream.seen.lock().unwrap());
        // Intended difference: only the C# gateway has a cookie store.
        for headers in seen.iter_mut().filter_map(|r| r["headers"].as_array_mut()) {
            headers.retain(|h| h != "cookie: s=1");
        }
        let seen = seen
            .into_iter()
            .map(|r| serde_json::from_str(&blank_handles(&r.to_string())).unwrap())
            .collect();
        out.push((format!("{method} {path} {headers:?}"), answer, seen));
    }
    out
}

#[tokio::test]
async fn matches_the_reference_image() {
    let Ok(image) = std::env::var("GATEWAY_IMAGE") else { return };
    let upstream = upstream().await;
    let table = routes(upstream.port);
    let reference = start(&table, Some(&image)).await;
    let subject = start(&table, None).await;
    let expected = outcomes(&reference, &upstream).await;
    let actual = outcomes(&subject, &upstream).await;
    let mut differences = String::new();
    for ((case, want, want_seen), (_, got, got_seen)) in expected.iter().zip(&actual) {
        if want != got {
            differences += &format!("\n== {case}\n reference {want:?}\n rust      {got:?}\n");
        }
        if want_seen != got_seen {
            differences += &format!("\n== {case} (upstream)\n reference {want_seen:?}\n rust      {got_seen:?}\n");
        }
    }
    let merged = async |port| -> Value {
        let headers = [("x-forwarded-host", "public.example"), ("x-forwarded-prefix", "apiv2")];
        serde_json::from_str(&send(port, "GET", "/swagger/v1/swagger.json", &headers, "").await.body).unwrap()
    };
    let (mut want, got) = (merged(reference.port).await, merged(subject.port).await);
    // Intended difference: the C# document also lists the catch-all route itself.
    want["paths"].as_object_mut().unwrap().remove("/{slug}");
    want["components"]["schemas"]
        .as_object_mut()
        .unwrap()
        .remove("HttpValidationProblemDetails");
    if let Some(tags) = want.get("tags").and_then(Value::as_array).cloned() {
        let mut tags = tags;
        tags.retain(|t| t["name"] != "API-V1");
        if tags.is_empty() {
            want.as_object_mut().unwrap().remove("tags");
        }
    }
    if want != got {
        differences += &format!("\n== openapi\n reference {want}\n rust      {got}\n");
    }
    assert!(differences.is_empty(), "{differences}");
}

#[tokio::test]
async fn scopes_are_enforced() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    let status = async |path, scopes| send(gateway.port, "GET", path, &[(SCOPES, scopes)], "").await.status;
    assert_eq!(status("/v1/any", "x").await, 403);
    assert_eq!(status("/v1/any", "b").await, 200);
    assert_eq!(status("/v1/all", "a").await, 403);
    assert_eq!(status("/v1/all", "a,c").await, 200);
    assert!(
        upstream.seen.lock().unwrap().len() == 2,
        "a refused call must not reach the upstream"
    );
}

#[tokio::test]
async fn an_encoded_question_mark_stays_in_the_path() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    send(gateway.port, "GET", "/v1/open/%3F%23?q=1", &[], "").await;
    assert_eq!(upstream.seen.lock().unwrap()[0]["target"], "/api/v1/open/%3F%23?q=1");
}

#[tokio::test]
async fn a_downstream_cookie_is_not_stored() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    send(gateway.port, "GET", "/v1/s/201", &[], "").await;
    send(gateway.port, "GET", "/v1/open", &[], "").await;
    let seen = upstream.seen.lock().unwrap();
    assert!(!seen.last().unwrap()["headers"].to_string().contains("cookie"));
}

#[tokio::test]
async fn dot_segments_are_resolved_before_matching() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    for path in ["/v1/open/../any", "/v1/open/%2e%2e/any", "/v1/open/%2E./any"] {
        assert_eq!(send(gateway.port, "GET", path, &[], "").await.status, 403, "{path}");
    }
}

#[tokio::test]
async fn a_repeated_identity_header_is_refused() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    let headers = [(SCOPES, "a"), (SCOPES, "b")];
    assert_eq!(send(gateway.port, "GET", "/v1/any", &headers, "").await.status, 400);
    assert!(upstream.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_route_file_reloads_and_a_broken_one_is_ignored() {
    let upstream = upstream().await;
    let mut table = routes(upstream.port);
    let gateway = start(&table, None).await;
    let file = gateway.dir.join("routes.json");
    let status = async || send(gateway.port, "GET", "/v1/added", &[], "").await.status;
    assert_eq!(status().await, 404);

    table["proxyConfig"]
        .as_array_mut()
        .unwrap()
        .push(json!({ "ProxyName": "up", "ApiUrl": "v1/added", "ProxyUrl": "v1/added" }));
    std::fs::write(&file, format!("// comment\n{table}")).unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(status().await, 200);

    std::fs::write(&file, "{ not json").unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await;
    assert_eq!(status().await, 200);
}

#[tokio::test]
async fn openapi_documents_are_merged_under_public_paths() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    let answer = send(gateway.port, "GET", "/swagger/v1/swagger.json", &[], "").await;
    let document: Value = serde_json::from_str(&answer.body).unwrap();
    let parameter = &document["paths"]["/v1/pets"]["get"]["parameters"][0];
    assert_eq!((parameter["explode"].as_bool(), parameter.get("required")), (Some(false), None));
    assert_eq!(document["paths"]["/v1/pets"]["get"]["tags"], json!(["Pets"]));
    assert!(document["components"]["schemas"]["Pet"].is_object());
}

async fn handshake(port: u16, scopes: &str) -> (TcpStream, String) {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let request = format!(
        "GET /v1/ws HTTP/1.1\r\nHost: gw\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: a2V5\r\nSec-WebSocket-Version: 13\r\n{SCOPES}: {scopes}\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        head.push(stream.read_u8().await.unwrap());
    }
    (stream, String::from_utf8(head).unwrap())
}

#[tokio::test]
async fn a_websocket_passes_bytes_both_ways_only_with_the_scope() {
    let upstream = upstream().await;
    let gateway = start(&routes(upstream.port), None).await;
    assert!(handshake(gateway.port, "x").await.1.starts_with("HTTP/1.1 403"));

    let (mut socket, head) = handshake(gateway.port, "a").await;
    assert!(head.starts_with("HTTP/1.1 101"), "{head}");
    assert!(head.to_ascii_lowercase().contains("sec-websocket-accept: accepted"));
    socket.write_all(b"ping").await.unwrap();
    let mut echoed = [0; 4];
    tokio::time::timeout(Duration::from_secs(5), socket.read_exact(&mut echoed))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echoed, b"ping");
}

/// Calls every route of a route table of your own on both gateways. Needs `PARITY_ROUTES` (a route file) and
/// `GATEWAY_IMAGE`; endpoints are repointed at the test upstream.
#[tokio::test]
async fn a_route_table_of_your_own_matches_the_reference_image() {
    let (Ok(image), Ok(file)) = (std::env::var("GATEWAY_IMAGE"), std::env::var("PARITY_ROUTES")) else {
        return;
    };
    let upstream = upstream().await;
    let text = std::fs::read_to_string(&file).unwrap();
    let mut table: Value = api_gateway::config::parse_lenient_json(&text).unwrap();
    let base = format!("http://127.0.0.1:{}/api/", upstream.port);
    let mut endpoints: serde_json::Map<String, Value> = ["cache", "translate", "scheduler"]
        .iter()
        .map(|n| (n.to_string(), json!(base)))
        .collect();
    let entries = table["proxyConfig"].as_array().unwrap().clone();
    for route in &entries {
        for name in [&route["ProxyName"], &route["ResourceAuth"]["Service"]] {
            if let Some(name) = name.as_str() {
                endpoints.insert(name.into(), json!(format!("{base}{name}/")));
            }
        }
    }
    table["EndPoints"] = Value::Object(endpoints);
    let reference = start(&table, Some(&image)).await;
    let subject = start(&table, None).await;

    let filled = |text: &str| -> String {
        let mut out = text.to_string();
        while let (Some(a), Some(b)) = (out.find('{'), out.find('}')) {
            let name = out[a + 1..b].to_string();
            let value = match name.as_str() {
                "userId" | "0" => "u1".to_string(),
                "brand" | "resource:Brand" => "acme".to_string(),
                other => format!("{}1", other.rsplit(':').next().unwrap()),
            };
            out.replace_range(a..=b, &value);
        }
        out
    };
    let global: Vec<String> = table["globalRequiredScopes"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s.as_str().map(String::from))
        .collect();
    let (mut calls, mut differences) = (0, Vec::new());
    for route in &entries {
        let path = format!("/{}?a=1,2&userId=x", filled(route["ApiUrl"].as_str().unwrap()));
        let mut scopes = global.clone();
        for key in ["AnyScopesPredicate", "AllScopesPredicate"] {
            scopes.extend(
                route[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| s.as_str())
                    .map(|s| filled(s.split('|').next().unwrap())),
            );
        }
        let scopes = scopes.join(",");
        let methods: Vec<&str> = match route["Method"].as_str() {
            Some(method) => vec![method, "PATCH"],
            None => vec!["GET", "POST"],
        };
        for method in methods {
            for granted in [scopes.as_str(), "nothing"] {
                let headers = [(SCOPES, granted), ("userid", "u1"), ("brand", "acme"), ("usertype", "t")];
                let mut results = Vec::new();
                for port in [reference.port, subject.port] {
                    upstream.seen.lock().unwrap().clear();
                    let answer = normalise(send(port, method, &path, &headers, "").await);
                    let seen = blank_handles(&json!(*upstream.seen.lock().unwrap()).to_string());
                    results.push((answer.status, blank_handles(&answer.body), seen));
                }
                calls += 1;
                if results[0] != results[1] {
                    differences.push(format!(
                        "{method} {path} [{granted}]\n reference {:?}\n rust      {:?}",
                        results[0], results[1]
                    ));
                }
            }
        }
    }
    println!(
        "{file}: {calls} calls over {} routes, {} differences",
        entries.len(),
        differences.len()
    );
    assert!(
        differences.is_empty(),
        "{}",
        differences.iter().take(8).cloned().collect::<Vec<_>>().join("\n")
    );
}
