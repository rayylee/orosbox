#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s > /tmp/orosbox-controlplane.log 2>&1 &
CP_PID=$!

echo "== start node agent =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --cpu-millicores 4000 \
  --memory-mb 8192 \
  --max-sandboxes 16 \
  --templates python,ubuntu \
  --runtime mock > /tmp/orosbox-nodeagent.log 2>&1 &
NA_PID=$!

cleanup() {
  kill "$CP_PID" "$NA_PID" 2>/dev/null || true
}
trap cleanup EXIT

echo "== wait for control plane =="
for _ in $(seq 1 50); do
  if curl -fsS http://127.0.0.1:18080/healthz >/dev/null 2>&1; then
    break
  fi
  sleep 0.2
done

echo "== wait for node heartbeat =="
for _ in $(seq 1 50); do
  if curl -fsS http://127.0.0.1:18080/v1/nodes 2>/dev/null | grep -q '"id":"node-1"'; then
    break
  fi
  sleep 0.2
done

echo "== nodes =="
curl -fsS http://127.0.0.1:18080/v1/nodes | python3 -m json.tool

echo "== create =="
CREATE=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"python","cpu_millicores":1000,"memory_mb":512,"command":["echo","hi"]}')
echo "$CREATE" | python3 -m json.tool
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== exec =="
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/exec" \
  -H 'Content-Type: application/json' \
  -d '{"command":["echo","hello"],"timeout_ms":5000}' | python3 -m json.tool

echo "== get =="
curl -fsS "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" | python3 -m json.tool

echo "== delete =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "== get after delete =="
curl -sS -o /dev/null -w 'HTTP %{http_code}\n' \
  "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID"

echo "e2e OK"
