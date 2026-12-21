package noderegistry

import (
	"testing"
	"time"
)

func TestHeartbeatFreshness(t *testing.T) {
	now := time.Unix(0, 0)
	r := New(5 * time.Second)
	r.SetClock(func() time.Time { return now })

	r.Register("n1", "127.0.0.1:9091", Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, nil, []string{"python"})
	r.Heartbeat("n1", "127.0.0.1:9091", StatusHealthy, Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, Allocatable{CPUMillicores: 500, MemoryMB: 512, Sandboxes: 1}, 0, 0, []string{"python"}, nil, true, nil)

	if got := len(r.Healthy()); got != 1 {
		t.Fatalf("Healthy() = %d, want 1", got)
	}

	now = now.Add(6 * time.Second)
	if got := len(r.Healthy()); got != 0 {
		t.Fatalf("Healthy() after TTL = %d, want 0", got)
	}
	if got := r.Expire(); got != 1 {
		t.Fatalf("Expire() = %d, want 1", got)
	}
	if got := len(r.List()); got != 0 {
		t.Fatalf("List() after expire = %d, want 0", got)
	}
}

func TestInFlightReservation(t *testing.T) {
	r := New(time.Minute)
	r.Register("n1", "127.0.0.1:9091", Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, nil, nil)
	r.Heartbeat("n1", "127.0.0.1:9091", StatusHealthy, Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, Allocatable{CPUMillicores: 1000, MemoryMB: 1024, Sandboxes: 2}, 0, 0, nil, nil, true, nil)

	n, ok := r.Get("n1")
	if !ok {
		t.Fatal("node not found")
	}

	if !n.StartIfFits(800, 512) {
		t.Fatal("first reservation should fit")
	}
	if n.StartIfFits(800, 512) {
		t.Fatal("second reservation should not fit")
	}
	n.ReleaseInFlight(800, 512)
	if !n.StartIfFits(800, 512) {
		t.Fatal("reservation after release should fit")
	}
	n.ReleaseInFlight(800, 512)
}

func TestTemplatesAreReported(t *testing.T) {
	r := New(time.Minute)
	r.Register("n1", "127.0.0.1:9091", Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, nil, []string{"python"})
	n, ok := r.Get("n1")
	if !ok {
		t.Fatal("node not found")
	}
	if !n.HasTemplate("python") {
		t.Fatal("node should report python template")
	}
	if n.HasTemplate("node") {
		t.Fatal("node should not report unknown template")
	}
}
