// Package webhook delivers sandbox lifecycle events to team-registered
// endpoints. Events are queued in-process and delivered asynchronously with
// HMAC-SHA256 signatures and a small number of retries.
package webhook

import (
	"bytes"
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"log/slog"
	"net/http"
	"sync"
	"time"

	"github.com/google/uuid"

	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/metrics"
	"github.com/orosbox/controlplane/internal/model"
)

// Targets resolves the webhook endpoints registered for a team.
type Targets interface {
	WebhookTargets(ctx context.Context, teamID string) ([]model.Webhook, error)
}

const (
	queueSize    = 1024
	maxAttempts  = 3
	deliverRetry = 500 * time.Millisecond
)

// Dispatcher fans lifecycle events out to the team's webhook endpoints.
type Dispatcher struct {
	targets Targets
	client  *http.Client
	queue   chan events.Event
	workers int
	wg      sync.WaitGroup
	metrics *metrics.Metrics
	logger  *slog.Logger

	ctx    context.Context
	cancel context.CancelFunc
}

// NewDispatcher creates a dispatcher with the given worker count.
func NewDispatcher(targets Targets, workers int, m *metrics.Metrics) *Dispatcher {
	if workers <= 0 {
		workers = 4
	}
	ctx, cancel := context.WithCancel(context.Background())
	return &Dispatcher{
		targets: targets,
		client:  &http.Client{Timeout: 5 * time.Second},
		queue:   make(chan events.Event, queueSize),
		workers: workers,
		metrics: m,
		logger:  slog.Default(),
		ctx:     ctx,
		cancel:  cancel,
	}
}

// Start launches the delivery workers. Call Stop to drain and exit.
func (d *Dispatcher) Start(ctx context.Context) {
	d.ctx, d.cancel = context.WithCancel(ctx)
	for i := 0; i < d.workers; i += 1 {
		d.wg.Add(1)
		go d.worker()
	}
}

// Stop cancels in-flight deliveries and waits for the workers to exit.
func (d *Dispatcher) Stop() {
	d.cancel()
	d.wg.Wait()
}

// Emit queues an event. It never blocks the caller; when the queue is full the
// event is dropped and logged.
func (d *Dispatcher) Emit(_ context.Context, event events.Event) {
	if event.Timestamp.IsZero() {
		event.Timestamp = time.Now().UTC()
	}
	select {
	case d.queue <- event:
	case <-d.ctx.Done():
	default:
		d.logger.Warn("webhook queue full, dropping event",
			"event", event.Type, "sandbox_id", event.SandboxID)
	}
}

func (d *Dispatcher) worker() {
	defer d.wg.Done()
	for {
		select {
		case <-d.ctx.Done():
			return
		case event := <-d.queue:
			d.deliver(event)
		}
	}
}

func (d *Dispatcher) deliver(event events.Event) {
	targets, err := d.targets.WebhookTargets(d.ctx, event.TeamID)
	if err != nil {
		d.logger.Error("webhook targets lookup", "team_id", event.TeamID, "err", err)
		return
	}
	if len(targets) == 0 {
		return
	}
	body, err := json.Marshal(event)
	if err != nil {
		d.logger.Error("webhook encode event", "event", event.Type, "err", err)
		return
	}
	for _, target := range targets {
		d.deliverOne(target, event.Type, body)
	}
}

func (d *Dispatcher) deliverOne(target model.Webhook, eventType string, body []byte) {
	timestamp := fmt.Sprintf("%d", time.Now().Unix())
	mac := hmac.New(sha256.New, []byte(target.Secret))
	mac.Write([]byte(timestamp + "." + string(body)))
	signature := "sha256=" + hex.EncodeToString(mac.Sum(nil))
	deliveryID := uuid.NewString()

	var lastErr error
	for attempt := 0; attempt < maxAttempts; attempt += 1 {
		if attempt > 0 {
			select {
			case <-time.After(time.Duration(attempt) * deliverRetry):
			case <-d.ctx.Done():
				return
			}
		}

		req, err := http.NewRequestWithContext(d.ctx, http.MethodPost, target.URL, bytes.NewReader(body))
		if err != nil {
			lastErr = err
			break
		}
		req.Header.Set("Content-Type", "application/json")
		req.Header.Set("X-Orosbox-Event", eventType)
		req.Header.Set("X-Orosbox-Timestamp", timestamp)
		req.Header.Set("X-Orosbox-Signature", signature)
		req.Header.Set("X-Orosbox-Delivery", deliveryID)

		resp, err := d.client.Do(req)
		if err == nil {
			_ = resp.Body.Close()
			if resp.StatusCode >= 200 && resp.StatusCode < 300 {
				if d.metrics != nil {
					d.metrics.WebhookDeliveries.WithLabelValues("success").Inc()
				}
				return
			}
			lastErr = fmt.Errorf("webhook returned %s", resp.Status)
		} else {
			lastErr = err
		}
	}

	if d.metrics != nil {
		d.metrics.WebhookDeliveries.WithLabelValues("failure").Inc()
	}
	d.logger.Warn("webhook delivery failed",
		"webhook_id", target.ID, "event", eventType, "err", lastErr)
}
