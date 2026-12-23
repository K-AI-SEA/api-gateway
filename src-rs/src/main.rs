use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use api_gateway::server::{self, Gateway};
use api_gateway::{config, telemetry};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

fn port() -> u16 {
    std::env::var("ASPNETCORE_HTTP_PORTS")
        .ok()
        .and_then(|v| v.split(';').next().and_then(|p| p.trim().parse().ok()))
        .unwrap_or(8080)
}

async fn healthcheck() -> ExitCode {
    let ask = async {
        let mut stream = TcpStream::connect(("127.0.0.1", port())).await?;
        stream
            .write_all(b"GET /health/ready HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await?;
        let mut reply = [0; 12];
        stream.read_exact(&mut reply).await?;
        Ok::<_, std::io::Error>(&reply[9..] == b"200")
    };
    match tokio::time::timeout(Duration::from_secs(3), ask).await {
        Ok(Ok(true)) => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    }
}

fn log_level(env: &[(String, String)]) -> tracing::Level {
    let root = config::build(None, env);
    match root
        .str("Logging:LogLevel:Default")
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "trace" => tracing::Level::TRACE,
        "debug" => tracing::Level::DEBUG,
        "warning" => tracing::Level::WARN,
        "error" | "critical" | "none" => tracing::Level::ERROR,
        _ => tracing::Level::INFO,
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--healthcheck") {
        return healthcheck().await;
    }
    let env: Vec<(String, String)> = std::env::vars_os()
        .map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned()))
        .collect();
    let telemetry = telemetry::init(log_level(&env));

    let route_file = std::env::var("GATEWAY_ROUTE_FILE")
        .ok()
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "/config/routes.json".into());
    let (stop, stopping) = watch::channel(false);
    let gateway = match Gateway::new(env, PathBuf::from(route_file), stopping) {
        Ok(gateway) => gateway,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::FAILURE;
        }
    };
    let listener = match TcpListener::bind(("0.0.0.0", port())).await {
        Ok(listener) => listener,
        Err(error) => {
            tracing::error!("Cannot listen on port {}: {error}", port());
            return ExitCode::FAILURE;
        }
    };
    tokio::spawn(gateway.clone().watch_route_file());
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM handler");
        tokio::select! {
            _ = terminate.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        let _ = stop.send(true);
    });
    server::serve(gateway, listener).await;
    if let Some(telemetry) = telemetry {
        telemetry.shutdown();
    }
    ExitCode::SUCCESS
}
