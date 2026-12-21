package reconcile

import (
	"context"
	"errors"
	"log/slog"
	"time"

	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/metrics"
	"github.com/orosbox/controlplane/internal/model"
	"github.com/orosbox/controlplane/internal/noderegistry"
	"github.com/orosbox/controlplane/internal/store"
)

// Result is a summary of one reconcile pass.
type Result struct {
	Sandboxes         int
	Routings          int
	ExitedSandboxes   int
	CleanedSandboxes  int
	CleanedRoutings   int
	RecreatedRoutings int
}

// Reconciler compares the desired state (sandbox/routing records) with the
// node-reported state (heartbeat sandbox IDs) and repairs drift.
type Reconciler struct {
	store        store.Store
	registry     *noderegistry.Registry
	reservations store.ReservationStore
	ingressPort  int
	interval     time.Duration
	grace        time.Duration
	now          func() time.Time
	missing      map[string]time.Time
	logger       *slog.Logger
	metrics      *metrics.Metrics
	events       events.Emitter
	exitedTTL    time.Duration
}

func New(
	st store.Store,
	registry *noderegistry.Registry,
	reservations store.ReservationStore,
	ingressPort int,
	interval time.Duration,
	grace time.Duration,
	metrics *metrics.Metrics,
) *Reconciler {
	return &Reconciler{
		store:        st,
		registry:     registry,
		reservations: reservations,
		ingressPort:  ingressPort,
		interval:     interval,
		grace:        grace,
		now:          time.Now,
		missing:      make(map[string]time.Time),
		logger:       slog.Default(),
		metrics:      metrics,
		events:       events.Noop{},
		exitedTTL:    10 * time.Minute,
	}
}

// SetClock is used by tests.
func (r *Reconciler) SetClock(now func() time.Time) {
	r.now = now
}

// SetLogger overrides the default logger.
func (r *Reconciler) SetLogger(logger *slog.Logger) {
	r.logger = logger
}

// SetEventEmitter routes lifecycle events to webhooks.
func (r *Reconciler) SetEventEmitter(emitter events.Emitter) {
	if emitter != nil {
		r.events = emitter
	}
}

// SetExitedTTL controls how long an exited sandbox stays inspectable before
// the TTL reaper deletes it.
func (r *Reconciler) SetExitedTTL(ttl time.Duration) {
	if ttl > 0 {
		r.exitedTTL = ttl
	}
}

// Run reconciles until ctx is cancelled.
func (r *Reconciler) Run(ctx context.Context) {
	ticker := time.NewTicker(r.interval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			result := r.Reconcile(ctx)
			r.logger.Info("reconcile",
				"sandboxes", result.Sandboxes,
				"routings", result.Routings,
				"exited_sandboxes", result.ExitedSandboxes,
				"cleaned_sandboxes", result.CleanedSandboxes,
				"cleaned_routings", result.CleanedRoutings,
				"recreated_routings", result.RecreatedRoutings,
			)
		}
	}
}

