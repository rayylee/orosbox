# Orosbox

A self-hosted, multi-node agent sandbox with a **Go control plane** and a
**Rust data plane**. It is a reference implementation of the architecture
designed in this workspace: decentralized best-of-K placement, a hub-and-spoke
node view, node-side admission, and gRPC contracts between the two planes.

> Status: MVP. The runtime adapter is a mock (or an opt-in host runner); the
> Firecracker/libkrun adapter is the next milestone.

完整设计与实施计划见 [`docs/DESIGN.md`](docs/DESIGN.md)。

## Architecture

```text
                 ┌─────────────────────────────────────────────┐
                 │                Control plane (Go)            │
                 │  HTTP API ── Scheduler (best-of-K) ── Store  │
                 │  gRPC NodeRegistry (heartbeat hub)           │
                 └───────────────┬─────────────────────────────┘
                                 │ gRPC NodeService
                 ┌───────────────▼─────────────────────────────┐
                 │              Data plane (Rust)               │
                 │  Node Agent                                 │
                 │   ├─ Admission (CPU/memory/max/semaphore)    │
                 │   ├─ Runtime adapter (mock / host / FC)      │
                 │   ├─ Sandbox state                           │
                 │   └─ Heartbeat loop ────────────────────────►│
                 └─────────────────────────────────────────────┘
```

**Design choices**

- **Best-of-K placement**: sample `K` healthy nodes, score by CPU and memory
  pressure, pick the least loaded. No central queue on the hot path.
- **Hub-and-spoke node view**: node agents push heartbeats to the control
  plane; every API replica reads the same registry. This avoids the
  `O(replicas × nodes)` gRPC fan-out of per-replica node discovery.
- **Node-side admission is the source of truth**: the control plane keeps a
  per-node in-flight count to avoid over-admitting within a replica, but the
  node agent makes the final CPU/memory/sandbox-count admission decision.
- **Templates are part of the node view**: nodes report their cached template
  IDs; the scheduler gives a locality bonus so creates prefer warm nodes.

## Repository layout

```text
orosbox/
├── proto/                 # gRPC contracts (single source of truth)
│   ├── node/v1/           # control plane -> node agent
│   └── registry/v1/       # node agent -> control plane
├── controlplane/          # Go: API, scheduler, registry, store, proxy
│   ├── cmd/controlplane/
│   ├── cmd/client-proxy/
│   └── internal/{api,scheduler,noderegistry,store,postgres,nodeclient}/
├── nodeagent/             # Rust: admission, runtime adapter, gRPC service
├── envd/                  # Rust: in-guest PID 1 daemon for Firecracker (exec over vsock)
├── sdk/
│   ├── python/            # zero-dependency Python SDK
│   └── typescript/        # zero-dependency TypeScript SDK (Node 18+)
├── scripts/
│   ├── e2e.sh             # mock end-to-end
│   ├── e2e-gvisor.sh      # gVisor + egress + overlay
│   ├── e2e-firecracker.sh # Firecracker microVM + envd over vsock (FC-1)
│   ├── install-firecracker.sh / fetch-firecracker-kernel.sh / build-template-ext4.sh
│   ├── e2e-state.sh       # Redis + Postgres + routing + client-proxy
│   ├── e2e-reservation.sh # idempotency + team quota + concurrent create
│   ├── e2e-reconcile.sh   # orphan routing + missing node/sandbox cleanup
│   ├── e2e-auth.sh        # API key auth + team isolation + per-team quota
│   ├── e2e-pause.sh       # gVisor pause/resume + state persistence
│   ├── e2e-sdk-python.sh  # Python SDK against a real control plane
│   ├── e2e-sdk-typescript.sh # TypeScript SDK against a real control plane
│   ├── e2e-lifecycle.sh   # TTL, list, exit status, webhooks
│   ├── e2e-tracing.sh     # OTel spans and cross-service trace propagation
│   ├── e2e-secrets.sh     # AES-GCM secrets + create-time env injection
│   ├── e2e-quota.sh       # CPU/memory team quotas
│   ├── e2e-observability.sh # Prometheus metrics + HTTP instrumentation
│   ├── e2e-files.sh       # Files API read/write/list/delete
│   └── e2e-pty.sh         # PTY create/write/read/resize/close
└── docs/
    ├── DESIGN.md          # 完整设计与实施计划
    └── architecture.md    # 架构说明
```

