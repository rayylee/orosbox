package reconcile

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/store"
)

type fixture struct {
	store        *store.MemoryStore
	reservations *store.MemoryReservation
	registry     *noderegistry.Registry
	reconciler   *Reconciler
	now          time.Time
}

func newFixture(t *testing.T, grace time.Duration) *fixture {
	t.Helper()
	f := &fixture{
		store:        store.NewMemory(),
		reservations: store.NewMemoryReservation(),
		registry:     noderegistry.New(time.Minute),
		now:          time.Unix(0, 0),
	}
	f.reconciler = New(f.store, f.registry, f.reservations, 8080, time.Second, grace, nil)
	f.reconciler.SetClock(func() time.Time { return f.now })
	return f
}

func (f *fixture) heartbeat(nodeID string, sandboxIDs []string) {
	f.heartbeatExited(nodeID, sandboxIDs, nil)
}

func (f *fixture) heartbeatExited(nodeID string, sandboxIDs []string, exited map[string]int32) {
	capacity := noderegistry.Capacity{CPUMillicores: 4000, MemoryMB: 8192, MaxSandboxes: 8}
	allocatable := noderegistry.Allocatable{CPUMillicores: 4000, MemoryMB: 8192, Sandboxes: 8}
	f.registry.Heartbeat(nodeID, "127.0.0.1:9001", noderegistry.StatusHealthy, capacity, allocatable, 0, 0, nil, sandboxIDs, true, exited)
}

func testSandbox(id, nodeID, sandboxIP, teamID string) model.Sandbox {
	return model.Sandbox{
		ID:            id,
		TeamID:        teamID,
		TemplateID:    "alpine",
		NodeID:        nodeID,
		SandboxIP:     sandboxIP,
		CPUMillicores: 1000,
		MemoryMB:      512,
		Status:        model.SandboxRunning,
		CreatedAt:     time.Unix(0, 0),
	}
}

func TestNoDrift(t *testing.T) {
	f := newFixture(t, time.Minute)
	f.heartbeat("node-1", []string{"s1"})
	ctx := context.Background()
	if err := f.store.Add(ctx, testSandbox("s1", "node-1", "10.0.0.2", "team-a")); err != nil {
		t.Fatal(err)
	}
	if err := f.store.SetRouting(ctx, model.Routing{SandboxID: "s1", NodeID: "node-1", SandboxIP: "10.0.0.2", Port: 8080}); err != nil {
		t.Fatal(err)
	}

	result := f.reconciler.Reconcile(ctx)
	if result.CleanedSandboxes != 0 || result.CleanedRoutings != 0 || result.RecreatedRoutings != 0 {
		t.Fatalf("unexpected result: %+v", result)
	}
	if _, err := f.store.Get(ctx, "s1"); err != nil {
		t.Fatalf("sandbox should still exist: %v", err)
	}
}

func TestSandboxMissingOnNode(t *testing.T) {
	f := newFixture(t, 30*time.Second)
	f.heartbeat("node-1", []string{"other"})
	ctx := context.Background()
	if err := f.store.Add(ctx, testSandbox("s1", "node-1", "10.0.0.2", "team-a")); err != nil {
		t.Fatal(err)
	}
	if err := f.store.SetRouting(ctx, model.Routing{SandboxID: "s1", NodeID: "node-1", SandboxIP: "10.0.0.2", Port: 8080}); err != nil {
		t.Fatal(err)
	}
	if err := f.reservations.FinishStart(ctx, "team-a", "s1", "ok:s1", true, store.Resources{}); err != nil {
		t.Fatal(err)
	}

	if result := f.reconciler.Reconcile(ctx); result.CleanedSandboxes != 0 {
		t.Fatalf("before grace = %+v, want no cleanup", result)
	}

	f.now = f.now.Add(31 * time.Second)
	if result := f.reconciler.Reconcile(ctx); result.CleanedSandboxes != 1 {
		t.Fatalf("after grace = %+v, want one cleanup", result)
	}
	if _, err := f.store.Get(ctx, "s1"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("sandbox after cleanup = %v, want ErrNotFound", err)
	}
	if _, err := f.store.GetRouting(ctx, "s1"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("routing after cleanup = %v, want ErrNotFound", err)
	}
	if result, _, err := f.reservations.Reserve(ctx, "team-a", "s2", store.Resources{}, store.Quota{Concurrency: 1}); err != nil || result != store.ReservationReserved {
		t.Fatalf("quota should be freed: result=%v err=%v", result, err)
	}
}

