package postgres

import (
	"context"
	"errors"
	"fmt"
	"os"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/model"
)

func TestAuthStore(t *testing.T) {
	dsn := os.Getenv("TEST_POSTGRES_DSN")
	if dsn == "" {
		t.Skip("TEST_POSTGRES_DSN not set")
	}

	ctx := context.Background()
	db, err := New(ctx, dsn, "")
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer db.Close()

	teamID := fmt.Sprintf("team-test-%d", time.Now().UnixNano())
	team := model.Team{ID: teamID, Name: "Test Team", ConcurrencyLimit: 2}
	if err := db.CreateTeam(ctx, team); err != nil {
		t.Fatalf("CreateTeam: %v", err)
	}
	got, err := db.GetTeam(ctx, teamID)
	if err != nil {
		t.Fatalf("GetTeam: %v", err)
	}
	if got.ConcurrencyLimit != 2 {
		t.Fatalf("team = %+v, want limit 2", got)
	}

	apiKey, raw, err := db.CreateAPIKey(ctx, teamID, "ci", []string{"sandbox", "admin"})
	if err != nil {
		t.Fatalf("CreateAPIKey: %v", err)
	}
	if raw == "" || apiKey.TeamID != teamID {
		t.Fatalf("apiKey = %+v raw=%q", apiKey, raw)
	}
	lookedUp, err := db.LookupAPIKey(ctx, raw)
	if err != nil {
		t.Fatalf("LookupAPIKey: %v", err)
	}
	if lookedUp.TeamID != teamID || !containsScope(lookedUp.Scopes, "admin") {
		t.Fatalf("lookedUp = %+v", lookedUp)
	}
	if _, err := db.LookupAPIKey(ctx, "orosbox_invalid"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("LookupAPIKey invalid = %v, want ErrNotFound", err)
	}

	teams, err := db.ListTeams(ctx)
	if err != nil {
		t.Fatalf("ListTeams: %v", err)
	}
	found := false
	for _, item := range teams {
		if item.ID == teamID {
			found = true
		}
	}
	if !found {
		t.Fatalf("ListTeams did not contain %s", teamID)
	}

	bootstrap := "orosbox_bootstrap_test_" + teamID
	if err := db.EnsureAPIKey(ctx, "default", "bootstrap", []string{"admin", "sandbox"}, bootstrap); err != nil {
		t.Fatalf("EnsureAPIKey: %v", err)
	}
	lookedUp, err = db.LookupAPIKey(ctx, bootstrap)
	if err != nil {
		t.Fatalf("LookupAPIKey bootstrap: %v", err)
	}
	if !containsScope(lookedUp.Scopes, "admin") {
		t.Fatalf("bootstrap scopes = %v", lookedUp.Scopes)
	}
}

func containsScope(scopes []string, want string) bool {
	for _, scope := range scopes {
		if scope == want {
			return true
		}
	}
	return false
}
