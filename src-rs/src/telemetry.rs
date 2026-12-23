//! OTLP/gRPC traces, metrics and logs, exported only when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.
//! The SDK reads the endpoint, `OTEL_SERVICE_NAME` and `OTEL_RESOURCE_ATTRIBUTES` itself.

use std::sync::OnceLock;
use std::time::Instant;

use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use opentelemetry::metrics::{Histogram, UpDownCounter};
use opentelemetry::trace::{SpanKind, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, global, propagation};
use opentelemetry_appender_tracing::layer::OpenTelemetryTracingBridge;
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::SdkMeterProvider;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{Layer, filter::filter_fn};

struct Instruments {
    server: Histogram<f64>,
    client: Histogram<f64>,
    sockets_open: UpDownCounter<i64>,
    socket_seconds: Histogram<f64>,
}

fn instruments() -> &'static Instruments {
    static INSTRUMENTS: OnceLock<Instruments> = OnceLock::new();
    INSTRUMENTS.get_or_init(|| {
        let meter = global::meter("ApiGateway");
        let seconds = |name: &'static str| {
            meter
                .f64_histogram(name)
                .with_unit("s")
                .with_boundaries(vec![
                    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
                ])
                .build()
        };
        Instruments {
            server: seconds("http.server.request.duration"),
            client: seconds("http.client.request.duration"),
            sockets_open: meter
                .i64_up_down_counter("gateway.websocket.active")
                .with_unit("{connection}")
                .build(),
            socket_seconds: meter
                .f64_histogram("gateway.websocket.duration")
                .with_unit("s")
                .with_boundaries(vec![1.0, 10.0, 60.0, 300.0, 1800.0, 3600.0, 14400.0, 43200.0, 86400.0])
                .build(),
        }
    })
}

pub struct Providers {
    traces: SdkTracerProvider,
    metrics: SdkMeterProvider,
    logs: SdkLoggerProvider,
}

impl Providers {
    /// Flushes what is still batched.
    pub fn shutdown(self) {
        let _ = self.traces.shutdown();
        let _ = self.metrics.shutdown();
        let _ = self.logs.shutdown();
    }
}

fn providers(service: Option<&str>) -> Result<Providers, opentelemetry_otlp::ExporterBuildError> {
    let mut resource = Resource::builder();
    if service.is_none() {
        resource = resource.with_service_name("api-gateway");
    }
    let resource = resource.build();
    Ok(Providers {
        traces: SdkTracerProvider::builder()
            .with_batch_exporter(SpanExporter::builder().with_tonic().build()?)
            .with_resource(resource.clone())
            .build(),
        metrics: SdkMeterProvider::builder()
            .with_periodic_exporter(MetricExporter::builder().with_tonic().build()?)
            .with_resource(resource.clone())
            .build(),
        logs: SdkLoggerProvider::builder()
            .with_batch_exporter(LogExporter::builder().with_tonic().build()?)
            .with_resource(resource)
            .build(),
    })
}

/// Console logging always; export when an endpoint is configured. Call inside the runtime.
pub fn init(level: tracing::Level) -> Option<Providers> {
    let set = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    // The SDK's own start-up chatter is left out below warnings.
    let console = tracing_subscriber::fmt::layer().with_ansi(false).with_filter(filter_fn(move |m| {
        *m.level() <= level && (*m.level() <= tracing::Level::WARN || !m.target().starts_with("opentelemetry"))
    }));
    let built = set("OTEL_EXPORTER_OTLP_ENDPOINT").map(|_| providers(set("OTEL_SERVICE_NAME").as_deref()));
    let exported = match &built {
        Some(Ok(p)) => Some(p),
        _ => None,
    };
    // The exporter's own transport logs would feed back into the exporter.
    let bridge = exported.map(|p| {
        OpenTelemetryTracingBridge::new(&p.logs).with_filter(filter_fn(move |m| {
            *m.level() <= level
                && !["h2", "hyper", "tonic", "tower", "opentelemetry"]
                    .iter()
                    .any(|t| m.target().starts_with(t))
        }))
    });
    tracing_subscriber::registry().with(console).with(bridge).init();
    match built {
        Some(Ok(p)) => {
            global::set_text_map_propagator(TraceContextPropagator::new());
            global::set_tracer_provider(p.traces.clone());
            global::set_meter_provider(p.metrics.clone());
            Some(p)
        }
        Some(Err(error)) => {
            tracing::error!("Telemetry is off: {error}");
            None
        }
        None => None,
    }
}

