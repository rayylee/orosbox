package webhook

import (
	"context"
	"crypto/hmac"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"sync"
	"testing"
	"time"

	"github.com/orosbox/controlplane/internal/events"
	"github.com/orosbox/controlplane/internal/model"
)

type fakeTargets struct {
	mu        sync.Mutex
	webhooks  []model.Webhook
	lookupErr error
}

func (f *fakeTargets) WebhookTargets(_ context.Context, _ string) ([]model.Webhook, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return append([]model.Webhook(nil), f.webhooks...), f.lookupErr
}

func TestDeliversSignedEvent(t *testing.T) {
	const secret = "test-secret"
	received := make(chan []byte, 1)
	headers := make(chan http.Header, 1)

	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		body, _ := io.ReadAll(r.Body)
		headers <- r.Header.Clone()
		received <- body
		w.WriteHeader(http.StatusOK)
	}))
	defer server.Close()

	targets := &fakeTargets{webhooks: []model.Webhook{
		{ID: "wh-1", TeamID: "team-a", URL: server.URL, Secret: secret},
	}}
	dispatcher := NewDispatcher(targets, 1, nil)
	dispatcher.Start(context.Background())
	defer dispatcher.Stop()

	dispatcher.Emit(context.Background(), events.Event{
		Type:      events.TypeSandboxCreated,
		TeamID:    "team-a",
		SandboxID: "s1",
		Timestamp: time.Now().UTC(),
	})

	var body []byte
	select {
	case body = <-received:
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for delivery")
	}
	header := <-headers

	var event events.Event
	if err := json.Unmarshal(body, &event); err != nil {
		t.Fatalf("decode body: %v", err)
	}
	if event.Type != events.TypeSandboxCreated || event.SandboxID != "s1" {
		t.Fatalf("event = %+v", event)
	}

	timestamp := header.Get("X-Orosbox-Timestamp")
	mac := hmac.New(sha256.New, []byte(secret))
	mac.Write([]byte(timestamp + "." + string(body)))
	want := "sha256=" + hex.EncodeToString(mac.Sum(nil))
	if got := header.Get("X-Orosbox-Signature"); got != want {
		t.Fatalf("signature = %q, want %q", got, want)
	}
	if got := header.Get("X-Orosbox-Event"); got != events.TypeSandboxCreated {
		t.Fatalf("event header = %q", got)
	}
}

func TestRetriesUntilSuccess(t *testing.T) {
	var mu sync.Mutex
	attempts := 0
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, _ *http.Request) {
		mu.Lock()
		attempts++
		count := attempts
		mu.Unlock()
		if count < 3 {
			w.WriteHeader(http.StatusInternalServerError)
			return
		}
		w.WriteHeader(http.StatusOK)
	}))
	defer server.Close()

	targets := &fakeTargets{webhooks: []model.Webhook{
		{ID: "wh-1", TeamID: "team-a", URL: server.URL, Secret: "secret"},
	}}
	dispatcher := NewDispatcher(targets, 1, nil)
	dispatcher.Start(context.Background())
	defer dispatcher.Stop()

	dispatcher.Emit(context.Background(), events.Event{
		Type:      events.TypeSandboxDeleted,
		TeamID:    "team-a",
		SandboxID: "s1",
	})

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		mu.Lock()
		count := attempts
		mu.Unlock()
		if count == 3 {
			return
		}
		time.Sleep(10 * time.Millisecond)
	}
	mu.Lock()
	defer mu.Unlock()
	t.Fatalf("attempts = %d, want 3", attempts)
}
