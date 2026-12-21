#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

STATE_DIR="/tmp/orosbox/observability-$$"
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

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane (reconcile 1s) =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --reconcile-interval 1s > /tmp/orosbox-observability-cp.log 2>&1 &
CP_PID=$!

echo "== start node agent (mock) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime mock \
  --templates alpine \
  --state-dir "$STATE_DIR" > /tmp/orosbox-observability-na.log 2>&1 &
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

echo "== create/exec/delete =="
CREATE=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}')
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
echo "sandbox: $SANDBOX_ID"

curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/exec" \
  -H 'Content-Type: application/json' \
  -d '{"command":["echo","metrics"],"timeout_ms":10000}' >/dev/null

curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -o /dev/null -w 'delete HTTP %{http_code}\n'

echo "== wait for reconcile metrics =="
sleep 2

echo "== scrape /metrics =="
curl -fsS http://127.0.0.1:18080/metrics > /tmp/orosbox-observability-metrics.txt
head -20 /tmp/orosbox-observability-metrics.txt

echo "== assert metrics =="
grep -q 'orosbox_http_requests_total{.*route="/v1/sandboxes".*status="201"' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: create request metric missing"
  exit 1
}
grep -q 'orosbox_http_requests_total{.*route="/v1/sandboxes/{id}/exec".*status="200"' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: exec request metric missing"
  exit 1
}
grep -q 'orosbox_active_sandboxes 0' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: active sandboxes metric wrong"
  exit 1
}
grep -q 'orosbox_active_routing_records 0' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: routing records metric wrong"
  exit 1
}
grep -q 'orosbox_healthy_nodes 1' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: healthy nodes metric missing"
  exit 1
}
grep -q 'orosbox_node_allocatable_cpu_millicores{node="node-1"}' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: node allocatable CPU metric missing"
  exit 1
}
grep -q 'orosbox_reconcile_passes_total' /tmp/orosbox-observability-metrics.txt || {
  echo "FAIL: reconcile metric missing"
  exit 1
}

echo "e2e-observability OK"