struct Headers<'a>(&'a HeaderMap);

impl propagation::Extractor for Headers<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(HeaderName::as_str).collect()
    }
}

struct HeadersMut<'a>(&'a mut HeaderMap);

impl propagation::Injector for HeadersMut<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(value)) = (key.parse::<HeaderName>(), HeaderValue::from_str(&value)) {
            self.0.insert(name, value);
        }
    }
}

/// One timed span: a request served, or a call made downstream.
pub struct Call {
    pub context: Context,
    attributes: Vec<KeyValue>,
    started: Instant,
    server: bool,
}

fn start(name: String, kind: SpanKind, parent: &Context, attributes: Vec<KeyValue>) -> Call {
    let tracer = global::tracer("ApiGateway");
    let server = kind == SpanKind::Server;
    let span = tracer
        .span_builder(name)
        .with_kind(kind)
        .with_attributes(attributes.clone())
        .start_with_context(&tracer, parent);
    Call {
        context: parent.with_span(span),
        attributes,
        started: Instant::now(),
        server,
    }
}

pub fn serving(method: &str, path: &str, headers: &HeaderMap) -> Call {
    let parent = global::get_text_map_propagator(|p| p.extract(&Headers(headers)));
    let call = start(
        method.to_string(),
        SpanKind::Server,
        &parent,
        vec![KeyValue::new("http.request.method", method.to_string())],
    );
    // On the span only: a path per caller is too many values for a metric.
    call.context.span().set_attribute(KeyValue::new("url.path", path.to_string()));
    call
}

/// Names the request's span by the route it matched: the template, never the caller's path.
pub fn routed(method: &str, api_url: &str) {
    let route = format!("/{}", api_url.trim_start_matches('/'));
    let context = Context::current();
    context.span().update_name(format!("{method} {route}"));
    context.span().set_attribute(KeyValue::new("http.route", route));
}

pub fn calling(method: &str, host: &str, headers: &mut HeaderMap) -> Call {
    let attributes = vec![
        KeyValue::new("http.request.method", method.to_string()),
        KeyValue::new("server.address", host.to_string()),
    ];
    let call = start(method.to_string(), SpanKind::Client, &Context::current(), attributes);
    if call.context.span().span_context().is_valid() {
        global::get_text_map_propagator(|p| p.inject_context(&call.context, &mut HeadersMut(headers)));
    }
    call
}

impl Call {
    pub fn finish(mut self, status: Option<u16>) {
        let span = self.context.span();
        if let Some(status) = status {
            let attribute = KeyValue::new("http.response.status_code", i64::from(status));
            span.set_attribute(attribute.clone());
            self.attributes.push(attribute);
        }
        if status.is_none_or(|s| s >= 500) {
            span.set_status(opentelemetry::trace::Status::error(""));
        }
        span.end();
        let histogram = if self.server {
            &instruments().server
        } else {
            &instruments().client
        };
        histogram.record(self.started.elapsed().as_secs_f64(), &self.attributes);
    }
}

pub fn socket_opened(route: &str) {
    instruments().sockets_open.add(1, &[KeyValue::new("route", route.to_string())]);
}

pub fn socket_closed(route: &str, reason: &'static str, seconds: f64) {
    let route = KeyValue::new("route", route.to_string());
    instruments().sockets_open.add(-1, std::slice::from_ref(&route));
    instruments()
        .socket_seconds
        .record(seconds, &[route, KeyValue::new("reason", reason)]);
}
