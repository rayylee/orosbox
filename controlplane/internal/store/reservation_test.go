package store

import (
	"context"
	"errors"
	"testing"
	"time"

	"github.com/alicebob/miniredis/v2"
	"github.com/redis/go-redis/v9"
)

func newTestRedisClient(t *testing.T, server *miniredis.Miniredis) *redis.Client {
	t.Helper()
	client := redis.NewClient(&redis.Options{Addr: server.Addr()})
	if err := client.Ping(context.Background()).Err(); err != nil {
		t.Fatalf("ping miniredis: %v", err)
	}
	t.Cleanup(func() { _ = client.Close() })
	return client
}

func exerciseReservation(t *testing.T, r ReservationStore) {
	t.Helper()
	ctx := context.Background()

	result, _, err := r.Reserve(ctx, "team-a", "s1", Resources{}, Quota{})
	if err != nil {
		t.Fatalf("Reserve: %v", err)
	}
	if result != ReservationReserved {
		t.Fatalf("Reserve = %v, want reserved", result)
	}

	result, _, err = r.Reserve(ctx, "team-a", "s1", Resources{}, Quota{})
	if err != nil {
		t.Fatalf("second Reserve: %v", err)
	}
	if result != ReservationWait {
		t.Fatalf("second Reserve = %v, want wait", result)
	}

	if err := r.FinishStart(ctx, "team-a", "s1", "ok:s1", true, Resources{}); err != nil {
		t.Fatalf("FinishStart: %v", err)
	}

	done := make(chan struct{})
	var winner string
	var waitErr error
	go func() {
		defer close(done)
		winner, waitErr = r.WaitForStart(ctx, "team-a", "s1")
	}()
	select {
	case <-done:
	case <-time.After(2 * time.Second):
		t.Fatal("WaitForStart timed out")
	}
	if waitErr != nil {
		t.Fatalf("WaitForStart: %v", waitErr)
	}
	if winner != "s1" {
		t.Fatalf("WaitForStart = %q, want s1", winner)
	}

	result, existing, err := r.Reserve(ctx, "team-a", "s1", Resources{}, Quota{})
	if err != nil {
		t.Fatalf("Reserve after finish: %v", err)
	}
	if result != ReservationDone {
		t.Fatalf("Reserve after finish = %v, want done", result)
	}
	parsed, err := ParseReservationResult(existing)
	if err != nil {
		t.Fatalf("ParseReservationResult: %v", err)
	}
	if parsed != "s1" {
		t.Fatalf("parsed result = %q, want s1", parsed)
	}
}

func TestMemoryReservationLifecycle(t *testing.T) {
	exerciseReservation(t, NewMemoryReservation())
}

func TestRedisReservationLifecycle(t *testing.T) {
	server := miniredis.RunT(t)
	client := newTestRedisClient(t, server)
	store := NewRedisReservation(client, time.Minute, time.Minute, time.Minute)
	exerciseReservation(t, store)
}

func exerciseQuota(t *testing.T, r ReservationStore) {
	t.Helper()
	ctx := context.Background()

	result, _, err := r.Reserve(ctx, "team-q", "s1", Resources{}, Quota{Concurrency: 1})
	if err != nil || result != ReservationReserved {
		t.Fatalf("Reserve s1 = %v, %v", result, err)
	}
	result, _, err = r.Reserve(ctx, "team-q", "s2", Resources{}, Quota{Concurrency: 1})
	if err != nil {
		t.Fatalf("Reserve s2: %v", err)
	}
	if result != ReservationQuota {
		t.Fatalf("Reserve s2 = %v, want quota", result)
	}

	if err := r.FinishStart(ctx, "team-q", "s1", "ok:s1", true, Resources{}); err != nil {
		t.Fatalf("FinishStart: %v", err)
	}
	result, _, err = r.Reserve(ctx, "team-q", "s2", Resources{}, Quota{Concurrency: 1})
	if err != nil {
		t.Fatalf("Reserve s2 after finish: %v", err)
	}
	if result != ReservationQuota {
		t.Fatalf("Reserve s2 after finish = %v, want quota", result)
	}

	if err := r.DeleteSandbox(ctx, "team-q", "s1"); err != nil {
		t.Fatalf("DeleteSandbox: %v", err)
	}
	result, _, err = r.Reserve(ctx, "team-q", "s2", Resources{}, Quota{Concurrency: 1})
	if err != nil {
		t.Fatalf("Reserve s2 after delete: %v", err)
	}
	if result != ReservationReserved {
		t.Fatalf("Reserve s2 after delete = %v, want reserved", result)
	}
}

