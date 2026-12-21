package store

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/alicebob/miniredis/v2"

	"github.com/orosbox/controlplane/internal/model"
)

func testSandbox(id string) model.Sandbox {
	return model.Sandbox{
		ID:            id,
		TemplateID:    "alpine",
		NodeID:        "node-1",
		SandboxIP:     "10.200.0.2",
		CPUMillicores: 1000,
		MemoryMB:      512,
		Status:        model.SandboxRunning,
		CreatedAt:     time.Now().UTC(),
	}
}

func testRouting(id string) model.Routing {
	return model.Routing{
		SandboxID:   id,
		NodeID:      "node-1",
		NodeAddress: "127.0.0.1:19091",
		SandboxIP:   "10.200.0.2",
		Port:        8080,
	}
}

func exerciseStore(t *testing.T, s Store) {
	t.Helper()
	ctx := context.Background()

	if err := s.Add(ctx, testSandbox("s1")); err != nil {
		t.Fatalf("Add: %v", err)
	}
	got, err := s.Get(ctx, "s1")
	if err != nil {
		t.Fatalf("Get: %v", err)
	}
	if got.ID != "s1" || got.SandboxIP != "10.200.0.2" {
		t.Fatalf("Get = %+v", got)
	}

	if err := s.UpdateStatus(ctx, "s1", model.SandboxPaused); err != nil {
		t.Fatalf("UpdateStatus: %v", err)
	}
	got, err = s.Get(ctx, "s1")
	if err != nil {
		t.Fatalf("Get after status update: %v", err)
	}
	if got.Status != model.SandboxPaused {
		t.Fatalf("status = %q, want paused", got.Status)
	}
	if err := s.UpdateStatus(ctx, "missing", model.SandboxPaused); !errors.Is(err, ErrNotFound) {
		t.Fatalf("UpdateStatus missing = %v, want ErrNotFound", err)
	}

	expiresAt := time.Now().Add(10 * time.Minute).UTC()
	if err := s.MarkExited(ctx, "s1", 7, expiresAt); err != nil {
		t.Fatalf("MarkExited: %v", err)
	}
	got, err = s.Get(ctx, "s1")
	if err != nil {
		t.Fatalf("Get after exit: %v", err)
	}
	if got.Status != model.SandboxExited {
		t.Fatalf("status = %q, want exited", got.Status)
	}
	if got.ExitCode == nil || *got.ExitCode != 7 {
		t.Fatalf("exit code = %v, want 7", got.ExitCode)
	}
	if got.ExpiresAt == nil || !got.ExpiresAt.Equal(expiresAt) {
		t.Fatalf("expires at = %v, want %v", got.ExpiresAt, expiresAt)
	}
	if err := s.MarkExited(ctx, "missing", 0, expiresAt); !errors.Is(err, ErrNotFound) {
		t.Fatalf("MarkExited missing = %v, want ErrNotFound", err)
	}

	if err := s.SetRouting(ctx, testRouting("s1")); err != nil {
		t.Fatalf("SetRouting: %v", err)
	}
	routing, err := s.GetRouting(ctx, "s1")
	if err != nil {
		t.Fatalf("GetRouting: %v", err)
	}
	if routing.SandboxIP != "10.200.0.2" || routing.Port != 8080 {
		t.Fatalf("GetRouting = %+v", routing)
	}

	if err := s.Delete(ctx, "s1"); err != nil {
		t.Fatalf("Delete: %v", err)
	}
	if err := s.DeleteRouting(ctx, "s1"); err != nil {
		t.Fatalf("DeleteRouting: %v", err)
	}
	if _, err := s.Get(ctx, "s1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("Get after delete = %v, want ErrNotFound", err)
	}
	if _, err := s.GetRouting(ctx, "s1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("GetRouting after delete = %v, want ErrNotFound", err)
	}
}

func TestMemoryStore(t *testing.T) {
	exerciseStore(t, NewMemory())
}

func TestRedisStore(t *testing.T) {
	server := miniredis.RunT(t)
	store, err := NewRedis(context.Background(), server.Addr())
	if err != nil {
		t.Fatalf("NewRedis: %v", err)
	}
	defer store.Close()
	exerciseStore(t, store)
}
