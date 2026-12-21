package store

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync"
	"time"

	"github.com/redis/go-redis/v9"
)

// Resources is the resource demand of one sandbox create.
type Resources struct {
	CPUMillicores uint32
	MemoryMB      uint64
}

// Quota is a team's concurrency and resource limits. Zero means unlimited.
type Quota struct {
	Concurrency   int
	CPUMillicores uint32
	MemoryMB      uint64
}

type ReservationResult int

const (
	ReservationReserved ReservationResult = iota
	ReservationWait
	ReservationDone
	ReservationQuota
)

// ReservationStore coordinates concurrent creates, idempotency keys, and
// per-team concurrency/CPU/memory quotas.
type ReservationStore interface {
	Reserve(ctx context.Context, teamID, sandboxID string, resources Resources, quota Quota) (ReservationResult, string, error)
	WaitForStart(ctx context.Context, teamID, sandboxID string) (string, error)
	FinishStart(ctx context.Context, teamID, sandboxID, result string, ok bool, resources Resources) error
	Release(ctx context.Context, teamID, sandboxID string) error

	GetIdempotency(ctx context.Context, teamID, key string) (string, error)
	SetIdempotency(ctx context.Context, teamID, key, sandboxID string) (string, error)
	DeleteIdempotency(ctx context.Context, teamID, key string) error

	DeleteSandbox(ctx context.Context, teamID, sandboxID string) error
}

func ParseReservationResult(result string) (string, error) {
	switch {
	case strings.HasPrefix(result, "ok:"):
		return strings.TrimPrefix(result, "ok:"), nil
	case strings.HasPrefix(result, "err:"):
		return "", errors.New(strings.TrimPrefix(result, "err:"))
	default:
		return "", fmt.Errorf("unexpected reservation result: %q", result)
	}
}

// MemoryReservation is the single-process reservation store.
type MemoryReservation struct {
	mu               sync.Mutex
	results          map[string]string
	pending          map[string]map[string]time.Time
	pendingResources map[string]map[string]Resources
	running          map[string]map[string]struct{}
	runningResources map[string]map[string]Resources
	idempotency      map[string]string
	staleTTL         time.Duration
}

func NewMemoryReservation() *MemoryReservation {
	return &MemoryReservation{
		results:          make(map[string]string),
		pending:          make(map[string]map[string]time.Time),
		pendingResources: make(map[string]map[string]Resources),
		running:          make(map[string]map[string]struct{}),
		runningResources: make(map[string]map[string]Resources),
		idempotency:      make(map[string]string),
		staleTTL:         90 * time.Second,
	}
}

func reservationKey(teamID, sandboxID string) string {
	return teamID + ":" + sandboxID
}

func (r *MemoryReservation) cleanPendingLocked(teamID string) {
	cutoff := time.Now().Add(-r.staleTTL)
	for sandboxID, at := range r.pending[teamID] {
		if at.Before(cutoff) {
			delete(r.pending[teamID], sandboxID)
			delete(r.pendingResources[teamID], sandboxID)
			delete(r.results, reservationKey(teamID, sandboxID))
		}
	}
}

func sumResources(resources map[string]Resources) (uint64, uint64) {
	var cpu, memory uint64
	for _, item := range resources {
		cpu += uint64(item.CPUMillicores)
		memory += item.MemoryMB
	}
	return cpu, memory
}

func quotaExceeded(resources Resources, quota Quota, running, pending map[string]Resources) bool {
	if quota.Concurrency > 0 && len(running)+len(pending) >= quota.Concurrency {
		return true
	}
	runningCPU, runningMemory := sumResources(running)
	pendingCPU, pendingMemory := sumResources(pending)
	if quota.CPUMillicores > 0 && runningCPU+pendingCPU+uint64(resources.CPUMillicores) > uint64(quota.CPUMillicores) {
		return true
	}
	if quota.MemoryMB > 0 && runningMemory+pendingMemory+resources.MemoryMB > quota.MemoryMB {
		return true
	}
	return false
}

