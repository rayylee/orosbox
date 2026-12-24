#!/usr/bin/env bash
# FC-1 acceptance: Firecracker microVM + envd over vsock, create / exec /
# pause / resume / delete, no guest network. Requires /dev/kvm, firecracker
# and mkfs.ext4 on the host.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"
CREATE_BUDGET_MS="${FC_CREATE_BUDGET_MS:-1500}"

fail() { echo "FAIL: $*"; exit 1; }

echo "== prerequisites =="
[ -w /dev/kvm ] || fail "/dev/kvm is not accessible"
command -v mkfs.ext4 >/dev/null || fail "mkfs.ext4 not found"

echo "== firecracker =="
# v1.16.1 and older hang host-initiated vsock connections after pause/resume
# (firecracker#6100); install a pinned release with the fix unless the caller
# supplied FIRECRACKER=<binary>.
./scripts/install-firecracker.sh
FIRECRACKER="${FIRECRACKER:-$ROOT/bin/firecracker}"
FC_VERSION="$("$FIRECRACKER" --version 2>&1 | head -1 | sed -E 's/^Firecracker v//')"
echo "using $FIRECRACKER (v$FC_VERSION)"
if python3 - "$FC_VERSION" <<'EOF'
import sys
parts = [int(p) for p in sys.argv[1].split(".")]
sys.exit(0 if (parts[0], parts[1], parts[2]) < (1, 16, 2) else 1)
EOF
then
  fail "firecracker v$FC_VERSION hangs vsock exec after pause/resume; use >= 1.16.2"
fi

echo "== guest kernel =="
./scripts/fetch-firecracker-kernel.sh

echo "== envd (static musl) =="
(cd envd && cargo build --release --target x86_64-unknown-linux-musl --quiet)

echo "== template image =="
./scripts/build-template-ext4.sh alpine

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

STATE_DIR="/tmp/orosbox/firecracker-$$"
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

echo "== start node agent (firecracker) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime firecracker \
  --firecracker-bin "$FIRECRACKER" \
  --kernel-path ./bin/vmlinux-6.1 \
  --template-dir ./templates \
  --state-dir "$STATE_DIR" \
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

exec_cmd() {
  local sid="$1"
  local script="$2"
  curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$sid/exec" \
    -H 'Content-Type: application/json' \
    -d "$(python3 -c 'import json,sys; print(json.dumps({"command":["/bin/sh","-c",sys.argv[1]],"timeout_ms":20000}))' "$script")" \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.stdout.write(d.get("stdout","")); sys.stderr.write(d.get("stderr","")); sys.exit(d.get("exit_code",0))'
}

