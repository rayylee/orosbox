#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

REDIS_PORT=16379
PGHOST=127.0.0.1
PGUSER=orosbox
PGPASSWORD=orosbox
PGDATABASE=orosbox
PG_DSN="postgres://orosbox:orosbox@127.0.0.1:5432/orosbox?sslmode=disable"
STATE_DIR="/tmp/orosbox/state-$$"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""
PROXY_PID=""
REDIS_PID=""

cleanup() {
  if [ -n "$PROXY_PID" ]; then kill "$PROXY_PID" 2>/dev/null || true; fi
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
    > /tmp/orosbox-redis.log 2>&1 &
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
PGPASSWORD="$PGPASSWORD" psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" >/dev/null <<'SQL'
CREATE TABLE IF NOT EXISTS templates (
    id          TEXT PRIMARY KEY,
    image       TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE TABLE IF NOT EXISTS audit_events (
    id         BIGSERIAL PRIMARY KEY,
    sandbox_id TEXT NOT NULL,
    event      TEXT NOT NULL,
    node_id    TEXT NOT NULL DEFAULT '',
    detail     JSONB NOT NULL DEFAULT '{}',
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS audit_events_sandbox_idx ON audit_events (sandbox_id);
TRUNCATE audit_events;
DELETE FROM templates;
SQL

echo "== build =="
(cd controlplane && mkdir -p bin && \
  go build -o bin/controlplane ./cmd/controlplane && \
  go build -o bin/client-proxy ./cmd/client-proxy)
(cd nodeagent && cargo build --quiet)

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --redis-addr "127.0.0.1:$REDIS_PORT" \
  --postgres-dsn "$PG_DSN" \
  --ingress-port 8080 > /tmp/orosbox-controlplane.log 2>&1 &
CP_PID=$!

echo "== start node agent (gVisor) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime gvisor \
  --runsc-path ./bin/runsc \
  --template-dir ./templates \
  --state-dir "$STATE_DIR" \
  --overlay-mode memory \
  --cpu-millicores 4000 \
  --memory-mb 8192 \
  --max-sandboxes 16 > /tmp/orosbox-nodeagent.log 2>&1 &
NA_PID=$!

echo "== start client proxy =="
./controlplane/bin/client-proxy \
  --listen 127.0.0.1:18081 \
  --redis-addr "127.0.0.1:$REDIS_PORT" \
  --domain .sandbox.local \
  --default-port 8080 > /tmp/orosbox-proxy.log 2>&1 &
PROXY_PID=$!

echo "== wait for control plane =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/healthz >/dev/null 2>&1 && break
  sleep 0.2
done

echo "== wait for node + template =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/v1/nodes 2>/dev/null | grep -q '"alpine"' && break
  sleep 0.2
done

echo "== create sandbox =="
CREATE=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"network_policy":{"allow":[{"host":"example.com","port":443}]}}')
echo "$CREATE" | python3 -m json.tool
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
PROXY_URL=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("proxy_url",""))')
[ -n "$PROXY_URL" ] || { echo "FAIL: no proxy_url"; exit 1; }

exec_cmd() {
  local sid="$1"
  shift
  curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$sid/exec" \
    -H 'Content-Type: application/json' \
    -d "{\"command\":[\"/bin/sh\",\"-c\",\"$1\"],\"timeout_ms\":20000}" \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.stdout.write(d.get("stdout","")); sys.stderr.write(d.get("stderr","")); sys.exit(d.get("exit_code",0))'
}

echo "== redis routing =="
ROUTING=$(redis-cli -p "$REDIS_PORT" --raw GET "sandbox:routing:$SANDBOX_ID")
echo "$ROUTING"
echo "$ROUTING" | grep -q "$SANDBOX_ID" || { echo "FAIL: routing missing"; exit 1; }
echo "$ROUTING" | grep -q '10\.200\.' || { echo "FAIL: routing sandbox IP missing"; exit 1; }

echo "== start HTTP server in sandbox =="
SCRIPT=$(base64 -w0 <<'EOF'
#!/bin/sh
while true; do
  printf 'HTTP/1.1 200 OK\r\nContent-Length: 6\r\nConnection: close\r\n\r\nhello\n' | nc -l -p 8080
done
EOF
)
exec_cmd "$SANDBOX_ID" "echo $SCRIPT | base64 -d > /tmp/serve.sh; chmod +x /tmp/serve.sh; nohup /tmp/serve.sh >/tmp/serve.log 2>&1 &"

echo "== request through client proxy =="
BODY=""
for _ in $(seq 1 40); do
  BODY=$(curl -sS -H "Host: $SANDBOX_ID.sandbox.local" http://127.0.0.1:18081/ 2>/dev/null || true)
  [ "$BODY" = "hello" ] && break
  sleep 0.2
done
echo "body: $BODY"
[ "$BODY" = "hello" ] || { echo "FAIL: client-proxy response"; exit 1; }

echo "== postgres audit =="
COUNT=$(PGPASSWORD="$PGPASSWORD" psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
  "SELECT count(*) FROM audit_events WHERE sandbox_id='$SANDBOX_ID' AND event='create'")
echo "create audit events: $COUNT"
[ "$COUNT" = "1" ] || { echo "FAIL: create audit missing"; exit 1; }

echo "== delete =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "== routing removed =="
ROUTING_AFTER=$(redis-cli -p "$REDIS_PORT" --raw GET "sandbox:routing:$SANDBOX_ID")
[ -z "$ROUTING_AFTER" ] || { echo "FAIL: routing still present: $ROUTING_AFTER"; exit 1; }

echo "== postgres delete audit =="
COUNT=$(PGPASSWORD="$PGPASSWORD" psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
  "SELECT count(*) FROM audit_events WHERE sandbox_id='$SANDBOX_ID' AND event='delete'")
echo "delete audit events: $COUNT"
[ "$COUNT" = "1" ] || { echo "FAIL: delete audit missing"; exit 1; }

echo "e2e-state OK"
