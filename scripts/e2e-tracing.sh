#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

OTELCOL_VERSION="0.167.0"
OTELCOL="${OTELCOL:-/tmp/orosbox-otelcol}"
STATE_DIR="/tmp/orosbox/tracing-$$"
OTEL_LOG="$STATE_DIR/otelcol.log"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""
COL_PID=""

cleanup() {
  if [ -n "$NA_PID" ]; then kill "$NA_PID" 2>/dev/null || true; fi
  if [ -n "$CP_PID" ]; then kill "$CP_PID" 2>/dev/null || true; fi
  if [ -n "$COL_PID" ]; then kill "$COL_PID" 2>/dev/null || true; fi
  rm -rf "$STATE_DIR" 2>/dev/null || true
}
trap cleanup EXIT

echo "== install otelcol =="
if [ ! -x "$OTELCOL" ]; then
  curl -fsSL -o /tmp/otelcol.tar.gz \
    "https://github.com/open-telemetry/opentelemetry-collector-releases/releases/download/v${OTELCOL_VERSION}/otelcol_${OTELCOL_VERSION}_linux_amd64.tar.gz"
  tar -xzf /tmp/otelcol.tar.gz -C /tmp otelcol
  mv /tmp/otelcol "$OTELCOL"
  rm /tmp/otelcol.tar.gz
fi
"$OTELCOL" --version

echo "== install runsc =="
./scripts/install-runsc.sh

echo "== fetch alpine template =="
./scripts/fetch-template.sh

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

cat > "$STATE_DIR/otelcol.yaml" <<'EOF'
receivers:
  otlp:
    protocols:
      grpc:
        endpoint: 127.0.0.1:4317
processors:
  batch:
    timeout: 1s
exporters:
  debug:
    verbosity: detailed
service:
  pipelines:
    traces:
      receivers: [otlp]
      processors: [batch]
      exporters: [debug]
EOF

echo "== start otelcol =="
"$OTELCOL" --config="$STATE_DIR/otelcol.yaml" > "$OTEL_LOG" 2>&1 &
COL_PID=$!
for _ in $(seq 1 50); do
  grep -q "Everything is ready" "$OTEL_LOG" 2>/dev/null && break
  sleep 0.2
done

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --otel-endpoint 127.0.0.1:4317 \
  --otel-insecure > /tmp/orosbox-tracing-cp.log 2>&1 &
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
  --max-sandboxes 16 \
  --otel-endpoint http://127.0.0.1:4317 > /tmp/orosbox-tracing-na.log 2>&1 &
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

echo "== exercise the stack =="
SANDBOX_ID=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}' \
  | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
echo "sandbox: $SANDBOX_ID"
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/exec" \
  -H 'Content-Type: application/json' \
  -d '{"command":["echo","traced"]}' >/dev/null
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" -o /dev/null
echo "requests done"

echo "== wait for spans to flush =="
sleep 5

python3 - "$OTEL_LOG" "$SANDBOX_ID" <<'PY'
import re
import sys

log = open(sys.argv[1]).read()
sandbox_id = sys.argv[2]

span_re = re.compile(
    r"Trace ID\s+:\s*([0-9a-f]+)\n\s+Parent ID\s+:\s*([0-9a-f]*)\n\s+ID\s+:\s*([0-9a-f]+)\n\s+Name\s+:\s*(.+)"
)
spans = [
    {"trace_id": m[0], "parent_id": m[1], "span_id": m[2], "name": m[3].strip()}
    for m in span_re.findall(log)
]

required = [
    "POST /v1/sandboxes",
    "scheduler.place",
    "node.v1.NodeService/CreateSandbox",
    "node.create_sandbox",
    "node.exec",
]
names = {span["name"] for span in spans}
missing = [name for name in required if name not in names]
assert not missing, f"missing spans: {missing}; have {sorted(names)}"

http_span = next(span for span in spans if span["name"] == "POST /v1/sandboxes")
node_span = next(span for span in spans if span["name"] == "node.create_sandbox")
assert node_span["trace_id"] == http_span["trace_id"], (
    f"trace id mismatch: http={http_span['trace_id']} node={node_span['trace_id']}"
)
assert node_span["parent_id"], "node.create_sandbox has no parent span"
assert f"sandbox_id: Str({sandbox_id})" in log, "sandbox_id attribute missing from spans"
assert "service.name: Str(orosbox-nodeagent)" in log, "node agent resource missing"

print("span names:", sorted(names))
print("trace id:", http_span["trace_id"])
print("e2e-tracing OK")
PY
