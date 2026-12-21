package noderegistry

import (
	"context"
	"sync"
	"time"
)

type Status string

const (
	StatusHealthy   Status = "healthy"
	StatusDraining  Status = "draining"
	StatusNotReady  Status = "not_ready"
	StatusUnhealthy Status = "unhealthy"
)

type Capacity struct {
	CPUMillicores        uint32
	MemoryMB             uint64
	MaxSandboxes         uint32
	MaxConcurrentCreates uint32
}

type Allocatable struct {
	CPUMillicores     uint32
	MemoryMB          uint64
	Sandboxes         uint32
	ConcurrentCreates uint32
}

// NodeSnapshot is an immutable view of the fields the scheduler and API read.
type NodeSnapshot struct {
	ID                  string
	Address             string
	Status              Status
	Labels              map[string]string
	Templates           map[string]struct{}
	SandboxIDs          map[string]struct{}
	Exited              map[string]int32
	ReportsSandboxIDs   bool
	Capacity            Capacity
	Allocatable         Allocatable
	SandboxesRunning    uint64
	NodeInFlightCreates uint64
	InFlightCPU         uint64
	InFlightMem         uint64
	InFlightSandboxes   uint32
}

// Node is the control-plane view of one data-plane node. Status and
// LastHeartbeat are registry-owned and guarded by the registry lock; the
// remaining fields are guarded by mu and written by heartbeat/register.
type Node struct {
	ID            string
	Status        Status
	LastHeartbeat time.Time

	mu                  sync.Mutex
	address             string
	labels              map[string]string
	templates           map[string]struct{}
	sandboxIDs          map[string]struct{}
	exited              map[string]int32
	reportsSandboxIDs   bool
	capacity            Capacity
	allocatable         Allocatable
	sandboxesRunning    uint64
	nodeInFlightCreates uint64
	inFlightCPU         uint64
	inFlightMem         uint64
	inFlightSandboxes   uint32
}

// Snapshot returns a copy of the scheduler-facing fields.
func (n *Node) Snapshot() NodeSnapshot {
	n.mu.Lock()
	defer n.mu.Unlock()

	return NodeSnapshot{
		ID:                  n.ID,
		Address:             n.address,
		Labels:              copyLabels(n.labels),
		Templates:           copyTemplates(n.templates),
		SandboxIDs:          copyStringSet(n.sandboxIDs),
		Exited:              copyInt32Map(n.exited),
		ReportsSandboxIDs:   n.reportsSandboxIDs,
		Capacity:            n.capacity,
		Allocatable:         n.allocatable,
		SandboxesRunning:    n.sandboxesRunning,
		NodeInFlightCreates: n.nodeInFlightCreates,
		InFlightCPU:         n.inFlightCPU,
		InFlightMem:         n.inFlightMem,
		InFlightSandboxes:   n.inFlightSandboxes,
	}
}

// StartIfFits reserves req against the node's allocatable capacity. It is
// atomic per node so concurrent placements on this replica see each other's
// in-flight reservations.
func (n *Node) StartIfFits(cpu uint32, mem uint64) bool {
	n.mu.Lock()
	defer n.mu.Unlock()

	if n.allocatable.CPUMillicores < uint32(n.inFlightCPU)+cpu {
		return false
	}
	if n.allocatable.MemoryMB < n.inFlightMem+mem {
		return false
	}
	if n.allocatable.Sandboxes <= n.inFlightSandboxes {
		return false
	}

	n.inFlightCPU += uint64(cpu)
	n.inFlightMem += mem
	n.inFlightSandboxes++

	return true
}

// ReleaseInFlight returns a reservation taken by StartIfFits.
func (n *Node) ReleaseInFlight(cpu uint32, mem uint64) {
	n.mu.Lock()
	defer n.mu.Unlock()

	if n.inFlightCPU >= uint64(cpu) {
		n.inFlightCPU -= uint64(cpu)
	} else {
		n.inFlightCPU = 0
	}
	if n.inFlightMem >= mem {
		n.inFlightMem -= mem
	} else {
		n.inFlightMem = 0
	}
	if n.inFlightSandboxes > 0 {
		n.inFlightSandboxes--
	}
}

func (n *Node) HasTemplate(id string) bool {
	if id == "" {
		return false
	}
	n.mu.Lock()
	defer n.mu.Unlock()
	_, ok := n.templates[id]
	return ok
}

func (n *Node) setStatus(status Status, at time.Time) {
	n.Status = status
	n.LastHeartbeat = at
}

type Registry struct {
	mu    sync.RWMutex
	nodes map[string]*Node
	ttl   time.Duration
	now   func() time.Time
}

func New(ttl time.Duration) *Registry {
	return &Registry{
		nodes: make(map[string]*Node),
		ttl:   ttl,
		now:   time.Now,
	}
}

// SetClock is used by tests.
func (r *Registry) SetClock(now func() time.Time) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.now = now
}

func (r *Registry) TTL() time.Duration { return r.ttl }

