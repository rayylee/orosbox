# Architecture

Orosbox is a multi-node agent sandbox with a Go control plane and a
Rust data plane. This document describes the MVP implementation and the design
choices behind it.

## Goals

- **Low-latency create**: a create is a resume from a template snapshot, not a
  cold boot.
- **Horizontal scale**: add nodes and API replicas without a central scheduler
  queue on the hot path.
- **Strong isolation**: the runtime boundary is a microVM (the MVP ships a
  mock/host/gVisor adapters; Firecracker/libkrun is the next milestone).
- **Multi-tenant ready**: teams, quotas, auth and network policy are part of
  the design, not bolted on later.
- **Operable**: node health, heartbeat TTL, explicit admission errors,
  structured logs and traces.

## Components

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
                 │   ├─ Runtime adapter (mock / host / gVisor / FC)│
                 │   ├─ Sandbox state                           │
                 │   └─ Heartbeat loop ────────────────────────►│
                 └─────────────────────────────────────────────┘
```

| Component | Language | Responsibility |
|---|---|---|
| API | Go | HTTP API, auth, create/exec/delete, idempotency |
| Scheduler | Go | best-of-K placement, in-flight accounting, retries |
| Node registry | Go | node view from heartbeats, TTL expiry |
| Store | Go | running sandbox records + routing (Redis; in-memory fallback) |
| Node agent | Rust | sandbox lifecycle, admission, runtime adapter, heartbeat |
| Runtime adapter | Rust | mock/host/gVisor now; Firecracker/libkrun later |
| Client proxy | Go (next) | route `*.domain` traffic to the node |

## Contracts

`proto/` is the single source of truth.

- `node.v1.NodeService` — control plane → node agent:
  `CreateSandbox`, `Exec`, `PauseSandbox`, `ResumeSandbox`, `DeleteSandbox`.
- `registry.v1.NodeRegistry` — node agent → control plane:
  `Register`, `Heartbeat`.

Generated Go code lives in `controlplane/gen`; the Rust build script
generates tonic/prost code from the same files into `OUT_DIR`.

## Control plane

### HTTP API

| Method | Path | Purpose |
|---|---|---|
| `POST` | `/v1/sandboxes` | create a sandbox |
| `POST` | `/v1/sandboxes/{id}/exec` | run a command |
| `GET` | `/v1/sandboxes/{id}` | inspect |
| `DELETE` | `/v1/sandboxes/{id}` | delete |
| `GET` | `/v1/nodes` | node view |
| `GET` | `/healthz` | health |

### Node registry (hub-and-spoke)

Every node agent pushes a heartbeat once per second:

```text
node agent ──Heartbeat──► control plane ──► in-memory registry
```

The control plane does **not** poll every node from every API replica. This
keeps the node-view fan-out at `N + R` (N node reports + R API replica reads)
instead of `R × N` gRPC calls. The registry expires nodes whose heartbeat is
older than `--node-ttl` (default 5s).

A heartbeat can auto-create a node, so a control-plane restart is tolerated:
the next heartbeat restores the node and its address. Heartbeats also carry
`sandbox_ids` and `reports_sandbox_ids`, which the reconcile loop uses to
detect sandboxes that disappeared from a node.

### Scheduler (best-of-K)

```text
Place(request):
  for attempt in 0..max_retries:
    candidates = sample(K, healthy_nodes)
    candidates = filter(candidates, request)   # CPU, memory, slots, status
    node = argmin(score(candidates, request))  # max(cpu, memory) pressure
    if node.StartIfFits(request):
      return node, release
  return NoCapacity
