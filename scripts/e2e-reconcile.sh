#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

REDIS_PORT=16381
STATE_DIR="/tmp/orosbox/reconcile-$$"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""
REDIS_PID=""

cleanup() {
  if [ -n "$NA_PID" ]; then kill "$NA_PID" 2>/dev/null || true; fi
  if [ -n "$CP_PID" ]; then kill "$CP_PID" 2>/dev/null || true; fi
  if [ -n "$REDIS_PID" ]; then kill "$REDIS_PID" 2>/dev/null || true; fi
  rm -rf "$STATE_DIR" 2>/dev/null || true
}
trap cleanup EXIT

echo "== start redis =="
if redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1; then
  echo "redis already running on $REDIS_PORT"
else
  redis-server --port "$REDIS_PORT" --save '' --appendonly no --dir /tmp \
    > /tmp/orosbox-reconcile-redis.log 2>&1 &
  REDIS_PID=$!
  for _ in $(seq 1 30); do
    redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1 && break
    sleep 0.2
  done
fi
redis-cli -p "$REDIS_PORT" ping

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane (reconcile 1s, grace 2s) =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --redis-addr "127.0.0.1:$REDIS_PORT" \
  --team-concurrency-limit 1 \
  --reconcile-interval 1s \
  --reconcile-grace 2s > /tmp/orosbox-reconcile-cp.log 2>&1 &
CP_PID=$!

start_node_agent() {
  ./nodeagent/target/debug/nodeagent \
    --listen 127.0.0.1:19091 \
    --controlplane 127.0.0.1:19090 \
    --node-id node-1 \
    --runtime mock \
    --templates alpine \
    --state-dir "$STATE_DIR" > /tmp/orosbox-reconcile-na.log 2>&1 &
  NA_PID=$!
}

wait_node() {
  local require_empty="$1"
  for _ in $(seq 1 80); do
    NODES=$(curl -fsS http://127.0.0.1:18080/v1/nodes 2>/dev/null || true)
    if [ -n "$NODES" ] && echo "$NODES" | python3 -c '
import json, sys
data = json.load(sys.stdin)
for node in data:
    if node["id"] == "node-1" and node["status"] == "healthy":
        if sys.argv[1] == "empty" and node.get("sandbox_ids"):
            sys.exit(1)
        sys.exit(0)
sys.exit(1)
' "$require_empty"; then
      return 0
    fi
    sleep 0.2
  done
  return 1
}

echo "== start node agent =="
start_node_agent

echo "== wait for control plane =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/healthz >/dev/null 2>&1 && break
  sleep 0.2
done
wait_node empty

create_sandbox() {
  local team="$1"
  local key="$2"
  curl -sS -X POST http://127.0.0.1:18080/v1/sandboxes \
    -H 'Content-Type: application/json' \
    -H "X-Team-ID: $team" \
    -H "Idempotency-Key: $key" \
    -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}' \
    -w '\n%{http_code}'
}

echo "== create sandbox A =="
RESP_A=$(create_sandbox team-a k1)
echo "$RESP_A"
CODE_A=$(echo "$RESP_A" | tail -n1)
[ "$CODE_A" = "201" ] || { echo "FAIL: create A code $CODE_A"; exit 1; }
ID_A=$(echo "$RESP_A" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== restart node agent (loses sandbox state) =="
kill "$NA_PID" 2>/dev/null || true
wait "$NA_PID" 2>/dev/null || true
start_node_agent
wait_node empty || { echo "FAIL: node did not come back empty"; exit 1; }

echo "== wait for A cleanup =="
CODE=""
for _ in $(seq 1 80); do
  CODE=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18080/v1/sandboxes/$ID_A" || true)
  [ "$CODE" = "404" ] && break
  sleep 0.5
done
echo "A get code: $CODE"
[ "$CODE" = "404" ] || { echo "FAIL: A not cleaned"; exit 1; }

echo "== A routing removed =="
ROUTING_A=$(redis-cli -p "$REDIS_PORT" --raw GET "sandbox:routing:$ID_A")
[ -z "$ROUTING_A" ] || { echo "FAIL: A routing still present: $ROUTING_A"; exit 1; }

echo "== team quota freed =="
RUNNING_A=$(redis-cli -p "$REDIS_PORT" --raw SMEMBERS "team:team-a:sandboxes" | tr '\n' ' ')
echo "team-a running: $RUNNING_A"
[ -z "$(echo $RUNNING_A | tr -d ' ')" ] || { echo "FAIL: team-a running set not empty"; exit 1; }

RESP_A2=$(create_sandbox team-a k2)
echo "$RESP_A2"
CODE_A2=$(echo "$RESP_A2" | tail -n1)
[ "$CODE_A2" = "201" ] || { echo "FAIL: quota not freed: $CODE_A2"; exit 1; }
ID_A2=$(echo "$RESP_A2" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== create sandbox B =="
RESP_B=$(create_sandbox team-b b1)
echo "$RESP_B"
CODE_B=$(echo "$RESP_B" | tail -n1)
[ "$CODE_B" = "201" ] || { echo "FAIL: create B code $CODE_B"; exit 1; }
ID_B=$(echo "$RESP_B" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== kill node agent (node missing) =="
kill "$NA_PID" 2>/dev/null || true
wait "$NA_PID" 2>/dev/null || true
NA_PID=""

echo "== wait for B cleanup =="
CODE=""
for _ in $(seq 1 120); do
  CODE=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18080/v1/sandboxes/$ID_B" || true)
  [ "$CODE" = "404" ] && break
  sleep 0.5
done
echo "B get code: $CODE"
[ "$CODE" = "404" ] || { echo "FAIL: B not cleaned"; exit 1; }

echo "== B routing removed =="
ROUTING_B=$(redis-cli -p "$REDIS_PORT" --raw GET "sandbox:routing:$ID_B")
[ -z "$ROUTING_B" ] || { echo "FAIL: B routing still present: $ROUTING_B"; exit 1; }

echo "== cleanup =="
# k2 was also reconciled away when the node went missing.
CODE_K2=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18080/v1/sandboxes/$ID_A2" || true)
echo "k2 get code: $CODE_K2"
[ "$CODE_K2" = "404" ] || { echo "FAIL: k2 should have been reconciled"; exit 1; }

echo "e2e-reconcile OK"
