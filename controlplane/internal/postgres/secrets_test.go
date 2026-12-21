package postgres

import (
	"context"
	"errors"
	"fmt"
	"os"
	"strings"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/secrets"
)

func TestSecrets(t *testing.T) {
	dsn := os.Getenv("TEST_POSTGRES_DSN")
	if dsn == "" {
		t.Skip("TEST_POSTGRES_DSN not set")
	}

	ctx := context.Background()
	db, err := New(ctx, dsn, "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer db.Close()

	teamID := fmt.Sprintf("team-secret-%d", time.Now().UnixNano())
	if err := db.CreateTeam(ctx, model.Team{ID: teamID, Name: teamID}); err != nil {
		t.Fatalf("CreateTeam: %v", err)
	}

	created, err := db.CreateSecret(ctx, teamID, "API_KEY", "super-secret-value")
	if err != nil {
		t.Fatalf("CreateSecret: %v", err)
	}
	if created.TeamID != teamID || created.Name != "API_KEY" {
		t.Fatalf("secret = %+v", created)
	}

	var stored string
	if err := db.pool.QueryRow(ctx, `SELECT value FROM secrets WHERE team_id=$1 AND name='API_KEY'`, teamID).Scan(&stored); err != nil {
		t.Fatalf("read stored secret: %v", err)
	}
	if strings.Contains(stored, "super-secret-value") {
		t.Fatal("secret stored as plaintext")
	}

	listed, err := db.ListSecrets(ctx, teamID)
	if err != nil {
		t.Fatalf("ListSecrets: %v", err)
	}
	if len(listed) != 1 || listed[0].Name != "API_KEY" {
		t.Fatalf("ListSecrets = %+v", listed)
	}

	values, err := db.GetSecretValues(ctx, teamID, []string{"API_KEY"})
	if err != nil {
		t.Fatalf("GetSecretValues: %v", err)
	}
	if values["API_KEY"] != "super-secret-value" {
		t.Fatalf("values = %+v", values)
	}
	if _, err := db.GetSecretValues(ctx, teamID, []string{"MISSING"}); !errors.Is(err, ErrNotFound) {
		t.Fatalf("GetSecretValues missing = %v, want ErrNotFound", err)
	}

	if err := db.DeleteSecret(ctx, teamID, "API_KEY"); err != nil {
		t.Fatalf("DeleteSecret: %v", err)
	}
	if _, err := db.GetSecretValues(ctx, teamID, []string{"API_KEY"}); !errors.Is(err, ErrNotFound) {
		t.Fatalf("GetSecretValues after delete = %v, want ErrNotFound", err)
	}
}

func TestSecretsDisabled(t *testing.T) {
	dsn := os.Getenv("TEST_POSTGRES_DSN")
	if dsn == "" {
		t.Skip("TEST_POSTGRES_DSN not set")
	}
	db, err := New(context.Background(), dsn, "")
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	defer db.Close()
	if _, err := db.CreateSecret(context.Background(), "default", "X", "v"); !errors.Is(err, secrets.ErrDisabled) {
		t.Fatalf("CreateSecret = %v, want ErrDisabled", err)
	}
}
