//! Span names. A file of its own: the tracer provider is the process's.

mod common;

use api_gateway::server;
use opentelemetry::global;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use serde_json::json;
use tokio::net::{TcpListener, TcpSocket};
use tokio::sync::watch;

#[tokio::test]
async fn a_request_span_is_named_by_its_route_template() {
    let spans = InMemorySpanExporter::default();
    global::set_tracer_provider(SdkTracerProvider::builder().with_simple_exporter(spans.clone()).build());
    // Bound and never listening: the downstream refuses.
    let refusing = TcpSocket::new_v4().unwrap();
    refusing.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let table = json!({
        "EndPoints": { "svc": format!("http://{}/", refusing.local_addr().unwrap()) },
        "proxyConfig": [{ "ProxyName": "svc", "ProxyUrl": "v1/bet/{betId}", "ApiUrl": "v1/bet/{betId}" }],
    });
    let file = std::env::temp_dir().join(format!("gateway-tracing-{}.json", std::process::id()));
    std::fs::write(&file, table.to_string()).unwrap();
    let (_stop, stopping) = watch::channel(false);
    let gateway = server::Gateway::new(Vec::new(), file.clone(), stopping).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let calls = async {
        common::send(port, "GET", "/v1/bet/abc123", &[], "").await;
        common::send(port, "GET", "/v1/nothing/here", &[], "").await;
    };
    // The server's future is not Send, so it runs beside the calls rather than spawned.
    tokio::select! {
        _ = server::serve(gateway, listener) => panic!("the server stopped"),
        _ = calls => {}
    }
    std::fs::remove_file(file).unwrap();

    let names: Vec<String> = spans.get_finished_spans().unwrap().iter().map(|s| s.name.to_string()).collect();
    assert!(names.contains(&"GET /v1/bet/{betId}".to_string()), "{names:?}");
    // No route matched: the method alone, so a caller's path never becomes a name.
    assert!(names.contains(&"GET".to_string()), "{names:?}");
}
