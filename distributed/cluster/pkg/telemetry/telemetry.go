// Package telemetry sets up OpenTelemetry tracing for the cluster node.
//
// Tracing is off by default. It is turned on only when an OTLP endpoint is
// configured through the standard OTEL_EXPORTER_OTLP_ENDPOINT or
// OTEL_EXPORTER_OTLP_TRACES_ENDPOINT variables, and can be forced off with
// OTEL_SDK_DISABLED=true or OTEL_TRACES_EXPORTER=none. When off, the global
// no-op tracer provider stays in place, so no exporter is created and nothing
// is sent.
//
// The W3C trace context propagator is always installed so that an incoming
// trace is passed on to the VectorXLite server.
//
// otelgrpc never records message contents (at most message sizes), so
// vectors and payload values never end up in spans.
package telemetry

import (
	"context"
	"fmt"
	"os"
	"strings"

	"go.opentelemetry.io/contrib/instrumentation/google.golang.org/grpc/otelgrpc"
	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/exporters/otlp/otlptrace/otlptracegrpc"
	"go.opentelemetry.io/otel/propagation"
	"go.opentelemetry.io/otel/sdk/resource"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"google.golang.org/grpc"
)

// ShutdownFunc flushes pending spans and stops the exporter.
type ShutdownFunc func(context.Context) error

func noopShutdown(context.Context) error { return nil }

// Enabled reports whether tracing should be on, based on the environment.
func Enabled() bool {
	return enabledFrom(os.Getenv)
}

func enabledFrom(getenv func(string) string) bool {
	is := func(key, want string) bool {
		return strings.EqualFold(strings.TrimSpace(getenv(key)), want)
	}
	set := func(key string) bool {
		return strings.TrimSpace(getenv(key)) != ""
	}

	if is("OTEL_SDK_DISABLED", "true") || is("OTEL_TRACES_EXPORTER", "none") {
		return false
	}
	return set("OTEL_EXPORTER_OTLP_ENDPOINT") || set("OTEL_EXPORTER_OTLP_TRACES_ENDPOINT")
}

// Init installs the propagator and, if tracing is enabled, an OTLP/gRPC
// tracer provider. defaultService is used when OTEL_SERVICE_NAME is unset.
// The returned ShutdownFunc is never nil.
func Init(ctx context.Context, defaultService string) (ShutdownFunc, error) {
	otel.SetTextMapPropagator(propagation.NewCompositeTextMapPropagator(
		propagation.TraceContext{},
		propagation.Baggage{},
	))

	if !Enabled() {
		return noopShutdown, nil
	}

	// Reads the standard OTEL_EXPORTER_OTLP_* variables. The connection is
	// made lazily, so a missing collector does not fail startup.
	exporter, err := otlptracegrpc.New(ctx)
	if err != nil {
		return noopShutdown, fmt.Errorf("create OTLP trace exporter: %w", err)
	}

	serviceName := strings.TrimSpace(os.Getenv("OTEL_SERVICE_NAME"))
	if serviceName == "" {
		serviceName = defaultService
	}
	res, err := resource.New(ctx,
		resource.WithFromEnv(),
		resource.WithTelemetrySDK(),
		resource.WithAttributes(attribute.String("service.name", serviceName)),
	)
	if err != nil {
		// A partial resource is still usable; keep what was detected.
		if res == nil {
			res = resource.Default()
		}
	}

	tp := sdktrace.NewTracerProvider(
		sdktrace.WithBatcher(exporter),
		sdktrace.WithResource(res),
	)
	otel.SetTracerProvider(tp)

	return tp.Shutdown, nil
}

// ServerOption instruments a gRPC server with tracing.
func ServerOption() grpc.ServerOption {
	return grpc.StatsHandler(otelgrpc.NewServerHandler())
}

// ClientDialOption instruments a gRPC client with tracing and injects the
// trace context into outgoing requests.
func ClientDialOption() grpc.DialOption {
	return grpc.WithStatsHandler(otelgrpc.NewClientHandler())
}