```

- **K** defaults to 3 and is configurable with `--scheduler-k`.
- **Score** is lower-is-better: `max(cpuScore, memScore)`, where each score is
  `(used + in-flight + requested) / capacity`. A node that already caches the
  requested template gets a `-0.1` bonus.
- **In-flight** is reserved per node under a mutex, so two placements on the
  same control-plane replica cannot both admit the same apparent capacity.
  The reservation is released as soon as the create RPC returns; the node's
  next heartbeat carries the real allocation.
- **Cross-replica over-admission** is still possible. The node agent is the
  final admission authority: it rejects a create that does not fit and the
  control plane retries with full-jitter backoff.

### Store

The running-state store is pluggable:

- **MemoryStore**: default for single-process development and tests.
- **RedisStore** (`--redis-addr`): multi-replica running state.
  - `sandbox:<id>`: sandbox record (JSON).
  - `sandbox:routing:<id>`: routing record (JSON).
  - `sandboxes`: set index used by `List`.
- **Postgres** (`--postgres-dsn`): template catalog and audit events. The API
  validates `template_id` against the catalog and writes `create`/`delete`
  audit rows.

### Authentication / teams

- `--auth-mode=none` (default) keeps local development unauthenticated; team
  comes from `X-Team-ID`.
- `--auth-mode=apikey` requires `X-API-Key`; Postgres `teams`/`api_keys` store
  SHA-256 hashes and scopes. The team comes from the key; `X-Team-ID` is
  ignored.
- Each team has its own `concurrency_limit`; over-quota creates return `429`.
- Sandboxes are team-scoped; cross-team reads/deletes return `403`.
- Admin endpoints (`/v1/admin/*`) require the `admin` scope; a bootstrap admin
  key can be upserted with `--bootstrap-admin-key`.

### Secrets

- `--secrets-master-key` is a base64 32-byte AES key; Postgres stores
  `nonce || ciphertext` in the `secrets` table.
- `POST /v1/secrets`, `GET /v1/secrets`, `DELETE /v1/secrets/{name}` are
  team-scoped and return metadata only.
- `POST /v1/sandboxes` accepts `secret_names`; the control plane decrypts the
  team's secrets and injects them into the sandbox env.
- Values never appear in sandbox GET responses, audit events, or logs.
- Destination-bound substitution in the egress proxy is a later milestone.

### Resource quotas

- Teams have `concurrency_limit`, `cpu_millicores_limit`, and
  `memory_mb_limit`; zero means unlimited.
- The reservation Lua script sums `team:{team}:running_resources` and
  `team:{team}:pending_resources` before allowing a create.
- `FinishStart` moves resources from pending to running; delete/reconcile
  removes them. Over-quota creates return `429`.
- The per-node scheduler and node-side admission still enforce physical node
  capacity; team quotas are enforced before placement.

### Reservations and team quota

Creates are coordinated by a reservation store:

- `X-Team-ID` selects the team (default `default`); `Idempotency-Key` makes
  retries safe.
- Redis keys: `reservation:{team}:{sandbox}:result`, `team:{team}:pending`
  (sorted set), `team:{team}:sandboxes` (set), `idempotency:{team}:{key}`.
- `Reserve` is a Lua script: existing result → wait/done; quota counts
  running + in-flight; otherwise add pending and set `pending`.
- `FinishStart` writes `ok:<id>` or `err:<message>`, removes pending, and adds
  to the running set on success.
- Delete removes the sandbox from the team's running set, freeing quota.

### Files API

- `ReadFile` / `WriteFile` / `ListFiles` / `DeleteFile` gRPC methods on the
  node agent.
- gVisor adapter implements them with `runsc exec` + `cat`/`find`/`stat`/`rm`;
  file content is raw bytes on the wire and base64 in JSON.
- Paths must be absolute; `..`, NUL, newline, and `|` are rejected.
- The API records the path in audit events, never the content.

### PTY API

- `PtyCreate` / `PtyRead` / `PtyWrite` / `PtyResize` / `PtyClose` gRPC methods
  on the node agent.
- gVisor adapter runs `runsc exec -detach -console-socket <path>`; the
  detached child creates a PTY pair and sends the master fd over `SCM_RIGHTS`.
- The node agent registers the master fd with `AsyncFd`, buffers output, and
  long-polls reads. `TIOCSWINSZ` resizes the PTY.
- The node agent is a child subreaper, so it reaps the `runsc-exec` helper and
  reports the sandbox process exit code.
- The master answers `ESC[6n` cursor queries so shell line editors work.
- Close kills the sandbox-internal process with `runsc kill -pid` and the host
  helper with `SIGKILL`, then removes the session.
- The HTTP API scopes every PTY call to a sandbox and the node verifies PTY
  ownership, so a leaked PTY id cannot cross teams.

### Sandbox lifecycle

- `POST /v1/sandboxes` accepts `ttl_seconds`; the record stores `expires_at`
  and a reaper deletes expired sandboxes on `--ttl-sweep-interval`.
- `GET /v1/sandboxes` lists the team's sandboxes newest-first.
- The node agent runs `runsc wait` per sandbox and reports exit codes in the
  heartbeat (`exited_sandboxes`). The reconciler marks the record `exited`,
  removes its routing, releases team quota, and sets an inspectability expiry
  (`--exited-ttl`) that the reaper enforces.
- Webhooks are stored in Postgres and delivered by an in-process dispatcher
  with HMAC-SHA256 signatures and retries. Events: `sandbox.created`,
  `sandbox.exited`, `sandbox.expired`, `sandbox.deleted`.

### Observability

- Prometheus `/metrics`: HTTP request count/latency, active sandboxes/routings,
  healthy nodes, placement failures, quota rejections, lifecycle counters,
  reconcile counters, webhook deliveries.
- OpenTelemetry: control plane exports HTTP server spans, `scheduler.place`,
  and gRPC client/server spans; node agent exports `node.create_sandbox`,
  `node.exec`, and `node.pty_create` spans. W3C `traceparent` is propagated
  over gRPC, so one create is one trace across the control plane and data plane.
- `deploy/` ships a Prometheus + Grafana + OTel Collector + Jaeger compose
  stack, a Grafana dashboard, and six provisioned alert rules.

### Legacy observability notes

- `GET /metrics` on the control-plane HTTP port exposes Prometheus metrics.
- `/metrics` bypasses API-key auth; restrict it at the network layer if the API
  port is public.
- HTTP middleware records request counts and latency by normalized route.
- Gauges expose active sandboxes/routing records, healthy nodes, per-node
  allocatable CPU/memory, and running sandboxes.
- Counters expose placement failures, quota rejections, and reconcile activity.

### Reconcile

`internal/reconcile` runs every `--reconcile-interval` and compares the store
with the node registry:

- Orphan routing records (no sandbox record) are deleted.
- Healthy sandboxes with a sandbox IP but no routing record get one recreated.
- Sandboxes whose node is missing, or whose node reports sandbox IDs and no
  longer lists them, are cleaned up after `--reconcile-grace`.
- Cleanup removes the sandbox record, routing record, and team quota.

### Pause / Resume

`POST /v1/sandboxes/{id}/pause` and `/resume` call the node agent's
`PauseSandbox` / `ResumeSandbox`, which run `runsc pause` / `runsc resume`.

- Memory, `/tmp` tmpfs, and the per-sandbox overlay are retained.
- Routing records stay; the sandbox still counts against team quota.
- Both operations are idempotent and return the sandbox object.
- This is in-memory pause/resume; the node agent must stay alive. Durable
  snapshots and fork are a later milestone.

### Python SDK

`sdk/python` is a zero-dependency (stdlib `urllib`) synchronous SDK:

- `Client`: create/get/delete, exec, pause/resume, list nodes.
- `Sandbox`: object handle with `exec`, `pause`, `resume`, `delete`, and
  context-manager auto-delete.
- `NetworkPolicy` / `NetworkRule` map to the create request.
- Errors map 401/403 → `AuthError`, 404 → `NotFoundError`, 429 →
  `QuotaExceededError`, other 4xx/5xx → `APIError`, transport →
  `TransportError`.

### Client proxy

`cmd/client-proxy` routes HTTP/WebSocket traffic by the `Host` header:

```text
Host: <sandbox-id>.sandbox.local
  → Redis sandbox:routing:<id>
  → reverse proxy to http://<sandbox-ip>:<port>
```

The routing record is written on create and removed on delete. The default
ingress port is 8080.

## Data plane

### Admission

`AdmissionController` enforces:

- CPU millicores quota.
- Memory MB quota.
- Maximum sandbox count.
- Maximum concurrent creates (a semaphore; the permit is released after the
  create ends, while the resource reservation stays held for the sandbox's
  lifetime).

The reservation is stored inside the sandbox state. Deleting the sandbox drops
it and returns the resources.

### Runtime adapters

- **MockRuntime** (default): never touches the host. `create` returns a fake
  IP, `exec` returns `mock exec: <command>`. Safe for CI and demos.
- **GVisorAdapter** (`--runtime gvisor`): runs each sandbox with `runsc` in
  rootless mode inside a per-sandbox network namespace. It needs no `/dev/kvm`,
  shares the read-only template rootfs and adds a per-sandbox overlay
  (`--overlay2=root:memory` by default), and gives a user-space kernel
  isolation boundary. A host-side egress proxy enforces the sandbox's
  domain/CIDR/port policy; direct egress is blocked by the namespace route and
  best-effort `iptables` rules.
- **HostRuntime** (opt-in): runs the command on the host. Development only;
  it is not a security boundary.
- **Firecracker/libkrun** (next): snapshot resume, uffd lazy memory, COW
  rootfs, network namespace, egress policy.

### Heartbeat

The heartbeat loop:

1. Connects to the control plane (`http://` is added if the CLI gets a bare
   host:port).
2. Sends `Heartbeat` with capacity, allocatable, running count, in-flight
   creates, templates and address.
3. If the control plane rejects the heartbeat (for example after a restart),
   re-registers and retries.

## Flows

### Create

```text
SDK → API → scheduler.Place (best-of-K)
             → NodeService.CreateSandbox (gRPC)
                 → admission.admit
                 → runtime.create
                 → store sandbox + reservation
             → API store record → 201
```

### Exec

```text
SDK → API → store.Get → NodeService.Exec → runtime.exec → response
```

### Delete

```text
SDK → API → NodeService.DeleteSandbox
             → remove sandbox (drops reservation)
             → runtime.delete
     → API store.Delete → 204
```

## Failure handling

| Failure | Behavior |
|---|---|
| Node heartbeat stale | registry expires the node; scheduler stops placing |
| Node refuses create | control plane retries with backoff; node stays eligible for capacity refusals |
| Node hard-fails create | control plane excludes it for the request and retries elsewhere |
| Control plane restarts | node heartbeat auto-creates the node with its address |
| API request cancelled | in-flight reservation is released |
| Sandbox delete | reservation is dropped, resources return |

## Security

- The runtime boundary is the microVM; the host adapter is development-only.
- The default runtime is the mock adapter, so a fresh checkout cannot execute
  host commands.
- gVisor sandboxes get a per-sandbox network namespace and veth pair. The
  only reachable address is the host-side egress proxy (`10.200.<i>.1:3128`),
  which enforces the sandbox's domain/CIDR/port policy over HTTP `CONNECT`.
  Direct egress is blocked by the namespace route and best-effort `iptables`.
- Production work belongs behind egress policy, read-only rootfs, COW writes
  and destination-bound credentials (next milestones).

## Scaling

- API replicas are stateless and schedule independently.
- Node view is hub-and-spoke, so adding API replicas does not multiply
  per-node gRPC calls.
- Node agents are horizontally scalable; the scheduler samples K nodes, so the
  per-create cost does not grow with cluster size.
- The central stores (Redis/Postgres) are shared dependencies; make them
  highly available before scaling the control plane.

## Roadmap

1. Firecracker/libkrun runtime adapter (gVisor adapter and egress proxy are implemented).
2. Pause/resume/fork and snapshot storage.
3. Fork and snapshot storage (pause/resume is implemented).
4. OIDC/RBAC (API key auth, per-team concurrency/CPU/memory quotas, and secrets are implemented).
5. TypeScript SDK (Python and TypeScript SDKs are implemented).
6. Template locality hard filter and template distribution controller.
7. Optional central queue for overload backpressure.
