// Package metrics exposes Prometheus metrics for the control plane.
package metrics

import (
	"context"
	"net/http"
	"strconv"
	"strings"
	"time"

	"github.com/prometheus/client_golang/prometheus"
	"github.com/prometheus/client_golang/prometheus/promhttp"

	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/store"
)

// Metrics holds the control-plane Prometheus registry and the metrics used by
// the API, scheduler, store, and reconcile loop.
type Metrics struct {
	Registry *prometheus.Registry

	HTTPRequests               *prometheus.CounterVec
	HTTPDuration               *prometheus.HistogramVec
	ActiveSandboxes            prometheus.GaugeFunc
	ActiveRoutingRecords       prometheus.GaugeFunc
	HealthyNodes               prometheus.GaugeFunc
	PlacementFailures          *prometheus.CounterVec
	QuotaExceeded              prometheus.Counter
	SandboxesExpired           prometheus.Counter
	SandboxesExited            prometheus.Counter
	WebhookDeliveries          *prometheus.CounterVec
	ReconcilePasses            prometheus.Counter
	ReconcileCleanedSandboxes  prometheus.Counter
	ReconcileCleanedRoutings   prometheus.Counter
	ReconcileRecreatedRoutings prometheus.Counter

	handler http.Handler
}

func New(st store.Store, registry *noderegistry.Registry) *Metrics {
	reg := prometheus.NewRegistry()
	m := &Metrics{
		Registry: reg,
		HTTPRequests: prometheus.NewCounterVec(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "http_requests_total",
			Help:      "HTTP requests by method, route, and status.",
		}, []string{"method", "route", "status"}),
		HTTPDuration: prometheus.NewHistogramVec(prometheus.HistogramOpts{
			Namespace: "orosbox",
			Name:      "http_request_duration_seconds",
			Help:      "HTTP request latency by method and route.",
			Buckets:   []float64{0.001, 0.005, 0.01, 0.05, 0.1, 0.5, 1, 2, 5, 10, 30},
		}, []string{"method", "route"}),
		ActiveSandboxes: prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Namespace: "orosbox",
			Name:      "active_sandboxes",
			Help:      "Number of sandbox records in the running-state store.",
		}, listCount(st, false)),
		ActiveRoutingRecords: prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Namespace: "orosbox",
			Name:      "active_routing_records",
			Help:      "Number of routing records in the running-state store.",
		}, listCount(st, true)),
		HealthyNodes: prometheus.NewGaugeFunc(prometheus.GaugeOpts{
			Namespace: "orosbox",
			Name:      "healthy_nodes",
			Help:      "Number of healthy nodes in the registry.",
		}, func() float64 {
			if registry == nil {
				return 0
			}
			return float64(len(registry.Healthy()))
		}),
		PlacementFailures: prometheus.NewCounterVec(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "placement_failures_total",
			Help:      "Sandbox placement failures by reason.",
		}, []string{"reason"}),
		QuotaExceeded: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "quota_exceeded_total",
			Help:      "Creates rejected by a team quota.",
		}),
		SandboxesExpired: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "sandboxes_expired_total",
			Help:      "Sandboxes deleted because their TTL passed.",
		}),
		SandboxesExited: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "sandboxes_exited_total",
			Help:      "Sandboxes whose init process exited.",
		}),
		WebhookDeliveries: prometheus.NewCounterVec(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "webhook_deliveries_total",
			Help:      "Webhook deliveries by result.",
		}, []string{"result"}),
		ReconcilePasses: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "reconcile_passes_total",
			Help:      "Reconcile passes completed.",
		}),
		ReconcileCleanedSandboxes: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "reconcile_cleaned_sandboxes_total",
			Help:      "Sandboxes removed by reconcile.",
		}),
		ReconcileCleanedRoutings: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "reconcile_cleaned_routings_total",
			Help:      "Orphan routing records removed by reconcile.",
		}),
		ReconcileRecreatedRoutings: prometheus.NewCounter(prometheus.CounterOpts{
			Namespace: "orosbox",
			Name:      "reconcile_recreated_routings_total",
			Help:      "Routing records recreated by reconcile.",
		}),
	}

	reg.MustRegister(
		m.HTTPRequests,
		m.HTTPDuration,
		m.ActiveSandboxes,
		m.ActiveRoutingRecords,
		m.HealthyNodes,
		m.PlacementFailures,
		m.QuotaExceeded,
		m.SandboxesExpired,
		m.SandboxesExited,
		m.WebhookDeliveries,
		m.ReconcilePasses,
		m.ReconcileCleanedSandboxes,
		m.ReconcileCleanedRoutings,
		m.ReconcileRecreatedRoutings,
		NewNodeCollector(registry),
	)
	m.handler = promhttp.HandlerFor(reg, promhttp.HandlerOpts{})
	return m
}

