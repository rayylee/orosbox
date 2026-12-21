package scheduler

import (
	"context"
	"errors"
	"math"

	"go.opentelemetry.io/otel"
	"go.opentelemetry.io/otel/attribute"
	"go.opentelemetry.io/otel/codes"
	"go.opentelemetry.io/otel/trace"
	"math/rand"
	"sync"
	"time"

	"github.com/orosbox/controlplane/internal/noderegistry"
)

var ErrNoCapacity = errors.New("no capacity")

// Request is the resource demand of one sandbox create.
type Request struct {
	CPUMillicores uint32
	MemoryMB      uint64
	TemplateID    string
}

// Scheduler implements best-of-K placement: sample K healthy nodes, filter by
// the request's CPU/memory demand, score by the tighter of CPU and memory
// pressure, and reserve in-flight capacity on the winner. It is intentionally
// per-replica and stateless beyond the shared node registry.
type Scheduler struct {
	registry    *noderegistry.Registry
	k           int
	maxRetries  int
	backoffBase time.Duration
	backoffMax  time.Duration

	rngMu sync.Mutex
	rng   *rand.Rand
}

func New(registry *noderegistry.Registry, k int) *Scheduler {
	if k <= 0 {
		k = 3
	}
	return &Scheduler{
		registry:    registry,
		k:           k,
		maxRetries:  3,
		backoffBase: 10 * time.Millisecond,
		backoffMax:  time.Second,
		rng:         rand.New(rand.NewSource(time.Now().UnixNano())),
	}
}

// Place picks a node and reserves its in-flight capacity. The returned release
// function must be called when the create attempt ends, whether it succeeded or
// failed.
func (s *Scheduler) Place(ctx context.Context, req Request) (*noderegistry.Node, func(), error) {
	ctx, span := otel.Tracer("orosbox/scheduler").Start(
		ctx,
		"scheduler.place",
		trace.WithSpanKind(trace.SpanKindInternal),
		trace.WithAttributes(
			attribute.String("sandbox.template_id", req.TemplateID),
			attribute.Int64("sandbox.cpu_millicores", int64(req.CPUMillicores)),
			attribute.Int64("sandbox.memory_mb", int64(req.MemoryMB)),
		),
	)
	defer span.End()

	for attempt := 0; attempt < s.maxRetries; attempt++ {
		if err := ctx.Err(); err != nil {
			return nil, nil, err
		}

		nodes := s.registry.Healthy()
		if len(nodes) == 0 {
			return nil, nil, ErrNoCapacity
		}

		candidates := s.sample(nodes, s.k)
		var best *noderegistry.Node
		bestScore := math.Inf(1)
		for _, node := range candidates {
			snap := node.Snapshot()
			if !fits(snap, req) {
				continue
			}
			score := score(snap, req)
			if score < bestScore {
				bestScore = score
				best = node
			}
		}

		if best == nil {
			if !s.sleep(ctx, attempt) {
				return nil, nil, ctx.Err()
			}
			continue
		}

		if best.StartIfFits(req.CPUMillicores, req.MemoryMB) {
			span.SetAttributes(
				attribute.String("node.id", best.ID),
				attribute.Int("scheduler.attempts", attempt+1),
			)
			release := func() {
				best.ReleaseInFlight(req.CPUMillicores, req.MemoryMB)
			}
			return best, release, nil
		}

		if !s.sleep(ctx, attempt) {
			return nil, nil, ctx.Err()
		}
	}

	span.SetStatus(codes.Error, "no capacity")
	return nil, nil, ErrNoCapacity
}

func fits(snap noderegistry.NodeSnapshot, req Request) bool {
	if snap.Capacity.CPUMillicores == 0 || snap.Capacity.MemoryMB == 0 {
		return false
	}
	if snap.Allocatable.CPUMillicores < req.CPUMillicores {
		return false
	}
	if snap.Allocatable.MemoryMB < req.MemoryMB {
		return false
	}
	return snap.Allocatable.Sandboxes > 0
}

// score is lower-is-better: the tighter of CPU and memory pressure, with a
// small bonus for nodes that already cache the requested template.
func score(snap noderegistry.NodeSnapshot, req Request) float64 {
	usedCPU := saturatingSubU32(snap.Capacity.CPUMillicores, snap.Allocatable.CPUMillicores)
	usedMem := saturatingSubU64(snap.Capacity.MemoryMB, snap.Allocatable.MemoryMB)

	cpuScore := float64(usedCPU+uint32(snap.InFlightCPU)+req.CPUMillicores) / float64(snap.Capacity.CPUMillicores)
	memScore := float64(usedMem+snap.InFlightMem+req.MemoryMB) / float64(snap.Capacity.MemoryMB)

	result := math.Max(cpuScore, memScore)
	if req.TemplateID != "" {
		if _, ok := snap.Templates[req.TemplateID]; ok {
			result -= 0.1
		}
	}
	return result
}

func (s *Scheduler) sample(nodes []*noderegistry.Node, k int) []*noderegistry.Node {
	if len(nodes) <= k {
		return nodes
	}

	s.rngMu.Lock()
	indices := s.rng.Perm(len(nodes))[:k]
	s.rngMu.Unlock()

	out := make([]*noderegistry.Node, 0, k)
	for _, i := range indices {
		out = append(out, nodes[i])
	}
	return out
}

// sleep waits with full-jitter exponential backoff. It returns false when ctx
// ends first.
func (s *Scheduler) sleep(ctx context.Context, attempt int) bool {
	if s.backoffBase <= 0 {
		return ctx.Err() == nil
	}

	window := s.backoffBase
	for i := 0; i < attempt && window < s.backoffMax; i++ {
		window *= 2
	}
	if window > s.backoffMax {
		window = s.backoffMax
	}

	s.rngMu.Lock()
	delay := time.Duration(s.rng.Int63n(int64(window)))
	s.rngMu.Unlock()

	if delay <= 0 {
		return ctx.Err() == nil
	}

	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return false
	case <-timer.C:
		return true
	}
}

func saturatingSubU32(a, b uint32) uint32 {
	if a < b {
		return 0
	}
	return a - b
}

func saturatingSubU64(a, b uint64) uint64 {
	if a < b {
		return 0
	}
	return a - b
}
