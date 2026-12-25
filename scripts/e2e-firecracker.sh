#!/usr/bin/env bash
# FC-2 acceptance: Firecracker microVM + envd over vsock, with the shared
# per-sandbox network (netns + veth + egress proxy + tap), files, PTYs,
# pause/resume, exited-sandbox reporting and cleanup. Requires /dev/kvm,
# firecracker >= 1.16.2, /dev/net/tun, iproute2, iptables and mkfs.ext4.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"
CREATE_BUDGET_MS="${FC_CREATE_BUDGET_MS:-1500}"

fail() { echo "FAIL: $*"; exit 1; }

echo "== prerequisites =="
[ -w /dev/kvm ] || fail "/dev/kvm is not accessible"
[ -c /dev/net/tun ] || { sudo modprobe tun 2>/dev/null || true; [ -c /dev/net/tun ] || fail "/dev/net/tun is missing"; }
command -v mkfs.ext4 >/dev/null || fail "mkfs.ext4 not found"
for tool in unshare nsenter ip iptables sysctl; do
  command -v "$tool" >/dev/null || fail "$tool not found"
done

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

files_post() {
  local action="$1"
  local body="$2"
  curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/files/$action" \
    -H 'Content-Type: application/json' -d "$body" -w '\n%{http_code}'
}

pty_post() {
  local pty="$1"
  local action="$2"
  local body="${3:-}"
  curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$pty/$action" \
    -H 'Content-Type: application/json' -d "$body" -w '\n%{http_code}'
}

pty_text() {
  python3 -c 'import base64,json,sys; print(base64.b64decode(json.load(sys.stdin)["data"]).decode(errors="replace"), end="")'
}

