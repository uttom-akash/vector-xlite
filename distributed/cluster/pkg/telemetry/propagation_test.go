package telemetry_test

import (
	"context"
	"fmt"
	"net"
	"strings"
	"sync"
	"testing"
	"time"

	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	"go.opentelemetry.io/otel/trace"
	"google.golang.org/grpc"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/grpc/metadata"
	"google.golang.org/grpc/test/bufconn"

	clusterpb "github.com/uttom-akash/vector-xlite/distributed/cluster/pkg/pb"
	"github.com/uttom-akash/vector-xlite/distributed/cluster/pkg/server"
	"github.com/uttom-akash/vector-xlite/distributed/cluster/pkg/telemetry"
	vxclient "github.com/uttom-akash/vector-xlite/standalone/clients/go/client"
	vxpb "github.com/uttom-akash/vector-xlite/standalone/clients/go/pb"
	vxtypes "github.com/uttom-akash/vector-xlite/standalone/clients/go/types"
)

const (
	secretCollection = "secret_collection_name"
	secretQuery      = "SELECT secret_payload_column FROM secret_collection_name"
)

var secretVector = []float32{0.125, 0.375, 0.875}

// fakeVectorServer stands in for the Rust server and records the incoming
// traceparent header.
type fakeVectorServer struct {
	vxpb.UnimplementedVectorXLitePBServer

	mu          sync.Mutex
	traceparent string
}

func (f *fakeVectorServer) Search(ctx context.Context, _ *vxpb.SearchPointPB) (*vxpb.SearchResponsePB, error) {
	md, _ := metadata.FromIncomingContext(ctx)
	f.mu.Lock()
	if v := md.Get("traceparent"); len(v) > 0 {
		f.traceparent = v[0]
	}
	f.mu.Unlock()
	return &vxpb.SearchResponsePB{Results: []*vxpb.SearchResultItemPB{{Rowid: 1, Distance: 0.5}}}, nil
}

func (f *fakeVectorServer) gotTraceparent() string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.traceparent
}

func dialer(l *bufconn.Listener) grpc.DialOption {
	return grpc.WithContextDialer(func(ctx context.Context, _ string) (net.Conn, error) {
		return l.DialContext(ctx)
	})
}

func serve(t *testing.T, s *grpc.Server, l *bufconn.Listener) {
	t.Helper()
	go func() { _ = s.Serve(l) }()
	t.Cleanup(s.Stop)
}