## Prerequisites

- Go 1.27+
- Rust 1.80+ (stable or nightly)
- protoc 29+ (`brew install protobuf` or download from GitHub releases)
- `protoc-gen-go` and `protoc-gen-go-grpc` on `PATH`

```bash
go install google.golang.org/protobuf/cmd/protoc-gen-go@latest
go install google.golang.org/grpc/cmd/protoc-gen-go-grpc@latest
```

## Quickstart

```bash
# 1. Generate Go stubs from proto
make proto

# 2. Build both planes
make build

# 3. Run the end-to-end smoke test
make e2e
```

`make e2e` starts a control plane and one node agent, creates a sandbox, runs
a command inside it, deletes it, and prints the node view. It uses the safe
mock runtime.

To run the same flow under a real gVisor sandbox (no KVM required):

```bash
./scripts/install-runsc.sh
./scripts/fetch-template.sh
make e2e-gvisor
```

The gVisor e2e asserts that `uname -a` reports `gvisor` and that the sandbox
network only has `lo`.

To run the state/routing e2e (requires Redis and PostgreSQL):

```bash
make e2e-state
```

It starts Redis and the client proxy, creates a sandbox, verifies the routing
record in Redis, proxies an HTTP request through `Host: <id>.sandbox.local`,
and checks create/delete audit rows in PostgreSQL.

The reconcile e2e (`make e2e-reconcile`) verifies cleanup after a node-agent
restart and after a node disappears.

## Manual run

Terminal 1:

```bash
cd controlplane
go run ./cmd/controlplane \
  --http-addr :8080 \
  --grpc-addr :9090 \
  --node-ttl 5s
```

Terminal 2 (mock runtime):

```bash
cd nodeagent
cargo run -- \
  --listen 127.0.0.1:9091 \
  --controlplane 127.0.0.1:9090 \
  --node-id node-1 \
  --cpu-millicores 4000 \
  --memory-mb 8192 \
  --max-sandboxes 32
```

Terminal 2 (gVisor runtime):

```bash
cd nodeagent
cargo run -- \
  --listen 127.0.0.1:9091 \
  --controlplane 127.0.0.1:9090 \
  --node-id node-1 \
  --runtime gvisor \
  --runsc-path ../bin/runsc \
  --template-dir ../templates \
  --state-dir /tmp/orosbox/sandboxes \
  --overlay-mode memory
```

## Runtime adapters

| Runtime | Flag | Isolation | KVM | Notes |
|---|---|---|---|---|
| Mock | `--runtime mock` | none | no | Default; safe for CI and demos |
| gVisor | `--runtime gvisor` | user-space kernel + per-sandbox netns | no | Rootless, egress proxy, shared template + overlay2 |
| Firecracker | `--runtime firecracker` | microVM (independent kernel) | yes | envd over virtio-vsock, per-sandbox rootfs image, pause/resume (FC-1) |
| Host | `--runtime host` | none | no | Development only; runs commands on the host |
| Firecracker/libkrun | planned | microVM | yes | Strong isolation, snapshot resume |

gVisor is the recommended runtime for hosts without `/dev/kvm`. Each sandbox
gets its own network namespace with a veth pair; `runsc` runs with
`--network=host` inside that namespace. The only reachable address is the
node-side egress proxy (`HTTP_PROXY` is set automatically), which enforces the
sandbox's network policy. Direct egress is blocked by the namespace's routing
and best-effort `iptables` rules. The gVisor adapter starts a keepalive init
process, so run commands through the `exec` API rather than the create-time
`command` field.

The template rootfs is shared read-only and every sandbox gets its own
writable overlay (`--overlay2=root:memory` by default), so no per-sandbox
rootfs copy is made. Use `--overlay-mode dir` for a directory-backed upper
layer or `--overlay-mode none` to fall back to copying the rootfs.

### Firecracker runtime (FC-1)

`--runtime firecracker` boots a real microVM per sandbox (needs `/dev/kvm`,
`/dev/net/tun`, Firecracker >= 1.16.2, `mkfs.ext4`). Commands run through
`envd`, a static PID 1 daemon inside the guest that listens on virtio-vsock;
the node agent connects over Firecracker's vsock UDS. The sandbox sits on the
same per-sandbox network as a gVisor sandbox (netns + veth + egress proxy,
plus a tap for the microVM), so `sandbox_ip`, `proxy_url`, network policies
and the client proxy behave identically. Files and PTYs go through envd too.
Design: [`docs/exec-envd.md`](docs/exec-envd.md).

