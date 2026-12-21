package store

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"time"

	"github.com/redis/go-redis/v9"

	"github.com/orosbox/controlplane/internal/model"
)

const (
	sandboxKeyPrefix = "sandbox:"
	routingKeyPrefix = "sandbox:routing:"
	sandboxSetKey    = "sandboxes"
	routingSetKey    = "routings"
)

// RedisStore is the multi-replica running-state store. Sandboxes are stored as
// JSON under sandbox:<id>; routing records under sandbox:routing:<id>. The
// "sandboxes" set is the index used by List.
type RedisStore struct {
	client *redis.Client
}

func NewRedis(ctx context.Context, addr string) (*RedisStore, error) {
	client := redis.NewClient(&redis.Options{Addr: addr})
	if err := client.Ping(ctx).Err(); err != nil {
		_ = client.Close()
		return nil, fmt.Errorf("ping redis %s: %w", addr, err)
	}
	return &RedisStore{client: client}, nil
}

func (s *RedisStore) Close() error {
	return s.client.Close()
}

// Client exposes the underlying Redis client for reservation/quota stores.
func (s *RedisStore) Client() *redis.Client {
	return s.client
}

func sandboxKey(id string) string {
	return sandboxKeyPrefix + id
}

func routingKey(id string) string {
	return routingKeyPrefix + id
}

func (s *RedisStore) Add(ctx context.Context, sandbox model.Sandbox) error {
	data, err := json.Marshal(sandbox)
	if err != nil {
		return fmt.Errorf("marshal sandbox: %w", err)
	}
	pipe := s.client.Pipeline()
	pipe.Set(ctx, sandboxKey(sandbox.ID), data, 0)
	pipe.SAdd(ctx, sandboxSetKey, sandbox.ID)
	if _, err := pipe.Exec(ctx); err != nil {
		return fmt.Errorf("store sandbox: %w", err)
	}
	return nil
}

func (s *RedisStore) Get(ctx context.Context, id string) (model.Sandbox, error) {
	data, err := s.client.Get(ctx, sandboxKey(id)).Result()
	if errors.Is(err, redis.Nil) {
		return model.Sandbox{}, ErrNotFound
	}
	if err != nil {
		return model.Sandbox{}, fmt.Errorf("get sandbox: %w", err)
	}
	var sandbox model.Sandbox
	if err := json.Unmarshal([]byte(data), &sandbox); err != nil {
		return model.Sandbox{}, fmt.Errorf("decode sandbox: %w", err)
	}
	return sandbox, nil
}

func (s *RedisStore) Delete(ctx context.Context, id string) error {
	pipe := s.client.Pipeline()
	pipe.Del(ctx, sandboxKey(id))
	pipe.SRem(ctx, sandboxSetKey, id)
	if _, err := pipe.Exec(ctx); err != nil {
		return fmt.Errorf("delete sandbox: %w", err)
	}
	return nil
}

func (s *RedisStore) List(ctx context.Context) ([]model.Sandbox, error) {
	ids, err := s.client.SMembers(ctx, sandboxSetKey).Result()
	if err != nil {
		return nil, fmt.Errorf("list sandbox ids: %w", err)
	}
	if len(ids) == 0 {
		return []model.Sandbox{}, nil
	}
	keys := make([]string, 0, len(ids))
	for _, id := range ids {
		keys = append(keys, sandboxKey(id))
	}
	values, err := s.client.MGet(ctx, keys...).Result()
	if err != nil {
		return nil, fmt.Errorf("list sandboxes: %w", err)
	}
	out := make([]model.Sandbox, 0, len(values))
	for _, value := range values {
		raw, ok := value.(string)
		if !ok {
			continue
		}
		var sandbox model.Sandbox
		if err := json.Unmarshal([]byte(raw), &sandbox); err != nil {
			return nil, fmt.Errorf("decode sandbox: %w", err)
		}
		out = append(out, sandbox)
	}
	return out, nil
}

