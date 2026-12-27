# Tracing with OpenTelemetry and Jaeger

The cluster node (Go) and the VectorXLite server (Rust) can export traces over
OTLP. A `Search` sent to the cluster shows up as one trace: the cluster's gRPC
server span, its call to the vector server, and the vector server's own span.
The W3C `traceparent` header carries the trace context between them.

Tracing is **off by default**. With no OTLP endpoint configured, no exporter
is created and nothing is sent or logged.

Spans hold only RPC metadata: service, method and status code. Vectors,
payload queries and result payloads are never recorded.

## 1. Start Jaeger

```bash
docker run --rm --name jaeger \
  -p 16686:16686 \
  -p 4317:4317 \
  jaegertracing/all-in-one:latest
```

Port 4317 receives OTLP over gRPC, and the Jaeger UI is on port 16686.

## 2. Run both processes with an OTLP endpoint

```bash
export OTEL_EXPORTER_OTLP_ENDPOINT=http://localhost:4317

# Vector server
cd standalone/server
OTEL_SERVICE_NAME=vectorxlite-server cargo run -- --port 5003

# Cluster node (in another shell, same export)
cd distributed/cluster
OTEL_SERVICE_NAME=vectorxlite-cluster \
  go run ./cmd/server -id node1 -port 500 -vector-addr 127.0.0.1:5003 -bootstrap
```

Send a search to the cluster, then open http://localhost:16686 and select the
`vectorxlite-cluster` service.

## Configuration

Both processes read the standard OpenTelemetry variables:

| Variable | Effect |
|---|---|
| `OTEL_EXPORTER_OTLP_ENDPOINT` / `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT` | Turns tracing on and sets the collector address (OTLP/gRPC). |
| `OTEL_SERVICE_NAME` | Service name. Defaults to `vectorxlite-cluster` / `vectorxlite-server`. |
| `OTEL_RESOURCE_ATTRIBUTES` | Extra resource attributes. |
| `OTEL_SDK_DISABLED=true` or `OTEL_TRACES_EXPORTER=none` | Forces tracing off. |
| `OTEL_BSP_*`, `OTEL_EXPORTER_OTLP_TIMEOUT`, … | Batch processor and exporter tuning. |

## Limits

- Writes (`CreateCollection`, `Insert`, …) go through Raft and are applied
  with a fresh context, so their calls to the vector server start a new trace
  instead of joining the client's.
- If tracing is on and the collector is down, the exporters log failed exports.