func TestNodeMissing(t *testing.T) {
	f := newFixture(t, 30*time.Second)
	ctx := context.Background()
	if err := f.store.Add(ctx, testSandbox("s1", "node-2", "10.0.0.2", "team-a")); err != nil {
		t.Fatal(err)
	}

	if result := f.reconciler.Reconcile(ctx); result.CleanedSandboxes != 0 {
		t.Fatalf("before grace = %+v, want no cleanup", result)
	}
	f.now = f.now.Add(31 * time.Second)
	if result := f.reconciler.Reconcile(ctx); result.CleanedSandboxes != 1 {
		t.Fatalf("after grace = %+v, want one cleanup", result)
	}
	if _, err := f.store.Get(ctx, "s1"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("sandbox after cleanup = %v, want ErrNotFound", err)
	}
}

func TestOrphanRouting(t *testing.T) {
	f := newFixture(t, time.Minute)
	ctx := context.Background()
	if err := f.store.SetRouting(ctx, model.Routing{SandboxID: "ghost", NodeID: "node-1", SandboxIP: "10.0.0.9", Port: 8080}); err != nil {
		t.Fatal(err)
	}

	result := f.reconciler.Reconcile(ctx)
	if result.CleanedRoutings != 1 {
		t.Fatalf("result = %+v, want one cleaned routing", result)
	}
	if _, err := f.store.GetRouting(ctx, "ghost"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("routing after cleanup = %v, want ErrNotFound", err)
	}
}

func TestRecreateRouting(t *testing.T) {
	f := newFixture(t, time.Minute)
	f.heartbeat("node-1", []string{"s1"})
	ctx := context.Background()
	if err := f.store.Add(ctx, testSandbox("s1", "node-1", "10.0.0.2", "team-a")); err != nil {
		t.Fatal(err)
	}

	result := f.reconciler.Reconcile(ctx)
	if result.RecreatedRoutings != 1 {
		t.Fatalf("result = %+v, want one recreated routing", result)
	}
	routing, err := f.store.GetRouting(ctx, "s1")
	if err != nil {
		t.Fatalf("routing not recreated: %v", err)
	}
	if routing.Port != 8080 || routing.SandboxIP != "10.0.0.2" {
		t.Fatalf("routing = %+v", routing)
	}
}

type recordingEmitter struct {
	events []events.Event
}

func (r *recordingEmitter) Emit(_ context.Context, event events.Event) {
	r.events = append(r.events, event)
}

func TestExitedSandboxIsMarkedAndQuotaReleased(t *testing.T) {
	f := newFixture(t, time.Minute)
	f.heartbeatExited("node-1", []string{"s1"}, map[string]int32{"s1": 3})
	ctx := context.Background()

	sbx := testSandbox("s1", "node-1", "10.0.0.2", "team-a")
	if err := f.store.Add(ctx, sbx); err != nil {
		t.Fatal(err)
	}
	if err := f.store.SetRouting(ctx, model.Routing{SandboxID: "s1", NodeID: "node-1", NodeAddress: "127.0.0.1:9001", SandboxIP: "10.0.0.2", Port: 8080}); err != nil {
		t.Fatal(err)
	}
	if _, _, err := f.reservations.Reserve(ctx, "team-a", "s1", store.Resources{CPUMillicores: 1000, MemoryMB: 512}, store.Quota{}); err != nil {
		t.Fatal(err)
	}
	emitter := &recordingEmitter{}
	f.reconciler.SetEventEmitter(emitter)

	result := f.reconciler.Reconcile(ctx)
	if result.ExitedSandboxes != 1 {
		t.Fatalf("ExitedSandboxes = %d, want 1", result.ExitedSandboxes)
	}

	got, err := f.store.Get(ctx, "s1")
	if err != nil {
		t.Fatal(err)
	}
	if got.Status != model.SandboxExited {
		t.Fatalf("status = %q, want exited", got.Status)
	}
	if got.ExitCode == nil || *got.ExitCode != 3 {
		t.Fatalf("exit code = %v, want 3", got.ExitCode)
	}
	if got.ExpiresAt == nil || !got.ExpiresAt.After(f.now) {
		t.Fatalf("expires at = %v, want a future expiry", got.ExpiresAt)
	}
	if _, err := f.store.GetRouting(ctx, "s1"); !errors.Is(err, store.ErrNotFound) {
		t.Fatalf("routing after exit = %v, want ErrNotFound", err)
	}
	if len(emitter.events) != 1 || emitter.events[0].Type != events.TypeSandboxExited {
		t.Fatalf("events = %+v, want one sandbox.exited", emitter.events)
	}
	if emitter.events[0].ExitCode == nil || *emitter.events[0].ExitCode != 3 {
		t.Fatalf("event exit code = %v, want 3", emitter.events[0].ExitCode)
	}
}