// TestSearchTracePropagatesToVectorServer traces one Search from a cluster
// client, through the cluster server, to the vector server, and checks that
// the trace context reaches the vector server and that no request data is
// recorded.
func TestSearchTracePropagatesToVectorServer(t *testing.T) {
	t.Setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "")
	t.Setenv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "")

	prevTP := otel.GetTracerProvider()
	prevProp := otel.GetTextMapPropagator()
	t.Cleanup(func() {
		otel.SetTracerProvider(prevTP)
		otel.SetTextMapPropagator(prevProp)
	})

	if _, err := telemetry.Init(context.Background(), "test"); err != nil {
		t.Fatalf("Init: %v", err)
	}
	exporter := tracetest.NewInMemoryExporter()
	tp := sdktrace.NewTracerProvider(sdktrace.WithSyncer(exporter))
	t.Cleanup(func() { _ = tp.Shutdown(context.Background()) })
	otel.SetTracerProvider(tp)

	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()

	// Vector server (stand-in for Rust).
	fake := &fakeVectorServer{}
	vectorLis := bufconn.Listen(1 << 20)
	vectorSrv := grpc.NewServer()
	vxpb.RegisterVectorXLitePBServer(vectorSrv, fake)
	serve(t, vectorSrv, vectorLis)

	vc, err := vxclient.NewClientWithOptions(ctx, "vector", 5*time.Second,
		dialer(vectorLis), telemetry.ClientDialOption())
	if err != nil {
		t.Fatalf("dial vector server: %v", err)
	}
	t.Cleanup(func() { _ = vc.Close() })

	// Cluster server, forwarding Search like cmd/server does.
	clusterLis := bufconn.Listen(1 << 20)
	clusterSrv := grpc.NewServer(telemetry.ServerOption())
	server.NewClusterServer(server.ClusterServerConfig{
		OnSearch: func(ctx context.Context, req *clusterpb.SearchRequest) (*clusterpb.SearchResponse, error) {
			sp, err := vxtypes.NewSearchPointBuilder().
				CollectionName(req.CollectionName).
				Vector(req.Vector).
				TopK(req.TopK).
				PayloadSearchQuery(req.PayloadSearchQuery).
				Build()
			if err != nil {
				return nil, err
			}
			resp, err := vc.Search(ctx, sp)
			if err != nil {
				return nil, err
			}
			out := &clusterpb.SearchResponse{}
			for _, r := range resp.Results {
				out.Results = append(out.Results, &clusterpb.SearchResultItem{Rowid: r.Rowid, Distance: r.Distance})
			}
			return out, nil
		},
	}).RegisterWithGRPC(clusterSrv)
	serve(t, clusterSrv, clusterLis)

	conn, err := grpc.NewClient("passthrough:///cluster",
		grpc.WithTransportCredentials(insecure.NewCredentials()),
		dialer(clusterLis), telemetry.ClientDialOption())
	if err != nil {
		t.Fatalf("dial cluster server: %v", err)
	}
	t.Cleanup(func() { _ = conn.Close() })

	resp, err := clusterpb.NewClusterServiceClient(conn).Search(ctx, &clusterpb.SearchRequest{
		CollectionName:     secretCollection,
		Vector:             secretVector,
		TopK:               3,
		PayloadSearchQuery: secretQuery,
	})
	if err != nil {
		t.Fatalf("Search: %v", err)
	}
	if len(resp.Results) != 1 {
		t.Fatalf("got %d results, want 1", len(resp.Results))
	}

	// Server spans end in the stats handler, possibly just after the client
	// has its response, so wait for all three spans.
	var spans tracetest.SpanStubs
	deadline := time.Now().Add(5 * time.Second)
	for {
		spans = exporter.GetSpans()
		if len(spans) >= 3 || time.Now().After(deadline) {
			break
		}
		time.Sleep(10 * time.Millisecond)
	}
	if len(spans) != 3 {
		t.Fatalf("got %d spans, want 3: %v", len(spans), spanNames(spans))
	}

	clusterClient := findSpan(t, spans, trace.SpanKindClient, "ClusterService/Search")
	clusterServer := findSpan(t, spans, trace.SpanKindServer, "ClusterService/Search")
	vectorClient := findSpan(t, spans, trace.SpanKindClient, "VectorXLitePB/Search")

	traceID := clusterClient.SpanContext.TraceID()
	for _, s := range spans {
		if s.SpanContext.TraceID() != traceID {
			t.Errorf("span %q has trace %s, want %s", s.Name, s.SpanContext.TraceID(), traceID)
		}
	}
	if clusterServer.Parent.SpanID() != clusterClient.SpanContext.SpanID() {
		t.Errorf("cluster server span is not a child of the cluster client span")
	}
	if vectorClient.Parent.SpanID() != clusterServer.SpanContext.SpanID() {
		t.Errorf("vector client span is not a child of the cluster server span")
	}

	want := fmt.Sprintf("00-%s-%s-01", traceID, vectorClient.SpanContext.SpanID())
	if got := fake.gotTraceparent(); got != want {
		t.Errorf("vector server got traceparent %q, want %q", got, want)
	}

	for _, s := range spans {
		assertNoRequestData(t, s)
	}
}

func spanNames(spans tracetest.SpanStubs) []string {
	names := make([]string, 0, len(spans))
	for _, s := range spans {
		names = append(names, fmt.Sprintf("%s(%s)", s.Name, s.SpanKind))
	}
	return names
}

func findSpan(t *testing.T, spans tracetest.SpanStubs, kind trace.SpanKind, suffix string) tracetest.SpanStub {
	t.Helper()
	for _, s := range spans {
		if s.SpanKind == kind && strings.HasSuffix(s.Name, suffix) {
			return s
		}
	}
	t.Fatalf("no %s span ending in %q among %v", kind, suffix, spanNames(spans))
	return tracetest.SpanStub{}
}

func assertNoRequestData(t *testing.T, s tracetest.SpanStub) {
	t.Helper()
	check := func(where, value string) {
		for _, secret := range []string{secretCollection, "secret_payload_column"} {
			if strings.Contains(value, secret) {
				t.Errorf("span %q leaks request data in %s: %q", s.Name, where, value)
			}
		}
		for _, v := range secretVector {
			if strings.Contains(value, fmt.Sprint(v)) {
				t.Errorf("span %q leaks vector value in %s: %q", s.Name, where, value)
			}
		}
	}
	for _, kv := range s.Attributes {
		check(string(kv.Key), kv.Value.Emit())
	}
	for _, ev := range s.Events {
		check("event "+ev.Name, ev.Name)
		for _, kv := range ev.Attributes {
			check("event "+ev.Name+"/"+string(kv.Key), kv.Value.Emit())
		}
	}
	check("status", s.Status.Description)
}