```bash
make e2e-firecracker
```

The e2e installs Firecracker v1.16.2 and the guest kernel into `bin/`, builds
`envd` for musl, packs the Alpine template into an ext4 image, and asserts
guest kernel, PID 1 = envd, exec output/exit codes, timeout cancellation,
egress allowed/denied/direct-blocked through the proxy, host-to-guest
ingress, the Files API, PTYs (resize, exit code, close kills), pause/resume
with a live shell, rootfs isolation, exited-sandbox reporting and cleanup.
A create (boot to envd ready, network included) takes about 0.9 s on a KVM
host.

## HTTP API

| Method | Path | Body |
|---|---|---|
| `POST` | `/v1/sandboxes` | `{"template_id":"alpine","cpu_millicores":1000,"memory_mb":512,"ttl_seconds":3600,"network_policy":{"allow":[{"host":"example.com","port":443}]}}` |
| `GET` | `/v1/sandboxes` | — |
| `POST` | `/v1/webhooks` | `{"url":"https://example.com/hook"}` |
| `GET` | `/v1/webhooks` | — |
| `DELETE` | `/v1/webhooks/{id}` | — |
| `POST` | `/v1/sandboxes/{id}/exec` | `{"command":["echo","hi"],"timeout_ms":5000}` |
| `POST` | `/v1/sandboxes/{id}/pause` | — |
| `POST` | `/v1/sandboxes/{id}/resume` | — |
| `POST` | `/v1/sandboxes/{id}/files/read` | `{"path":"/tmp/a.txt"}` |
| `POST` | `/v1/sandboxes/{id}/files/write` | `{"path":"/tmp/a.txt","content":"<base64>","mode":420}` |
| `POST` | `/v1/sandboxes/{id}/files/list` | `{"path":"/tmp","recursive":false}` |
| `POST` | `/v1/sandboxes/{id}/files/delete` | `{"path":"/tmp/a.txt"}` |
| `POST` | `/v1/sandboxes/{id}/pty` | `{"command":["/bin/sh"],"rows":24,"cols":80}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/read` | `{"timeout_ms":5000}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/write` | `{"data":"<base64>"}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/resize` | `{"rows":40,"cols":120}` |
| `DELETE` | `/v1/sandboxes/{id}/pty/{pty_id}` | — |
| `GET` | `/v1/sandboxes/{id}` | — |
| `DELETE` | `/v1/sandboxes/{id}` | — |
| `GET` | `/v1/nodes` | — |
| `POST` | `/v1/secrets` | `{"name":"MY_SECRET","value":"..."}` |
| `GET` | `/v1/secrets` | — |
| `DELETE` | `/v1/secrets/{name}` | — |
| `POST` | `/v1/admin/teams` | `{"id":"team-a","name":"Team A","concurrency_limit":1}` |
| `GET` | `/v1/admin/teams` | — |
| `POST` | `/v1/admin/api-keys` | `{"team_id":"team-a","name":"ci","scopes":["sandbox"]}` |
| `GET` | `/healthz` | — |

Create response:

```json
{"sandbox_id":"...","node_id":"node-1","proxy_url":"http://10.200.0.1:3128"}
```

Exec response:

```json
{"exit_code":0,"stdout":"hi\n","stderr":""}
```

## State stores

- **Redis** (`--redis-addr`): running sandbox records (`sandbox:<id>`), routing
  records (`sandbox:routing:<id>`), and the `sandboxes` index. This is the
  multi-replica state store. If `--redis-addr` is empty, an in-memory store is
  used.
- **PostgreSQL** (`--postgres-dsn`): template catalog and audit events. The
  control plane validates `template_id` against the catalog and writes
  `create`/`delete` audit events. If the DSN is empty, catalog validation and
  audit are disabled.

The state e2e runs both stores:

```bash
make e2e-state
```

## Authentication / teams / quotas

Auth is off by default for local development:

```bash
--auth-mode=none      # default; team from X-Team-ID
--auth-mode=apikey    # require X-API-Key; team from the key
```

With `apikey`:

- `X-API-Key` is required for every `/v1` request; invalid keys return `401`.
- Postgres `teams` and `api_keys` tables store teams and SHA-256 key hashes.
- The team comes from the API key; `X-Team-ID` is ignored.
- Each team has its own `concurrency_limit`; over-quota creates return `429`.
- Sandboxes are team-scoped: reading/deleting another team's sandbox returns `403`.
- Admin endpoints require the `admin` scope.

Bootstrap an admin key at startup:

```bash
--auth-mode=apikey \
--postgres-dsn 'postgres://orosbox:orosbox@127.0.0.1:5432/orosbox?sslmode=disable' \
--bootstrap-admin-key 'orosbox_admin_dev'
```

Admin API:

```bash
curl -X POST localhost:8080/v1/admin/teams \
  -H 'X-API-Key: orosbox_admin_dev' \
  -H 'Content-Type: application/json' \
  -d '{"id":"team-a","name":"Team A","concurrency_limit":1}'

curl -X POST localhost:8080/v1/admin/api-keys \
  -H 'X-API-Key: orosbox_admin_dev' \
  -H 'Content-Type: application/json' \
  -d '{"team_id":"team-a","name":"ci","scopes":["sandbox"]}'
```

The raw key is returned only in the create response. Run the auth e2e with
`make e2e-auth`.

## Secrets

Secrets are stored encrypted in Postgres and injected into the sandbox
environment at create time.

```bash
--secrets-master-key "$(head -c 32 /dev/urandom | base64 -w0)"
```

- AES-256-GCM; the database stores `nonce || ciphertext`, never plaintext.
- `POST /v1/secrets` with `{"name":"MY_SECRET","value":"..."}`; the response is
  metadata only.
- `GET /v1/secrets` lists metadata; `DELETE /v1/secrets/{name}` removes it.
- `POST /v1/sandboxes` accepts `"secret_names":["MY_SECRET"]`; the control plane
  decrypts the team's secrets and injects them as env vars.
- Values are never returned by `GET /v1/sandboxes/{id}`, never written to audit
  events, and never logged.
- Secrets are team-scoped; a different team gets `400 secret not found`.
- If `--secrets-master-key` is empty, secret endpoints return `501`.

Run the secrets e2e:

```bash
make e2e-secrets
```

## Resource quotas

Teams have three independent limits, all enforced at reservation time:

| Field | Meaning |
|---|---|
| `concurrency_limit` | Running + in-flight sandboxes; `0` = unlimited |
| `cpu_millicores_limit` | Sum of running + in-flight CPU millicores; `0` = unlimited |
| `memory_mb_limit` | Sum of running + in-flight memory MB; `0` = unlimited |

Example admin create:

```bash
curl -X POST localhost:8080/v1/admin/teams \
  -H 'X-API-Key: ...' \
  -H 'Content-Type: application/json' \
  -d '{"id":"team-a","name":"Team A","concurrency_limit":0,"cpu_millicores_limit":2000,"memory_mb_limit":1024}'
```

- The reservation Lua script sums `team:{team}:running_resources` and
  `team:{team}:pending_resources` before allowing a create.
- On success, `FinishStart` moves resources from pending to running.
- Delete/reconcile cleanup removes the sandbox from the running resource hash.
- Over-quota creates return `429 team quota exceeded`.

Run the quota e2e:

```bash
make e2e-quota
```

It verifies CPU and memory limits, boundary behavior, and quota release on delete.

## Reservations / idempotency / team quota

Creates are coordinated by the reservation store (Redis when `--redis-addr` is
set, in-memory otherwise):

- `X-Team-ID` selects the team (default `default`).
- `Idempotency-Key` makes retries safe. Two concurrent requests with the same
  key resolve to one sandbox: the first creates, the second waits for the
  result and returns the same ID.
- `--team-concurrency-limit` caps running + in-flight creates per team
  (`0` = unlimited). Over-quota creates return `429`.
- Deleting a sandbox removes it from the team's running set, freeing quota.

Redis keys:

```text
reservation:{team}:{sandbox}:result   pending / ok:<id> / err:<message>
team:{team}:pending                    sorted set of in-flight creates
team:{team}:sandboxes                  set of running sandboxes
idempotency:{team}:{key}               idempotency-key -> sandbox ID
```

Run the reservation e2e:

```bash
make e2e-reservation
```

It covers idempotent replay, team quota (`429`), per-team isolation, quota
release on delete, and two concurrent creates with the same key.

## Files API

