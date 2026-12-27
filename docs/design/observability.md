# Observability design (issue #38)

Status: proposed. This document splits issue #38 (Prometheus, Grafana, Loki,
Jaeger, OpenTelemetry) into small, independent changes. It contains no code.
The first change is #44 (Jaeger tracing).

## 1. What `docs/Roadmap.md` already proposes

The section "Observability for Distributed Clusters" in
[`Roadmap.md`](../Roadmap.md) proposes:

- **Stack:** Prometheus (metrics), Grafana (dashboards), Loki + Promtail
  (logs), Jaeger (traces), OpenTelemetry (instrumentation standard).
- **Layout:** `pkg/observability/{metrics,logging,tracing}` plus
  `config/observability.go`, and `deployments/observability/` containing a
  `docker-compose.yml`, Prometheus scrape config and alerts, Grafana
  datasources and dashboards, Loki config and Jaeger config.
- **About 40 metrics** in Raft, VectorDB, cluster health, gRPC and system
  groups (`raft_commit_index`, `raft_leader_changes_total`,
  `grpc_server_handled_total`, `vectordb_operation_duration_seconds`, …).
- **Logging** with zerolog or zap, carrying `trace_id`.
- **Five phases:** 1 metrics, 2 dashboards, 3 logging, 4 tracing, 5 health
  and production.

Where this design differs from the Roadmap:

