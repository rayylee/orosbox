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
STATE_DIR="/tmp/orosbox/lifecycle-$$"
HOOK_PORT=18099
HOOK_LOG="$STATE_DIR/events.jsonl"
HOOK_SECRET="$STATE_DIR/hook.secret"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""
HOOK_PID=""
WEBHOOK_ID=""

cleanup() {
  if [ -n "$WEBHOOK_ID" ]; then
    curl -sS -X DELETE "http://127.0.0.1:18080/v1/webhooks/$WEBHOOK_ID" \
      -H "X-Team-ID: $TEAM_ID" -o /dev/null 2>/dev/null || true
  fi
  if [ -n "$HOOK_PID" ]; then kill "$HOOK_PID" 2>/dev/null || true; fi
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

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --postgres-dsn "$PG_DSN" \
  --reconcile-interval 1s \
  --ttl-sweep-interval 1s \
  --exited-ttl 5s > /tmp/orosbox-lifecycle-cp.log 2>&1 &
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
  --max-sandboxes 16 > /tmp/orosbox-lifecycle-na.log 2>&1 &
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

TEAM_ID="lifecycle-$$"
curl -fsS -X POST http://127.0.0.1:18080/v1/admin/teams \
  -H 'Content-Type: application/json' \
  -d "{\"id\":\"$TEAM_ID\",\"name\":\"Lifecycle $TEAM_ID\"}" >/dev/null
TEAM=(-H "X-Team-ID: $TEAM_ID")

create_sandbox() {
  curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
    "${TEAM[@]}" -H 'Content-Type: application/json' -d "$1"
}

echo "== register webhook =="
HOOK=$(curl -fsS -X POST http://127.0.0.1:18080/v1/webhooks \
  "${TEAM[@]}" -H 'Content-Type: application/json' \
  -d "{\"url\":\"http://127.0.0.1:$HOOK_PORT/hook\"}")
echo "$HOOK" | python3 -m json.tool
WEBHOOK_ID=$(echo "$HOOK" | python3 -c 'import json,sys; print(json.load(sys.stdin)["id"])')
echo "$HOOK" | python3 -c 'import json,sys; print(json.load(sys.stdin)["secret"])' > "$HOOK_SECRET"

echo "== start webhook receiver =="
python3 - "$HOOK_LOG" "$HOOK_SECRET" "$HOOK_PORT" <<'PY' &
import hashlib, hmac, http.server, json, sys

log_path, secret_path, port = sys.argv[1], sys.argv[2], int(sys.argv[3])
secret = open(secret_path).read().strip().encode()

class Handler(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", "0") or 0))
        timestamp = self.headers.get("X-Orosbox-Timestamp", "")
        signature = self.headers.get("X-Orosbox-Signature", "")
        expected = "sha256=" + hmac.new(secret, timestamp.encode() + b"." + body, hashlib.sha256).hexdigest()
        event = json.loads(body)
        record = {
            "event": event["type"],
            "sandbox_id": event["sandbox_id"],
            "signature_ok": hmac.compare_digest(signature, expected),
        }
        with open(log_path, "a") as handle:
            handle.write(json.dumps(record) + "\n")
        self.send_response(200)
        self.end_headers()

    def log_message(self, *args):
        pass

http.server.HTTPServer(("127.0.0.1", port), Handler).serve_forever()
PY
HOOK_PID=$!
sleep 1

echo "== create sandbox with TTL =="
CREATE=$(create_sandbox '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"ttl_seconds":3}')
echo "$CREATE" | python3 -m json.tool
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
sleep 0.5
INFO=$(curl -fsS http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID "${TEAM[@]}")
echo "$INFO" | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d.get("expires_at"), d; print("expires_at:", d["expires_at"])'

echo "== list sandboxes =="
LIST=$(curl -fsS http://127.0.0.1:18080/v1/sandboxes "${TEAM[@]}")
echo "$LIST" | python3 -c '
import json, sys
items = json.load(sys.stdin)
ids = [item["id"] for item in items]
assert len(ids) >= 1, ids
assert ids[0] == sys.argv[1], ids
print("listed:", ids)
' "$SANDBOX_ID"

echo "== wait for TTL expiry =="
CODE=""
for _ in $(seq 1 20); do
  CODE=$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID "${TEAM[@]}")
  [ "$CODE" = "404" ] && break
  sleep 0.5
done
echo "get after TTL: HTTP $CODE"
[ "$CODE" = "404" ] || { echo "FAIL: TTL sandbox was not reaped"; exit 1; }

echo "== exited sandbox reports exit code and is reaped =="
EXIT_CREATE=$(create_sandbox '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"command":["/bin/sh","-c","sleep 2"]}')
EXIT_ID=$(echo "$EXIT_CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
EXIT_STATUS=""
EXIT_CODE=""
for _ in $(seq 1 30); do
  INFO=$(curl -fsS http://127.0.0.1:18080/v1/sandboxes/$EXIT_ID "${TEAM[@]}" 2>/dev/null) || { sleep 0.5; continue; }
  EXIT_STATUS=$(echo "$INFO" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')
  EXIT_CODE=$(echo "$INFO" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("exit_code"))')
  [ "$EXIT_STATUS" = "exited" ] && break
  sleep 0.5
done
echo "status=$EXIT_STATUS exit_code=$EXIT_CODE"
[ "$EXIT_STATUS" = "exited" ] || { echo "FAIL: sandbox did not report exited"; exit 1; }
[ "$EXIT_CODE" = "0" ] || { echo "FAIL: exit code $EXIT_CODE, want 0"; exit 1; }

echo "== webhook events =="
for _ in $(seq 1 20); do
  if [ -f "$HOOK_LOG" ] && grep -q 'sandbox.created' "$HOOK_LOG" && grep -q 'sandbox.expired' "$HOOK_LOG"; then
    break
  fi
  sleep 0.5
done
cat "$HOOK_LOG" 2>/dev/null || true
python3 - "$HOOK_LOG" <<'PY'
import json, sys
records = [json.loads(line) for line in open(sys.argv[1])]
events = {record["event"] for record in records}
assert "sandbox.created" in events, events
assert "sandbox.expired" in events, events
bad = [record for record in records if not record["signature_ok"]]
assert not bad, bad
print("webhook events:", sorted(events), "signatures ok")
PY

echo "== metrics =="
curl -fsS http://127.0.0.1:18080/metrics | grep -E 'sandboxes_(expired|exited)_total' | grep -v '^#'

echo "e2e-lifecycle OK"
