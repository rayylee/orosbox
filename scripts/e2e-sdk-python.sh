#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

STATE_DIR="/tmp/orosbox/sdk-python-$$"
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

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s > /tmp/orosbox-sdk-python-cp.log 2>&1 &
CP_PID=$!

echo "== start node agent (mock) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime mock \
  --templates alpine \
  --state-dir "$STATE_DIR" > /tmp/orosbox-sdk-python-na.log 2>&1 &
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

echo "== run SDK e2e =="
PYTHONPATH="$ROOT/sdk/python/src" python3 - <<'PY'
from orosbox import (
    Client,
    NetworkPolicy,
    NetworkRule,
    NotFoundError,
    Sandbox,
)

client = Client("http://127.0.0.1:18080", team_id="default")

nodes = client.list_nodes()
assert any(node.id == "node-1" for node in nodes), nodes
print("nodes:", [node.id for node in nodes])

policy = NetworkPolicy(allow=(NetworkRule(host="example.com", port=443),))
first = client.create_sandbox(
    template_id="alpine",
    network_policy=policy,
    idempotency_key="sdk-1",
)
print("created:", first.id, first.status)
assert first.status == "running", first

replay = client.create_sandbox(
    template_id="alpine",
    network_policy=policy,
    idempotency_key="sdk-1",
)
assert replay.id == first.id, (replay.id, first.id)
print("idempotent replay:", replay.id)

result = client.exec(first.id, "echo hello-from-sdk")
print("exec:", result.exit_code, repr(result.stdout))
assert result.exit_code == 0, result
assert "echo hello-from-sdk" in result.stdout, result

paused = client.pause(first.id)
print("pause:", paused.status)
assert paused.status == "paused", paused

resumed = client.resume(first.id)
print("resume:", resumed.status)
assert resumed.status == "running", resumed

with Sandbox.create(client, template_id="alpine", idempotency_key="sdk-2") as sbx:
    print("context sandbox:", sbx.id, sbx.info.status)
    assert sbx.info.status == "running", sbx.info
    ctx_result = sbx.exec("echo ctx")
    assert ctx_result.exit_code == 0, ctx_result
    context_id = sbx.id

try:
    client.get_sandbox(context_id)
except NotFoundError:
    print("context sandbox auto-deleted:", context_id)
else:
    raise AssertionError("context sandbox was not deleted")

client.delete_sandbox(first.id)
print("deleted:", first.id)
print("sdk-python e2e OK")
PY

echo "e2e-sdk-python OK"
