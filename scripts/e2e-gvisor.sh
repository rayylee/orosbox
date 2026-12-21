#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"
OVERLAY_MODE="${OVERLAY_MODE:-memory}"

echo "== install runsc =="
./scripts/install-runsc.sh

echo "== fetch alpine template =="
./scripts/fetch-template.sh

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

STATE_DIR="/tmp/orosbox/sandboxes-$$"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""
cleanup() {
  if [ -n "$CP_PID" ]; then kill "$CP_PID" 2>/dev/null || true; fi
  if [ -n "$NA_PID" ]; then kill "$NA_PID" 2>/dev/null || true; fi
  rm -rf "$STATE_DIR" 2>/dev/null || true
}
trap cleanup EXIT

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s > /tmp/orosbox-controlplane.log 2>&1 &
CP_PID=$!

echo "== start node agent (gVisor + overlay: $OVERLAY_MODE) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime gvisor \
  --runsc-path ./bin/runsc \
  --template-dir ./templates \
  --state-dir "$STATE_DIR" \
  --overlay-mode "$OVERLAY_MODE" \
  --cpu-millicores 4000 \
  --memory-mb 8192 \
  --max-sandboxes 16 > /tmp/orosbox-nodeagent.log 2>&1 &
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

echo "== nodes =="
curl -fsS http://127.0.0.1:18080/v1/nodes | python3 -m json.tool

create_sandbox() {
  curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
    -H 'Content-Type: application/json' \
    -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"network_policy":{"allow":[{"host":"example.com","port":443}]}}'
}

echo "== create sandbox A (alpine + egress policy) =="
CREATE_A=$(create_sandbox)
echo "$CREATE_A" | python3 -m json.tool
SANDBOX_ID_A=$(echo "$CREATE_A" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
PROXY_URL=$(echo "$CREATE_A" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("proxy_url",""))')
[ -n "$PROXY_URL" ] || { echo "FAIL: no proxy_url in create response"; exit 1; }

exec_cmd() {
  local sid="$1"
  shift
  curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$sid/exec" \
    -H 'Content-Type: application/json' \
    -d "{\"command\":[\"/bin/sh\",\"-c\",\"$1\"],\"timeout_ms\":20000}" \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.stdout.write(d.get("stdout","")); sys.stderr.write(d.get("stderr","")); sys.exit(d.get("exit_code",0))'
}

echo "== uname =="
UNAME=$(exec_cmd "$SANDBOX_ID_A" "uname -a")
echo "$UNAME"
echo "$UNAME" | grep -q gvisor || { echo "FAIL: not running under gVisor"; exit 1; }

echo "== network =="
NET=$(exec_cmd "$SANDBOX_ID_A" "cat /proc/net/dev")
echo "$NET"
if echo "$NET" | grep -Eq 'tap0|docker0|eth0'; then
  echo "FAIL: unexpected host interface"
  exit 1
fi
echo "$NET" | grep -q 'lo:' || { echo "FAIL: lo missing"; exit 1; }
echo "$NET" | grep -q 'vpeer-xsbx-' || { echo "FAIL: sandbox veth missing"; exit 1; }

echo "== egress allowed =="
ALLOWED=$(exec_cmd "$SANDBOX_ID_A" "curl -sS -x $PROXY_URL -I https://example.com")
echo "$ALLOWED" | head -5
echo "$ALLOWED" | grep -q 'HTTP/' || { echo "FAIL: allowed egress failed"; exit 1; }

echo "== egress denied =="
set +e
DENIED=$(exec_cmd "$SANDBOX_ID_A" "curl -sS -x $PROXY_URL -I https://httpbin.org")
DENIED_RC=$?
set -e
echo "$DENIED" | head -5
[ "$DENIED_RC" -ne 0 ] || { echo "FAIL: denied egress succeeded"; exit 1; }

echo "== direct egress blocked =="
set +e
DIRECT=$(exec_cmd "$SANDBOX_ID_A" "curl -sS --noproxy '*' -I https://example.com")
DIRECT_RC=$?
set -e
echo "$DIRECT" | head -5
[ "$DIRECT_RC" -ne 0 ] || { echo "FAIL: direct egress succeeded"; exit 1; }

echo "== echo =="
OUT=$(exec_cmd "$SANDBOX_ID_A" "echo hello-from-gvisor")
echo "$OUT"
[ "$OUT" = "hello-from-gvisor" ] || { echo "FAIL: unexpected exec output"; exit 1; }

echo "== create sandbox B (same template) =="
CREATE_B=$(create_sandbox)
echo "$CREATE_B" | python3 -m json.tool
SANDBOX_ID_B=$(echo "$CREATE_B" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== overlay isolation =="
WRITE_A=$(exec_cmd "$SANDBOX_ID_A" "echo overlay-ok > /root/overlay-test.txt && cat /root/overlay-test.txt")
echo "$WRITE_A"
[ "$WRITE_A" = "overlay-ok" ] || { echo "FAIL: overlay write failed"; exit 1; }

set +e
READ_B=$(exec_cmd "$SANDBOX_ID_B" "cat /root/overlay-test.txt" 2>&1)
READ_B_RC=$?
set -e
echo "$READ_B" | head -5
[ "$READ_B_RC" -ne 0 ] || { echo "FAIL: sandbox B sees sandbox A's overlay write"; exit 1; }

[ ! -f templates/alpine/rootfs/root/overlay-test.txt ] || {
  echo "FAIL: template rootfs was modified"
  exit 1
}

BUNDLE_KB=$(du -sk "$STATE_DIR/$SANDBOX_ID_A" | cut -f1)
echo "bundle size: ${BUNDLE_KB} KB"
[ "$BUNDLE_KB" -lt 2048 ] || { echo "FAIL: bundle too large; overlay not used?"; exit 1; }

echo "== delete =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_B" \
  -o /dev/null -w 'HTTP %{http_code}\n'
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A" \
  -o /dev/null -w 'HTTP %{http_code}\n'
curl -sS -o /dev/null -w 'HTTP %{http_code}\n' \
  "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A"

echo "e2e-gvisor OK"
