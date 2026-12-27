//! Tracing tests using an in-memory span exporter.
//!
//! Everything runs in one test function because the tracer provider is
//! global to the process.

use opentelemetry::global;
use opentelemetry::trace::{SpanId, SpanKind, Status as SpanStatus, TraceId};
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider, SpanData};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use tonic::metadata::MetadataValue;
use tonic::Request;
use vector_xlite::customizer::SqliteConnectionCustomizer;
use vector_xlite_grpc::proto::{self as pb, vector_x_lite_pb_server::VectorXLitePb};
use vector_xlite_grpc::telemetry::RPC_SERVICE;
use vector_xlite_grpc::vector_xlite_grpc::VectorXLiteGrpc;

const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
const PARENT_SPAN_ID: &str = "00f067aa0ba902b7";
const TRACEPARENT: &str = "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01";

const COLLECTION: &str = "traced_items";
const SECRET_PAYLOAD: &str = "top-secret-payload";
const VECTOR: [f32; 3] = [0.125, 0.375, 0.875];

fn service() -> VectorXLiteGrpc {
    let pool = Pool::builder()
        .max_size(10)
        .connection_customizer(SqliteConnectionCustomizer::new())
        .build(SqliteConnectionManager::memory())
        .expect("pool");
    VectorXLiteGrpc::new(pool)
}

fn with_traceparent<T>(msg: T) -> Request<T> {
    let mut req = Request::new(msg);
    req.metadata_mut()
        .insert("traceparent", MetadataValue::from_static(TRACEPARENT));
    req
}

fn find<'a>(spans: &'a [SpanData], method: &str) -> &'a SpanData {
    let name = format!("{RPC_SERVICE}/{method}");
    spans
        .iter()
        .find(|s| s.name == name)
        .unwrap_or_else(|| panic!("no span named {name}"))
}

fn attr<'a>(span: &'a SpanData, key: &str) -> Option<String> {
    span.attributes
        .iter()
        .find(|kv| kv.key.as_str() == key)
        .map(|kv| kv.value.as_str().into_owned())
}

/// Spans must only hold RPC metadata, never request or payload values.
fn assert_no_request_data(span: &SpanData) {
    let allowed = ["rpc.system", "rpc.service", "rpc.method", "rpc.grpc.status_code"];
    for kv in &span.attributes {
        let key = kv.key.as_str();
        assert!(allowed.contains(&key), "unexpected attribute {key}");
        let value = kv.value.as_str();
        assert!(!value.contains(SECRET_PAYLOAD), "payload leaked in {key}");
        assert!(!value.contains(COLLECTION), "request data leaked in {key}");
        for v in VECTOR {
            assert!(!value.contains(&v.to_string()), "vector leaked in {key}");
        }
    }
    assert!(span.events.events.is_empty(), "span must not record events");
    if let SpanStatus::Error { description } = &span.status {
        assert!(!description.contains(COLLECTION), "request data leaked in status");
    }
}

#[tokio::test]
async fn server_spans_continue_incoming_trace_without_recording_data() {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    global::set_tracer_provider(provider.clone());

    let svc = service();

    svc.create_collection(Request::new(pb::CollectionConfigPb {
        collection_name: COLLECTION.to_string(),
        distance: "Cosine".to_string(),
        vector_dimension: 3,
        payload_table_schema: format!(
            "CREATE TABLE {COLLECTION} (rowid INTEGER PRIMARY KEY, secret TEXT)"
        ),
        index_file_path: String::new(),
    }))
    .await
    .expect("create collection");

    svc.insert(Request::new(pb::InsertPointPb {
        collection_name: COLLECTION.to_string(),
        id: 1,
        vector: VECTOR.to_vec(),
        payload_insert_query: format!(
            "INSERT INTO {COLLECTION} (rowid, secret) VALUES (?1, '{SECRET_PAYLOAD}')"
        ),
    }))
    .await
    .expect("insert");

    exporter.reset();

    // 1. Search with an incoming traceparent joins the caller's trace.
    let resp = svc
        .search(with_traceparent(pb::SearchPointPb {
            collection_name: COLLECTION.to_string(),
            vector: VECTOR.to_vec(),
            top_k: 1,
            payload_search_query: String::new(),
        }))
        .await
        .expect("search");
    assert_eq!(resp.into_inner().results.len(), 1);

    let spans = exporter.get_finished_spans().expect("spans");
    assert_eq!(spans.len(), 1, "one span per request");
    let span = find(&spans, "Search");
    assert_eq!(span.span_kind, SpanKind::Server);
    assert_eq!(
        span.span_context.trace_id(),
        TraceId::from_hex(TRACE_ID).unwrap()
    );
    assert_eq!(span.parent_span_id, SpanId::from_hex(PARENT_SPAN_ID).unwrap());
    assert_ne!(span.span_context.span_id(), SpanId::from_hex(PARENT_SPAN_ID).unwrap());
    assert_eq!(attr(span, "rpc.system").as_deref(), Some("grpc"));
    assert_eq!(attr(span, "rpc.service").as_deref(), Some(RPC_SERVICE));
    assert_eq!(attr(span, "rpc.method").as_deref(), Some("Search"));
    assert_eq!(attr(span, "rpc.grpc.status_code").as_deref(), Some("0"));
    assert!(!matches!(span.status, SpanStatus::Error { .. }));
    assert_no_request_data(span);

    // 2. Without traceparent a new root span is started.
    exporter.reset();
    svc.collection_exists(Request::new(pb::CollectionExistsRequestPb {
        collection_name: COLLECTION.to_string(),
    }))
    .await
    .expect("collection exists");
    let spans = exporter.get_finished_spans().expect("spans");
    let span = find(&spans, "CollectionExists");
    assert_eq!(span.parent_span_id, SpanId::INVALID);
    assert_ne!(
        span.span_context.trace_id(),
        TraceId::from_hex(TRACE_ID).unwrap()
    );
    assert_no_request_data(span);

    // 3. Failed requests mark the span as an error, without the message.
    exporter.reset();
    let err = svc
        .search(with_traceparent(pb::SearchPointPb {
            collection_name: "missing_traced_items".to_string(),
            vector: VECTOR.to_vec(),
            top_k: 1,
            payload_search_query: String::new(),
        }))
        .await
        .expect_err("search on missing collection must fail");
    let spans = exporter.get_finished_spans().expect("spans");
    let span = find(&spans, "Search");
    assert!(matches!(span.status, SpanStatus::Error { .. }));
    assert_eq!(
        attr(span, "rpc.grpc.status_code"),
        Some((err.code() as i64).to_string())
    );
    if let SpanStatus::Error { description } = &span.status {
        assert!(!description.contains("missing_traced_items"));
    }
    assert_no_request_data(span);

    provider.shutdown().expect("shutdown");
}
