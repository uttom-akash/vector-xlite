//! OpenTelemetry tracing for the gRPC server.
//!
//! Tracing is off by default. It is turned on only when an OTLP endpoint is
//! configured through the standard `OTEL_EXPORTER_OTLP_ENDPOINT` or
//! `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` variables, and can be forced off with
//! `OTEL_SDK_DISABLED=true` or `OTEL_TRACES_EXPORTER=none`. When off, the
//! global no-op tracer is used: no exporter is created and nothing is sent.
//!
//! Spans only carry RPC metadata (system, service, method, status code).
//! Vectors, payload queries and result payloads are never recorded.

use std::env;

use opentelemetry::propagation::{Extractor, TextMapPropagator};
use opentelemetry::trace::{SpanKind, Status as SpanStatus, TraceContextExt, Tracer};
use opentelemetry::{global, Context, KeyValue};
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::SdkTracerProvider;
use opentelemetry_sdk::Resource;
use tonic::metadata::{KeyRef, MetadataMap};
use tonic::{Request, Response, Status};

/// Fully qualified gRPC service name, as used in span names.
pub const RPC_SERVICE: &str = "vectorxlite_pb.VectorXLitePB";
const TRACER_NAME: &str = "vector_xlite_grpc";
const DEFAULT_SERVICE_NAME: &str = "vectorxlite-server";

/// Flushes and shuts down the tracer provider when dropped.
pub struct TelemetryGuard(Option<SdkTracerProvider>);

impl TelemetryGuard {
    /// Returns true when spans are being exported.
    pub fn is_enabled(&self) -> bool {
        self.0.is_some()
    }
}

impl Drop for TelemetryGuard {
    fn drop(&mut self) {
        if let Some(provider) = self.0.take() {
            if let Err(e) = provider.shutdown() {
                eprintln!("tracing: shutdown failed: {e}");
            }
        }
    }
}

/// Decides from the environment whether tracing should be on.
pub fn enabled_from<F>(get: F) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    let set = |key: &str| get(key).map(|v| !v.trim().is_empty()).unwrap_or(false);
    let is = |key: &str, want: &str| {
        get(key)
            .map(|v| v.trim().eq_ignore_ascii_case(want))
            .unwrap_or(false)
    };

    if is("OTEL_SDK_DISABLED", "true") || is("OTEL_TRACES_EXPORTER", "none") {
        return false;
    }
    set("OTEL_EXPORTER_OTLP_ENDPOINT") || set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
}

/// Installs an OTLP (gRPC) tracer provider if tracing is enabled.
///
/// Must be called from inside the Tokio runtime. Keep the returned guard
/// alive for the lifetime of the server.
pub fn init() -> TelemetryGuard {
    if !enabled_from(|key| env::var(key).ok()) {
        return TelemetryGuard(None);
    }

    // The exporter reads the standard OTEL_EXPORTER_OTLP_* variables and
    // connects lazily, so a missing collector does not fail startup.
    let exporter = match opentelemetry_otlp::SpanExporter::builder()
        .with_tonic()
        .build()
    {
        Ok(exporter) => exporter,
        Err(e) => {
            eprintln!("tracing: disabled, failed to create OTLP exporter: {e}");
            return TelemetryGuard(None);
        }
    };

    let mut resource = Resource::builder();
    let service_name_set = env::var("OTEL_SERVICE_NAME")
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false);
    if !service_name_set {
        resource = resource.with_service_name(DEFAULT_SERVICE_NAME);
    }

    let provider = SdkTracerProvider::builder()
        .with_batch_exporter(exporter)
        .with_resource(resource.build())
        .build();
    global::set_tracer_provider(provider.clone());

    TelemetryGuard(Some(provider))
}

/// Reads W3C trace context headers from gRPC metadata.
pub struct MetadataExtractor<'a>(pub &'a MetadataMap);

impl Extractor for MetadataExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|v| v.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0
            .keys()
            .map(|k| match k {
                KeyRef::Ascii(k) => k.as_str(),
                KeyRef::Binary(k) => k.as_str(),
            })
            .collect()
    }
}

/// Starts a server span for `method`, child of the caller's trace context if
/// the request carries a `traceparent` header.
pub fn start_server_span(metadata: &MetadataMap, method: &'static str) -> Context {
    let parent = TraceContextPropagator::new().extract(&MetadataExtractor(metadata));
    let tracer = global::tracer(TRACER_NAME);
    let span = tracer
        .span_builder(format!("{RPC_SERVICE}/{method}"))
        .with_kind(SpanKind::Server)
        .with_attributes([
            KeyValue::new("rpc.system", "grpc"),
            KeyValue::new("rpc.service", RPC_SERVICE),
            KeyValue::new("rpc.method", method),
        ])
        .start_with_context(&tracer, &parent);
    parent.with_span(span)
}

/// Records the gRPC status code and ends the span. Only the generic code
/// description is recorded, never the error message, which may echo
/// request data.
pub fn end_server_span<T>(cx: &Context, result: &Result<T, Status>) {
    let span = cx.span();
    let code = match result {
        Ok(_) => tonic::Code::Ok,
        Err(status) => status.code(),
    };
    span.set_attribute(KeyValue::new("rpc.grpc.status_code", code as i64));
    if code != tonic::Code::Ok {
        span.set_status(SpanStatus::error(code.description()));
    }
    span.end();
}

/// Runs a unary handler body inside a server span.
pub fn traced<Req, Res, F>(
    req: Request<Req>,
    method: &'static str,
    handler: F,
) -> Result<Response<Res>, Status>
where
    F: FnOnce(Req) -> Result<Response<Res>, Status>,
{
    let cx = start_server_span(req.metadata(), method);
    let result = handler(req.into_inner());
    end_server_span(&cx, &result);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |key| map.get(key).cloned()
    }

    #[test]
    fn off_by_default() {
        assert!(!enabled_from(env_of(&[])));
        assert!(!enabled_from(env_of(&[("OTEL_EXPORTER_OTLP_ENDPOINT", "  ")])));
    }

    #[test]
    fn on_with_endpoint() {
        assert!(enabled_from(env_of(&[(
            "OTEL_EXPORTER_OTLP_ENDPOINT",
            "http://localhost:4317"
        )])));
        assert!(enabled_from(env_of(&[(
            "OTEL_EXPORTER_OTLP_TRACES_ENDPOINT",
            "http://localhost:4317"
        )])));
    }

    #[test]
    fn explicitly_disabled() {
        assert!(!enabled_from(env_of(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4317"),
            ("OTEL_SDK_DISABLED", "TRUE"),
        ])));
        assert!(!enabled_from(env_of(&[
            ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4317"),
            ("OTEL_TRACES_EXPORTER", "none"),
        ])));
    }
}