func TestMemoryReservationQuota(t *testing.T) {
	exerciseQuota(t, NewMemoryReservation())
}

func TestRedisReservationQuota(t *testing.T) {
	server := miniredis.RunT(t)
	client := newTestRedisClient(t, server)
	store := NewRedisReservation(client, time.Minute, time.Minute, time.Minute)
	exerciseQuota(t, store)
}

func exerciseIdempotency(t *testing.T, r ReservationStore) {
	t.Helper()
	ctx := context.Background()

	winner, err := r.SetIdempotency(ctx, "team-i", "k1", "s1")
	if err != nil {
		t.Fatalf("SetIdempotency: %v", err)
	}
	if winner != "s1" {
		t.Fatalf("SetIdempotency = %q, want s1", winner)
	}
	winner, err = r.SetIdempotency(ctx, "team-i", "k1", "s2")
	if err != nil {
		t.Fatalf("second SetIdempotency: %v", err)
	}
	if winner != "s1" {
		t.Fatalf("second SetIdempotency = %q, want s1", winner)
	}
	got, err := r.GetIdempotency(ctx, "team-i", "k1")
	if err != nil {
		t.Fatalf("GetIdempotency: %v", err)
	}
	if got != "s1" {
		t.Fatalf("GetIdempotency = %q, want s1", got)
	}
	if err := r.DeleteIdempotency(ctx, "team-i", "k1"); err != nil {
		t.Fatalf("DeleteIdempotency: %v", err)
	}
	if _, err := r.GetIdempotency(ctx, "team-i", "k1"); !errors.Is(err, ErrNotFound) {
		t.Fatalf("GetIdempotency after delete = %v, want ErrNotFound", err)
	}
}

func TestMemoryReservationIdempotency(t *testing.T) {
	exerciseIdempotency(t, NewMemoryReservation())
}

func TestRedisReservationIdempotency(t *testing.T) {
	server := miniredis.RunT(t)
	client := newTestRedisClient(t, server)
	store := NewRedisReservation(client, time.Minute, time.Minute, time.Minute)
	exerciseIdempotency(t, store)
}

func TestMemoryReservationErrorResult(t *testing.T) {
	ctx := context.Background()
	r := NewMemoryReservation()
	if _, _, err := r.Reserve(ctx, "team-e", "s1", Resources{}, Quota{}); err != nil {
		t.Fatalf("Reserve: %v", err)
	}
	if err := r.FinishStart(ctx, "team-e", "s1", "err:boom", false, Resources{}); err != nil {
		t.Fatalf("FinishStart: %v", err)
	}
	if _, err := r.WaitForStart(ctx, "team-e", "s1"); err == nil || err.Error() != "boom" {
		t.Fatalf("WaitForStart = %v, want boom", err)
	}
}