| Roadmap | This design | Reason |
|---|---|---|
| Tracing is Phase 4 | Tracing goes first (#44) | #44 is already open, and traces explain the Raft write path best. |
| `go.opentelemetry.io/otel/exporters/jaeger` | `otlptracegrpc` exporter | The Jaeger exporter is deprecated and removed from OTel Go. Jaeger accepts OTLP natively (4317 gRPC, 4318 HTTP). |
| zerolog / zap | stdlib `log/slog` | No new dependency. Go 1.25 is already required. |
| Covers the Go cluster only | Also covers the Rust server | Every write ends in `standalone/server`. |
| About 40 metrics up front | 8 metrics first | Ship the few that answer "is it up, is it slow, who is leader". |
| `pkg/observability/...` | `distributed/cluster/pkg/telemetry/` | Matches the current flat `pkg/` layout (`client`, `consensus`, `server`). |

## 2. What exists today

### Go cluster (`distributed/cluster`)
- **Logging:** stdlib `log.Printf` and `fmt.Printf`, unstructured.
  `pkg/server/interceptor.go` has `LoggingInterceptor` (prints method and
  result) and `LeaderRedirectInterceptor`. They are chained in
  `cmd/server/main.go` (`grpc.ChainUnaryInterceptor`).
- **Client:** `pkg/client/interceptor.go` has `RedirectInterceptor` and
  `LoggingInterceptor`, chained in `pkg/client/client.go`
  (`grpc.WithChainUnaryInterceptor`).
- **Raft:** hashicorp/raft logs to stdout. Its transitive `go-metrics` and
  `hclog` dependencies are not configured.
- **FSM:** `pkg/consensus/fsm.go` `Apply` builds `context.Background()`, so
  any request context, including trace context, is lost between the RPC
  handler and the call to VectorXLite. It also ignores errors returned by
  `VectorClient.CreateCollection` and `VectorClient.Insert` (a separate bug,
  not in scope here).
- **Not present:** metrics, tracing, an HTTP listener, and Go unit tests
  (no `_test.go`). CI (`.github/workflows/ci-go.yml`) only runs `go build`.
- **Ports:** base port `xxx` gives `xxx1` Raft, `xxx2` cluster gRPC, and
  `xxx3` VectorXLite when local. `convertRaftToClusterAddr` relies on the
  1 → 2 suffix.

### Go standalone client (`standalone/clients/go/client`)
- The cluster FSM uses it to call the Rust server
  (`grpc.DialContext(...)` in `client.go`). It has no interceptors and no
  stats handler.

### Rust server (`standalone/server`)
- tonic 0.14 on tokio. The only output is `println!` at startup in
  `src/main.rs`. There is no `tracing`, metrics or OTel dependency.
  The handlers are in `src/vector_xlite_grpc.rs`.

## 3. Signals that matter first

### Spans
| Span | Where | Kind |
|---|---|---|
| `vectorxlite.cluster.ClusterService/<Method>` | cluster gRPC server (otelgrpc) | server |
| `raft.apply` | around `Apply(...).Error()` in the write handlers | internal |
| `fsm.apply` | `VxFSM.Apply`, one per log entry, on every node | internal |
| `VectorXLitePb/<Method>` | Go standalone client (otelgrpc) and Rust tonic server | client / server |
| `sqlite.query` | Rust executor around query execution | internal |

Attributes: `node.id`, `raft.state`, `raft.index`, `collection.name`,
`rpc.grpc.status_code`. Never record vectors or payload values.

### Metrics
| Metric | Type | Labels | Source |
|---|---|---|---|
| `grpc_server_requests_total` | counter | `method`, `code` | Go cluster |
| `grpc_server_handling_seconds` | histogram | `method` | Go cluster |
| `raft_state` | gauge (0 follower, 1 candidate, 2 leader) | — | Go cluster |
| `raft_leader_changes_total` | counter | — | Go cluster (raft observer) |
| `raft_commit_index` | gauge | — | Go cluster (`raft.Stats()`) |
| `raft_applied_index` | gauge | — | Go cluster (`raft.Stats()`) |
| `raft_apply_duration_seconds` | histogram | `command` | Go cluster |
| `vxlite_op_duration_seconds` | histogram | `op`, `status` | Rust server |

Keep label sets bounded: no collection names, IDs or addresses as labels.

## 4. Sequence of changes

Each step is one PR. It builds and is useful on its own, and it is disabled
unless configured, so default behaviour and CI are unchanged. Sizes are
rough added lines, excluding `go.sum` and `Cargo.lock`.

### Step 1: #44, Jaeger tracing in the Go cluster (~150 LOC)
- **Files:** new `distributed/cluster/pkg/telemetry/tracing.go`
  (`InitTracing(ctx, serviceName, nodeID) (shutdown func, error)`: OTel SDK,
  `otlptracegrpc` exporter, W3C `tracecontext` propagator. It is a no-op
  unless `OTEL_EXPORTER_OTLP_ENDPOINT` is set.)
  `cmd/server/main.go` (call `InitTracing`, add
  `grpc.StatsHandler(otelgrpc.NewServerHandler())`, flush on shutdown).
  `pkg/client/client.go` (`otelgrpc.NewClientHandler()`).
  `standalone/clients/go/client/client.go` (client handler on the dial).
  Manual `raft.apply` span in the `OnCreateCollection` and `OnInsert` hooks.
  `go.mod` gets `go.opentelemetry.io/otel`, `.../sdk`,
  `.../exporters/otlp/otlptrace/otlptracegrpc` and
  `go.opentelemetry.io/contrib/instrumentation/google.golang.org/grpc/otelgrpc`.
- **Tests:** `pkg/telemetry/tracing_test.go` checks that `InitTracing` with no
  endpoint returns a working no-op. A test using `tracetest.InMemoryExporter`
  and an in-process gRPC server (`bufconn`) checks that a server span is
  recorded and that a client span is its parent. Add `go test ./...` for
  `distributed/cluster` to `ci-go.yml`.
- **Manual check:** `docker run -p 4317:4317 -p 16686:16686
  jaegertracing/all-in-one`, set `OTEL_EXPORTER_OTLP_ENDPOINT`, insert
  through the CLI, then view the trace at `:16686`.

### Step 2: trace context across Raft (~80 LOC)
- **Files:** `pkg/consensus/commands.go`, which adds
  ``TraceParent string `json:"traceparent,omitempty"` `` to `Command`. The write
  hooks in `cmd/server/main.go` inject the current context.
  `pkg/consensus/fsm.go` `Apply` extracts it and starts `fsm.apply` as a
  child on the leader and as a linked span on followers, then passes that
  context to `VectorClient`.
- **Tests:** a JSON round trip with and without the field. An old log entry
  without `traceparent` must still apply.
- **Risk:** the Raft log is persisted. The field must stay optional, and its
  absence must never be an error.

### Step 3: tracing in the Rust server (~120 LOC)
- **Files:** `standalone/server/Cargo.toml` adds `tracing`,
  `tracing-subscriber`, `tracing-opentelemetry`, `opentelemetry`,
  `opentelemetry_sdk` and `opentelemetry-otlp` (choose versions that match
  each other at implementation time). `src/main.rs` sets up the subscriber
  and the OTLP exporter when the env var is set, and adds a tonic layer that
  extracts `traceparent` from request metadata. `src/vector_xlite_grpc.rs`
  gets `#[tracing::instrument(skip_all, fields(collection))]` on handlers.
- **Tests:** a unit test for the metadata extractor (a `traceparent` header
  gives the expected trace ID). The existing `cargo build` CI step covers
  compilation.

### Step 4: Prometheus metrics in the Go cluster (~150 LOC)
- **Files:** new `pkg/telemetry/metrics.go` (registry, gRPC unary
  interceptor, Raft collector reading `State()` and `Stats()`, and a
  `raft.Observer` for leader changes). `cmd/server/main.go` adds a
  `-metrics-addr` flag, defaulting to off, and serves `promhttp.Handler()`
  at `/metrics`. Suggested port suffix: `xxx4`, because `xxx1`–`xxx3` are
  taken.
- **Tests:** `httptest` scrape after one fake RPC, asserting the metric
  names and a `code="OK"` sample.

### Step 5: Prometheus metrics in the Rust server (~120 LOC)
- **Files:** `Cargo.toml` adds `prometheus` (or `metrics` +
  `metrics-exporter-prometheus`). `src/main.rs` adds a tower layer that
  records `vxlite_op_duration_seconds` and an HTTP `/metrics` listener on an
  opt-in `--metrics-port`.
- **Tests:** the layer records one sample per request (unit test on the
  layer).

### Step 6: structured logs with trace IDs (~150 LOC)
- **Files:** in Go, replace `log.Printf` and `fmt.Printf` in
  `cmd/server/main.go`, `pkg/server/interceptor.go` and
  `pkg/consensus/*.go` with `log/slog` (JSON handler, `trace_id` and
  `span_id` taken from context), and route hashicorp/raft output through
  `hclog` into slog. In Rust, add a `tracing-subscriber` JSON fmt layer.
- **Tests:** a log line written inside a span contains `trace_id`.
- Loki then needs only a log shipper. No code changes.

### Step 7: local observability stack (config only)
- **Files:** `deployments/observability/docker-compose.yml` (otel-collector,
  Jaeger, Prometheus, Loki, Promtail or Alloy, Grafana),
  `prometheus.yml`, `grafana/datasources.yml`, `otel-collector.yml`.
- **Tests:** `docker compose config` validates the file. Manual smoke test
  with `tools/python/start_cluster.py`.

### Step 8: deferred
Grafana dashboards, alert rules, the rest of the Roadmap's metric list,
health and readiness probes, and sampling tuning. Do these after Steps 1–7
are used against a real cluster.

## 5. Risks and rules
- **Off by default.** Every exporter and listener is opt-in through a flag or
  env var, so tests and the CLI behave as before.
- **Persisted state.** Only Step 2 touches the Raft log format, and only by
  adding one optional field.
- **Ports.** A new listener must not reuse port suffixes 1–3 (see
  `convertRaftToClusterAddr`).
- **Cardinality and privacy.** Do not put vectors, payloads or user strings
  in metric labels. Span attributes are limited to the list in §3.
- **Versions.** Pin the OTel versions in the PR that adds them, and check
  that they work with grpc 1.77 and tonic 0.14 there, not in this document.