func listCount(st store.Store, routing bool) func() float64 {
	return func() float64 {
		if st == nil {
			return 0
		}
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()
		if routing {
			items, err := st.ListRouting(ctx)
			if err != nil {
				return 0
			}
			return float64(len(items))
		}
		items, err := st.List(ctx)
		if err != nil {
			return 0
		}
		return float64(len(items))
	}
}

func (m *Metrics) Handler() http.Handler {
	return m.handler
}

func (m *Metrics) Instrument(next http.Handler) http.Handler {
	return http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		start := time.Now()
		recorder := &statusRecorder{ResponseWriter: w, status: http.StatusOK}
		next.ServeHTTP(recorder, r)
		route := RouteLabel(r.URL.Path)
		m.HTTPRequests.WithLabelValues(r.Method, route, strconv.Itoa(recorder.status)).Inc()
		m.HTTPDuration.WithLabelValues(r.Method, route).Observe(time.Since(start).Seconds())
	})
}

type statusRecorder struct {
	http.ResponseWriter
	status int
}

func (r *statusRecorder) WriteHeader(status int) {
	r.status = status
	r.ResponseWriter.WriteHeader(status)
}

func (r *statusRecorder) Unwrap() http.ResponseWriter {
	return r.ResponseWriter
}

// RouteLabel maps a concrete request path to a stable route template for
// metrics and tracing labels.
func RouteLabel(path string) string {
	switch {
	case path == "/healthz", path == "/metrics", path == "/v1/nodes",
		path == "/v1/sandboxes", path == "/v1/secrets",
		path == "/v1/admin/teams", path == "/v1/admin/api-keys":
		return path
	case strings.HasPrefix(path, "/v1/sandboxes/"):
		switch {
		case strings.HasSuffix(path, "/exec"):
			return "/v1/sandboxes/{id}/exec"
		case strings.HasSuffix(path, "/pause"):
			return "/v1/sandboxes/{id}/pause"
		case strings.HasSuffix(path, "/resume"):
			return "/v1/sandboxes/{id}/resume"
		case strings.HasSuffix(path, "/files/read"):
			return "/v1/sandboxes/{id}/files/read"
		case strings.HasSuffix(path, "/files/write"):
			return "/v1/sandboxes/{id}/files/write"
		case strings.HasSuffix(path, "/files/list"):
			return "/v1/sandboxes/{id}/files/list"
		case strings.HasSuffix(path, "/files/delete"):
			return "/v1/sandboxes/{id}/files/delete"
		case strings.HasSuffix(path, "/pty"):
			return "/v1/sandboxes/{id}/pty"
		case strings.HasSuffix(path, "/read"):
			return "/v1/sandboxes/{id}/pty/{pty_id}/read"
		case strings.HasSuffix(path, "/write"):
			return "/v1/sandboxes/{id}/pty/{pty_id}/write"
		case strings.HasSuffix(path, "/resize"):
			return "/v1/sandboxes/{id}/pty/{pty_id}/resize"
		case strings.Contains(path, "/pty/"):
			return "/v1/sandboxes/{id}/pty/{pty_id}"
		default:
			return "/v1/sandboxes/{id}"
		}
	case strings.HasPrefix(path, "/v1/secrets/"):
		return "/v1/secrets/{name}"
	default:
		return path
	}
}

type nodeCollector struct {
	registry  *noderegistry.Registry
	cpu       *prometheus.Desc
	memory    *prometheus.Desc
	sandboxes *prometheus.Desc
}

func NewNodeCollector(registry *noderegistry.Registry) *nodeCollector {
	return &nodeCollector{
		registry: registry,
		cpu: prometheus.NewDesc(
			"orosbox_node_allocatable_cpu_millicores",
			"Allocatable CPU millicores reported by each node.",
			[]string{"node"}, nil,
		),
		memory: prometheus.NewDesc(
			"orosbox_node_allocatable_memory_mb",
			"Allocatable memory MB reported by each node.",
			[]string{"node"}, nil,
		),
		sandboxes: prometheus.NewDesc(
			"orosbox_node_sandboxes_running",
			"Running sandboxes reported by each node.",
			[]string{"node"}, nil,
		),
	}
}

func (c *nodeCollector) Describe(ch chan<- *prometheus.Desc) {
	ch <- c.cpu
	ch <- c.memory
	ch <- c.sandboxes
}

func (c *nodeCollector) Collect(ch chan<- prometheus.Metric) {
	if c.registry == nil {
		return
	}
	for _, info := range c.registry.ListInfo() {
		ch <- prometheus.MustNewConstMetric(c.cpu, prometheus.GaugeValue, float64(info.Allocatable.CPUMillicores), info.ID)
		ch <- prometheus.MustNewConstMetric(c.memory, prometheus.GaugeValue, float64(info.Allocatable.MemoryMB), info.ID)
		ch <- prometheus.MustNewConstMetric(c.sandboxes, prometheus.GaugeValue, float64(info.SandboxesRunning), info.ID)
	}
}