func (r *MemoryReservation) Reserve(_ context.Context, teamID, sandboxID string, resources Resources, quota Quota) (ReservationResult, string, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	r.cleanPendingLocked(teamID)

	key := reservationKey(teamID, sandboxID)
	if result, ok := r.results[key]; ok {
		if result == "pending" {
			return ReservationWait, "", nil
		}
		return ReservationDone, result, nil
	}
	// A result key can expire before the stale pending entry; drop any
	// self-pending state so it is not counted against the new request.
	delete(r.pending[teamID], sandboxID)
	delete(r.pendingResources[teamID], sandboxID)

	if quotaExceeded(resources, quota, r.runningResources[teamID], r.pendingResources[teamID]) {
		return ReservationQuota, "", nil
	}

	if r.pending[teamID] == nil {
		r.pending[teamID] = make(map[string]time.Time)
	}
	if r.pendingResources[teamID] == nil {
		r.pendingResources[teamID] = make(map[string]Resources)
	}
	r.pending[teamID][sandboxID] = time.Now()
	r.pendingResources[teamID][sandboxID] = resources
	r.results[key] = "pending"
	return ReservationReserved, "", nil
}

func (r *MemoryReservation) WaitForStart(ctx context.Context, teamID, sandboxID string) (string, error) {
	ticker := time.NewTicker(50 * time.Millisecond)
	defer ticker.Stop()

	for {
		r.mu.Lock()
		result, ok := r.results[reservationKey(teamID, sandboxID)]
		r.mu.Unlock()
		if !ok {
			return "", ErrNotFound
		}
		if result != "pending" {
			return ParseReservationResult(result)
		}

		select {
		case <-ctx.Done():
			return "", ctx.Err()
		case <-ticker.C:
		}
	}
}

func (r *MemoryReservation) FinishStart(_ context.Context, teamID, sandboxID, result string, ok bool, resources Resources) error {
	r.mu.Lock()
	defer r.mu.Unlock()

	key := reservationKey(teamID, sandboxID)
	r.results[key] = result
	delete(r.pending[teamID], sandboxID)
	delete(r.pendingResources[teamID], sandboxID)
	if ok {
		if r.running[teamID] == nil {
			r.running[teamID] = make(map[string]struct{})
		}
		if r.runningResources[teamID] == nil {
			r.runningResources[teamID] = make(map[string]Resources)
		}
		r.running[teamID][sandboxID] = struct{}{}
		r.runningResources[teamID][sandboxID] = resources
	}
	return nil
}

func (r *MemoryReservation) Release(_ context.Context, teamID, sandboxID string) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.results, reservationKey(teamID, sandboxID))
	delete(r.pending[teamID], sandboxID)
	delete(r.pendingResources[teamID], sandboxID)
	return nil
}

func (r *MemoryReservation) GetIdempotency(_ context.Context, teamID, key string) (string, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	sandboxID, ok := r.idempotency[teamID+":"+key]
	if !ok {
		return "", ErrNotFound
	}
	return sandboxID, nil
}

func (r *MemoryReservation) SetIdempotency(_ context.Context, teamID, key, sandboxID string) (string, error) {
	r.mu.Lock()
	defer r.mu.Unlock()
	mapKey := teamID + ":" + key
	if existing, ok := r.idempotency[mapKey]; ok {
		return existing, nil
	}
	r.idempotency[mapKey] = sandboxID
	return sandboxID, nil
}

func (r *MemoryReservation) DeleteIdempotency(_ context.Context, teamID, key string) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.idempotency, teamID+":"+key)
	return nil
}

func (r *MemoryReservation) DeleteSandbox(_ context.Context, teamID, sandboxID string) error {
	r.mu.Lock()
	defer r.mu.Unlock()
	delete(r.running[teamID], sandboxID)
	delete(r.runningResources[teamID], sandboxID)
	return nil
}

// RedisReservation is the multi-replica reservation store.
type RedisReservation struct {
	client         *redis.Client
	resultTTL      time.Duration
	staleTTL       time.Duration
	idempotencyTTL time.Duration
}

func NewRedisReservation(client *redis.Client, resultTTL, staleTTL, idempotencyTTL time.Duration) *RedisReservation {
	if resultTTL <= 0 {
		resultTTL = 30 * time.Second
	}
	if staleTTL <= 0 {
		staleTTL = 90 * time.Second
	}
	if idempotencyTTL <= 0 {
		idempotencyTTL = 24 * time.Hour
	}
	return &RedisReservation{
		client:         client,
		resultTTL:      resultTTL,
		staleTTL:       staleTTL,
		idempotencyTTL: idempotencyTTL,
	}
}

