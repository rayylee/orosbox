// Package events defines the lifecycle events emitted by the control plane.
package events

import (
	"context"
	"time"
)

// Lifecycle event types delivered to webhooks.
const (
	TypeSandboxCreated = "sandbox.created"
	TypeSandboxExited  = "sandbox.exited"
	TypeSandboxExpired = "sandbox.expired"
	TypeSandboxDeleted = "sandbox.deleted"
)

// Event is one sandbox lifecycle occurrence.
type Event struct {
	Type      string    `json:"type"`
	TeamID    string    `json:"team_id"`
	SandboxID string    `json:"sandbox_id"`
	NodeID    string    `json:"node_id,omitempty"`
	Template  string    `json:"template_id,omitempty"`
	Status    string    `json:"status,omitempty"`
	ExitCode  *int32    `json:"exit_code,omitempty"`
	Timestamp time.Time `json:"timestamp"`
}

// Emitter delivers events. Implementations must be safe for concurrent use
// and must not block the caller; delivery happens asynchronously.
type Emitter interface {
	Emit(ctx context.Context, event Event)
}

// Noop drops every event. It is the default when webhooks are disabled.
type Noop struct{}

// Emit implements Emitter.
func (Noop) Emit(context.Context, Event) {}