// Reconcile performs one pass.
func (r *Reconciler) Reconcile(ctx context.Context) Result {
	var result Result
	if r.metrics != nil {
		r.metrics.ReconcilePasses.Inc()
	}

	sandboxes, err := r.store.List(ctx)
	if err != nil {
		r.logger.Error("reconcile list sandboxes", "err", err)
		return result
	}
	routings, err := r.store.ListRouting(ctx)
	if err != nil {
		r.logger.Error("reconcile list routings", "err", err)
		return result
	}
	result.Sandboxes = len(sandboxes)
	result.Routings = len(routings)

	byID := make(map[string]model.Sandbox, len(sandboxes))
	for _, sandbox := range sandboxes {
		byID[sandbox.ID] = sandbox
	}

	// A routing record without a sandbox record is an orphan.
	for _, routing := range routings {
		if _, ok := byID[routing.SandboxID]; !ok {
			if err := r.store.DeleteRouting(ctx, routing.SandboxID); err != nil {
				r.logger.Error("reconcile delete orphan routing", "sandbox_id", routing.SandboxID, "err", err)
				continue
			}
			result.CleanedRoutings++
		}
	}

	now := r.now()
	for _, sandbox := range sandboxes {
		node, ok := r.registry.Get(sandbox.NodeID)
		if !ok {
			if r.markMissing(sandbox.ID, now) {
				r.cleanup(ctx, sandbox, "node missing")
				result.CleanedSandboxes++
			}
			continue
		}

		snap := node.Snapshot()
		// An older node agent does not report per-sandbox state; skip the
		// per-sandbox check unless it explicitly says it does.
		if snap.ReportsSandboxIDs {
			if _, running := snap.SandboxIDs[sandbox.ID]; !running {
				if r.markMissing(sandbox.ID, now) {
					r.cleanup(ctx, sandbox, "sandbox missing on node")
					result.CleanedSandboxes++
				}
				continue
			}
		}
		delete(r.missing, sandbox.ID)

		// Propagate the init process exit reported by the node heartbeat.
		if code, exited := snap.Exited[sandbox.ID]; exited && sandbox.Status != model.SandboxExited {
			if err := r.markExited(ctx, sandbox, code); err != nil {
				r.logger.Error("reconcile mark exited", "sandbox_id", sandbox.ID, "err", err)
				continue
			}
			result.ExitedSandboxes++
			continue
		}

		// Recreate a missing routing record when the sandbox is still healthy.
		if _, err := r.store.GetRouting(ctx, sandbox.ID); errors.Is(err, store.ErrNotFound) && sandbox.SandboxIP != "" {
			routing := model.Routing{
				SandboxID:   sandbox.ID,
				NodeID:      sandbox.NodeID,
				NodeAddress: snap.Address,
				SandboxIP:   sandbox.SandboxIP,
				Port:        r.ingressPort,
			}
			if err := r.store.SetRouting(ctx, routing); err != nil {
				r.logger.Error("reconcile recreate routing", "sandbox_id", sandbox.ID, "err", err)
				continue
			}
			result.RecreatedRoutings++
		}
	}

	// Drop missing markers for sandboxes that no longer exist.
	for id := range r.missing {
		if _, ok := byID[id]; !ok {
			delete(r.missing, id)
		}
	}
	if r.metrics != nil {
		r.metrics.SandboxesExited.Add(float64(result.ExitedSandboxes))
		r.metrics.ReconcileCleanedSandboxes.Add(float64(result.CleanedSandboxes))
		r.metrics.ReconcileCleanedRoutings.Add(float64(result.CleanedRoutings))
		r.metrics.ReconcileRecreatedRoutings.Add(float64(result.RecreatedRoutings))
	}
	return result
}

func (r *Reconciler) markExited(ctx context.Context, sandbox model.Sandbox, code int32) error {
	expiresAt := r.now().Add(r.exitedTTL).UTC()
	if sandbox.ExpiresAt != nil && sandbox.ExpiresAt.Before(expiresAt) {
		expiresAt = *sandbox.ExpiresAt
	}
	if err := r.store.MarkExited(ctx, sandbox.ID, code, expiresAt); err != nil {
		return err
	}
	// A dead sandbox has no ingress; drop the route so the proxy stops
	// forwarding to it.
	_ = r.store.DeleteRouting(ctx, sandbox.ID)
	if r.reservations != nil && sandbox.TeamID != "" {
		_ = r.reservations.DeleteSandbox(ctx, sandbox.TeamID, sandbox.ID)
	}
	if r.events != nil {
		r.events.Emit(ctx, events.Event{
			Type:      events.TypeSandboxExited,
			TeamID:    sandbox.TeamID,
			SandboxID: sandbox.ID,
			NodeID:    sandbox.NodeID,
			Template:  sandbox.TemplateID,
			Status:    string(model.SandboxExited),
			ExitCode:  &code,
			Timestamp: r.now().UTC(),
		})
	}
	r.logger.Info("sandbox exited", "sandbox_id", sandbox.ID, "exit_code", code)
	return nil
}

func (r *Reconciler) markMissing(id string, now time.Time) bool {
	since, ok := r.missing[id]
	if !ok {
		r.missing[id] = now
		return false
	}
	return now.Sub(since) >= r.grace
}

func (r *Reconciler) cleanup(ctx context.Context, sandbox model.Sandbox, reason string) {
	_ = r.store.Delete(ctx, sandbox.ID)
	_ = r.store.DeleteRouting(ctx, sandbox.ID)
	if r.reservations != nil && sandbox.TeamID != "" {
		_ = r.reservations.DeleteSandbox(ctx, sandbox.TeamID, sandbox.ID)
	}
	delete(r.missing, sandbox.ID)
	r.logger.Info("reconcile cleaned sandbox",
		"sandbox_id", sandbox.ID,
		"node_id", sandbox.NodeID,
		"reason", reason,
	)
}
