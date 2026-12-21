package api

import (
	"context"
	"encoding/json"
	"net/http/httptest"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/nodeclient"
	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/store"
)

func newTestServer(st store.Store, reservations store.ReservationStore) *Server {
	return &Server{
		store:        st,
		clients:      nodeclient.NewPool(),
		registry:     noderegistry.New(time.Minute),
		reservations: reservations,
		events:       events.Noop{},
		authMode:     "none",
	}
}

func TestSweepExpiredDeletesOnlyExpired(t *testing.T) {
	ctx := context.Background()
	st := store.NewMemory()
	srv := newTestServer(st, store.NewMemoryReservation())

	past := time.Now().Add(-time.Minute).UTC()
	future := time.Now().Add(time.Hour).UTC()
	sandboxes := []model.Sandbox{
		{ID: "expired", TeamID: "team-a", Status: model.SandboxRunning, ExpiresAt: &past, CreatedAt: past},
		{ID: "live", TeamID: "team-a", Status: model.SandboxRunning, ExpiresAt: &future, CreatedAt: past},
		{ID: "no-ttl", TeamID: "team-a", Status: model.SandboxRunning, CreatedAt: past},
	}
	for _, sbx := range sandboxes {
		if err := st.Add(ctx, sbx); err != nil {
			t.Fatal(err)
		}
	}

	srv.sweepExpired(ctx)

	if _, err := st.Get(ctx, "expired"); err == nil {
		t.Fatal("expired sandbox was not deleted")
	}
	for _, id := range []string{"live", "no-ttl"} {
		if _, err := st.Get(ctx, id); err != nil {
			t.Fatalf("sandbox %s should still exist: %v", id, err)
		}
	}
}

func TestHandleListSandboxesFiltersByTeamAndSortsNewestFirst(t *testing.T) {
	ctx := context.Background()
	st := store.NewMemory()
	srv := newTestServer(st, store.NewMemoryReservation())

	base := time.Now().Add(-time.Hour).UTC()
	sandboxes := []model.Sandbox{
		{ID: "old", TeamID: "team-a", Status: model.SandboxRunning, CreatedAt: base},
		{ID: "new", TeamID: "team-a", Status: model.SandboxRunning, CreatedAt: base.Add(time.Minute)},
		{ID: "other", TeamID: "team-b", Status: model.SandboxRunning, CreatedAt: base.Add(time.Minute)},
	}
	for _, sbx := range sandboxes {
		if err := st.Add(ctx, sbx); err != nil {
			t.Fatal(err)
		}
	}

	req := httptest.NewRequest("GET", "/v1/sandboxes", nil)
	req.Header.Set("X-Team-ID", "team-a")
	rec := httptest.NewRecorder()
	srv.handleListSandboxes(rec, req)

	if rec.Code != 200 {
		t.Fatalf("status = %d, body = %s", rec.Code, rec.Body.String())
	}
	var got []model.Sandbox
	if err := json.Unmarshal(rec.Body.Bytes(), &got); err != nil {
		t.Fatal(err)
	}
	if len(got) != 2 {
		t.Fatalf("len = %d, want 2: %+v", len(got), got)
	}
	if got[0].ID != "new" || got[1].ID != "old" {
		t.Fatalf("order = [%s, %s], want newest first", got[0].ID, got[1].ID)
	}
}
