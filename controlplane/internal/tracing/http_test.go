package tracing

import (
	"net/http"
	"net/http/httptest"
	"testing"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/propagation"
	sdktrace "go.opentelemetry.io/otel/sdk/trace"
	"go.opentelemetry.io/otel/sdk/trace/tracetest"
	"go.opentelemetry.io/otel/trace"
	"go.opentelemetry.io/otel/trace/noop"
)

func TestHTTPMiddlewareExtractsTraceParent(t *testing.T) {
	recorder := tracetest.NewSpanRecorder()
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
	otel.SetTracerProvider(provider)
	otel.SetTextMapPropagator(propagation.TraceContext{})
	t.Cleanup(func() {
		otel.SetTracerProvider(noop.NewTracerProvider())
		otel.SetTextMapPropagator(propagation.NewCompositeTextMapPropagator())
	})

	handler := HTTPMiddleware(func(*http.Request) string { return "/v1/sandboxes" })(
		http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
			span := trace.SpanFromContext(r.Context())
			if !span.SpanContext().IsValid() {
				t.Fatal("handler did not receive a valid span context")
			}
			if got := span.SpanContext().TraceID().String(); got != "0af7651916cd43dd8448eb211c80319c" {
				t.Fatalf("trace id = %s, want 0af7651916cd43dd8448eb211c80319c", got)
			}
			SetAttributes(r.Context(), attribute.String("sandbox.id", "s1"))
			w.WriteHeader(http.StatusCreated)
		}),
	)

	req := httptest.NewRequest(http.MethodPost, "/v1/sandboxes", nil)
	req.Header.Set("traceparent", "00-0af7651916cd43dd8448eb211c80319c-b7ad6b7169203331-01")
	httpRec := httptest.NewRecorder()
	handler.ServeHTTP(httpRec, req)

	if httpRec.Code != http.StatusCreated {
		t.Fatalf("status = %d", httpRec.Code)
	}

	spans := recorder.Ended()
	if len(spans) != 1 {
		t.Fatalf("spans = %d, want 1", len(spans))
	}
	span := spans[0]
	if span.Name() != "POST /v1/sandboxes" {
		t.Fatalf("span name = %q", span.Name())
	}
	if got := span.Parent().SpanID().String(); got != "b7ad6b7169203331" {
		t.Fatalf("parent span id = %s, want b7ad6b7169203331", got)
	}
	attrs := attribute.NewSet(span.Attributes()...)
	if got, ok := attrs.Value("http.response.status_code"); !ok || got.AsInt64() != http.StatusCreated {
		t.Fatalf("status attribute = %v", got)
	}
	if got, ok := attrs.Value("sandbox.id"); !ok || got.AsString() != "s1" {
		t.Fatalf("sandbox attribute = %v", got)
	}
}

func TestHTTPMiddlewareMarksServerErrors(t *testing.T) {
	recorder := tracetest.NewSpanRecorder()
	provider := sdktrace.NewTracerProvider(sdktrace.WithSpanProcessor(recorder))
	otel.SetTracerProvider(provider)
	t.Cleanup(func() { otel.SetTracerProvider(noop.NewTracerProvider()) })

	handler := HTTPMiddleware(func(*http.Request) string { return "/boom" })(
		http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
			http.Error(w, "boom", http.StatusInternalServerError)
		}),
	)

	httpRec := httptest.NewRecorder()
	handler.ServeHTTP(httpRec, httptest.NewRequest(http.MethodGet, "/boom", nil))

	spans := recorder.Ended()
	if len(spans) != 1 {
		t.Fatalf("spans = %d, want 1", len(spans))
	}
	if spans[0].Status().Code != codes.Error {
		t.Fatalf("status = %v, want Error", spans[0].Status().Code)
	}
}
