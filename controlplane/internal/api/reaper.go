package api

import (
	"context"
	"log/slog"
	"time"

	"github.com/orosbox/controlplane/internal/events"
)

// RunReaper deletes sandboxes whose ExpiresAt has passed. It runs until ctx
// is cancelled.
func (s *Server) RunReaper(ctx context.Context, interval time.Duration) {
	if interval <= 0 {
		return
	}
	ticker := time.NewTicker(interval)
	defer ticker.Stop()
	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			s.sweepExpired(ctx)
		}
	}
}

// sweepExpired deletes expired sandboxes and emits sandbox.expired. It is
// exported for tests.
func (s *Server) sweepExpired(ctx context.Context) {
	sandboxes, err := s.store.List(ctx)
	if err != nil {
		slog.Error("ttl reaper list sandboxes", "err", err)
		return
	}
	now := time.Now().UTC()
	for _, sbx := range sandboxes {
		if sbx.ExpiresAt == nil || now.Before(*sbx.ExpiresAt) {
			continue
		}
		if err := s.deleteSandbox(ctx, sbx, events.TypeSandboxExpired, ""); err != nil {
			slog.Error("ttl reaper delete sandbox", "sandbox_id", sbx.ID, "err", err)
			continue
		}
		if s.metrics != nil {
			s.metrics.SandboxesExpired.Inc()
		}
		slog.Info("sandbox expired", "sandbox_id", sbx.ID, "team_id", sbx.TeamID)
	}
}
