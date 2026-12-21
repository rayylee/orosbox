#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

STATE_DIR="/tmp/orosbox/pty-$$"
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
  --node-ttl 5s > /tmp/orosbox-pty-cp.log 2>&1 &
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
  --max-sandboxes 16 > /tmp/orosbox-pty-na.log 2>&1 &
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

echo "== create PTY =="
PTY_CREATE=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty" \
  -H 'Content-Type: application/json' \
  -d '{"command":["/bin/sh"],"rows":24,"cols":80}')
echo "$PTY_CREATE" | python3 -m json.tool
PTY_ID=$(echo "$PTY_CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
echo "pty: $PTY_ID"

pty_post() {
  local action="$1"
  local body="$2"
  curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty/$PTY_ID/$action" \
    -H 'Content-Type: application/json' \
    -d "$body" \
    -w '\n%{http_code}'
}

read_chunk() {
  local raw="$1"
  echo "$raw" | sed '$d' | python3 -c 'import base64,json,sys; print(base64.b64decode(json.load(sys.stdin)["data"]).decode(errors="replace"), end="")'
}

echo "== wait for shell prompt =="
PROMPT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post read '{"timeout_ms":1000}')
  [ "$(echo "$RAW" | tail -n1)" = "200" ] || { echo "FAIL: read prompt: $RAW"; exit 1; }
  PROMPT="$PROMPT$(read_chunk "$RAW")"
  echo "$PROMPT" | grep -q '/ #' && break
done
printf 'prompt: %s\n' "$PROMPT"
echo "$PROMPT" | grep -q '/ #' || { echo "FAIL: no shell prompt: $PROMPT"; exit 1; }

echo "== write command =="
WRITE=$(pty_post write "{\"data\":\"$(printf 'echo hello-pty\n' | base64 -w0)\"}")
echo "$WRITE"
[ "$(echo "$WRITE" | tail -n1)" = "200" ] || { echo "FAIL: write"; exit 1; }

echo "== read output =="
READ_TEXT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post read '{"timeout_ms":1000}')
  [ "$(echo "$RAW" | tail -n1)" = "200" ] || { echo "FAIL: read: $RAW"; exit 1; }
  READ_TEXT="$READ_TEXT$(read_chunk "$RAW")"
  echo "$READ_TEXT" | grep -q $'\rhello-pty' && break
done
printf 'output: %s\n' "$READ_TEXT"
echo "$READ_TEXT" | grep -q $'\rhello-pty' || { echo "FAIL: missing hello-pty output"; exit 1; }

echo "== resize =="
RESIZE=$(pty_post resize '{"rows":40,"cols":120}')
echo "$RESIZE"
[ "$(echo "$RESIZE" | tail -n1)" = "200" ] || { echo "FAIL: resize"; exit 1; }

echo "== resize took effect (stty size) =="
WRITE_SIZE=$(pty_post write "{\"data\":\"$(printf 'stty size\n' | base64 -w0)\"}")
[ "$(echo "$WRITE_SIZE" | tail -n1)" = "200" ] || { echo "FAIL: write stty"; exit 1; }
SIZE_OUT=""
for _ in $(seq 1 20); do
  RAW=$(pty_post read '{"timeout_ms":1000}')
  [ "$(echo "$RAW" | tail -n1)" = "200" ] || { echo "FAIL: read stty: $RAW"; exit 1; }
  SIZE_OUT="$SIZE_OUT$(read_chunk "$RAW")"
  echo "$SIZE_OUT" | grep -q $'\r40 120' && break
done
printf 'stty output: %s\n' "$SIZE_OUT"
echo "$SIZE_OUT" | grep -q $'\r40 120' || { echo "FAIL: stty size did not report 40 120"; exit 1; }

echo "== close PTY =="
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty/$PTY_ID")
echo "HTTP $CODE"
[ "$CODE" = "204" ] || { echo "FAIL: close should be 204"; exit 1; }

echo "== close twice is 404 =="
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty/$PTY_ID")
echo "HTTP $CODE"
[ "$CODE" = "404" ] || { echo "FAIL: second close should be 404"; exit 1; }

echo "== read after close =="
CODE=$(curl -s -o /tmp/orosbox-pty-closed.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty/$PTY_ID/read" \
  -H 'Content-Type: application/json' \
  -d '{"timeout_ms":100}')
echo "code: $CODE"
cat /tmp/orosbox-pty-closed.json
[ "$CODE" = "404" ] || { echo "FAIL: read after close should be 404"; exit 1; }

echo "== exit code propagation =="
PTY_EXIT_CREATE=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty" \
  -H 'Content-Type: application/json' \
  -d '{"command":["/bin/sh","-c","echo exiting; exit 7"],"rows":24,"cols":80}')
PTY_EXIT_ID=$(echo "$PTY_EXIT_CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
EXIT_PAYLOAD=""
EXIT_CLOSED="false"
EXIT_CODE=""
for _ in $(seq 1 30); do
  RAW=$(curl -sS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty/$PTY_EXIT_ID/read" \
    -H 'Content-Type: application/json' \
    -d '{"timeout_ms":1000}')
  EXIT_PAYLOAD="$EXIT_PAYLOAD$RAW"
  EXIT_CLOSED=$(echo "$RAW" | python3 -c 'import json,sys; print(str(json.load(sys.stdin)["closed"]).lower())')
  if [ "$EXIT_CLOSED" = "true" ]; then
    EXIT_CODE=$(echo "$RAW" | python3 -c 'import json,sys; print(json.load(sys.stdin)["exit_code"])')
    break
  fi
done
echo "closed=$EXIT_CLOSED exit_code=$EXIT_CODE"
[ "$EXIT_CLOSED" = "true" ] || { echo "FAIL: PTY did not close: $EXIT_PAYLOAD"; exit 1; }
[ "$EXIT_CODE" = "7" ] || { echo "FAIL: exit code $EXIT_CODE, want 7"; exit 1; }

echo "== PTY close kills the sandbox process =="
PTY_SLEEP_CREATE=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty" \
  -H 'Content-Type: application/json' \
  -d '{"command":["/bin/sleep","1000"],"rows":24,"cols":80}')
PTY_SLEEP_ID=$(echo "$PTY_SLEEP_CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["pty_id"])')
sleep 1
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pty/$PTY_SLEEP_ID" -o /dev/null
sleep 2
PS_OUT=$(curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/exec" \
  -H 'Content-Type: application/json' \
  -d '{"command":["/bin/ps","-o","args"]}')
echo "$PS_OUT" | python3 -m json.tool
echo "$PS_OUT" | grep -q 'sleep 1000' && { echo "FAIL: PTY process survived close"; exit 1; }

echo "== delete sandbox =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "e2e-pty OK"
