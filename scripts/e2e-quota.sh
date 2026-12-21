#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

REDIS_PORT=16384
PGHOST=127.0.0.1
PGUSER=orosbox
PGPASSWORD=orosbox
PGDATABASE=orosbox
PG_DSN="postgres://orosbox:orosbox@127.0.0.1:5432/orosbox?sslmode=disable"
STATE_DIR="/tmp/orosbox/quota-$$"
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
    > /tmp/orosbox-quota-redis.log 2>&1 &
  REDIS_PID=$!
  for _ in $(seq 1 30); do
    redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1 && break
    sleep 0.2
  done
fi
redis-cli -p "$REDIS_PORT" ping

echo "== ensure postgres =="
if ! pg_isready -h "$PGHOST" -p 5432 >/dev/null 2>&1; then
  pg_ctlcluster 16 main start || true
fi
if ! su postgres -c "psql -tAc \"SELECT 1 FROM pg_roles WHERE rolname='orosbox'\"" | grep -q 1; then
  su postgres -c "psql -c \"CREATE USER orosbox WITH PASSWORD 'orosbox';\""
fi
if ! su postgres -c "psql -tAc \"SELECT 1 FROM pg_database WHERE datname='orosbox'\"" | grep -q 1; then
  su postgres -c "createdb -O orosbox orosbox"
fi

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --redis-addr "127.0.0.1:$REDIS_PORT" \
  --postgres-dsn "$PG_DSN" > /tmp/orosbox-quota-cp.log 2>&1 &
CP_PID=$!

echo "== start node agent (mock) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime mock \
  --templates alpine \
  --state-dir "$STATE_DIR" > /tmp/orosbox-quota-na.log 2>&1 &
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

admin_team() {
  curl -fsS -X POST http://127.0.0.1:18080/v1/admin/teams \
    -H 'Content-Type: application/json' \
    -d "$1"
}

echo "== create teams with resource limits =="
admin_team '{"id":"team-cpu","name":"team-cpu","concurrency_limit":0,"cpu_millicores_limit":2000,"memory_mb_limit":0}' >/dev/null
admin_team '{"id":"team-mem","name":"team-mem","concurrency_limit":0,"cpu_millicores_limit":0,"memory_mb_limit":1024}' >/dev/null

create_sandbox() {
  local team="$1"
  local cpu="$2"
  local memory="$3"
  curl -sS -X POST http://127.0.0.1:18080/v1/sandboxes \
    -H 'Content-Type: application/json' \
    -H "X-Team-ID: $team" \
    -d "{\"template_id\":\"alpine\",\"cpu_millicores\":$cpu,\"memory_mb\":$memory}" \
    -w '\n%{http_code}'
}

parse_id() {
  python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])'
}

echo "== CPU quota =="
RESP_1=$(create_sandbox team-cpu 1500 512)
echo "$RESP_1"
[ "$(echo "$RESP_1" | tail -n1)" = "201" ] || { echo "FAIL: first CPU create"; exit 1; }
ID_1=$(echo "$RESP_1" | sed '$d' | parse_id)

RESP_2=$(create_sandbox team-cpu 1000 512)
echo "$RESP_2"
[ "$(echo "$RESP_2" | tail -n1)" = "429" ] || { echo "FAIL: CPU quota not enforced"; exit 1; }

RESP_3=$(create_sandbox team-cpu 500 512)
echo "$RESP_3"
[ "$(echo "$RESP_3" | tail -n1)" = "201" ] || { echo "FAIL: CPU quota too strict"; exit 1; }
ID_3=$(echo "$RESP_3" | sed '$d' | parse_id)

RESP_4=$(create_sandbox team-cpu 1 1)
echo "$RESP_4"
[ "$(echo "$RESP_4" | tail -n1)" = "429" ] || { echo "FAIL: CPU boundary not enforced"; exit 1; }

echo "== delete frees CPU quota =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$ID_1" \
  -H 'X-Team-ID: team-cpu' -o /dev/null -w 'HTTP %{http_code}\n'
RESP_5=$(create_sandbox team-cpu 1500 512)
echo "$RESP_5"
[ "$(echo "$RESP_5" | tail -n1)" = "201" ] || { echo "FAIL: CPU quota not freed"; exit 1; }
ID_5=$(echo "$RESP_5" | sed '$d' | parse_id)

echo "== memory quota =="
RESP_M1=$(create_sandbox team-mem 1000 512)
echo "$RESP_M1"
[ "$(echo "$RESP_M1" | tail -n1)" = "201" ] || { echo "FAIL: first memory create"; exit 1; }
ID_M1=$(echo "$RESP_M1" | sed '$d' | parse_id)

RESP_M2=$(create_sandbox team-mem 1000 600)
echo "$RESP_M2"
[ "$(echo "$RESP_M2" | tail -n1)" = "429" ] || { echo "FAIL: memory quota not enforced"; exit 1; }

RESP_M3=$(create_sandbox team-mem 1000 512)
echo "$RESP_M3"
[ "$(echo "$RESP_M3" | tail -n1)" = "201" ] || { echo "FAIL: memory quota too strict"; exit 1; }
ID_M3=$(echo "$RESP_M3" | sed '$d' | parse_id)

echo "== redis resource accounting =="
RUNNING=$(redis-cli -p "$REDIS_PORT" --raw HGETALL "team:team-cpu:running_resources")
echo "$RUNNING"
echo "$RUNNING" | grep -q "$ID_3" || { echo "FAIL: running resources missing sandbox"; exit 1; }
echo "$RUNNING" | grep -q "$ID_5" || { echo "FAIL: running resources missing new sandbox"; exit 1; }
PENDING=$(redis-cli -p "$REDIS_PORT" --raw HGETALL "team:team-cpu:pending_resources")
[ -z "$PENDING" ] || { echo "FAIL: pending resources not cleared: $PENDING"; exit 1; }

echo "== cleanup =="
for id in "$ID_3" "$ID_5" "$ID_M1" "$ID_M3"; do
  curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$id" \
    -H 'X-Team-ID: team-cpu' -o /dev/null -w "delete $id HTTP %{http_code}\n" || true
done

echo "e2e-quota OK"