Sandboxes expose read/write/list/delete operations over the node agent:

| Method | Path | Body |
|---|---|---|
| `POST` | `/v1/sandboxes/{id}/files/read` | `{"path":"/tmp/a.txt"}` |
| `POST` | `/v1/sandboxes/{id}/files/write` | `{"path":"/tmp/a.txt","content":"<base64>","mode":420}` |
| `POST` | `/v1/sandboxes/{id}/files/list` | `{"path":"/tmp","recursive":false}` |
| `POST` | `/v1/sandboxes/{id}/files/delete` | `{"path":"/tmp/a.txt"}` |
| `POST` | `/v1/sandboxes/{id}/pty` | `{"command":["/bin/sh"],"rows":24,"cols":80}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/read` | `{"timeout_ms":5000}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/write` | `{"data":"<base64>"}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/resize` | `{"rows":40,"cols":120}` |
| `DELETE` | `/v1/sandboxes/{id}/pty/{pty_id}` | — |

- File content is base64 in JSON; binary-safe.
- Paths must be absolute; `..` traversal, NUL, newline, and `|` are rejected.
- Read returns `404` for a missing file; write returns `502` if the parent
  directory is missing or the sandbox cannot write.
- Audit records the path only, never file content.
- Python SDK:

```python
sbx.files.write("/tmp/a.txt", b"hello")
print(sbx.files.read("/tmp/a.txt"))
print(sbx.files.list("/tmp"))
sbx.files.delete("/tmp/a.txt")
```

Run the files e2e:

```bash
make e2e-files
```

It covers text/binary round trips, listing, deletion, and path traversal
rejection.

## PTY API

Sandboxes expose interactive PTY sessions over the node agent. The node agent
creates the PTY with `runsc exec -detach -console-socket`, receives the master
fd over `SCM_RIGHTS`, and multiplexes reads/writes through unary RPCs, so the
HTTP API stays long-poll friendly and the SDK needs no WebSocket support.

| Method | Path | Body |
|---|---|---|
| `POST` | `/v1/sandboxes/{id}/pty` | `{"command":["/bin/sh"],"rows":24,"cols":80}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/read` | `{"timeout_ms":5000}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/write` | `{"data":"<base64>"}` |
| `POST` | `/v1/sandboxes/{id}/pty/{pty_id}/resize` | `{"rows":40,"cols":120}` |
| `DELETE` | `/v1/sandboxes/{id}/pty/{pty_id}` | — |

- Create returns `{"pty_id":"pty-..."}`; every later call is scoped to the
  sandbox in the path and the node verifies the PTY belongs to it.
- Read long-polls up to `timeout_ms` (max 30000) and returns
  `{"data":"<base64>","closed":false,"exit_code":0}`. Once the process exits it
  returns `closed=true` with the real exit code.
- The node agent answers ANSI cursor-position queries (`ESC[6n`) so line
  editors like BusyBox `ash` work without a full terminal emulator.
- Close kills the sandbox process (`runsc kill -pid`) and the detached
  `runsc exec` helper. Reading or closing again returns `404`.
- Python SDK:

```python
with sbx.pty(["/bin/sh"]) as pty:
    pty.sendline("echo hello")
    print(pty.read().data.decode())   # b'hello
'
    pty.resize(40, 120)
```

Run the PTY e2e:

```bash
make e2e-pty
```

It covers prompt/command interaction, output reads, resize via `stty size`,
close semantics, exit-code propagation, and process cleanup on close.

## Observability

### Metrics

Prometheus metrics are exposed at `/metrics` (HTTP instrumentation, node/store
gauges, scheduler and lifecycle counters). The Grafana dashboard and alert rules
in `deploy/grafana/` cover request rate/latency/errors, sandbox lifecycle,
scheduler failures, reconcile cleanup, and webhook delivery.

### Tracing

The control plane and node agent export OpenTelemetry spans over OTLP gRPC:

```bash
controlplane --otel-endpoint 127.0.0.1:4317 --otel-insecure
nodeagent   --otel-endpoint http://127.0.0.1:4317
```

The HTTP middleware creates one server span per request, the scheduler records
`scheduler.place` spans, the gRPC client/server interceptors propagate W3C
`traceparent`, and the node agent creates `node.create_sandbox`, `node.exec`,
and `node.pty_create` spans under the same trace. A single create therefore
shows up as one trace across API → scheduler → node agent → gVisor.