echo "== create sandbox A (alpine, env injected, egress policy) =="
T0=$(date +%s%N)
CREATE_A=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"env":{"GREETING":"from-env"},"network_policy":{"allow":[{"host":"example.com","port":443}]}}')
T1=$(date +%s%N)
CREATE_MS=$(( (T1 - T0) / 1000000 ))
echo "$CREATE_A" | python3 -m json.tool
echo "create took ${CREATE_MS} ms (firecracker spawn -> guest booted -> envd ready)"
[ "$CREATE_MS" -le "$CREATE_BUDGET_MS" ] || fail "create exceeded the ${CREATE_BUDGET_MS} ms budget"
SANDBOX_ID_A=$(echo "$CREATE_A" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
PROXY_URL=$(echo "$CREATE_A" | python3 -c 'import json,sys; print(json.load(sys.stdin).get("proxy_url",""))')
guest_ip() {
  exec_cmd "$1" "ip -4 -o addr show eth0 | awk '{print \$4}' | cut -d/ -f1"
}
SANDBOX_IP=$(guest_ip "$SANDBOX_ID_A")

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

echo "== network =="
echo "sandbox_ip=$SANDBOX_IP proxy_url=$PROXY_URL"
# The proxy listens on the subnet's .1, the guest takes .3, like a gVisor sandbox.
SUBNET=$(echo "$PROXY_URL" | sed -nE 's#^http://10\.200\.([0-9]+)\.1:3128$#\1#p')
[ -n "$SUBNET" ] || fail "unexpected proxy_url '$PROXY_URL'"
[ -n "$SANDBOX_IP" ] || fail "guest has no IPv4 address on eth0"
[ "$SANDBOX_IP" = "10.200.$SUBNET.3" ] || fail "guest address is $SANDBOX_IP, want 10.200.$SUBNET.3"
NET=$(exec_cmd "$SANDBOX_ID_A" "cat /proc/net/dev")
echo "$NET"
if echo "$NET" | grep -Eq 'vpeer-|veth-|tap-|docker0|ens|enp'; then
  fail "host interfaces leaked into the guest"
fi
GUEST_PROXY=$(exec_cmd "$SANDBOX_ID_A" 'echo "$HTTP_PROXY"')
[ "$GUEST_PROXY" = "$PROXY_URL" ] || fail "HTTP_PROXY inside the guest is '$GUEST_PROXY', want '$PROXY_URL'"

echo "== exec: stdout, stderr, exit code =="
OUT=$(exec_cmd "$SANDBOX_ID_A" 'echo hello-from-firecracker')
echo "$OUT"
[ "$OUT" = "hello-from-firecracker" ] || fail "unexpected exec output"
ENV_OUT=$(exec_cmd "$SANDBOX_ID_A" 'echo "$GREETING"')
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
[ "$LEFTOVER" = "0" ] || fail "timed-out exec left processes running in the guest"

echo "== egress allowed (example.com via proxy) =="
ALLOWED=$(exec_cmd "$SANDBOX_ID_A" "curl -sS -x $PROXY_URL -I https://example.com")
echo "$ALLOWED" | head -3
echo "$ALLOWED" | grep -q 'HTTP/' || fail "allowed egress failed"

echo "== egress denied (httpbin.org is not in the policy) =="
set +e
DENIED=$(exec_cmd "$SANDBOX_ID_A" "curl -sS -x $PROXY_URL -I https://httpbin.org")
DENIED_RC=$?
set -e
echo "$DENIED" | head -3
[ "$DENIED_RC" -ne 0 ] || fail "denied egress succeeded"

echo "== direct egress blocked =="
set +e
DIRECT=$(exec_cmd "$SANDBOX_ID_A" "curl -sS --noproxy '*' --max-time 5 -I https://example.com")
DIRECT_RC=$?
set -e
echo "$DIRECT" | head -3
[ "$DIRECT_RC" -ne 0 ] || fail "direct egress succeeded"

echo "== ingress: host reaches a service in the guest =="
# busybox in the Alpine template has no httpd; nc serves one canned HTTP reply.
exec_cmd "$SANDBOX_ID_A" "mkdir -p /www && printf 'HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\ningress-ok' > /www/resp.txt && (setsid nc -l -p 8080 < /www/resp.txt > /dev/null 2>&1 &)" || fail "could not start listener"
sleep 0.5
INGRESS=$(curl -fsS --noproxy '*' "http://$SANDBOX_IP:8080/x.txt")
echo "$INGRESS"
[ "$INGRESS" = "ingress-ok" ] || fail "host could not reach the guest at $SANDBOX_IP:8080"

echo "== files: write / read / list / binary / traversal / delete =="
WRITE=$(files_post write '{"path":"/tmp/hello.txt","content":"aGVsbG8gZmlsZXM=","mode":420}')
[ "$(echo "$WRITE" | tail -n1)" = "200" ] || { echo "$WRITE"; fail "files write"; }
READ=$(files_post read '{"path":"/tmp/hello.txt"}')
[ "$(echo "$READ" | tail -n1)" = "200" ] || { echo "$READ"; fail "files read"; }
READ_CONTENT=$(echo "$READ" | sed '$d' | python3 -c 'import base64,json,sys; print(base64.b64decode(json.load(sys.stdin)["content"]).decode(), end="")')
[ "$READ_CONTENT" = "hello files" ] || fail "files read content: $READ_CONTENT"
LIST=$(files_post list '{"path":"/tmp","recursive":false}')
[ "$(echo "$LIST" | tail -n1)" = "200" ] || { echo "$LIST"; fail "files list"; }
echo "$LIST" | sed '$d' | python3 -c 'import json,sys; entries=json.load(sys.stdin)["entries"]; assert any(e["path"].endswith("hello.txt") and not e["is_dir"] and e["size"]==11 for e in entries), entries' \
  || fail "files list missing hello.txt with size 11"
BIN_B64=$(python3 -c 'import base64; print(base64.b64encode(bytes(range(256))).decode())')
WRITE_BIN=$(files_post write "{\"path\":\"/tmp/blob.bin\",\"content\":\"$BIN_B64\",\"mode\":384}")
[ "$(echo "$WRITE_BIN" | tail -n1)" = "200" ] || fail "files write binary"
READ_BIN_B64=$(files_post read '{"path":"/tmp/blob.bin"}' | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["content"])')
python3 -c 'import base64,sys; assert base64.b64decode(sys.argv[1]) == bytes(range(256))' "$READ_BIN_B64" || fail "binary content mismatch"
exec_cmd "$SANDBOX_ID_A" "test -b /dev/vda -a \"\$(stat -c %a /tmp/blob.bin)\" = 600" || fail "mode 0600 not applied"
CODE=$(curl -s -o /tmp/orosbox-fc-traversal.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/files/write" \
  -H 'Content-Type: application/json' \
  -d '{"path":"/tmp/../etc/passwd","content":"eA=="}')
[ "$CODE" = "400" ] || fail "path traversal not rejected ($CODE)"
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/files/delete" \
  -H 'Content-Type: application/json' -d '{"path":"/tmp/hello.txt"}' -o /dev/null -w 'delete HTTP %{http_code}\n'
CODE=$(curl -s -o /tmp/orosbox-fc-missing.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/files/read" \
  -H 'Content-Type: application/json' -d '{"path":"/tmp/hello.txt"}')
[ "$CODE" != "200" ] || fail "deleted file still readable"

echo "== pty: shell, write, read, resize, exit code =="
PTY_CREATE=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty" \
  -H 'Content-Type: application/json' -d '{"command":["/bin/sh"],"rows":24,"cols":80}')
PTY_ID=$(echo "$PTY_CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
echo "pty: $PTY_ID"
PROMPT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post "$PTY_ID" read '{"timeout_ms":500}')
  [ "$(echo "$RAW" | tail -n1)" = "200" ] || { echo "$RAW"; fail "pty read prompt"; }
  PROMPT="$PROMPT$(echo "$RAW" | sed '$d' | pty_text)"
  echo "$PROMPT" | grep -q '/ #' && break
done
echo "$PROMPT" | grep -q '/ #' || fail "no shell prompt: $PROMPT"
WRITE=$(pty_post "$PTY_ID" write '{"data":"ZWNobyBoZWxsby1wdHkK"}')
[ "$(echo "$WRITE" | tail -n1)" = "200" ] || fail "pty write"
READ_TEXT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post "$PTY_ID" read '{"timeout_ms":500}')
  READ_TEXT="$READ_TEXT$(echo "$RAW" | sed '$d' | pty_text)"
  echo "$READ_TEXT" | grep -q $'\rhello-pty' && break
done
echo "$READ_TEXT" | grep -q $'\rhello-pty' || fail "missing hello-pty output: $READ_TEXT"
RESIZE=$(pty_post "$PTY_ID" resize '{"rows":40,"cols":120}')
[ "$(echo "$RESIZE" | tail -n1)" = "200" ] || fail "pty resize"
WRITE_SIZE=$(pty_post "$PTY_ID" write '{"data":"c3R0eSBzaXplCg=="}')
[ "$(echo "$WRITE_SIZE" | tail -n1)" = "200" ] || fail "pty write stty"
SIZE_OUT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post "$PTY_ID" read '{"timeout_ms":500}')
  SIZE_OUT="$SIZE_OUT$(echo "$RAW" | sed '$d' | pty_text)"
  echo "$SIZE_OUT" | grep -q $'\r40 120' && break
done
echo "$SIZE_OUT" | grep -q $'\r40 120' || fail "stty size did not report 40 120: $SIZE_OUT"
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$PTY_ID")
[ "$CODE" = "204" ] || fail "pty close should be 204, got $CODE"
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$PTY_ID")
[ "$CODE" = "404" ] || fail "second pty close should be 404, got $CODE"
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$PTY_ID/read" \
  -H 'Content-Type: application/json' -d '{"timeout_ms":100}')
[ "$CODE" = "404" ] || fail "pty read after close should be 404, got $CODE"

echo "== pty: exit code propagation =="
PTY_EXIT=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty" \
  -H 'Content-Type: application/json' -d '{"command":["/bin/sh","-c","echo exiting; exit 7"],"rows":24,"cols":80}')
PTY_EXIT_ID=$(echo "$PTY_EXIT" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
EXIT_CLOSED="false"
EXIT_CODE=""
EXIT_PAYLOAD=""
for _ in $(seq 1 30); do
  RAW=$(curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$PTY_EXIT_ID/read" \
    -H 'Content-Type: application/json' -d '{"timeout_ms":1000}')
  EXIT_CLOSED=$(echo "$RAW" | python3 -c 'import json,sys; print(str(json.load(sys.stdin)["closed"]).lower())')
  if [ "$EXIT_CLOSED" = "true" ]; then
    EXIT_CODE=$(echo "$RAW" | python3 -c 'import json,sys; print(json.load(sys.stdin)["exit_code"])')
    break
  fi
  EXIT_PAYLOAD="$EXIT_PAYLOAD$(echo "$RAW" | python3 -c 'import base64,json,sys; print(base64.b64decode(json.load(sys.stdin)["data"]).decode(errors="replace"), end="")')"
done
echo "closed=$EXIT_CLOSED exit_code=$EXIT_CODE output='$EXIT_PAYLOAD'"
[ "$EXIT_CLOSED" = "true" ] || fail "pty did not close"
[ "$EXIT_CODE" = "7" ] || fail "pty exit code $EXIT_CODE, want 7"
echo "$EXIT_PAYLOAD" | grep -q exiting || fail "pty output before exit was lost"

echo "== pty: close kills the process =="
PTY_SLEEP=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty" \
  -H 'Content-Type: application/json' -d '{"command":["/bin/sleep","1000"],"rows":24,"cols":80}')
PTY_SLEEP_ID=$(echo "$PTY_SLEEP" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
sleep 1
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$PTY_SLEEP_ID" -o /dev/null
sleep 1
PS_OUT=$(exec_cmd "$SANDBOX_ID_A" "ps -o args")
echo "$PS_OUT" | grep -q 'sleep 1000' && fail "pty process survived close"

echo "== pause / resume: a shell and a file survive =="
PTY_LIVE=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty" \
  -H 'Content-Type: application/json' -d '{"command":["/bin/sh"],"rows":24,"cols":80}')
PTY_LIVE_ID=$(echo "$PTY_LIVE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
sleep 1
pty_post "$PTY_LIVE_ID" read '{"timeout_ms":500}' > /dev/null
pty_post "$PTY_LIVE_ID" write '{"data":"Rk9PPTYK"}' > /dev/null   # FOO=6
pty_post "$PTY_LIVE_ID" read '{"timeout_ms":500}' > /dev/null
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/files/write" \
  -H 'Content-Type: application/json' -d '{"path":"/tmp/before-pause.txt","content":"c3Vydml2ZWQ="}' -o /dev/null
sleep 0.5
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pause" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); print("status:", d["status"]); sys.exit(0 if d["status"]=="paused" else 1)'
sleep 1
curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/resume" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); print("status:", d["status"]); sys.exit(0 if d["status"]=="running" else 1)'
pty_post "$PTY_LIVE_ID" write '{"data":"ZWNobyAkRk9PCg=="}' > /dev/null   # echo $FOO
LIVE_OUT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post "$PTY_LIVE_ID" read '{"timeout_ms":500}')
  [ "$(echo "$RAW" | tail -n1)" = "200" ] || { echo "$RAW"; fail "pty read after resume"; }
  LIVE_OUT="$LIVE_OUT$(echo "$RAW" | sed '$d' | pty_text)"
  echo "$LIVE_OUT" | grep -q $'\r6' && break
done
echo "$LIVE_OUT" | grep -q $'\r6' || fail "shell state did not survive pause/resume: $LIVE_OUT"
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A/pty/$PTY_LIVE_ID" -o /dev/null
SURVIVED=$(files_post read '{"path":"/tmp/before-pause.txt"}' | sed '$d' | python3 -c 'import base64,json,sys; print(base64.b64decode(json.load(sys.stdin)["content"]).decode(), end="")')
[ "$SURVIVED" = "survived" ] || fail "file written before pause was lost"
RESUMED=$(exec_cmd "$SANDBOX_ID_A" 'echo after-resume')
[ "$RESUMED" = "after-resume" ] || fail "exec after resume failed"

echo "== create sandbox B (second microVM, isolated rootfs) =="
CREATE_B=$(curl -fsS -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}')
echo "$CREATE_B" | python3 -m json.tool
SANDBOX_ID_B=$(echo "$CREATE_B" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
SANDBOX_IP_B=$(guest_ip "$SANDBOX_ID_B")
[ "$SANDBOX_IP_B" != "$SANDBOX_IP" ] || fail "two sandboxes share an IP"

exec_cmd "$SANDBOX_ID_A" "echo overlay-ok > /root/overlay-test.txt" || fail "rootfs write failed"
set +e
READ_B=$(exec_cmd "$SANDBOX_ID_B" "cat /root/overlay-test.txt" 2>&1)
READ_B_RC=$?
set -e
echo "B reads A's file: rc=$READ_B_RC '$READ_B'"
[ "$READ_B_RC" -ne 0 ] || fail "sandbox B sees sandbox A's rootfs write"
[ ! -e templates/alpine/rootfs/root/overlay-test.txt ] || fail "template rootfs was modified"
HOST_B=$(exec_cmd "$SANDBOX_ID_B" "cat /proc/sys/kernel/hostname")
[ "$HOST_B" = "$SANDBOX_ID_B" ] || fail "hostname was not set from Init"

echo "== delete sandbox A =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A" \
  -o /dev/null -w 'HTTP %{http_code}\n'
curl -sS -o /dev/null -w 'HTTP %{http_code}\n' "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_A"

echo "== exited sandbox is reported when the VMM dies =="
FC_PID=$(pgrep -f "$STATE_DIR/$SANDBOX_ID_B/api.sock" | head -1)
[ -n "$FC_PID" ] || fail "could not find the firecracker process for sandbox B"
kill -9 "$FC_PID"
STATUS=""
for _ in $(seq 1 40); do
  STATUS=$(curl -fsS "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_B" | python3 -c 'import json,sys; print(json.load(sys.stdin)["status"])')
  [ "$STATUS" = "exited" ] && break
  sleep 0.5
done
echo "sandbox B status after SIGKILL: $STATUS"
[ "$STATUS" = "exited" ] || fail "exited sandbox was not reported (status=$STATUS)"
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID_B" \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "== cleanup verified =="
for sid in "$SANDBOX_ID_A" "$SANDBOX_ID_B"; do
  if pgrep -f "$STATE_DIR/$sid/api.sock" >/dev/null; then
    fail "firecracker process for $sid is still running"
  fi
  [ ! -e "$STATE_DIR/$sid" ] || fail "state dir for $sid was not removed"
done
if ip -o link show | grep -q 'veth-xsbx-'; then
  fail "per-sandbox veth leaked: $(ip -o link show | grep veth-xsbx-)"
fi
if ip netns list 2>/dev/null | grep -q .; then
  echo "(named netns present before the run are left alone)"
fi
pgrep -x firecracker >/dev/null && fail "firecracker processes are still running" || echo "no firecracker processes left"

echo "e2e-firecracker OK"
