package metrics

import (
	"context"
	"net/http"
	"net/http/httptest"
	"strings"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/store"
)

func scrape(t *testing.T, m *Metrics) string {
	t.Helper()
	req := httptest.NewRequest(http.MethodGet, "/metrics", nil)
	rec := httptest.NewRecorder()
	m.Handler().ServeHTTP(rec, req)
	if rec.Code != http.StatusOK {
		t.Fatalf("metrics status = %d", rec.Code)
	}
	return rec.Body.String()
}

func TestMetricsExposeStoreAndNodeGauges(t *testing.T) {
	ctx := context.Background()
	st := store.NewMemory()
	reg := noderegistry.New(time.Minute)
	m := New(st, reg)

	if err := st.Add(ctx, model.Sandbox{ID: "s1", NodeID: "n1", Status: model.SandboxRunning}); err != nil {
		t.Fatal(err)
	}
	if err := st.SetRouting(ctx, model.Routing{SandboxID: "s1", NodeID: "n1", SandboxIP: "10.0.0.2", Port: 8080}); err != nil {
		t.Fatal(err)
	}
	reg.Register("n1", "127.0.0.1:9001", noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 8}, nil, nil)
	reg.Heartbeat("n1", "127.0.0.1:9001", noderegistry.StatusHealthy,
		noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 8},
		noderegistry.Allocatable{CPUMillicores: 4000, MemoryMB: 8192, Sandboxes: 8},
		1, 0, nil, nil, true, nil)

	body := scrape(t, m)
	for _, want := range []string{
		"orosbox_active_sandboxes 1",
		"orosbox_active_routing_records 1",
		"orosbox_healthy_nodes 1",
		`orosbox_node_allocatable_cpu_millicores{node="n1"} 4000`,
		`orosbox_node_allocatable_memory_mb{node="n1"} 8192`,
		`orosbox_node_sandboxes_running{node="n1"} 1`,
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("metrics missing %q\n%s", want, body)
		}
	}
}

func TestMetricsInstrumentHTTP(t *testing.T) {
	m := New(nil, nil)
	handler := m.Instrument(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusCreated)
	}))

	req := httptest.NewRequest(http.MethodPost, "/v1/sandboxes", nil)
	handler.ServeHTTP(httptest.NewRecorder(), req)

	body := scrape(t, m)
	for _, want := range []string{
		`route="/v1/sandboxes"`,
		`status="201"`,
		"orosbox_http_request_duration_seconds",
	} {
		if !strings.Contains(body, want) {
			t.Fatalf("metrics missing %q\n%s", want, body)
		}
	}
}

func TestRouteLabel(t *testing.T) {
	cases := map[string]string{
		"/v1/sandboxes":            "/v1/sandboxes",
		"/v1/sandboxes/abc":        "/v1/sandboxes/{id}",
		"/v1/sandboxes/abc/exec":   "/v1/sandboxes/{id}/exec",
		"/v1/sandboxes/abc/pause":  "/v1/sandboxes/{id}/pause",
		"/v1/sandboxes/abc/resume": "/v1/sandboxes/{id}/resume",
		"/v1/secrets/abc":          "/v1/secrets/{name}",
		"/v1/nodes":                "/v1/nodes",
	}
	for path, want := range cases {
		if got := RouteLabel(path); got != want {
			t.Fatalf("RouteLabel(%q) = %q, want %q", path, got, want)
		}
	}
}
