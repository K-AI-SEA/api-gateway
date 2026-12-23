//! Starts a gateway (the binary, or an image) on a route table, and talks plain HTTP/1.1 to it.
#![allow(dead_code)]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

pub const SCOPES: &str = "auth-claim-scopes";

/// A free port, never the same one twice. Kept below the range the system hands out to `:0` binds.
pub fn free_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(0);
    loop {
        let offset = NEXT.fetch_add(1, Ordering::Relaxed);
        let port = 20000 + (std::process::id() as u16 % 100) * 100 + offset;
        if std::net::TcpListener::bind(("0.0.0.0", port)).is_ok() {
            return port;
        }
    }
}

pub enum Gateway {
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

pub struct Running {
    pub gateway: Gateway,
    pub port: u16,
    pub dir: PathBuf,
}

pub async fn start(table: &Value, image: Option<&str>) -> Running {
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
        if ready(port).await {
            return Running { gateway, port, dir };
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("gateway did not become ready");
}

#[derive(Debug, PartialEq, Clone)]
pub struct Answer {
    pub status: u16,
    pub headers: Vec<String>,
    pub body: String,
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
pub async fn send(port: u16, method: &str, path: &str, headers: &[(&str, &str)], body: &str) -> Answer {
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

impl Running {
    /// Asks the gateway to stop, as a pod shutdown does.
    pub fn terminate(&self) {
        let status = match &self.gateway {
            Gateway::Process(child) => Command::new("kill").args(["-TERM", &child.id().to_string()]).status(),
            Gateway::Container(name) => Command::new("docker")
                .args(["kill", "-s", "TERM", name])
                .stdout(Stdio::null())
                .status(),
        };
        assert!(status.expect("signal").success());
    }
}

/// Never panics: while other tests spawn processes, a connect can land on a socket about to be closed.
async fn ready(port: u16) -> bool {
    let ask = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
        stream
            .write_all(b"GET /health/ready HTTP/1.1\r\nHost: gw\r\nConnection: close\r\n\r\n")
            .await?;
        let mut reply = [0; 12];
        stream.read_exact(&mut reply).await?;
        Ok::<_, std::io::Error>(reply.ends_with(b"200"))
    };
    matches!(tokio::time::timeout(Duration::from_secs(2), ask).await, Ok(Ok(true)))
}

/// A port that refuses connections for as long as the socket is held: bound, never listening.
pub fn refusing_port() -> (TcpSocket, u16) {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}