`--otel-sample-ratio` controls head-based sampling when the caller has no trace
context (default 1.0).

Run the tracing e2e:

```bash
make e2e-tracing
```

It starts `otelcol`, exercises create/exec/delete, and asserts the span names,
the shared trace ID, and the `sandbox_id`/`service.name` attributes.

### Dashboards and alerts

`deploy/` contains a ready-to-run observability stack:

- `deploy/docker-compose.observability.yml`: Prometheus, Grafana, OTel
  Collector, Jaeger.
- `deploy/grafana/dashboards/orosbox-overview.json`: 11-panel overview.
- `deploy/grafana/provisioning/alerting/`: six alert rules (HTTP 5xx ratio,
  p99 latency, no healthy nodes, webhook failures, placement failures,
  reconcile cleanup) plus a webhook contact point and notification policy.
- `deploy/prometheus/prometheus.yml` and `deploy/otelcol/config.yaml`.

Start it with:

```bash
docker compose -f deploy/docker-compose.observability.yml up -d
```

Then run the control plane with `--http-addr 0.0.0.0:8080` so the Prometheus
container can scrape it through `host.docker.internal:8080`. Grafana is at
`http://localhost:3000` (anonymous admin), Jaeger at `http://localhost:16686`.
Point the `orosbox-webhook` contact point at your Slack/PagerDuty webhook.

### Metrics reference

The control plane exposes Prometheus metrics on the same HTTP port:

```bash
curl localhost:8080/metrics
```

`/metrics` bypasses API-key auth so Prometheus can scrape it; restrict it at
the network layer if the API port is public.

| Metric | Meaning |
|---|---|
| `orosbox_http_requests_total{method,route,status}` | HTTP requests |
| `orosbox_http_request_duration_seconds{method,route}` | HTTP latency |
| `orosbox_active_sandboxes` | Sandbox records in the store |
| `orosbox_active_routing_records` | Routing records |
| `orosbox_healthy_nodes` | Healthy nodes |
| `orosbox_node_allocatable_cpu_millicores{node}` | Node allocatable CPU |
| `orosbox_node_allocatable_memory_mb{node}` | Node allocatable memory |
| `orosbox_node_sandboxes_running{node}` | Running sandboxes per node |
| `orosbox_placement_failures_total{reason}` | Placement failures |
| `orosbox_quota_exceeded_total` | Team quota rejections |
| `orosbox_reconcile_passes_total` | Reconcile passes |
| `orosbox_reconcile_cleaned_sandboxes_total` | Reconcile sandbox cleanup |
| `orosbox_reconcile_cleaned_routings_total` | Reconcile orphan routing cleanup |
| `orosbox_reconcile_recreated_routings_total` | Reconcile routing recreation |

Prometheus scrape config:

```yaml
scrape_configs:
  - job_name: orosbox
    static_configs:
      - targets: ["127.0.0.1:8080"]
```

Run the observability e2e:

```bash
make e2e-observability
```

## Reconcile loop

The control plane runs a reconcile loop (`--reconcile-interval`, default `5s`)
that compares desired state (sandbox/routing records) with node-reported state.
Node agents include `sandbox_ids` and `reports_sandbox_ids` in heartbeats.

- **Orphan routing**: a routing record without a sandbox record is deleted.
- **Missing routing**: a healthy sandbox with a sandbox IP but no routing
  record gets its routing recreated.
- **Node missing**: if a sandbox's node is gone for `--reconcile-grace`
  (default `30s`), the sandbox record, routing record, and team quota are
  cleaned up.
- **Sandbox missing on node**: if a node reports sandbox IDs and no longer
  lists a sandbox, the same cleanup runs after the grace period.

Run the reconcile e2e:

```bash
make e2e-reconcile
```

It restarts the node agent (sandbox state lost), verifies the sandbox and
routing are removed and team quota is freed, then kills the node agent and
verifies the node-missing path.

## Pause / Resume

gVisor sandboxes can be paused and resumed in place:

```bash
curl -X POST localhost:8080/v1/sandboxes/<id>/pause
curl -X POST localhost:8080/v1/sandboxes/<id>/resume
```

- `pause` calls `runsc pause`; `resume` calls `runsc resume`.
- Memory, `/tmp` tmpfs, and the per-sandbox overlay are retained.
- Routing records stay in place; the sandbox keeps counting against team quota.
- Both endpoints are idempotent: pausing an already paused sandbox returns `200`.
- The node agent must stay alive; this is in-memory pause/resume, not a durable
  snapshot. Fork/snapshot storage is a later milestone.