func (r *Registry) Register(id, address string, cap Capacity, labels map[string]string, templates []string) *Node {
	r.mu.Lock()
	defer r.mu.Unlock()

	n, ok := r.nodes[id]
	if !ok {
		n = &Node{ID: id}
		r.nodes[id] = n
	}

	n.mu.Lock()
	n.address = address
	n.capacity = cap
	n.labels = copyLabels(labels)
	n.templates = templateSet(templates)
	n.sandboxIDs = map[string]struct{}{}
	n.reportsSandboxIDs = false
	// A re-register after a control-plane restart has no fresh allocatable
	// sample yet; start from capacity and let the first heartbeat correct it.
	n.allocatable = Allocatable{
		CPUMillicores:     cap.CPUMillicores,
		MemoryMB:          cap.MemoryMB,
		Sandboxes:         cap.MaxSandboxes,
		ConcurrentCreates: cap.MaxConcurrentCreates,
	}
	n.mu.Unlock()

	n.setStatus(StatusHealthy, r.now())
	return n
}

func (r *Registry) Heartbeat(id, address string, status Status, cap Capacity, alloc Allocatable, running uint64, inFlight uint64, templates []string, sandboxIDs []string, reportsSandboxIDs bool, exited map[string]int32) (*Node, bool) {
	r.mu.Lock()
	defer r.mu.Unlock()

	n, ok := r.nodes[id]
	if !ok {
		// Tolerate a control-plane restart: create the node from the
		// heartbeat. The heartbeat carries the address, so creates can be
		// dispatched as soon as the node is seen.
		n = &Node{ID: id}
		r.nodes[id] = n
	}

	n.mu.Lock()
	if address != "" {
		n.address = address
	}
	n.capacity = cap
	n.allocatable = alloc
	n.sandboxesRunning = running
	n.nodeInFlightCreates = inFlight
	n.templates = templateSet(templates)
	n.sandboxIDs = stringSet(sandboxIDs)
	n.exited = copyInt32Map(exited)
	n.reportsSandboxIDs = reportsSandboxIDs
	n.mu.Unlock()

	n.setStatus(status, r.now())
	return n, true
}

func (r *Registry) Get(id string) (*Node, bool) {
	r.mu.RLock()
	defer r.mu.RUnlock()
	n, ok := r.nodes[id]
	return n, ok
}

func (r *Registry) List() []*Node {
	r.mu.RLock()
	defer r.mu.RUnlock()

	out := make([]*Node, 0, len(r.nodes))
	for _, n := range r.nodes {
		out = append(out, n)
	}
	return out
}

// ListInfo returns immutable snapshots for the API.
func (r *Registry) ListInfo() []NodeSnapshot {
	r.mu.RLock()
	defer r.mu.RUnlock()

	out := make([]NodeSnapshot, 0, len(r.nodes))
	for _, n := range r.nodes {
		snapshot := n.Snapshot()
		// Status is registry-owned; read it under the registry lock.
		snapshot.Status = n.Status
		out = append(out, snapshot)
	}
	return out
}

// Healthy returns nodes that report healthy and have a fresh heartbeat.
func (r *Registry) Healthy() []*Node {
	now := r.now()
	r.mu.RLock()
	defer r.mu.RUnlock()

	out := make([]*Node, 0, len(r.nodes))
	for _, n := range r.nodes {
		if n.Status == StatusHealthy && now.Sub(n.LastHeartbeat) <= r.ttl {
			out = append(out, n)
		}
	}
	return out
}

// Expire drops nodes whose heartbeat is older than the TTL.
func (r *Registry) Expire() int {
	now := r.now()
	r.mu.Lock()
	defer r.mu.Unlock()

	removed := 0
	for id, n := range r.nodes {
		if now.Sub(n.LastHeartbeat) > r.ttl {
			delete(r.nodes, id)
			removed++
		}
	}
	return removed
}

// Run expires stale nodes until ctx is cancelled.
func (r *Registry) Run(ctx context.Context, interval time.Duration) {
	ticker := time.NewTicker(interval)
	defer ticker.Stop()

	for {
		select {
		case <-ctx.Done():
			return
		case <-ticker.C:
			r.Expire()
		}
	}
}

func copyLabels(in map[string]string) map[string]string {
	if len(in) == 0 {
		return map[string]string{}
	}
	out := make(map[string]string, len(in))
	for k, v := range in {
		out[k] = v
	}
	return out
}

func templateSet(in []string) map[string]struct{} {
	out := make(map[string]struct{}, len(in))
	for _, id := range in {
		if id != "" {
			out[id] = struct{}{}
		}
	}
	return out
}

func copyTemplates(in map[string]struct{}) map[string]struct{} {
	out := make(map[string]struct{}, len(in))
	for id := range in {
		out[id] = struct{}{}
	}
	return out
}

func stringSet(in []string) map[string]struct{} {
	out := make(map[string]struct{}, len(in))
	for _, id := range in {
		if id != "" {
			out[id] = struct{}{}
		}
	}
	return out
}

func copyInt32Map(in map[string]int32) map[string]int32 {
	if in == nil {
		return nil
	}
	out := make(map[string]int32, len(in))
	for key, value := range in {
		out[key] = value
	}
	return out
}

func copyStringSet(in map[string]struct{}) map[string]struct{} {
	out := make(map[string]struct{}, len(in))
	for id := range in {
		out[id] = struct{}{}
	}
	return out
}
