#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

STATE_DIR="/tmp/orosbox/files-$$"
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

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s > /tmp/orosbox-files-cp.log 2>&1 &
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
  --max-sandboxes 16 > /tmp/orosbox-files-na.log 2>&1 &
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

echo "== create sandbox =="
CREATE=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}')
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
echo "sandbox: $SANDBOX_ID"

files_post() {
  local action="$1"
  local body="$2"
  curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/files/$action" \
    -H 'Content-Type: application/json' \
    -d "$body" \
    -w '\n%{http_code}'
}

echo "== write text file =="
TEXT_B64=$(printf 'hello files\n' | base64 -w0)
WRITE=$(files_post write "{\"path\":\"/tmp/hello.txt\",\"content\":\"$TEXT_B64\",\"mode\":420}")
echo "$WRITE"
[ "$(echo "$WRITE" | tail -n1)" = "200" ] || { echo "FAIL: write"; exit 1; }

echo "== read text file =="
READ=$(files_post read '{"path":"/tmp/hello.txt"}')
echo "$READ" | sed '$d' | python3 -m json.tool
[ "$(echo "$READ" | tail -n1)" = "200" ] || { echo "FAIL: read"; exit 1; }
READ_CONTENT=$(echo "$READ" | sed '$d' | python3 -c 'import base64,json,sys; print(base64.b64decode(json.load(sys.stdin)["content"]).decode(), end="")')
[ "$READ_CONTENT" = "hello files" ] || { echo "FAIL: read content: $READ_CONTENT"; exit 1; }

echo "== list files =="
LIST=$(files_post list '{"path":"/tmp","recursive":false}')
echo "$LIST" | sed '$d' | python3 -m json.tool
[ "$(echo "$LIST" | tail -n1)" = "200" ] || { echo "FAIL: list"; exit 1; }
echo "$LIST" | sed '$d' | python3 -c 'import json,sys; entries=json.load(sys.stdin)["entries"]; assert any(e["path"].endswith("hello.txt") for e in entries), entries' || {
  echo "FAIL: list missing hello.txt"
  exit 1
}

echo "== binary round trip =="
BIN_B64=$(python3 -c 'import base64; print(base64.b64encode(bytes(range(256))).decode())')
WRITE_BIN=$(files_post write "{\"path\":\"/tmp/blob.bin\",\"content\":\"$BIN_B64\",\"mode\":420}")
[ "$(echo "$WRITE_BIN" | tail -n1)" = "200" ] || { echo "FAIL: write binary"; exit 1; }
READ_BIN=$(files_post read '{"path":"/tmp/blob.bin"}')
READ_BIN_B64=$(echo "$READ_BIN" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["content"])')
python3 -c 'import base64,sys; assert base64.b64decode(sys.argv[1]) == bytes(range(256))' "$READ_BIN_B64" || {
  echo "FAIL: binary content mismatch"
  exit 1
}

echo "== path traversal rejected =="
CODE=$(curl -s -o /tmp/orosbox-files-traversal.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/files/write" \
  -H 'Content-Type: application/json' \
  -d "{\"path\":\"../etc/passwd\",\"content\":\"$TEXT_B64\",\"mode\":420}")
echo "code: $CODE"
cat /tmp/orosbox-files-traversal.json
[ "$CODE" = "400" ] || { echo "FAIL: traversal not rejected"; exit 1; }

echo "== delete file =="
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/files/delete" \
  -H 'Content-Type: application/json' \
  -d '{"path":"/tmp/hello.txt"}' \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "== read deleted file =="
CODE=$(curl -s -o /tmp/orosbox-files-missing.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/files/read" \
  -H 'Content-Type: application/json' \
  -d '{"path":"/tmp/hello.txt"}')
echo "code: $CODE"
cat /tmp/orosbox-files-missing.json
[ "$CODE" = "404" ] || { echo "FAIL: deleted file not 404"; exit 1; }

echo "== delete sandbox =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "e2e-files OK"
