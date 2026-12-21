package store

import (
	"context"
	"errors"
	"sync"
	"time"

	"github.com/orosbox/controlplane/internal/model"
)

// ErrNotFound is returned when a sandbox or routing record does not exist.
var ErrNotFound = errors.New("not found")

// Store is the running-state store. Redis is the multi-replica backend;
// MemoryStore is the single-process default and test backend.
type Store interface {
	Add(ctx context.Context, sandbox model.Sandbox) error
	Get(ctx context.Context, id string) (model.Sandbox, error)
	Delete(ctx context.Context, id string) error
	List(ctx context.Context) ([]model.Sandbox, error)
	UpdateStatus(ctx context.Context, id string, status model.SandboxStatus) error
	// MarkExited records the init process exit code and the expiry that
	// controls how long the dead sandbox stays inspectable.
	MarkExited(ctx context.Context, id string, exitCode int32, expiresAt time.Time) error

	SetRouting(ctx context.Context, routing model.Routing) error
	GetRouting(ctx context.Context, id string) (model.Routing, error)
	DeleteRouting(ctx context.Context, id string) error
	ListRouting(ctx context.Context) ([]model.Routing, error)
}

// MemoryStore keeps sandboxes and routing records in process memory.
type MemoryStore struct {
	mu       sync.RWMutex
	items    map[string]model.Sandbox
	routings map[string]model.Routing
}

func NewMemory() *MemoryStore {
	return &MemoryStore{
		items:    make(map[string]model.Sandbox),
		routings: make(map[string]model.Routing),
	}
}

func (s *MemoryStore) Add(_ context.Context, sandbox model.Sandbox) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.items[sandbox.ID] = sandbox
	return nil
}

func (s *MemoryStore) Get(_ context.Context, id string) (model.Sandbox, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	sandbox, ok := s.items[id]
	if !ok {
		return model.Sandbox{}, ErrNotFound
	}
	return sandbox, nil
}

func (s *MemoryStore) Delete(_ context.Context, id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.items, id)
	return nil
}

func (s *MemoryStore) List(_ context.Context) ([]model.Sandbox, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]model.Sandbox, 0, len(s.items))
	for _, sandbox := range s.items {
		out = append(out, sandbox)
	}
	return out, nil
}

func (s *MemoryStore) UpdateStatus(_ context.Context, id string, status model.SandboxStatus) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	sandbox, ok := s.items[id]
	if !ok {
		return ErrNotFound
	}
	sandbox.Status = status
	s.items[id] = sandbox
	return nil
}

func (s *MemoryStore) MarkExited(_ context.Context, id string, exitCode int32, expiresAt time.Time) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	sandbox, ok := s.items[id]
	if !ok {
		return ErrNotFound
	}
	sandbox.Status = model.SandboxExited
	sandbox.ExitCode = &exitCode
	sandbox.ExpiresAt = &expiresAt
	s.items[id] = sandbox
	return nil
}

func (s *MemoryStore) SetRouting(_ context.Context, routing model.Routing) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	s.routings[routing.SandboxID] = routing
	return nil
}

func (s *MemoryStore) GetRouting(_ context.Context, id string) (model.Routing, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	routing, ok := s.routings[id]
	if !ok {
		return model.Routing{}, ErrNotFound
	}
	return routing, nil
}

func (s *MemoryStore) DeleteRouting(_ context.Context, id string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	delete(s.routings, id)
	return nil
}

func (s *MemoryStore) ListRouting(_ context.Context) ([]model.Routing, error) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]model.Routing, 0, len(s.routings))
	for _, routing := range s.routings {
		out = append(out, routing)
	}
	return out, nil
}
