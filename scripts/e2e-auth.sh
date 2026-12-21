#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

export PATH="$PATH:$(go env GOPATH)/bin"

REDIS_PORT=16382
PGHOST=127.0.0.1
PGUSER=orosbox
PGPASSWORD=orosbox
PGDATABASE=orosbox
PG_DSN="postgres://orosbox:orosbox@127.0.0.1:5432/orosbox?sslmode=disable"
ADMIN_KEY="orosbox_admin_e2e"
STATE_DIR="/tmp/orosbox/auth-$$"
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

echo "== start redis =="
if redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1; then
  echo "redis already running on $REDIS_PORT"
else
  redis-server --port "$REDIS_PORT" --save '' --appendonly no --dir /tmp \
    > /tmp/orosbox-auth-redis.log 2>&1 &
  REDIS_PID=$!
  for _ in $(seq 1 30); do
    redis-cli -p "$REDIS_PORT" ping >/dev/null 2>&1 && break
    sleep 0.2
  done
fi
redis-cli -p "$REDIS_PORT" ping

echo "== ensure postgres =="
if ! pg_isready -h "$PGHOST" -p 5432 >/dev/null 2>&1; then
  pg_ctlcluster 16 main start || true
fi
if ! su postgres -c "psql -tAc \"SELECT 1 FROM pg_roles WHERE rolname='orosbox'\"" | grep -q 1; then
  su postgres -c "psql -c \"CREATE USER orosbox WITH PASSWORD 'orosbox';\""
fi
if ! su postgres -c "psql -tAc \"SELECT 1 FROM pg_database WHERE datname='orosbox'\"" | grep -q 1; then
  su postgres -c "createdb -O orosbox orosbox"
fi

echo "== build =="
(cd controlplane && mkdir -p bin && go build -o bin/controlplane ./cmd/controlplane)
(cd nodeagent && cargo build --quiet)

echo "== start control plane (auth=apikey) =="
./controlplane/bin/controlplane \
  --http-addr 127.0.0.1:18080 \
  --grpc-addr 127.0.0.1:19090 \
  --node-ttl 5s \
  --redis-addr "127.0.0.1:$REDIS_PORT" \
  --postgres-dsn "$PG_DSN" \
  --auth-mode apikey \
  --bootstrap-admin-key "$ADMIN_KEY" > /tmp/orosbox-auth-cp.log 2>&1 &
CP_PID=$!

echo "== start node agent (mock) =="
./nodeagent/target/debug/nodeagent \
  --listen 127.0.0.1:19091 \
  --controlplane 127.0.0.1:19090 \
  --node-id node-1 \
  --runtime mock \
  --templates alpine \
  --state-dir "$STATE_DIR" > /tmp/orosbox-auth-na.log 2>&1 &
NA_PID=$!

echo "== wait for control plane =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/healthz >/dev/null 2>&1 && break
  sleep 0.2
done
echo "== wait for node =="
for _ in $(seq 1 50); do
  curl -fsS http://127.0.0.1:18080/v1/nodes -H "X-API-Key: $ADMIN_KEY" 2>/dev/null | grep -q '"node-1"' && break
  sleep 0.2
done

admin_post() {
  local path="$1"
  local body="$2"
  curl -sS -X POST "http://127.0.0.1:18080$path" \
    -H 'Content-Type: application/json' \
    -H "X-API-Key: $ADMIN_KEY" \
    -d "$body" \
    -w '\n%{http_code}'
}

create_team() {
  local id="$1"
  local limit="$2"
  admin_post /v1/admin/teams "{\"id\":\"$id\",\"name\":\"$id\",\"concurrency_limit\":$limit}"
}

create_key() {
  local team="$1"
  admin_post /v1/admin/api-keys "{\"team_id\":\"$team\",\"name\":\"ci\",\"scopes\":[\"sandbox\"]}"
}

echo "== create teams =="
TEAM_A=$(create_team team-a 1)
echo "$TEAM_A"
[ "$(echo "$TEAM_A" | tail -n1)" = "201" ] || { echo "FAIL: create team-a"; exit 1; }
TEAM_B=$(create_team team-b 1)
echo "$TEAM_B"
[ "$(echo "$TEAM_B" | tail -n1)" = "201" ] || { echo "FAIL: create team-b"; exit 1; }

echo "== create api keys =="
KEY_A_RESP=$(create_key team-a)
echo "$KEY_A_RESP" | sed '$d' | python3 -c 'import json,sys; d=json.load(sys.stdin); print("team-a key id:", d["id"])'
KEY_A=$(echo "$KEY_A_RESP" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["key"])')
[ -n "$KEY_A" ] || { echo "FAIL: no team-a key"; exit 1; }

KEY_B_RESP=$(create_key team-b)
echo "$KEY_B_RESP" | sed '$d' | python3 -c 'import json,sys; d=json.load(sys.stdin); print("team-b key id:", d["id"])'
KEY_B=$(echo "$KEY_B_RESP" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["key"])')
[ -n "$KEY_B" ] || { echo "FAIL: no team-b key"; exit 1; }

