package postgres

import (
	"context"
	"errors"
	"os"
	"testing"
)

func TestTemplatesAndAudit(t *testing.T) {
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

	template, err := db.GetTemplate(ctx, "alpine")
	if err != nil {
		t.Fatalf("GetTemplate alpine: %v", err)
	}
	if template.ID != "alpine" || template.Image == "" {
		t.Fatalf("template = %+v", template)
	}

	if _, err := db.GetTemplate(ctx, "does-not-exist"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("GetTemplate missing = %v, want ErrNotFound", err)
	}

	if err := db.Audit(ctx, "create", "sandbox-1", "node-1", map[string]any{"k": "v"}); err != nil {
		t.Fatalf("Audit: %v", err)
	}
}
