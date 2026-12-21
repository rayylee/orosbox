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

func TestWebhookStore(t *testing.T) {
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

	teamID := fmt.Sprintf("team-webhook-%d", time.Now().UnixNano())
	if err := db.CreateTeam(ctx, model.Team{ID: teamID, Name: "Webhook Team"}); err != nil {
		t.Fatalf("CreateTeam: %v", err)
	}

	webhook, err := db.CreateWebhook(ctx, teamID, "https://example.com/hook")
	if err != nil {
		t.Fatalf("CreateWebhook: %v", err)
	}
	if webhook.ID == "" || webhook.Secret == "" || webhook.URL != "https://example.com/hook" {
		t.Fatalf("webhook = %+v", webhook)
	}

	listed, err := db.ListWebhooks(ctx, teamID)
	if err != nil {
		t.Fatalf("ListWebhooks: %v", err)
	}
	if len(listed) != 1 || listed[0].ID != webhook.ID {
		t.Fatalf("listed = %+v", listed)
	}
	if listed[0].Secret != "" {
		t.Fatalf("list leaked secret: %q", listed[0].Secret)
	}

	targets, err := db.WebhookTargets(ctx, teamID)
	if err != nil {
		t.Fatalf("WebhookTargets: %v", err)
	}
	if len(targets) != 1 || targets[0].Secret != webhook.Secret {
		t.Fatalf("targets = %+v", targets)
	}

	if err := db.DeleteWebhook(ctx, teamID, webhook.ID); err != nil {
		t.Fatalf("DeleteWebhook: %v", err)
	}
	if err := db.DeleteWebhook(ctx, teamID, webhook.ID); !errors.Is(err, ErrNotFound) {
		t.Fatalf("second delete = %v, want ErrNotFound", err)
	}
}