Run the pause/resume e2e:

```bash
make e2e-pause
```

It writes to `/tmp` and `/root`, pauses, verifies status/routing, resumes, and
checks the data is still there.

## Python SDK

A zero-dependency Python SDK lives in `sdk/python` (Python 3.9+, stdlib only):

```bash
pip install -e sdk/python
```

```python
from orosbox import Client, NetworkPolicy, NetworkRule, Sandbox

client = Client("http://127.0.0.1:8080", api_key="orosbox_...")

with Sandbox.create(
    client,
    template_id="alpine",
    cpu_millicores=1000,
    memory_mb=512,
    network_policy=NetworkPolicy(allow=(NetworkRule(host="example.com", port=443),)),
) as sbx:
    print(sbx.id, sbx.info.status)
    result = sbx.exec("echo hello")
    print(result.exit_code, result.stdout)
    print(sbx.pause().status)
    print(sbx.resume().status)
```

- `Client`: `create_sandbox`, `get_sandbox`, `delete_sandbox`, `exec`,
  `read_file`/`write_file`/`list_files`/`delete_file`, `pty_*`, `pause`,
  `resume`, `list_nodes`.
- `Sandbox`: `create`, `from_id`, `exec`, file methods, `pty`, `pause`,
  `resume`, `delete`, `refresh`, and context-manager auto-delete.
- Errors: `AuthError`, `NotFoundError`, `QuotaExceededError`, `APIError`,
  `TransportError`.
- `exec` accepts a string (run through `/bin/sh -c`) or an argv list.

Run the SDK e2e:

```bash
make e2e-sdk-python
```

## TypeScript SDK

A zero-dependency TypeScript SDK lives in `sdk/typescript` (Node 18+, native
`fetch`, ESM):

```bash
npm install ./sdk/typescript
```

```ts
import { Client, Sandbox } from "orosbox";

const client = new Client("http://127.0.0.1:8080", { apiKey: "orosbox_..." });

await using sbx = await Sandbox.create(client, { templateId: "alpine" });
console.log(sbx.id, sbx.info.status);
const result = await sbx.exec("echo hello");
console.log(result.exitCode, result.stdout);

const pty = await sbx.pty(["/bin/sh"]);
try {
  await pty.sendline("echo hello-pty");
  const chunk = await pty.read(5000);
  console.log(new TextDecoder().decode(chunk.data));
} finally {
  await pty.close();
}
```

- `Client`: `createSandbox`, `getSandbox`, `deleteSandbox`, `exec`,
  `readFile`/`writeFile`/`listFiles`/`deleteFile`, `pty*`, `pause`, `resume`,
  `listNodes`.
- `Sandbox`/`Pty` implement `Symbol.asyncDispose`, so `await using` cleans up
  sandboxes and PTY sessions automatically.
- Binary content uses `Uint8Array`; JSON transport is base64.
- Errors: `AuthError`, `NotFoundError`, `QuotaExceededError`, `APIError`,
  `TransportError`, `ProtocolError`.

Run the SDK e2e (real control plane + gVisor):

```bash
make e2e-sdk-typescript
```

## Sandbox lifecycle

- **TTL**: `POST /v1/sandboxes` accepts `ttl_seconds` (0/omitted = no expiry).
  The record exposes `expires_at`, and a reaper (`--ttl-sweep-interval`, default
  5s) deletes the sandbox once it passes.
- **List**: `GET /v1/sandboxes` returns the calling team's sandboxes, newest
  first. In `--auth-mode=none` development mode it returns all sandboxes unless
  `X-Team-ID` is set.
- **Exit status**: the node agent watches the sandbox init process with
  `runsc wait`, reports the exit code in heartbeats, and the reconciler marks
  the record `status: "exited"` with `exit_code`. The record stays inspectable
  for `--exited-ttl` (default 10m) before the reaper deletes it.
- **Webhooks**: `POST /v1/webhooks` registers a team-owned endpoint. The control
  plane POSTs `sandbox.created`, `sandbox.exited`, `sandbox.expired`, and
  `sandbox.deleted` events with an HMAC-SHA256 `X-Orosbox-Signature` header
  (`sha256=<hex>` over `timestamp + "." + body`), a `X-Orosbox-Timestamp`
  header, and up to 3 delivery attempts. Webhooks require `--postgres-dsn`.
