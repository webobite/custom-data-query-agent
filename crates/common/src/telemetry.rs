//! Logs, traces and metrics.
//!
//! - Logs: JSON by default, with the service name on every line, so logs from
//!   several services can be read together.
//! - Traces: when `OTEL_EXPORTER_OTLP_ENDPOINT` (or
//!   `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) is set, spans are also sent to an
//!   OpenTelemetry collector over OTLP/HTTP. `OTEL_EXPORTER_OTLP_HEADERS`
//!   carries a hosted collector's API key. A run keeps one trace id from the
//!   gateway request through every service: it travels in gRPC metadata
//!   (`traceparent`, `x-request-id`), in each event's envelope and in the
//!   `traceparent` and `Cdq-Trace-Id` headers of NATS messages.
//! - Metrics: every service records Prometheus metrics. The gateway serves
//!   them at `/metrics`; the other services serve them on `METRICS_ADDR`
//!   (for example `0.0.0.0:9100`) when it is set.

use std::sync::OnceLock;

use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};
use opentelemetry::{Context, KeyValue};
use tracing_opentelemetry::OpenTelemetrySpanExt;
use tracing_subscriber::{EnvFilter, Layer, fmt, prelude::*};

static TRACER: OnceLock<opentelemetry_sdk::trace::SdkTracerProvider> = OnceLock::new();
static METRICS: OnceLock<PrometheusHandle> = OnceLock::new();

/// Starts logging (and tracing export, when configured) for a service.
/// `LOG_LEVEL` sets the level (default `info`) and `LOG_FORMAT=pretty`
/// switches to human-readable output for local work.
pub fn init(service: &'static str) {
    let level = crate::config::env_or("LOG_LEVEL", "info").to_ascii_lowercase();
    let filter = EnvFilter::try_new(format!(
        "{level},h2=warn,tower=warn,hyper=warn,sqlx=warn,opentelemetry=warn,reqwest=warn"
    ))
    .unwrap_or_else(|_| EnvFilter::new("info"));
    let pretty = crate::config::env_or("LOG_FORMAT", "json").eq_ignore_ascii_case("pretty");
    let fmt_layer = if pretty {
        fmt::layer().with_target(false).boxed()
    } else {
        fmt::layer()
            .json()
            .flatten_event(true)
            .with_current_span(true)
            .with_target(false)
            .boxed()
    };
    let otel_layer = otel_tracer(service).map(|tracer| {
        tracing_opentelemetry::layer()
            .with_tracer(tracer)
            .with_error_records_to_exceptions(true)
    });
    let result = tracing_subscriber::registry()
        .with(filter)
        .with(fmt_layer)
        .with(otel_layer)
        .try_init();
    // A second call (for example in the all-in-one binary or in tests) is fine.
    if result.is_ok() {
        tracing::info!(service, traces = TRACER.get().is_some(), "logging started");
    }
    metrics_handle();
}

fn otel_tracer(service: &'static str) -> Option<opentelemetry_sdk::trace::SdkTracer> {
    use opentelemetry::trace::TracerProvider;
    let configured = crate::config::env_opt("OTEL_EXPORTER_OTLP_ENDPOINT").is_some()
        || crate::config::env_opt("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT").is_some();
    if !configured || TRACER.get().is_some() {
        return None;
    }
    let exporter = match opentelemetry_otlp::SpanExporter::builder()
        .with_http()
        .build()
    {
        Ok(e) => e,
        Err(err) => {
            eprintln!("traces are off: the OTLP exporter could not start: {err}");
            return None;
        }
    };
    let name = crate::config::env_or("OTEL_SERVICE_NAME", &format!("cdq-{service}"));
    let provider = opentelemetry_sdk::trace::SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(
            opentelemetry_sdk::Resource::builder()
                .with_service_name(name)
                .with_attribute(KeyValue::new("service.namespace", "cdq"))
                .build(),
        )
        .build();
    let tracer = provider.tracer(service);
    let _ = TRACER.set(provider);
    Some(tracer)
}

/// Sends any spans still buffered. Call before the process exits.
pub fn shutdown() {
    if let Some(provider) = TRACER.get() {
        let _ = provider.shutdown();
    }
}

/// The process's metrics recorder, installed on first use.
pub fn metrics_handle() -> &'static PrometheusHandle {
    METRICS.get_or_init(|| {
        let recorder = PrometheusBuilder::new()
            .set_buckets(&[
                0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0,
            ])
            .expect("static buckets are valid")
            .build_recorder();
        let handle = recorder.handle();
        // Fails only if another recorder is set, which nothing else does.
        let _ = metrics::set_global_recorder(recorder);
        handle
    })
}

/// Serves `/metrics` in Prometheus text format on `METRICS_ADDR`, when it is
/// set, until the process stops. For services without an HTTP port of their
/// own; the gateway serves `/metrics` on its main port instead.
pub fn serve_metrics_from_env() -> anyhow::Result<()> {
    let Some(addr) = crate::config::env_opt("METRICS_ADDR") else {
        return Ok(());
    };
    let addr: std::net::SocketAddr = addr
        .parse()
        .map_err(|_| anyhow::anyhow!("METRICS_ADDR must be host:port, got {addr:?}"))?;
    let handle = metrics_handle();
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(l) => l,
            Err(err) => {
                tracing::error!(%addr, error = %err, "cannot serve metrics");
                return;
            }
        };
        tracing::info!(%addr, "serving metrics");
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 1024];
                let n = match tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    socket.read(&mut buf),
                )
                .await
                {
                    Ok(Ok(n)) => n,
                    _ => return,
                };
                let request = String::from_utf8_lossy(&buf[..n]);
                let response = if request.starts_with("GET /metrics ") {
                    let body = handle.render();
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/plain; version=0.0.4\r\n\
                         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                } else {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_string()
                };
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    Ok(())
}