func redisResultKey(teamID, sandboxID string) string {
	return "reservation:" + teamID + ":" + sandboxID + ":result"
}

func redisPendingKey(teamID string) string {
	return "team:" + teamID + ":pending"
}

func redisRunningKey(teamID string) string {
	return "team:" + teamID + ":sandboxes"
}

func redisPendingResourcesKey(teamID string) string {
	return "team:" + teamID + ":pending_resources"
}

func redisRunningResourcesKey(teamID string) string {
	return "team:" + teamID + ":running_resources"
}

func redisIdempotencyKey(teamID, key string) string {
	return "idempotency:" + teamID + ":" + key
}

var reserveScript = redis.NewScript(`
local result_key = KEYS[1]
local pending_key = KEYS[2]
local running_key = KEYS[3]
local pending_res = KEYS[4]
local running_res = KEYS[5]
local sandbox = ARGV[1]
local limit = tonumber(ARGV[2])
local cpu = tonumber(ARGV[3])
local memory = tonumber(ARGV[4])
local cpu_limit = tonumber(ARGV[5])
local memory_limit = tonumber(ARGV[6])
local result_ttl = tonumber(ARGV[7])
local stale_ttl = tonumber(ARGV[8])
local now = tonumber(ARGV[9])

local stale = redis.call('ZRANGEBYSCORE', pending_key, '-inf', now - stale_ttl)
for i = 1, #stale do
  redis.call('ZREM', pending_key, stale[i])
  redis.call('HDEL', pending_res, stale[i])
end

local existing = redis.call('GET', result_key)
if existing then
  if existing == 'pending' then
    return {'wait', ''}
  end
  return {'done', existing}
end

local running_count = redis.call('SCARD', running_key)
local pending_count = redis.call('ZCARD', pending_key)
redis.call('ZREM', pending_key, sandbox)
redis.call('HDEL', pending_res, sandbox)
if limit > 0 and (running_count + pending_count) >= limit then
  return {'quota', ''}
end

local running_cpu = 0
local running_mem = 0
local values = redis.call('HVALS', running_res)
for i = 1, #values do
  local c, m = string.match(values[i], '^(%d+),(%d+)$')
  if c then
    running_cpu = running_cpu + tonumber(c)
    running_mem = running_mem + tonumber(m)
  end
end
local pending_cpu = 0
local pending_mem = 0
values = redis.call('HVALS', pending_res)
for i = 1, #values do
  local c, m = string.match(values[i], '^(%d+),(%d+)$')
  if c then
    pending_cpu = pending_cpu + tonumber(c)
    pending_mem = pending_mem + tonumber(m)
  end
end

if cpu_limit > 0 and (running_cpu + pending_cpu + cpu) > cpu_limit then
  return {'quota', ''}
end
if memory_limit > 0 and (running_mem + pending_mem + memory) > memory_limit then
  return {'quota', ''}
end

redis.call('ZADD', pending_key, now, sandbox)
redis.call('HSET', pending_res, sandbox, cpu .. ',' .. memory)
redis.call('SET', result_key, 'pending', 'EX', result_ttl)
return {'reserved', ''}
`)

var finishScript = redis.NewScript(`
local result_key = KEYS[1]
local pending_key = KEYS[2]
local running_key = KEYS[3]
local pending_res = KEYS[4]
local running_res = KEYS[5]
local sandbox = ARGV[1]
local result = ARGV[2]
local ok = tonumber(ARGV[3])
local ttl = tonumber(ARGV[4])
local cpu = tonumber(ARGV[5])
local memory = tonumber(ARGV[6])

redis.call('SET', result_key, result, 'EX', ttl)
redis.call('ZREM', pending_key, sandbox)
redis.call('HDEL', pending_res, sandbox)
if ok == 1 then
  redis.call('SADD', running_key, sandbox)
  redis.call('HSET', running_res, sandbox, cpu .. ',' .. memory)
end
return 1
`)

