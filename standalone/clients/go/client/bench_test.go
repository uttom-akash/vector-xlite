package client

// gRPC client benchmarks (issue #16). They need a running standalone server
// and are skipped unless VXL_BENCH_ADDR is set, e.g.:
//
//	VXL_BENCH_ADDR=localhost:50051 go test ./client -run '^$' -bench . -benchmem
//
// See docs/BENCHMARKS.md.

import (
	"context"
	"fmt"
	"math/rand"
	"os"
	"testing"
	"time"

	types "github.com/uttom-akash/vector-xlite/standalone/clients/go/types"
)

const (
	benchSeed    = 42
	benchDim     = 32
	benchPrefill = 1000
	benchTopK    = 10
)

func randomVector(r *rand.Rand, dim int) []float32 {
	v := make([]float32, dim)
	for i := range v {
		v[i] = r.Float32()*2 - 1
	}
	return v
}

// setupBench connects to the server and creates a collection pre-filled with
// benchPrefill points. It returns the client, the collection name and the
// next free id.
func setupBench(b *testing.B) (*Client, string, int64) {
	b.Helper()
	addr := os.Getenv("VXL_BENCH_ADDR")
	if addr == "" {
		b.Skip("VXL_BENCH_ADDR not set; skipping gRPC benchmarks")
	}

	ctx := context.Background()
	c, err := NewClient(ctx, addr, 5*time.Second)
	if err != nil {
		b.Fatalf("connect: %v", err)
	}

	name := fmt.Sprintf("bench_go_%d", time.Now().UnixNano())
	cfg, err := types.NewCollectionConfigBuilder().
		CollectionName(name).
		Distance(types.DistanceCosine).
		VectorDimension(benchDim).
		PayloadTableSchema(fmt.Sprintf("CREATE TABLE %s (rowid INTEGER PRIMARY KEY, category TEXT)", name)).
		Build()
	if err != nil {
		b.Fatalf("config: %v", err)
	}
	if err := c.CreateCollection(ctx, cfg); err != nil {
		b.Fatalf("create collection: %v", err)
	}

	b.Cleanup(func() {
		_, _ = c.DeleteCollection(context.Background(), name)
		_ = c.Close()
	})

	r := rand.New(rand.NewSource(benchSeed))
	for id := int64(1); id <= benchPrefill; id++ {
		if err := insertRandom(ctx, c, name, id, r); err != nil {
			b.Fatalf("prefill insert %d: %v", id, err)
		}
	}
	return c, name, benchPrefill + 1
}

func insertRandom(ctx context.Context, c *Client, name string, id int64, r *rand.Rand) error {
	p, err := types.NewInsertPointBuilder().
		CollectionName(name).
		Id(id).
		Vector(randomVector(r, benchDim)).
		PayloadInsertQuery(fmt.Sprintf("INSERT INTO %s(rowid, category) VALUES (?1, 'c%d')", name, r.Intn(16))).
		Build()
	if err != nil {
		return err
	}
	return c.Insert(ctx, p)
}

func BenchmarkInsert(b *testing.B) {
	c, name, nextID := setupBench(b)
	ctx := context.Background()
	r := rand.New(rand.NewSource(benchSeed + 1))

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		if err := insertRandom(ctx, c, name, nextID+int64(i), r); err != nil {
			b.Fatalf("insert: %v", err)
		}
	}
}

func benchSearch(b *testing.B, payload func(c string, i int) string) {
	c, name, _ := setupBench(b)
	ctx := context.Background()
	r := rand.New(rand.NewSource(benchSeed + 2))
	queries := make([][]float32, 256)
	for i := range queries {
		queries[i] = randomVector(r, benchDim)
	}

	b.ReportAllocs()
	b.ResetTimer()
	for i := 0; i < b.N; i++ {
		q := &types.SearchPoint{
			CollectionName:     name,
			Vector:             queries[i%len(queries)],
			TopK:               benchTopK,
			PayloadSearchQuery: payload(name, i),
		}
		if _, err := c.Search(ctx, q); err != nil {
			b.Fatalf("search: %v", err)
		}
	}
}

func BenchmarkSearch(b *testing.B) {
	benchSearch(b, func(string, int) string { return "" })
}

func BenchmarkReadByPayload(b *testing.B) {
	benchSearch(b, func(name string, i int) string {
		return fmt.Sprintf("SELECT * FROM %s WHERE category = 'c%d'", name, i%16)
	})
}