echo "== create sandbox A (alpine, env injected) =="
T0=$(date +%s%N)
CREATE_A=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"env":{"GREETING":"from-env"}}')
T1=$(date +%s%N)
CREATE_MS=$(( (T1 - T0) / 1000000 ))
echo "$CREATE_A" | python3 -m json.tool
echo "create took ${CREATE_MS} ms (firecracker spawn -> guest booted -> envd ready)"
[ "$CREATE_MS" -le "$CREATE_BUDGET_MS" ] || fail "create exceeded the ${CREATE_BUDGET_MS} ms budget"
SANDBOX_ID_A=$(echo "$CREATE_A" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== guest kernel =="
UNAME_R=$(exec_cmd "$SANDBOX_ID_A" "uname -r")
echo "$UNAME_R"
echo "$UNAME_R" | grep -q '^6\.1\.' || fail "guest kernel is not the Firecracker vmlinux-6.1 image"
[ "$UNAME_R" != "$(uname -r)" ] || fail "guest reports the host kernel; not a microVM"

echo "== microVM devices and PID 1 =="
exec_cmd "$SANDBOX_ID_A" "test -b /dev/vda -a -c /dev/vsock" || fail "virtio block/vsock devices missing"
exec_cmd "$SANDBOX_ID_A" "test ! -e /dev/kvm" || fail "guest can see /dev/kvm"
PID1=$(exec_cmd "$SANDBOX_ID_A" "cat /proc/1/comm")
echo "pid 1: $PID1"
[ "$PID1" = "envd" ] || fail "PID 1 is not envd"

echo "== no host network leaked =="
NET=$(exec_cmd "$SANDBOX_ID_A" "cat /proc/net/dev")
echo "$NET"
if echo "$NET" | grep -Eq 'eth0|tap0|docker0|vpeer|enp|ens'; then
  fail "unexpected non-loopback interface in FC-1"
fi
echo "$NET" | grep -q 'lo:' || fail "lo missing"

echo "== exec: stdout, stderr, exit code =="
OUT=$(exec_cmd "$SANDBOX_ID_A" 'echo hello-from-firecracker')
echo "$OUT"
[ "$OUT" = "hello-from-firecracker" ] || fail "unexpected exec output"

ENV_OUT=$(exec_cmd "$SANDBOX_ID_A" 'echo "$GREETING"')
echo "env GREETING=$ENV_OUT"
[ "$ENV_OUT" = "from-env" ] || fail "create-time env was not injected"

set +e
ERR_OUT=$(exec_cmd "$SANDBOX_ID_A" 'echo to-stderr >&2; exit 7' 2>&1)
ERR_RC=$?
set -e
echo "stderr+exit: '$ERR_OUT' rc=$ERR_RC"
[ "$ERR_RC" -eq 7 ] || fail "expected exit code 7, got $ERR_RC"
echo "$ERR_OUT" | grep -q to-stderr || fail "stderr was not captured"

echo "== exec: timeout kills the process =="
TIMEOUT_OUT=$(curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/exec" \
  -H 'Content-Type: application/json' \
  -d '{"command":["/bin/sh","-c","sleep 30; echo should-not-print"],"timeout_ms":1500}')
echo "$TIMEOUT_OUT"
echo "$TIMEOUT_OUT" | grep -q 'timed out' || fail "exec timeout was not reported"
sleep 0.5
LEFTOVER=$(exec_cmd "$SANDBOX_ID_A" "ps | grep -c '[s]leep' || true")
echo "sleep processes left in guest: $LEFTOVER"
[ "$LEFTOVER" = "0" ] || fail "timed-out exec left processes running in the guest"

echo "== pause / resume =="
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pause" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); print("status:", d["status"]); sys.exit(0 if d["status"]=="paused" else 1)'
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/resume" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); print("status:", d["status"]); sys.exit(0 if d["status"]=="running" else 1)'
RESUMED=$(exec_cmd "$SANDBOX_ID_A" 'echo after-resume')
[ "$RESUMED" = "after-resume" ] || fail "exec after resume failed"

echo "== create sandbox B (second microVM, isolated rootfs) =="
CREATE_B=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}')
echo "$CREATE_B" | python3 -m json.tool
SANDBOX_ID_B=$(echo "$CREATE_B" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

exec_cmd "$SANDBOX_ID_A" "echo overlay-ok > /root/overlay-test.txt" || fail "rootfs write failed"
set +e
READ_B=$(exec_cmd "$SANDBOX_ID_B" "cat /root/overlay-test.txt" 2>&1)
READ_B_RC=$?
set -e
echo "B reads A's file: rc=$READ_B_RC '$READ_B'"
[ "$READ_B_RC" -ne 0 ] || fail "sandbox B sees sandbox A's rootfs write"
[ ! -e templates/alpine/rootfs/root/overlay-test.txt ] || fail "template rootfs was modified"

HOST_B=$(exec_cmd "$SANDBOX_ID_B" "cat /proc/sys/kernel/hostname")
echo "B hostname: $HOST_B"
[ "$HOST_B" = "$SANDBOX_ID_B" ] || fail "hostname was not set from Init"

echo "== delete =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_B" \
  -o /dev/null -w 'HTTP %{http_code}\n'
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A" \
  -o /dev/null -w 'HTTP %{http_code}\n'
curl -sS -o /dev/null -w 'HTTP %{http_code}\n' \
  "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A"

echo "== cleanup verified =="
for sid in "$SANDBOX_ID_A" "$SANDBOX_ID_B"; do
  if pgrep -f "$STATE_DIR/$sid/api.sock" >/dev/null; then
    fail "firecracker process for $sid is still running"
  fi
  [ ! -e "$STATE_DIR/$sid" ] || fail "state dir for $sid was not removed"
done
pgrep -x firecracker >/dev/null && fail "firecracker processes are still running" || echo "no firecracker processes left"

echo "e2e-firecracker OK"