/// A W3C `traceparent` value for an event: the run's trace id and a span id
/// taken from the event id, so every service that handles the event joins
/// the same trace.
pub fn traceparent_for(trace_id: &str, event_id: &uuid::Uuid) -> String {
    let span = &event_id.simple().to_string()[..16];
    format!("00-{}-{span}-01", trace_hex(trace_id))
}

/// A 32-character hex trace id for any trace id text: a UUID or hex id as it
/// is, anything else hashed.
pub fn trace_hex(trace_id: &str) -> String {
    let compact: String = trace_id.chars().filter(|c| *c != '-').collect();
    if compact.len() == 32
        && compact.bytes().all(|b| b.is_ascii_hexdigit())
        && compact.bytes().any(|b| b != b'0')
    {
        return compact.to_ascii_lowercase();
    }
    use sha2::{Digest, Sha256};
    hex::encode(&Sha256::digest(trace_id.as_bytes())[..16])
}

/// Parses a `traceparent` header into a remote parent context.
pub fn parent_from_traceparent(value: &str) -> Option<Context> {
    let mut parts = value.trim().split('-');
    let (version, trace, span, flags) =
        (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if version != "00" || trace.len() != 32 || span.len() != 16 || flags.len() != 2 {
        return None;
    }
    let trace_id = TraceId::from_hex(trace).ok()?;
    let span_id = SpanId::from_hex(span).ok()?;
    if trace_id == TraceId::INVALID || span_id == SpanId::INVALID {
        return None;
    }
    let flags = u8::from_str_radix(flags, 16).ok()?;
    let context = SpanContext::new(
        trace_id,
        span_id,
        TraceFlags::new(flags),
        true,
        TraceState::default(),
    );
    Some(Context::new().with_remote_span_context(context))
}

/// A parent context whose trace id is the request's trace id, for the first
/// span of a request that arrived without a `traceparent`.
pub fn parent_for_trace_id(trace_id: &str) -> Option<Context> {
    let span = uuid::Uuid::new_v4().simple().to_string();
    parent_from_traceparent(&format!("00-{}-{}-01", trace_hex(trace_id), &span[..16]))
}

/// The `traceparent` of the current span, to send to the next service.
pub fn current_traceparent() -> Option<String> {
    let context = tracing::Span::current().context();
    let span = context.span();
    let sc = span.span_context();
    sc.is_valid().then(|| {
        format!(
            "00-{}-{}-{:02x}",
            sc.trace_id(),
            sc.span_id(),
            sc.trace_flags().to_u8()
        )
    })
}

/// The span a consumer handles one event in, joined to the run's trace.
pub fn event_span(
    consumer: &str,
    subject: &str,
    attempt: i64,
    traceparent: Option<&str>,
    trace_id: Option<&str>,
) -> tracing::Span {
    let span = tracing::info_span!(
        "event",
        otel.name = %format!("handle {subject}"),
        consumer,
        subject,
        attempt,
        trace_id = trace_id.unwrap_or(""),
    );
    let parent = traceparent
        .and_then(parent_from_traceparent)
        .or_else(|| trace_id.and_then(parent_for_trace_id));
    if let Some(parent) = parent {
        let _ = span.set_parent(parent);
    }
    span
}

/// The span for one gRPC call, joined to the caller's trace.
pub fn grpc_span<B>(request: &http::Request<B>) -> tracing::Span {
    let header = |name: &str| {
        request
            .headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    let request_id = header("x-request-id").unwrap_or_default();
    let span = tracing::info_span!(
        "grpc",
        otel.name = %request.uri().path(),
        rpc = %request.uri().path(),
        request_id = %request_id,
    );
    let parent = header("traceparent")
        .as_deref()
        .and_then(parent_from_traceparent)
        .or_else(|| {
            (!request_id.is_empty())
                .then(|| parent_for_trace_id(&request_id))
                .flatten()
        });
    if let Some(parent) = parent {
        let _ = span.set_parent(parent);
    }
    span
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn traceparents_round_trip() {
        let event = uuid::Uuid::parse_str("0193b4d2-7c1e-7a10-9a7b-1234567890ab").unwrap();
        let tp = traceparent_for("6f1c2a3b-4d5e-4f60-8a9b-0c1d2e3f4a5b", &event);
        assert_eq!(
            tp,
            "00-6f1c2a3b4d5e4f608a9b0c1d2e3f4a5b-0193b4d27c1e7a10-01"
        );
        let parent = parent_from_traceparent(&tp).unwrap();
        let span = parent.span();
        assert_eq!(
            span.span_context().trace_id().to_string(),
            "6f1c2a3b4d5e4f608a9b0c1d2e3f4a5b"
        );
        assert!(parent_from_traceparent("00-zz-01").is_none());
        assert!(
            parent_from_traceparent(&format!("00-{}-{}-01", "0".repeat(32), "1".repeat(16)))
                .is_none()
        );
    }

    #[test]
    fn other_trace_ids_are_hashed_to_hex() {
        let hex = trace_hex("req-42");
        assert_eq!(hex.len(), 32);
        assert_eq!(hex, trace_hex("req-42"));
        assert_ne!(hex, trace_hex("req-43"));
    }

    #[test]
    fn metrics_render_in_prometheus_format() {
        let handle = metrics_handle();
        metrics::counter!("cdq_test_total", "kind" => "x").increment(2);
        let text = handle.render();
        assert!(text.contains("cdq_test_total{kind=\"x\"} 2"), "{text}");
    }
}