func (r *RedisReservation) Reserve(ctx context.Context, teamID, sandboxID string, resources Resources, quota Quota) (ReservationResult, string, error) {
	res, err := reserveScript.Run(ctx, r.client,
		[]string{
			redisResultKey(teamID, sandboxID),
			redisPendingKey(teamID),
			redisRunningKey(teamID),
			redisPendingResourcesKey(teamID),
			redisRunningResourcesKey(teamID),
		},
		sandboxID,
		quota.Concurrency,
		resources.CPUMillicores,
		resources.MemoryMB,
		quota.CPUMillicores,
		quota.MemoryMB,
		int(r.resultTTL.Seconds()),
		int(r.staleTTL.Seconds()),
		time.Now().Unix(),
	).Result()
	if err != nil {
		return 0, "", fmt.Errorf("reserve: %w", err)
	}

	values, ok := res.([]interface{})
	if !ok || len(values) < 2 {
		return 0, "", fmt.Errorf("unexpected reserve result: %v", res)
	}
	status, _ := values[0].(string)
	result, _ := values[1].(string)

	switch status {
	case "reserved":
		return ReservationReserved, "", nil
	case "wait":
		return ReservationWait, "", nil
	case "done":
		return ReservationDone, result, nil
	case "quota":
		return ReservationQuota, "", nil
	default:
		return 0, "", fmt.Errorf("unknown reserve status: %q", status)
	}
}

func (r *RedisReservation) WaitForStart(ctx context.Context, teamID, sandboxID string) (string, error) {
	ticker := time.NewTicker(50 * time.Millisecond)
	defer ticker.Stop()

	for {
		result, err := r.client.Get(ctx, redisResultKey(teamID, sandboxID)).Result()
		if errors.Is(err, redis.Nil) {
			return "", ErrNotFound
		}
		if err != nil {
			return "", fmt.Errorf("wait for start: %w", err)
		}
		if result != "pending" {
			return ParseReservationResult(result)
		}

		select {
		case <-ctx.Done():
			return "", ctx.Err()
		case <-ticker.C:
		}
	}
}

func (r *RedisReservation) FinishStart(ctx context.Context, teamID, sandboxID, result string, ok bool, resources Resources) error {
	okArg := 0
	if ok {
		okArg = 1
	}
	return finishScript.Run(ctx, r.client,
		[]string{
			redisResultKey(teamID, sandboxID),
			redisPendingKey(teamID),
			redisRunningKey(teamID),
			redisPendingResourcesKey(teamID),
			redisRunningResourcesKey(teamID),
		},
		sandboxID,
		result,
		okArg,
		int(r.resultTTL.Seconds()),
		resources.CPUMillicores,
		resources.MemoryMB,
	).Err()
}

func (r *RedisReservation) Release(ctx context.Context, teamID, sandboxID string) error {
	pipe := r.client.Pipeline()
	pipe.Del(ctx, redisResultKey(teamID, sandboxID))
	pipe.ZRem(ctx, redisPendingKey(teamID), sandboxID)
	pipe.HDel(ctx, redisPendingResourcesKey(teamID), sandboxID)
	_, err := pipe.Exec(ctx)
	return err
}

func (r *RedisReservation) GetIdempotency(ctx context.Context, teamID, key string) (string, error) {
	sandboxID, err := r.client.Get(ctx, redisIdempotencyKey(teamID, key)).Result()
	if errors.Is(err, redis.Nil) {
		return "", ErrNotFound
	}
	if err != nil {
		return "", err
	}
	return sandboxID, nil
}

func (r *RedisReservation) SetIdempotency(ctx context.Context, teamID, key, sandboxID string) (string, error) {
	mapKey := redisIdempotencyKey(teamID, key)
	set, err := r.client.SetNX(ctx, mapKey, sandboxID, r.idempotencyTTL).Result()
	if err != nil {
		return "", err
	}
	if set {
		return sandboxID, nil
	}
	existing, err := r.client.Get(ctx, mapKey).Result()
	if err != nil {
		return "", err
	}
	return existing, nil
}

func (r *RedisReservation) DeleteIdempotency(ctx context.Context, teamID, key string) error {
	return r.client.Del(ctx, redisIdempotencyKey(teamID, key)).Err()
}

func (r *RedisReservation) DeleteSandbox(ctx context.Context, teamID, sandboxID string) error {
	pipe := r.client.Pipeline()
	pipe.SRem(ctx, redisRunningKey(teamID), sandboxID)
	pipe.HDel(ctx, redisRunningResourcesKey(teamID), sandboxID)
	_, err := pipe.Exec(ctx)
	return err
}