create_with_key() {
  local key="$1"
  local team_header="$2"
  curl -sS -X POST http://127.0.0.1:18080/v1/sandboxes \
    -H 'Content-Type: application/json' \
    -H "X-API-Key: $key" \
    -H "X-Team-ID: $team_header" \
    -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}' \
    -w '\n%{http_code}'
}

echo "== missing key =="
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}')
echo "code: $CODE"
[ "$CODE" = "401" ] || { echo "FAIL: missing key not 401"; exit 1; }

echo "== invalid key =="
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18080/v1/sandboxes \
  -H 'Content-Type: application/json' \
  -H 'X-API-Key: orosbox_invalid' \
  -d '{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512}')
echo "code: $CODE"
[ "$CODE" = "401" ] || { echo "FAIL: invalid key not 401"; exit 1; }

echo "== team-a create =="
RESP_A1=$(create_with_key "$KEY_A" team-a)
echo "$RESP_A1"
[ "$(echo "$RESP_A1" | tail -n1)" = "201" ] || { echo "FAIL: team-a create"; exit 1; }
ID_A1=$(echo "$RESP_A1" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== team-a quota =="
RESP_A2=$(create_with_key "$KEY_A" team-a)
echo "$RESP_A2"
[ "$(echo "$RESP_A2" | tail -n1)" = "429" ] || { echo "FAIL: team-a quota not 429"; exit 1; }

echo "== team-b independent =="
RESP_B1=$(create_with_key "$KEY_B" team-b)
echo "$RESP_B1"
[ "$(echo "$RESP_B1" | tail -n1)" = "201" ] || { echo "FAIL: team-b create"; exit 1; }
ID_B1=$(echo "$RESP_B1" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')

echo "== cross-team read forbidden =="
CODE=$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:18080/v1/sandboxes/$ID_B1" \
  -H "X-API-Key: $KEY_A")
echo "code: $CODE"
[ "$CODE" = "403" ] || { echo "FAIL: cross-team read not 403"; exit 1; }

echo "== own read =="
CODE=$(curl -s -o /tmp/orosbox-auth-get.json -w '%{http_code}' "http://127.0.0.1:18080/v1/sandboxes/$ID_A1" \
  -H "X-API-Key: $KEY_A")
echo "code: $CODE"
[ "$CODE" = "200" ] || { echo "FAIL: own read not 200"; exit 1; }
python3 -c 'import json; d=json.load(open("/tmp/orosbox-auth-get.json")); assert d["team_id"]=="team-a", d' || {
  echo "FAIL: wrong team_id"
  exit 1
}

echo "== X-Team-ID is ignored in apikey mode =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$ID_A1" \
  -H "X-API-Key: $KEY_A" -o /dev/null -w 'delete A1 HTTP %{http_code}\n'
RESP_SPOOF=$(create_with_key "$KEY_A" team-b)
echo "$RESP_SPOOF"
[ "$(echo "$RESP_SPOOF" | tail -n1)" = "201" ] || { echo "FAIL: spoof create"; exit 1; }
ID_SPOOF=$(echo "$RESP_SPOOF" | sed '$d' | python3 -c 'import json,sys; print(json.load(sys.stdin)["sandbox_id"])')
curl -fsS "http://127.0.0.1:18080/v1/sandboxes/$ID_SPOOF" -H "X-API-Key: $KEY_A" \
  | python3 -c 'import json,sys; d=json.load(sys.stdin); assert d["team_id"]=="team-a", d' || {
  echo "FAIL: X-Team-ID was not ignored"
  exit 1
}

echo "== admin list teams =="
CODE=$(curl -s -o /tmp/orosbox-auth-teams.json -w '%{http_code}' \
  http://127.0.0.1:18080/v1/admin/teams -H "X-API-Key: $ADMIN_KEY")
echo "code: $CODE"
[ "$CODE" = "200" ] || { echo "FAIL: admin list teams"; exit 1; }
python3 -c 'import json; d=json.load(open("/tmp/orosbox-auth-teams.json")); ids={t["id"] for t in d}; assert "team-a" in ids and "team-b" in ids, ids' || {
  echo "FAIL: teams missing"
  exit 1
}

echo "== non-admin cannot create team =="
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18080/v1/admin/teams \
  -H 'Content-Type: application/json' \
  -H "X-API-Key: $KEY_A" \
  -d '{"id":"team-c","name":"team-c","concurrency_limit":1}')
echo "code: $CODE"
[ "$CODE" = "403" ] || { echo "FAIL: non-admin team create not 403"; exit 1; }

echo "== cleanup =="
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$ID_B1" \
  -H "X-API-Key: $KEY_B" -o /dev/null -w 'delete B1 HTTP %{http_code}\n'
curl -fsS -X DELETE "http://127.0.0.1:18080/v1/sandboxes/$ID_SPOOF" \
  -H "X-API-Key: $KEY_A" -o /dev/null -w 'delete spoof HTTP %{http_code}\n'

echo "e2e-auth OK"