func (s *RedisStore) UpdateStatus(ctx context.Context, id string, status model.SandboxStatus) error {
	data, err := s.client.Get(ctx, sandboxKey(id)).Result()
	if errors.Is(err, redis.Nil) {
		return ErrNotFound
	}
	if err != nil {
		return fmt.Errorf("get sandbox for status update: %w", err)
	}
	var sandbox model.Sandbox
	if err := json.Unmarshal([]byte(data), &sandbox); err != nil {
		return fmt.Errorf("decode sandbox for status update: %w", err)
	}
	sandbox.Status = status
	updated, err := json.Marshal(sandbox)
	if err != nil {
		return fmt.Errorf("encode sandbox for status update: %w", err)
	}
	if err := s.client.Set(ctx, sandboxKey(id), updated, 0).Err(); err != nil {
		return fmt.Errorf("update sandbox status: %w", err)
	}
	return nil
}

func (s *RedisStore) MarkExited(ctx context.Context, id string, exitCode int32, expiresAt time.Time) error {
	data, err := s.client.Get(ctx, sandboxKey(id)).Result()
	if errors.Is(err, redis.Nil) {
		return ErrNotFound
	}
	if err != nil {
		return fmt.Errorf("get sandbox for exit update: %w", err)
	}
	var sandbox model.Sandbox
	if err := json.Unmarshal([]byte(data), &sandbox); err != nil {
		return fmt.Errorf("decode sandbox for exit update: %w", err)
	}
	sandbox.Status = model.SandboxExited
	sandbox.ExitCode = &exitCode
	sandbox.ExpiresAt = &expiresAt
	updated, err := json.Marshal(sandbox)
	if err != nil {
		return fmt.Errorf("encode sandbox for exit update: %w", err)
	}
	if err := s.client.Set(ctx, sandboxKey(id), updated, 0).Err(); err != nil {
		return fmt.Errorf("update sandbox exit: %w", err)
	}
	return nil
}

func (s *RedisStore) SetRouting(ctx context.Context, routing model.Routing) error {
	data, err := json.Marshal(routing)
	if err != nil {
		return fmt.Errorf("marshal routing: %w", err)
	}
	pipe := s.client.Pipeline()
	pipe.Set(ctx, routingKey(routing.SandboxID), data, 0)
	pipe.SAdd(ctx, routingSetKey, routing.SandboxID)
	if _, err := pipe.Exec(ctx); err != nil {
		return fmt.Errorf("store routing: %w", err)
	}
	return nil
}

func (s *RedisStore) GetRouting(ctx context.Context, id string) (model.Routing, error) {
	data, err := s.client.Get(ctx, routingKey(id)).Result()
	if errors.Is(err, redis.Nil) {
		return model.Routing{}, ErrNotFound
	}
	if err != nil {
		return model.Routing{}, fmt.Errorf("get routing: %w", err)
	}
	var routing model.Routing
	if err := json.Unmarshal([]byte(data), &routing); err != nil {
		return model.Routing{}, fmt.Errorf("decode routing: %w", err)
	}
	return routing, nil
}

func (s *RedisStore) DeleteRouting(ctx context.Context, id string) error {
	pipe := s.client.Pipeline()
	pipe.Del(ctx, routingKey(id))
	pipe.SRem(ctx, routingSetKey, id)
	if _, err := pipe.Exec(ctx); err != nil {
		return fmt.Errorf("delete routing: %w", err)
	}
	return nil
}

func (s *RedisStore) ListRouting(ctx context.Context) ([]model.Routing, error) {
	ids, err := s.client.SMembers(ctx, routingSetKey).Result()
	if err != nil {
		return nil, fmt.Errorf("list routing ids: %w", err)
	}
	if len(ids) == 0 {
		return []model.Routing{}, nil
	}
	keys := make([]string, 0, len(ids))
	for _, id := range ids {
		keys = append(keys, routingKey(id))
	}
	values, err := s.client.MGet(ctx, keys...).Result()
	if err != nil {
		return nil, fmt.Errorf("list routings: %w", err)
	}
	out := make([]model.Routing, 0, len(values))
	for _, value := range values {
		raw, ok := value.(string)
		if !ok {
			continue
		}
		var routing model.Routing
		if err := json.Unmarshal([]byte(raw), &routing); err != nil {
			return nil, fmt.Errorf("decode routing: %w", err)
		}
		out = append(out, routing)
	}
	return out, nil
}