func exerciseResourceQuota(t *testing.T, r ReservationStore) {
	t.Helper()
	ctx := context.Background()
	quota := Quota{CPUMillicores: 2000, MemoryMB: 1024}

	result, _, err := r.Reserve(ctx, "team-r", "s1", Resources{CPUMillicores: 1500, MemoryMB: 512}, quota)
	if err != nil || result != ReservationReserved {
		t.Fatalf("Reserve s1 = %v, %v", result, err)
	}
	result, _, err = r.Reserve(ctx, "team-r", "s2", Resources{CPUMillicores: 1000, MemoryMB: 512}, quota)
	if err != nil || result != ReservationQuota {
		t.Fatalf("Reserve s2 = %v, %v, want quota", result, err)
	}
	result, _, err = r.Reserve(ctx, "team-r", "s3", Resources{CPUMillicores: 500, MemoryMB: 512}, quota)
	if err != nil || result != ReservationReserved {
		t.Fatalf("Reserve s3 = %v, %v", result, err)
	}
	result, _, err = r.Reserve(ctx, "team-r", "s4", Resources{CPUMillicores: 1, MemoryMB: 1}, quota)
	if err != nil || result != ReservationQuota {
		t.Fatalf("Reserve s4 = %v, %v, want quota", result, err)
	}

	if err := r.FinishStart(ctx, "team-r", "s1", "ok:s1", true, Resources{CPUMillicores: 1500, MemoryMB: 512}); err != nil {
		t.Fatalf("FinishStart s1: %v", err)
	}
	result, _, err = r.Reserve(ctx, "team-r", "s5", Resources{CPUMillicores: 1500, MemoryMB: 512}, quota)
	if err != nil || result != ReservationQuota {
		t.Fatalf("Reserve s5 = %v, %v, want quota", result, err)
	}

	if err := r.DeleteSandbox(ctx, "team-r", "s1"); err != nil {
		t.Fatalf("DeleteSandbox s1: %v", err)
	}
	result, _, err = r.Reserve(ctx, "team-r", "s5", Resources{CPUMillicores: 1500, MemoryMB: 512}, quota)
	if err != nil || result != ReservationReserved {
		t.Fatalf("Reserve s5 after delete = %v, %v", result, err)
	}

	_ = r.FinishStart(ctx, "team-r", "s3", "ok:s3", true, Resources{CPUMillicores: 500, MemoryMB: 512})
	_ = r.FinishStart(ctx, "team-r", "s5", "ok:s5", true, Resources{CPUMillicores: 1500, MemoryMB: 512})
	_ = r.DeleteSandbox(ctx, "team-r", "s3")
	_ = r.DeleteSandbox(ctx, "team-r", "s5")
}

func TestMemoryReservationResourceQuota(t *testing.T) {
	exerciseResourceQuota(t, NewMemoryReservation())
}

func TestRedisReservationResourceQuota(t *testing.T) {
	server := miniredis.RunT(t)
	client := newTestRedisClient(t, server)
	store := NewRedisReservation(client, time.Minute, time.Minute, time.Minute)
	exerciseResourceQuota(t, store)
}

func exerciseMemoryQuota(t *testing.T, r ReservationStore) {
	t.Helper()
	ctx := context.Background()
	quota := Quota{MemoryMB: 1024}

	result, _, err := r.Reserve(ctx, "team-m", "s1", Resources{CPUMillicores: 1000, MemoryMB: 512}, quota)
	if err != nil || result != ReservationReserved {
		t.Fatalf("Reserve s1 = %v, %v", result, err)
	}
	result, _, err = r.Reserve(ctx, "team-m", "s2", Resources{CPUMillicores: 1000, MemoryMB: 600}, quota)
	if err != nil || result != ReservationQuota {
		t.Fatalf("Reserve s2 = %v, %v, want quota", result, err)
	}
	result, _, err = r.Reserve(ctx, "team-m", "s3", Resources{CPUMillicores: 1000, MemoryMB: 512}, quota)
	if err != nil || result != ReservationReserved {
		t.Fatalf("Reserve s3 = %v, %v", result, err)
	}
}

func TestMemoryReservationMemoryQuota(t *testing.T) {
	exerciseMemoryQuota(t, NewMemoryReservation())
}

func TestRedisReservationMemoryQuota(t *testing.T) {
	server := miniredis.RunT(t)
	client := newTestRedisClient(t, server)
	store := NewRedisReservation(client, time.Minute, time.Minute, time.Minute)
	exerciseMemoryQuota(t, store)
}
