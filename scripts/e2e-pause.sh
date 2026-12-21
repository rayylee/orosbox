#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

REDIS_PORT=16383
STATE_DIR="/tmp/orosbox/pause-$$"
rm -rf "$STATE_DIR"
mkdir -p "$STATE_DIR"

CP_PID=""
NA_PID=""
REDIS_PID=""

cleanup() {
  if [ -n "$NA_PID" ]; then kill "$NA_PID" 2>/dev/null || true; fi
  if [ -n "$CP_PID" ]; then kill "$CP_PID" 2>/dev/null || true; fi
  if [ -n "$REDIS_PID" ]; then kill "$REDIS_PID" 2>/dev/null || true; fi
  rm -rf "$STATE_DIR" 2>/dev/null || true
}
trap cleanup EXIT

echo "== install runsc =="
./scripts/install-runsc.sh

echo "== fetch alpine template =="
./scripts/fetch-template.sh

echo "== start redis =="
if redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1; then
  echo "redis already running on $REDIS_PORT"
else
  redis-server --port "$REDIS_PORT" --save '' --appendonly no --dir /tmp \
    > /tmp/orosbox-pause-redis.log 2>&1 &
  REDIS_PID=$!
  for _ in $(seq 1 30); do
    redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1 && break
    sleep 0.2
  done
fi
redis-cli -p "$REDIS_PORT" ping

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --redis-addr "127.0.0.1:$REDIS_PORT" > /tmp/orosbox-pause-cp.log 2>&1 &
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
  --max-sandboxes 16 > /tmp/orosbox-pause-na.log 2>&1 &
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
echo "$CREATE" | python3 -m json.tool
SANDBOX_ID=$(echo "$CREATE" | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

exec_cmd() {
  curl -fsS -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/exec" \
    -H 'Content-Type: application/json' \
    -d "{\"command\":[\"/bin/sh\",\"-c\",\"$1\"],\"timeout_ms\":20000}" \
    | python3 -c 'import json,sys; d=json.load(sys.stdin); sys.stdout.write(d.get("stdout","")); sys.stderr.write(d.get("stderr","")); sys.exit(d.get("exit_code",0))'
}

echo "== write state =="
exec_cmd "echo pause-ok > /tmp/pause-test.txt; echo overlay-ok > /root/pause-test.txt; cat /tmp/pause-test.txt /root/pause-test.txt"

echo "== pause =="
PAUSE_CODE=$(curl -sS -o /tmp/orosbox-pause.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pause")
echo "pause code: $PAUSE_CODE"
cat /tmp/orosbox-pause.json | python3 -m json.tool
[ "$PAUSE_CODE" = "200" ] || { echo "FAIL: pause code"; exit 1; }
python3 -c 'import json; d=json.load(open("/tmp/orosbox-pause.json")); assert d["status"]=="paused", d' || {
  echo "FAIL: status not paused"
  exit 1
}

echo "== get status =="
curl -fsS "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["status"]=="paused", d' || {
  echo "FAIL: GET status not paused"
  exit 1
}

echo "== routing kept while paused =="
ROUTING=$(redis-cli -p "$REDIS_PORT" --raw GET "sandbox:routing:$SANDBOX_ID")
[ -n "$ROUTING" ] || { echo "FAIL: routing removed while paused"; exit 1; }

echo "== resume =="
RESUME_CODE=$(curl -sS -o /tmp/orosbox-resume.json -w '%{http_code}' \
  -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/resume")
echo "resume code: $RESUME_CODE"
cat /tmp/orosbox-resume.json | python3 -m json.tool
[ "$RESUME_CODE" = "200" ] || { echo "FAIL: resume code"; exit 1; }
python3 -c 'import json; d=json.load(open("/tmp/orosbox-resume.json")); assert d["status"]=="running", d' || {
  echo "FAIL: status not running"
  exit 1
}

echo "== state survives pause/resume =="
STATE=$(exec_cmd "cat /tmp/pause-test.txt /root/pause-test.txt")
echo "$STATE"
[ "$STATE" = "pause-ok
overlay-ok" ] || { echo "FAIL: state lost"; exit 1; }

echo "== idempotent pause/resume =="
CODE1=$(curl -sS -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pause")
CODE2=$(curl -sS -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/pause")
CODE3=$(curl -sS -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/resume")
CODE4=$(curl -sS -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID/resume")
echo "pause=$CODE1 pause=$CODE2 resume=$CODE3 resume=$CODE4"
[ "$CODE1" = "200" ] && [ "$CODE2" = "200" ] && [ "$CODE3" = "200" ] && [ "$CODE4" = "200" ] || {
  echo "FAIL: idempotent pause/resume"
  exit 1
}

echo "== delete =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$SANDBOX_ID" \
  -o /dev/null -w 'HTTP %{http_code}\n'

echo "e2e-pause OK"
