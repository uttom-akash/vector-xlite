package telemetry

import (
	"context"
	"testing"

	"go.opentelemetry.io/otel"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
)

func TestEnabledFrom(t *testing.T) {
	cases := []struct {
		name string
		env  map[string]string
		want bool
	}{
		{"nothing set", map[string]string{}, false},
		{"blank endpoint", map[string]string{"OTEL_EXPORTER_OTLP_ENDPOINT": "  "}, false},
		{"endpoint", map[string]string{"OTEL_EXPORTER_OTLP_ENDPOINT": "http://localhost:4317"}, true},
		{"traces endpoint", map[string]string{"OTEL_EXPORTER_OTLP_TRACES_ENDPOINT": "http://localhost:4317"}, true},
		{"sdk disabled", map[string]string{
			"OTEL_EXPORTER_OTLP_ENDPOINT": "http://localhost:4317",
			"OTEL_SDK_DISABLED":           "TRUE",
		}, false},
		{"exporter none", map[string]string{
			"OTEL_EXPORTER_OTLP_ENDPOINT": "http://localhost:4317",
			"OTEL_TRACES_EXPORTER":        "none",
		}, false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := enabledFrom(func(k string) string { return tc.env[k] })
			if got != tc.want {
				t.Fatalf("enabledFrom(%v) = %v, want %v", tc.env, got, tc.want)
			}
		})
	}
}

func TestInitIsNoopByDefault(t *testing.T) {
	t.Setenv("OTEL_EXPORTER_OTLP_ENDPOINT", "")
	t.Setenv("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT", "")
	t.Setenv("OTEL_SDK_DISABLED", "")

	before := otel.GetTracerProvider()
	shutdown, err := Init(context.Background(), "test")
	if err != nil {
		t.Fatalf("Init returned error: %v", err)
	}
	if shutdown == nil {
		t.Fatal("Init returned nil shutdown")
	}
	if err := shutdown(context.Background()); err != nil {
		t.Fatalf("shutdown returned error: %v", err)
	}
	after := otel.GetTracerProvider()
	if _, ok := after.(*sdktrace.TracerProvider); ok {
		t.Fatal("Init installed an SDK tracer provider while tracing is off")
	}
	if before != after {
		t.Fatal("Init changed the global tracer provider while tracing is off")
	}
	if otel.GetTextMapPropagator().Fields() == nil {
		t.Fatal("Init did not install a propagator")
	}
}
