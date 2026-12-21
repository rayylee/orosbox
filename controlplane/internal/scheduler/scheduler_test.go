package scheduler

import (
	"context"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/noderegistry"
)

func newRegistry(t *testing.T) *noderegistry.Registry {
	t.Helper()
	r := noderegistry.New(time.Minute)
	r.Register("n1", "127.0.0.1:9001", noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, nil, []string{"python"})
	r.Register("n2", "127.0.0.1:9002", noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, nil, nil)
	r.Heartbeat("n1", "127.0.0.1:9001", noderegistry.StatusHealthy, noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, noderegistry.Allocatable{CPUMillicores: 1000, MemoryMB: 1024, Sandboxes: 2}, 0, 0, []string{"python"}, nil, true, nil)
	r.Heartbeat("n2", "127.0.0.1:9002", noderegistry.StatusHealthy, noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, noderegistry.Allocatable{CPUMillicores: 3000, MemoryMB: 7168, Sandboxes: 4}, 0, 0, nil, nil, true, nil)
	return r
}

func TestPlacePicksLeastLoaded(t *testing.T) {
	s := New(newRegistry(t), 2)
	s.backoffBase = 0

	node, release, err := s.Place(context.Background(), Request{CPUMillicores: 500, MemoryMB: 512})
	if err != nil {
		t.Fatalf("Place: %v", err)
	}
	defer release()

	if node.ID != "n2" {
		t.Fatalf("Place picked %s, want n2", node.ID)
	}
}

func TestPlaceRespectsInFlight(t *testing.T) {
	r := noderegistry.New(time.Minute)
	r.Register("n1", "127.0.0.1:9001", noderegistry.Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, nil, nil)
	r.Heartbeat("n1", "127.0.0.1:9001", noderegistry.StatusHealthy, noderegistry.Capacity{CPUMillicores: 1000, MemoryMB: 1024, MaxSandboxes: 2}, noderegistry.Allocatable{CPUMillicores: 1000, MemoryMB: 1024, Sandboxes: 2}, 0, 0, nil, nil, true, nil)

	s := New(r, 3)
	s.backoffBase = 0

	_, release, err := s.Place(context.Background(), Request{CPUMillicores: 800, MemoryMB: 512})
	if err != nil {
		t.Fatalf("first Place: %v", err)
	}
	if _, _, err := s.Place(context.Background(), Request{CPUMillicores: 800, MemoryMB: 512}); err == nil {
		t.Fatal("second Place should fail while first reservation is held")
	}
	release()

	_, release2, err := s.Place(context.Background(), Request{CPUMillicores: 800, MemoryMB: 512})
	if err != nil {
		t.Fatalf("Place after release: %v", err)
	}
	release2()
}

func TestPlaceFiltersMemory(t *testing.T) {
	s := New(newRegistry(t), 2)
	s.backoffBase = 0

	if _, _, err := s.Place(context.Background(), Request{CPUMillicores: 100, MemoryMB: 16384}); err == nil {
		t.Fatal("Place should reject a request larger than every node's allocatable memory")
	}
}

func TestPlacePrefersTemplateLocality(t *testing.T) {
	r := noderegistry.New(time.Minute)
	r.Register("n1", "127.0.0.1:9001", noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, nil, []string{"python"})
	r.Register("n2", "127.0.0.1:9002", noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, nil, nil)
	r.Heartbeat("n1", "127.0.0.1:9001", noderegistry.StatusHealthy, noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, noderegistry.Allocatable{CPUMillicores: 4000, MemoryMB: 8192, Sandboxes: 4}, 0, 0, []string{"python"}, nil, true, nil)
	r.Heartbeat("n2", "127.0.0.1:9002", noderegistry.StatusHealthy, noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 4}, noderegistry.Allocatable{CPUMillicores: 4000, MemoryMB: 8192, Sandboxes: 4}, 0, 0, nil, nil, true, nil)

	s := New(r, 2)
	s.backoffBase = 0

	node, release, err := s.Place(context.Background(), Request{CPUMillicores: 100, MemoryMB: 128, TemplateID: "python"})
	if err != nil {
		t.Fatalf("Place: %v", err)
	}
	defer release()
	if node.ID != "n1" {
		t.Fatalf("Place picked %s, want n1 (template locality)", node.ID)
	}
}

func TestPlaceNoHealthyNodes(t *testing.T) {
	s := New(noderegistry.New(time.Minute), 3)
	s.backoffBase = 0

	if _, _, err := s.Place(context.Background(), Request{CPUMillicores: 100, MemoryMB: 128}); err == nil {
		t.Fatal("Place should fail with no healthy nodes")
	}
}