- Metrics: `sandboxes_expired_total`, `sandboxes_exited_total`,
  `webhook_deliveries_total`.

Run the lifecycle e2e:

```bash
make e2e-lifecycle
```

It covers TTL expiry, listing, exit-code reporting, webhook signatures, and
the new metrics.

## Client proxy

`cmd/client-proxy` routes HTTP/WebSocket traffic by the `Host` header:

```text
Host: <sandbox-id>.sandbox.local
  → Redis sandbox:routing:<id>
  → http://<sandbox-ip>:<port>
```

Start it with:

```bash
go run ./cmd/client-proxy \
  --listen :18081 \
  --redis-addr 127.0.0.1:6379 \
  --domain .sandbox.local \
  --default-port 8080
```

The routing record is written when a sandbox is created and removed on delete.
The default ingress port is 8080; pass `--ingress-port` to the control plane to
change it.

## Network policy / egress

gVisor sandboxes have no direct internet access. The node agent creates a
per-sandbox network namespace and veth pair, runs the egress proxy on the host
side, and sets `HTTP_PROXY`/`HTTPS_PROXY` inside the sandbox.

- Policy is attached at create time: `network_policy.allow[]` with `host`
  (domain suffix), `cidr`, and `port`; default deny.
- The proxy handles HTTP `CONNECT`; allowed destinations are tunneled, denied
  destinations get `403`.
- Direct connections are blocked by the namespace route and best-effort
  `iptables` rules.
- The create response includes `proxy_url`; the e2e test uses it to verify
  allowed, denied, and direct paths.

## Scheduling

```text
Place(request):
  for attempt in 0..max_retries:
    candidates = sample(K, healthy_nodes)
    candidates = filter(candidates, request)   # CPU, memory, status
    node = argmin(score(candidates, request))  # max(cpu, memory) pressure
    if node.reserve_in_flight(request):
      return node
  return NoCapacity
```

The in-flight reservation is per control-plane replica. It prevents two
concurrent placements on the same replica from both using the same apparent
capacity. Cross-replica over-admission is still possible; the node agent's
admission controller rejects the second create and the control plane retries
with backoff.

## What is implemented

- [x] Proto contracts for node and registry services
- [x] Go control plane: HTTP API, best-of-K scheduler, node registry, in-memory sandbox store
- [x] Redis store for sandboxes + routing records
- [x] Reservation/idempotency/team quota (Redis + in-memory)
- [x] API key auth + team-scoped access + per-team quotas
- [x] Per-team CPU/memory resource quotas
- [x] Secrets (AES-GCM at rest, team-scoped, create-time env injection)
- [x] Prometheus metrics + HTTP instrumentation
- [x] Pause/resume (in-memory, gVisor `runsc pause/resume`)
- [x] Python SDK (zero-dependency, sync)
- [x] TypeScript SDK (zero-dependency, ESM, Node 18+)
- [x] Files API (read/write/list/delete, binary-safe)
- [x] PTY API (interactive shell, resize, exit codes, process cleanup)
- [x] Sandbox lifecycle (TTL auto-expiry, list, exit status, signed webhooks)
- [x] Observability v2 (OTel trace export, Grafana dashboard, provisioned alert rules)
- [x] Reconcile loop (orphan routing, missing node/sandbox cleanup)
- [x] PostgreSQL template catalog + audit events
- [x] Client proxy with Host-based routing (`<id>.sandbox.local`)
- [x] Rust node agent: admission control, sandbox state, gRPC service, heartbeat loop
- [x] gVisor runtime adapter (rootless, no KVM, OCI rootfs, real exec)
- [x] Firecracker runtime FC-1 (microVM, envd over virtio-vsock, create/exec/pause/resume/delete)
- [x] Shared template rootfs + per-sandbox overlay (`runsc --overlay2`)
- [x] Per-sandbox egress proxy with domain/CIDR/port allowlist
- [x] End-to-end create/exec/delete under mock and gVisor
- [x] Egress allowed/denied/direct checks in gVisor e2e
- [ ] Firecracker/libkrun runtime adapter
- [ ] Fork and snapshot storage (pause/resume is implemented)
- [ ] OIDC/RBAC

## License

Apache-2.0
