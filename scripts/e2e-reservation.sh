#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

REDIS_PORT=16380
STATE_DIR="/tmp/orosbox/reservation-$$"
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
    > /tmp/orosbox-reservation-redis.log 2>&1 &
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

echo "== start control plane (team limit = 1) =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --redis-addr "127.0.0.1:$REDIS_PORT" \
  --team-concurrency-limit 1 > /tmp/orosbox-reservation-cp.log 2>&1 &
CP_PID=$!

echo "== start node agent (mock) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime mock \
  --templates alpine \
  --state-dir "$STATE_DIR" > /tmp/orosbox-reservation-na.log 2>&1 &
NA_PID=$!

echo "== wait for control plane =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/healthz >/dev/null 2>&1 && break
  sleep 0.2
done

echo "== wait for node =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/v1/nodes 2>/dev/null | grep -q '"node-1"' && break
  sleep 0.2
done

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

parse_id() {
  python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])'
}

split_response() {
  local response="$1"
  echo "$response" | tail -n1
}

response_body() {
  echo "$1" | sed '$d'
}

echo "== idempotent create =="
RESP_A=$(create_sandbox team-a k1)
CODE_A=$(echo "$RESP_A" | tail -n1)
BODY_A=$(echo "$RESP_A" | sed '$d')
echo "$BODY_A"
[ "$CODE_A" = "201" ] || { echo "FAIL: first create code $CODE_A"; exit 1; }
ID_A=$(echo "$BODY_A" | parse_id)

RESP_A2=$(create_sandbox team-a k1)
CODE_A2=$(echo "$RESP_A2" | tail -n1)
BODY_A2=$(echo "$RESP_A2" | sed '$d')
echo "$BODY_A2"
[ "$CODE_A2" = "200" ] || { echo "FAIL: replay code $CODE_A2"; exit 1; }
ID_A2=$(echo "$BODY_A2" | parse_id)
[ "$ID_A2" = "$ID_A" ] || { echo "FAIL: replay id $ID_A2 != $ID_A"; exit 1; }

echo "== team quota =="
RESP_Q=$(create_sandbox team-a k2)
CODE_Q=$(echo "$RESP_Q" | tail -n1)
echo "$RESP_Q"
[ "$CODE_Q" = "429" ] || { echo "FAIL: quota code $CODE_Q"; exit 1; }

echo "== other team is independent =="
RESP_B=$(create_sandbox team-b b1)
CODE_B=$(echo "$RESP_B" | tail -n1)
BODY_B=$(echo "$RESP_B" | sed '$d')
echo "$BODY_B"
[ "$CODE_B" = "201" ] || { echo "FAIL: team-b code $CODE_B"; exit 1; }
ID_B=$(echo "$BODY_B" | parse_id)

echo "== delete team-a sandbox frees quota =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$ID_A" \
  -o /dev/null -w 'HTTP %{http_code}\n'

RESP_A3=$(create_sandbox team-a k2)
CODE_A3=$(echo "$RESP_A3" | tail -n1)
BODY_A3=$(echo "$RESP_A3" | sed '$d')
echo "$BODY_A3"
[ "$CODE_A3" = "201" ] || { echo "FAIL: post-delete code $CODE_A3"; exit 1; }
ID_A3=$(echo "$BODY_A3" | parse_id)

echo "== concurrent same idempotency key =="
create_sandbox team-c k3 > /tmp/orosbox-reservation-r1.txt &
P1=$!
create_sandbox team-c k3 > /tmp/orosbox-reservation-r2.txt &
P2=$!
wait "$P1" "$P2"

R1=$(cat /tmp/orosbox-reservation-r1.txt)
R2=$(cat /tmp/orosbox-reservation-r2.txt)
CODE_R1=$(echo "$R1" | tail -n1)
CODE_R2=$(echo "$R2" | tail -n1)
ID_R1=$(echo "$R1" | sed '$d' | parse_id)
ID_R2=$(echo "$R2" | sed '$d' | parse_id)
echo "r1 code=$CODE_R1 id=$ID_R1"
echo "r2 code=$CODE_R2 id=$ID_R2"
[ "$ID_R1" = "$ID_R2" ] || { echo "FAIL: concurrent ids differ"; exit 1; }
[ "$CODE_R1" = "201" ] || [ "$CODE_R2" = "201" ] || {
  echo "FAIL: neither concurrent request returned 201"
  exit 1
}

echo "== redis keys =="
IDEMPOTENT=$(redis-cli -p "$REDIS_PORT" --raw GET "idempotency:team-a:k1")
echo "idempotency:team-a:k1 = $IDEMPOTENT"
[ "$IDEMPOTENT" = "$ID_A" ] || { echo "FAIL: idempotency key missing"; exit 1; }

RUNNING=$(redis-cli -p "$REDIS_PORT" --raw SMEMBERS "team:team-a:sandboxes" | sort | tr '\n' ' ')
echo "team:team-a:sandboxes = $RUNNING"
echo "$RUNNING" | grep -q "$ID_A3" || { echo "FAIL: running set missing new sandbox"; exit 1; }

echo "== cleanup remaining sandboxes =="
for id in "$ID_B" "$ID_A3" "$ID_R1"; do
  curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$id" \
    -o /dev/null -w "delete $id HTTP %{http_code}\n" || true
done

echo "e2e-reservation OK"
