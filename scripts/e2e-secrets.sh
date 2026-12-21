#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

PGHOST=127.0.0.1
PGUSER=orosbox
PGPASSWORD=orosbox
PGDATABASE=orosbox
PG_DSN="postgres://orosbox:orosbox@127.0.0.1:5432/orosbox?sslmode=disable"
MASTER_KEY="$(head -c 32 /dev/urandom | base64 -w0)"
STATE_DIR="/tmp/orosbox/secrets-$$"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""

cleanup() {
  if [ -n "$NA_PID" ]; then kill "$NA_PID" 2>/dev/null || true; fi
  if [ -n "$CP_PID" ]; then kill "$CP_PID" 2>/dev/null || true; fi
  rm -rf "$STATE_DIR" 2>/dev/null || true
}
trap cleanup EXIT

echo "== install runsc =="
./scripts/install-runsc.sh

echo "== fetch alpine template =="
./scripts/fetch-template.sh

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

echo "== start control plane (secrets enabled) =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --postgres-dsn "$PG_DSN" \
  --secrets-master-key "$MASTER_KEY" > /tmp/orosbox-secrets-cp.log 2>&1 &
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
  --max-sandboxes 16 > /tmp/orosbox-secrets-na.log 2>&1 &
NA_PID=$!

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

echo "== create secret =="
SECRET_RESP=$(curl -fsS -X POST http://127.0.0.1:18080/v1/secrets \
  -H 'Content-Type: application/json' \
  -H 'X-Team-ID: team-a' \
  -d '{"name":"MY_SECRET","value":"super-secret-value"}' \
  -w '\n%{http_code}')
echo "$SECRET_RESP" | sed '$d' | python3 -m json.tool
[ "$(echo "$SECRET_RESP" | tail -n1)" = "201" ] || { echo "FAIL: create secret"; exit 1; }
echo "$SECRET_RESP" | grep -q 'super-secret-value' && { echo "FAIL: secret value leaked in create response"; exit 1; }

echo "== list secrets =="
LIST=$(curl -fsS http://127.0.0.1:18080/v1/secrets -H 'X-Team-ID: team-a')
echo "$LIST" | python3 -m json.tool
echo "$LIST" | grep -q 'super-secret-value' && { echo "FAIL: secret value leaked in list"; exit 1; }
echo "$LIST" | grep -q 'MY_SECRET' || { echo "FAIL: secret missing from list"; exit 1; }

echo "== create sandbox with secret =="
CREATE=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -H 'X-Team-ID: team-a' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"secret_names":["MY_SECRET"]}')
echo "$CREATE" | python3 -m json.tool
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
echo "$CREATE" | grep -q 'super-secret-value' && { echo "FAIL: secret value leaked in create sandbox response"; exit 1; }

echo "== secret available in sandbox =="
EXEC=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/exec" \
  -H 'Content-Type: application/json' \
  -d '{"command":["/bin/sh","-c","echo $MY_SECRET"],"timeout_ms":20000}')
echo "$EXEC" | python3 -m json.tool
VALUE=$(echo "$EXEC" | python3 -c 'import json,sys; print(json.load(sys.stdin)["stdout"].strip())')
[ "$VALUE" = "super-secret-value" ] || { echo "FAIL: secret not injected: $VALUE"; exit 1; }

echo "== sandbox GET does not leak =="
GET=$(curl -fsS "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" -H 'X-Team-ID: team-a')
echo "$GET" | python3 -m json.tool
echo "$GET" | grep -q 'super-secret-value' && { echo "FAIL: secret value leaked in GET"; exit 1; }

echo "== audit does not leak =="
AUDIT=$(PGPASSWORD="$PGPASSWORD" psql -h "$PGHOST" -U "$PGUSER" -d "$PGDATABASE" -tAc \
  "SELECT detail::text FROM audit_events WHERE sandbox_id='$SANDBOX_ID' AND event='create'")
echo "$AUDIT"
echo "$AUDIT" | grep -q 'super-secret-value' && { echo "FAIL: secret value leaked in audit"; exit 1; }
echo "$AUDIT" | grep -q 'secret_names' || { echo "FAIL: audit missing secret_names"; exit 1; }

echo "== cross-team secret is not visible =="
CODE=$(curl -s -o /tmp/orosbox-secrets-cross.json -w '%{http_code}' \
  -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -H 'X-Team-ID: team-b' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"secret_names":["MY_SECRET"]}')
echo "code: $CODE"
cat /tmp/orosbox-secrets-cross.json
[ "$CODE" = "400" ] || { echo "FAIL: cross-team secret not rejected"; exit 1; }

echo "== delete secret =="
curl -fsS -X DELETE http://127.0.0.1:18080/v1/secrets/MY_SECRET \
  -H 'X-Team-ID: team-a' -o /dev/null -w 'HTTP %{http_code}\n'

echo "== deleted secret cannot be used =="
CODE=$(curl -s -o /tmp/orosbox-secrets-missing.json -w '%{http_code}' \
  -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -H 'X-Team-ID: team-a' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"secret_names":["MY_SECRET"]}')
echo "code: $CODE"
[ "$CODE" = "400" ] || { echo "FAIL: missing secret not rejected"; exit 1; }

echo "== delete sandbox =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -H 'X-Team-ID: team-a' -o /dev/null -w 'HTTP %{http_code}\n'

echo "e2e-secrets OK"
