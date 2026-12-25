# Orosbox 设计文档

| 项目 | 内容 |
|---|---|
| 文档版本 | 0.18.0 |
| 状态 | Draft（MVP 已实现，v1 规划中） |
| 日期 | 2026-12-16 |
| 适用范围 | 控制面、数据面、调度、状态、网络、存储、安全、可观测、实施计划 |
| 关联文档 | `README.md`、`docs/architecture.md`、`proto/` |

---

## 1. 背景与目标

### 1.1 背景

AI agent 需要一种**隔离、低延迟、可暂停/恢复、可编程**的沙箱运行环境。现有方案各有侧重：

- **E2B**：Firecracker microVM + 成熟 Python/JS SDK；控制面无中心调度，API 副本各自做 best-of-K 放置；模板快照 resume 实现低延迟创建。
- **CubeSandbox**：RustVMM + KVM；CubeMaster 中心调度器，插件化 pipeline，模板局部性、节点配额、恢复放置做得比较完整；Go 控制面 + Rust 数据面。
- **OpenShell**：策略优先，Landlock/seccomp + Cedar/SMT 验证，多运行时（Docker/Podman/K8s/VM/Windows），Rust 核心。
- **microsandbox**：本地优先、libkrun、Rust 核心、多语言 SDK，嵌入式场景强。

Orosbox 的目标是吸收这些方案的优点，做一套**可自托管、多节点、Go 控制面 + Rust 数据面**的 agent sandbox：

- 热路径保持 E2B 的无中心 best-of-K，低延迟、易水平扩展。
- 吸收 CubeSandbox 的模板局部性、每节点创建并发限流、恢复放置策略。
- 用 hub-and-spoke 节点视图解决 E2B 的同步 fan-out 问题。
- 节点侧准入作为最终事实源，控制面 in-flight 只做副本内防超发。

### 1.2 设计目标

| 目标 | 说明 |
|---|---|
| 低延迟创建 | 创建 = 从模板快照 resume，调度决策本身要轻 |
| 多节点水平扩展 | 加节点、加 API 副本都能线性扩 |
| 强隔离 | microVM 边界（Firecracker/libkrun），独立内核 |
| 可暂停/恢复/fork | 内存 + rootfs 快照，跨节点恢复 |
| 多租户 | team/workspace、配额、RBAC、网络策略 |
| 可运维 | 节点健康、滚动升级、故障恢复、可观测 |
| 可扩展 | 调度策略、runtime、存储、网络可插拔 |

### 1.3 非目标

- 不是通用容器平台或 PaaS。
- 不做 serverless 函数调度。
- MVP 不做 GPU、Windows、跨云联邦。
- 不自己写 VMM；使用 Firecracker/libkrun/gVisor 等现成运行时。

---

## 2. 范围与里程碑

### 2.1 MVP（已实现）

- Go 控制面：HTTP API、best-of-K 调度器、节点 registry、内存 store、gRPC NodeRegistry。
- Rust 数据面：准入控制、Mock/Host/gVisor runtime adapter、gRPC NodeService、心跳。
- Proto 契约：`node.v1`、`registry.v1`。
- 端到端 create/exec/get/delete（mock 与 gVisor 两条路径）。
- 每沙箱 netns + veth + egress 代理 + domain/CIDR/port 网络策略。
- 共享只读模板 rootfs + 每沙箱 overlay（`runsc --overlay2`），不复制 rootfs。
- Redis 运行态 store（sandbox + routing）、Postgres 模板目录/审计、client-proxy。
- Prometheus 指标 + HTTP instrumentation。
- Files API（read/write/list/delete，二进制安全）。
- PTY API（`runsc exec -detach -console-socket` + SCM_RIGHTS master fd，长轮询读写、resize、退出码、关闭清理）。
- 生命周期治理：TTL 自动过期、沙箱列表、init 进程退出状态与退出码、HMAC 签名 Webhook 事件。
- 可观测性 v2：OTel trace（控制面 + 节点 agent，跨服务 traceparent 传播）、Grafana 仪表盘与告警规则、Prometheus/OTel Collector/Jaeger 部署栈。
- 预约/幂等/团队配额（Redis Lua + in-memory）。
- Reconcile 循环（孤儿路由、节点/沙箱失联清理、配额释放）。
- API Key 认证 + 团队隔离 + 每团队配额。
- 每团队 CPU/内存配额（running + in-flight 资源记账）。
- Secrets（AES-GCM at rest、团队隔离、创建时 env 注入）。
- Pause/Resume（gVisor `runsc pause/resume`，内存态）。
- Python SDK（零依赖、同步、覆盖 create/exec/pause/resume/delete/files/pty）。

### 2.2 v1（计划）

- Firecracker/libkrun runtime adapter。
- Redis/Postgres 状态存储、routing、client-proxy。
- Pause/resume/fork、快照存储。
- Auth、team/workspace、配额、网络策略。
- Python/TypeScript SDK（均已实现）。

### 2.3 v2（后续）

- GPU、Windows、K8s operator、联邦。
- 中心队列背压、模板分发控制器、跨集群调度。

---

## 3. 参考与取舍

| 维度 | E2B | CubeSandbox | Orosbox 的选择 |
|---|---|---|---|
| 调度 | API 副本各自 best-of-K，无中心队列 | CubeMaster 中心 pipeline + 多 Profile | **默认 best-of-K，可选中心队列背压** |
| 节点视图 | 每副本独立同步节点 | CubeOps hub-and-spoke | **hub-and-spoke** |
| 模板局部性 | 放置逻辑无显式模板局部性 | `template_locality` 强制 guard + `image_score` | **软打分起步，后续可硬过滤** |
| 语言 | Go 控制面/数据面，Python/JS SDK | Go 控制面 + Rust 数据面，多语言 SDK | **Go 控制面 + Rust 数据面** |
| 隔离 | Firecracker | RustVMM/KVM | **Firecracker/libkrun，gVisor 可选** |
| 背压 | 无中心队列，靠拒绝 + 重试 | 中心 buffer queue | **默认快速失败，过载时可选队列** |
| 恢复放置 | preferred node + CPU/feature + remap | `restoreplace` 显式决策树 | **采用显式恢复放置树** |

**核心取舍**：

- **无中心 vs 中心队列**：默认无中心，过载时才用队列。中心队列会引入排队延迟、队头阻塞和单点瓶颈；无中心会牺牲背压和全局 bin-packing。
- **强一致 vs 最终一致**：节点容量不需要全局强一致，节点侧准入 + 重试足够；沙箱记录和路由需要最终一致 + 幂等。
- **模板局部性 vs 放置自由**：模板大、复用率高时，模板局部性比“全局最空节点”更重要；模板小或共享存储时可以放宽。

---

## 4. 总体架构

```text
                 ┌─────────────────────────────────────────────┐
                 │                Control plane (Go)            │
                 │  HTTP API ── Scheduler (best-of-K) ── Store  │
                 │  gRPC NodeRegistry (heartbeat hub)           │
                 │  Client Proxy ── routing ──► node agents      │
                 └───────────────┬─────────────────────────────┘
                                 │ gRPC NodeService
                 ┌───────────────▼─────────────────────────────┐
                 │              Data plane (Rust)               │
                 │  Node Agent                                 │
                 │   ├─ Admission（CPU/memory/max/semaphore）    │
                 │   ├─ Runtime adapter（Firecracker/libkrun）   │
                 │   ├─ Network（netns/veth/tap/nftables/eBPF）  │
                 │   ├─ Storage（template cache/COW/volumes）    │
                 │   └─ envd（exec/files/pty）                    │
                 └─────────────────────────────────────────────┘
                                 │
                 ┌───────────────▼─────────────────────────────┐
                 │              共享状态                          │
                 │  Redis：running sandbox / routing / reservation│
                 │  Postgres：template / team / snapshot metadata │
                 │  Object Storage：snapshot / template rootfs    │
                 └───────────────────────────────────────────────┘
```

### 4.1 组件职责

| 组件 | 语言 | 职责 |
|---|---|---|
| API | Go | 鉴权、参数校验、create/exec/pause/resume/delete、幂等 |
| Scheduler | Go | 节点视图、过滤、打分、重试、拒绝分类 |
| Node Registry | Go | 节点心跳、TTL 过期、共享节点视图 |
| Store | Go | 运行态沙箱记录（MVP 内存；v1 Redis/Postgres） |
| Node Agent | Rust | 沙箱生命周期、runtime 适配、准入、网络、存储、心跳 |
| envd | Rust/Go | 沙箱内守护进程：exec、文件、PTY、健康检查 |
| Client Proxy | Go | 按 routing 记录把 `*.domain` 流量转到对应节点 |
| Redis | — | 运行态记录、路由、启动预约、团队配额 |
| Postgres | — | 模板、build、快照元数据、team、审计 |
| Object Storage | — | 快照 blob、模板 rootfs、持久卷备份 |

### 4.2 契约

`proto/` 是唯一事实源：

- `node.v1.NodeService`：控制面 → 节点 agent。
- `registry.v1.NodeRegistry`：节点 agent → 控制面。

Go stubs 在 `controlplane/gen`；Rust 由 `build.rs` + tonic-build 生成到 `OUT_DIR`。

---

## 5. 组件详细设计

### 5.1 控制面

#### 5.1.1 API

- 对外 REST，内部 gRPC。
- 核心接口：

| 方法 | 路径 | 说明 |
|---|---|---|
| `POST` | `/v1/sandboxes` | 创建（本质是 resume） |
| `POST` | `/v1/sandboxes/{id}/exec` | 执行命令 |
| `POST` | `/v1/sandboxes/{id}/pause` | 暂停 |
| `POST` | `/v1/sandboxes/{id}/resume` | 恢复 |
| `POST` | `/v1/sandboxes/{id}/fork` | 分叉 |
| `POST` | `/v1/sandboxes/{id}/snapshots` | 创建快照 |
| `GET` | `/v1/sandboxes/{id}` | 查询 |
| `DELETE` | `/v1/sandboxes/{id}` | 删除 |
| `GET` | `/v1/nodes` | 节点视图 |
| `GET` | `/healthz` | 健康检查 |

- 鉴权：API key / OIDC；team/workspace 维度；scope 控制。
- 幂等：`Idempotency-Key` + Redis 记录，重试复用结果。

#### 5.1.2 Scheduler

- 输入：`Request{CPUMillicores, MemoryMB, TemplateID, Labels}`。
- 输出：节点 + in-flight release 函数。
- 算法：best-of-K，见第 7 章。
- 配置：`K`、`MaxRetries`、`BackoffBase/Max`；`R`/`Alpha` 作为后续调优参数。

#### 5.1.3 Node Registry

- 心跳：节点 agent 每秒上报 `{node_id, address, status, capacity, allocatable, sandboxes_running, in_flight_creates, templates}`。
- TTL：默认 5s；过期节点移除。
- 共享视图：所有 API 副本读同一个 registry（MVP 内存；v1 Redis/独立服务）。
- 心跳包含 `sandbox_ids` / `reports_sandbox_ids`，供 reconcile 判断节点上实际运行的沙箱。
- 控制面重启：heartbeat 带地址，自动重建节点。

#### 5.1.4 Store

- 已实现：`MemoryStore`（单进程/测试）与 `RedisStore`（`--redis-addr`）。
  - `sandbox:<id>`：sandbox record（JSON）。
  - `sandbox:routing:<id>`：routing record（JSON）。
  - `sandboxes`：List 使用的 set 索引。
- 已实现：Postgres（`--postgres-dsn`）模板目录 + 审计事件；API 校验
  `template_id`，写 create/delete audit。
- 未实现：reservation/team quota/idempotency（后续里程碑）。

#### 5.1.5 Client Proxy

- 已实现：`cmd/client-proxy` 按 `Host: <id>.sandbox.local` 查 Redis
  `sandbox:routing:<id>`，反向代理到 `http://<sandbox_ip>:<port>`（默认 8080）。
- 支持 HTTP/WebSocket（`httputil.ReverseProxy`）；TCP 透传/mTLS 后续。

#### 5.1.6 Auth

- **已实现**：`--auth-mode=apikey`。
  - `X-API-Key` 必填；Postgres `teams` / `api_keys` 存 SHA-256 hash。
  - 团队从 key 解析；`X-Team-ID` 在 apikey 模式下被忽略。
  - 每团队 `concurrency_limit`；超限 429。
  - 沙箱按 team 隔离；跨团队读/删 403。
  - `/v1/admin/*` 需要 `admin` scope；`--bootstrap-admin-key` 可注入管理员 key。
- **未实现**：OIDC/mTLS、细粒度 RBAC。

#### 5.1.7 Secrets

- **已实现**：`--secrets-master-key`（base64 32 字节 AES key）。
  - Postgres `secrets` 表存 `nonce || ciphertext`（AES-256-GCM），不存明文。
  - `POST /v1/secrets`、`GET /v1/secrets`、`DELETE /v1/secrets/{name}`，按 team 隔离，只返回 metadata。
  - `POST /v1/sandboxes` 支持 `secret_names`；控制面解密后注入 env。
  - `GET /v1/sandboxes/{id}`、审计、日志都不包含 secret 明文。
- **未实现**：目的地绑定替换（egress proxy 层）。

### 5.2 数据面

#### 5.2.1 Node Agent

- 每个节点一个进程，root 运行（Firecracker/KVM/NBD/cgroup 需要）。
- 职责：sandbox 生命周期、准入、网络、存储、runtime 适配、心跳。
- gRPC `NodeService`：`CreateSandbox`、`Exec`、`PauseSandbox`、`ResumeSandbox`、`DeleteSandbox`。

#### 5.2.2 Admission Controller

- 检查：CPU millicores、内存 MB、最大沙箱数、最大并发 create。
- 资源预留：`Reservation` 持有资源账本；create 并发许可在 create 结束后释放，资源预留保留到沙箱删除。
- 错误：`CpuExhausted`、`MemoryExhausted`、`SandboxLimit`、`CreateConcurrency`。
- 原则：**节点侧准入是最终事实源**；控制面 in-flight 只做副本内防超发。

#### 5.2.3 Runtime Adapter

- `MockRuntime`：默认，安全，不碰宿主；用于 CI/演示。
- `GVisorAdapter`（已实现）：`--runtime gvisor`；rootless，运行在每沙箱
  netns 内（`nsenter` + `runsc --network=host`），不需要 `/dev/kvm`；模板 rootfs
  共享只读，每沙箱用 `--overlay2=root:memory`（或 `dir`）做可写层，不复制
  rootfs；生成 OCI bundle，用 `runsc run -detach` 启动，`runsc exec` 执行命令；
  提供用户态内核隔离。节点侧 egress 代理监听 `10.200.<i>.1:3128`，沙箱内自动
  设置 `HTTP_PROXY`/`HTTPS_PROXY`；代理按 domain/CIDR/port 策略放行 HTTP
  CONNECT，拒绝返回 403；直连被 netns 路由和尽力而为的 iptables 阻断。
  支持 `runsc pause` / `resume`，保留内存和 overlay 状态。
- `HostRuntime`：显式 opt-in，开发用；不是安全边界。
- `FirecrackerAdapter`（计划）：
  - 快照 resume、uffd 惰性内存、NBD COW rootfs。
  - 每 sandbox 一个 Firecracker 进程，独立 cgroup/netns。
- `LibkrunAdapter`（计划）：更轻量、跨平台。

#### 5.2.4 Network

- 每 sandbox 独立 netns + veth；`runsc --network=host` 在 netns 内运行。
- 节点侧 egress 代理监听 `10.200.<i>.1:3128`；沙箱内设置 `HTTP_PROXY`/`HTTPS_PROXY`。
- 默认 deny egress；代理只放行策略中的 domain/CIDR/port，拒绝返回 403。
- 直连被 netns 路由和尽力而为的 iptables 规则阻断。
- 出口策略：域名/CIDR allowlist、DNS 拦截、TLS SNI、L7 规则（可选）。
- 入口：client-proxy 路由、端口转发、service URL（后续）。
- 凭证：目的地绑定替换（真实值不进 VM）或 env vars（简单模式，后续）。

#### 5.2.5 Storage

- 模板缓存：节点本地 disk，按 template_id 缓存，LRU 淘汰。
- rootfs：共享只读模板 + 每沙箱 overlay（`runsc --overlay2`）；`memory` 模式
  可写层在内存，`dir` 模式落盘，`none` 回退到复制 rootfs。
- 快照：内存 diff + rootfs diff → 对象存储；本地缓存优先。
- 持久卷：挂载到沙箱，独立生命周期。
- 懒加载：uffd 只加载被触发的内存页；NBD COW 只读被触发的块。

#### 5.2.6 envd

- 沙箱内守护进程：exec、文件读写、PTY、健康检查。
- 通过 vsock/localhost 与 node agent 通信。
- 启动时 `/init` 注入 env、token、CPU 数。
- Firecracker 路径的详细设计（virtio-vsock 通道、帧协议、Init/Exec 语义、
  `FirecrackerAdapter` 进程模型、切片计划）见 [`docs/exec-envd.md`](exec-envd.md)。
  FC-1 已实现 envd 的 Init/Exec/Ping 与 create/exec/pause/resume/delete，
  用 `make e2e-firecracker` 验收。

---

## 6. 核心流程

### 6.1 Create

```text
SDK → API → auth/validate → Reserve(Redis) → scheduler.Place(best-of-K)
      → NodeService.CreateSandbox(gRPC)
          → admission.admit
          → runtime.create（快照 resume）
          → envd /init
      → API 写 sandbox record + routing → 201
```

### 6.2 Exec

```text
SDK → API/ClientProxy → NodeService.Exec → envd → 沙箱内进程 → 响应
```

### 6.3 Pause/Resume/Fork

- **Pause/Resume（已实现）**：`POST /v1/sandboxes/{id}/pause` / `resume`
  → NodeService → `runsc pause` / `resume`；保留内存、`/tmp` tmpfs 和 overlay；
  routing 保留；幂等；配额继续占用。
- **Fork（计划）**：需要内存 + rootfs 快照；gVisor 的 checkpoint/restore
  仍是实验性，等 Firecracker/KVM 再做可靠实现。
- **快照存储（计划）**：内存 diff + rootfs diff → 对象存储；跨节点恢复。

### 6.4 Delete

```text
SDK → API → NodeService.DeleteSandbox
     → 删除网络/存储/运行时状态
     → 释放 reservation
     → API 删除 record/routing → 204
```

### 6.5 Heartbeat

```text
node agent ──Heartbeat(1s)──► control plane ──► registry
control plane ──Expire(TTL 5s)──► 移除失联节点
```

### 6.6 Reconcile

- 节点心跳丢失 → 标记 unhealthy → 重调度/恢复。
- 孤儿沙箱 → 清理。
- 快照恢复 → origin 优先，跨节点检查 CPUID/kernel。
- 路由记录与实际节点不一致 → 修复/删除。

---

## 7. 调度设计

> 本节描述目标设计。MVP 已实现 best-of-K 基础版（K 采样、CPU/内存/沙箱数过滤、打分、in-flight、重试）；CPU 型号/feature、highest/spread/random、R/Alpha 等为后续里程碑。

### 7.1 Best-of-K

```text
Place(request):
  for attempt in 0..max_retries:
    candidates = sample(K, healthy_nodes)
    candidates = filter(candidates, request)
    node = argmin(score(candidates, request))
    if node.StartIfFits(request):
      return node, release
  return NoCapacity
```

- `K=3` 起步，可配置；`R`/`Alpha` 作为后续调优参数，当前实现按 `(used + in-flight + requested) / capacity` 打分。
- 采样：均匀随机 K 个，不遍历全量。
- 选择：最低分；支持 `highest`、`spread`、`random top_n`。

### 7.2 过滤条件

| 条件 | 说明 |
|---|---|
| 节点状态 | 只有 `Healthy` 接受新沙箱 |
| CPU | 架构、型号、feature、pinning |
| 内存 | hugepage base/capacity/used/reserved/in-flight |
| 沙箱数 | `max_sandboxes` |
| 创建并发 | 每节点 `max_concurrent_creates` |
| 模板局部性 | 请求带 `template_id` 时，硬过滤或软打分 |
| 标签/亲和 | nodeSelector、required/preferred |
| 网络隔离 | host isolation 分区 |

### 7.3 打分

```text
score = max(cpuScore, memScore) + templateBonus

cpuScore = (usedCPU + inFlightCPU + requestedCPU) / capacityCPU
memScore = (usedMem + inFlightMem + requestedMem) / capacityMem

templateBonus = hasLocalTemplate ? -0.1 : 0
```

- 低分优先。
- `usedCPU = capacity - allocatable`（节点心跳上报）。
- `inFlight` 是控制面副本内的预留，避免同一副本重复计入。
- 当前实现没有独立的 in-flight 惩罚项；in-flight 已计入 `used + inFlight`。

### 7.4 In-flight 记账

- 每个节点一把锁；`StartIfFits` 原子检查并预留。
- 预留在 create RPC 返回后释放；节点下一次心跳携带真实分配。
- 只在副本内有效；跨副本靠节点侧准入 + 重试。

### 7.5 跨副本协调

- **节点侧准入是最终事实源**：Node Agent 的 `CreateSandbox` 做 CPU/memory/max/semaphore 准入。
- **可选的跨节点创建并发租约**：Redis 里给每个节点维护带 TTL 的 create-concurrency 计数，API 放置前 `INCR`，完成后 `DECR`。注意热 key 和往返成本，建议只在跨副本重试率高时打开。
- **团队配额**：Redis token bucket / Lua，限制每团队并发创建数，作为全局背压第一道闸门。
- **不要在每次调度都打 Redis**：调度读内存视图，Redis 只用于预约/配额/幂等。

### 7.6 重试与退避

| 拒绝类型 | 处理 |
|---|---|
| `ResourceExhausted`（容量拒绝） | 节点不排除，full-jitter 指数退避后重试 |
| `HugepageAdmissionRefused` | 排除节点，不消耗重试次数 |
| 硬失败 | 排除节点，消耗一次 attempt |
| `RefusedForGood` | 立即失败 |
| 超时 | 返回 `WarmedNode`，用于 resume remap |

- 退避：base 10ms，翻倍，上限 1s，full jitter。
- 最多 3 次尝试（可配置）。

### 7.7 模板局部性

- 节点心跳上报 `templates`。
- 请求带 `template_id`：
  - 模板大/复用率高：硬过滤（必须有本地副本）。
  - 模板小/共享存储：软打分（`-0.1`）。
- 模板分发控制器：确保副本数、新节点预热、LRU 淘汰。
- 共享存储后端（JFS/Cubestor）不需要 `image_score`。

### 7.8 背压

- 默认：快速失败 + 分类重试（E2B 风格），适合低延迟。
- 可选：中心队列（CubeSandbox 风格），按 team 做 fair queueing，适合过载场景。
- 节点侧：`max_concurrent_creates` + `max_sandboxes` + CPU/memory 配额。
- 团队侧：Redis 配额。

### 7.9 恢复放置

- origin 节点优先。
- 跨节点只在共享后端 ready 时允许。
- 内存恢复要求 CPUID 匹配（+ kernel 或 machine type 匹配）。
- 文件系统冷启动可以任意有包的健康节点。
- `PinToOrigin`（host mount 绑定）时禁止跨节点。

### 7.10 调度边界

- 无全局 bin-packing；best-of-K 是概率性负载均衡。
- 无中心队列时无全局背压；过载靠团队配额 + 节点拒绝 + 重试。
- 跨副本 in-flight 不强一致；节点准入兜底。
- 模板局部性是软约束（起步），后续可硬过滤。

---

## 8. 状态与一致性

### 8.1 存储

| 存储 | 内容 |
|---|---|
| Redis | `sandbox:{id}`、`sandbox:routing:{id}`、`sandboxes` 索引（已实现）；reservation/team quota（计划） |
| Postgres | template catalog、audit_events（已实现）；build/snapshot metadata/team（计划） |
| Object Storage | snapshot blob、template rootfs、持久卷备份 |

### 8.2 预约与幂等

- **已实现**：`ReservationStore`（Redis / in-memory）。
  - `X-Team-ID` 选择团队（默认 `default`）。
  - `Idempotency-Key` 映射到 sandbox ID（`idempotency:{team}:{key}`）。
  - `Reserve` 用 Lua 脚本：已有结果返回 wait/done；配额统计 running + in-flight；
    否则加入 pending zset 并设置 result=pending。
  - `FinishStart` 写 `ok:<id>` / `err:<message>`，移除 pending，成功时加入 running set。
  - CPU/内存配额：`team:{team}:running_resources` / `pending_resources` hash
    记录每个沙箱的 `cpu,memory`；`Reserve` 用 Lua 脚本求和并检查
    `cpu_millicores_limit` / `memory_mb_limit`；`FinishStart` 从 pending 移到
    running；删除/reconcile 清理 running。
  - 删除沙箱时从 running set 移除，释放配额。
- **未实现**：跨团队 fair scheduling、per-team 动态限额、kill claim。

### 8.3 路由

- `sandbox:routing:{id}`：sandbox → node address / sandbox IP / ingress port（已实现）。
- client-proxy 读路由并反向代理；路由记录带 execution ID 的计划后续。

### 8.4 Reconcile

- **已实现**：`internal/reconcile` 每 `--reconcile-interval` 跑一次。
  - 孤儿路由（无 sandbox record）→ 删除。
  - 健康沙箱缺路由且有 sandbox IP → 重建路由。
  - 节点失联，或节点上报 `sandbox_ids` 且不再包含该沙箱 → 超过
    `--reconcile-grace` 后清理 sandbox record、routing record，并释放团队配额。
- **未实现**：节点重新加入后的自动重建/迁移、跨集群联邦。

### 8.5 失败模式

| 失败 | 行为 |
|---|---|
| API 副本崩溃 | 预约 TTL + 幂等 key，避免重复创建 |
| 节点崩溃 | 快照恢复/重建 |
| Redis 故障 | 创建 fail-closed 或降级只读，避免脑裂 |
| 网络分区 | 节点 fencing，避免双写 |
| 控制面重启 | heartbeat 自动重建节点 |

---

## 9. 网络设计

- **隔离**：每 sandbox 独立 netns + veth；节点侧 nftables/eBPF。
- **默认 deny egress**：只允许 egress 代理通道。
- **Egress 代理（已实现）**：每沙箱 `10.200.<i>.1:3128`；沙箱内设置
  `HTTP_PROXY`/`HTTPS_PROXY`；代理解析目标并按 domain/CIDR/port 策略决定
  放行或 403；直连被 netns 路由和尽力而为的 iptables 阻断。
- **出口策略**：域名/CIDR allowlist、DNS 拦截、TLS SNI、L7 规则。
- **入口**：client-proxy 路由、端口转发、service URL。
- **凭证**：目的地绑定替换（真实值不进 VM）；至少不要把明文 secret 放进 env。
- **网络 slot 池**：新池 32、复用池 100、归还延迟 3s（参考 E2B）。
- **DNS**：per-sandbox resolv.conf；DNS 策略可管理 TTL 地址授权。

---

## 10. 存储设计

- **模板缓存**：节点本地 disk，按 template_id 缓存，LRU 淘汰。
- **rootfs**：共享只读模板 + 每沙箱 overlay（`runsc --overlay2`）；
  `memory` 模式可写层在内存，`dir` 模式落盘，`none` 回退到复制 rootfs。
- **快照**：内存 diff + rootfs diff → 对象存储；本地缓存优先。
- **持久卷**：挂载到沙箱，独立生命周期。
- **懒加载**：uffd 只加载被触发的内存页；NBD COW 只读被触发的块。
- **兼容性**：快照记录 CPUID、kernel release、VMM 版本、rootfs digest；恢复时校验。
- **GC**：引用计数 + TTL；未引用快照/模板块回收。

---

## 11. 安全与多租户

### 11.1 隔离

- microVM 边界、独立内核、只读 rootfs、COW 写层、无 host mount 默认。
- 容器/gVisor 只作为可信或高密度场景的可选项，不作为默认安全边界。

### 11.2 认证与授权

- API key / OIDC / mTLS。
- team/workspace、RBAC、scope。
- 配额：并发沙箱数、CPU/内存上限、创建速率。

### 11.3 Secrets

- **已实现**：AES-256-GCM at rest；团队隔离；创建时解密并注入 env；
  明文不出现在 API 响应、审计或日志。
- **未实现**：目的地绑定替换（真实值不进 VM，TLS 代理只在允许的 host 替换）。
- 永不记录 secret 到日志/trace/错误。

### 11.4 审计

- OCSF 风格事件：create/exec/pause/resume/delete/network deny。
- OTel trace：API → NodeAgent → runtime。
- 日志脱敏。

### 11.5 威胁模型

| 威胁 | 缓解 |
|---|---|
| 沙箱逃逸 | microVM 边界、独立内核、最小设备、只读 rootfs |
| egress 滥用 | 默认 deny、allowlist、DNS 拦截、TLS SNI |
| 凭证泄漏 | 目的地绑定替换、日志脱敏 |
| 跨租户访问 | netns、RBAC、配额、审计 |
| 节点被攻破 | 节点隔离、fencing、镜像签名、最小权限 |

---

## 12. 可观测性与运维

### 12.1 指标

- **已实现**：`GET /metrics`（Prometheus，`/metrics` 绕过 API key 认证）。
  - `orosbox_http_requests_total{method,route,status}`
  - `orosbox_http_request_duration_seconds{method,route}`
  - `orosbox_active_sandboxes` / `active_routing_records`
  - `orosbox_healthy_nodes`
  - `orosbox_node_allocatable_cpu_millicores{node}` / `memory_mb{node}` /
    `sandboxes_running{node}`
  - `orosbox_placement_failures_total{reason}` / `quota_exceeded_total`
  - `orosbox_reconcile_*`
- **未实现**：OTel trace、告警规则、Grafana dashboard。

### 12.2 日志与追踪

- 结构化日志、per-sandbox trace ID、不记录 secret。
- OTel：API → NodeAgent → runtime 全链路。

### 12.3 健康与运维

- 节点心跳、drain、cordon、自动摘除。
- 滚动升级、快照兼容性检查、模板版本化。
- Runbook：节点失联、Redis 故障、快照损坏、模板分发失败。

### 12.4 SLO

| 指标 | 目标（待定） |
|---|---|
| create p99 | < 1s（不含模板拉取） |
| placement failure rate | < 0.5% |
| retry rate | < 2% |
| 节点利用率 | 60%～80% |
| 模板命中率 | > 90% |

---

## 13. 实现计划

### 13.1 里程碑

| 里程碑 | 内容 | 状态 |
|---|---|---|
| M0 | MVP：Go 控制面 + Rust 数据面 + best-of-K + 心跳 + e2e | ✅ 已完成 |
| M1 | Runtime adapter：gVisor ✅ / egress 代理 ✅ / Firecracker FC-1 ✅（网络、快照 ⏳） | 部分完成 |
| M2 | Redis/Postgres 状态、routing、client-proxy | ✅ |
| M3 | Pause/resume/fork、快照存储 | 计划 |
| M4 | Auth/team/配额/网络策略/secrets | 计划 |
| M5 | Python SDK ✅ / TypeScript SDK ✅ | 已完成 |
| M6 | 规模化/HA：模板分发、创建并发、可观测 | 计划 |
| M7 | GPU/Windows/K8s operator/联邦 | 后续 |

### 13.2 任务分解

#### M1：Runtime Adapter

> 状态：M1a gVisor adapter 已完成（rootless、`--network=none`、OCI rootfs、
> exec/pause/resume/delete、e2e 通过）。M1b Firecracker adapter 的 FC-1 和
> FC-2 切片已完成（envd over vsock、create/exec/pause/resume/delete、
> netns + tap + egress、files、PTY，见 `docs/exec-envd.md`）；快照留在 FC-3。

- [x] gVisor `runsc` 生命周期（run -detach / exec / pause / resume / delete）。
- [x] OCI bundle 生成（rootfs、/proc、/dev、/sys、/tmp）。
- [x] Alpine 模板下载与模板扫描。
- [x] 隔离验证（`uname -a` 显示 gvisor，网络只有 `lo` + veth）。
- [x] 每沙箱 netns + veth + egress 代理。
- [x] domain/CIDR/port 网络策略 + HTTP CONNECT。
- [x] 允许/拒绝/直连 egress e2e。
- [x] 共享只读模板 + `runsc --overlay2`（memory/dir/none）。
- [x] 两个沙箱 overlay 隔离 + 模板不被修改的 e2e。
- [x] Firecracker FC-1：envd（PID 1，virtio-vsock，Init/Exec/Ping）+ adapter
      create/exec/pause/resume/delete + `make e2e-firecracker`。
- [x] Firecracker FC-2：复用 netns + veth + egress 代理，tap 接入 microVM；
      envd files / PTY；pause 后数据保留；exited 上报。
- [ ] Firecracker 进程管理（快照/resume，FC-3）。
- [ ] uffd 惰性内存加载。
- [ ] NBD/vhost-user COW rootfs。
- [ ] 准入错误码对齐。
- 验收：单节点 create/exec/delete 通过；create p99 < 1s；快照 resume 成功率 > 99%。

#### M2：状态与路由

- [x] Redis store（sandbox record/routing）。
- [x] Postgres schema（template catalog/audit）。
- [x] Client Proxy（HTTP/WebSocket，Host 路由）。
- [x] 幂等/预约/团队配额。
- [x] Reconcile 循环。
- 验收：控制面重启后节点自动恢复；路由正确；并发 create 无重复。

#### M3：Pause/Resume/Fork

- [x] Pause/Resume（内存态，gVisor `runsc pause/resume`）。
- [x] 状态持久化：内存、`/tmp`、overlay 保留。
- [ ] 内存 diff + rootfs diff → 对象存储。
- [ ] 恢复放置树（origin 优先、跨节点约束）。
- [ ] 快照兼容性检查（CPUID/kernel/VMM/rootfs）。
- [ ] 快照 GC。
- 验收：pause/resume 数据不丢；fork 共享只读快照；跨节点恢复成功率 > 99%。

#### M4：多租户与安全

- [x] API key 认证（`X-API-Key`，SHA-256 hash）。
- [x] team 模型 + 每团队 concurrency_limit。
- [x] 团队隔离（跨团队读/删 403）。
- [x] 管理 API（teams / api-keys）+ bootstrap admin key。
- [x] Secrets 创建/列表/删除 + 创建时 env 注入。
- [ ] OIDC/mTLS。
- [ ] 细粒度 RBAC / scope。
- [x] 配额 CPU/内存限制。
- [ ] Secrets 目的地绑定替换。
- 验收：跨租户隔离测试通过；egress 默认拒绝；secret 只在创建时进入沙箱 env，不出现在 API/审计/日志。

#### M5：SDK

- [ ] Proto/OpenAPI 生成（当前手写模型）。
- [x] Python SDK（Sandbox/Client/NetworkPolicy/Exec/Pause/Resume/Delete/Files/PTY）。
- [x] TypeScript SDK（Client/Sandbox/Pty，files + PTY，`await using` 自动清理）。
- [x] 超时/错误映射（Auth/NotFound/Quota/API/Transport）。
- 验收：SDK e2e 通过；PyPI/npm 发布。

#### M6：规模化与 HA

- [ ] 模板分发控制器。
- [ ] 每节点创建并发限流。
- [ ] 可选中心队列 + fair queueing。
- [x] Prometheus 指标 + HTTP instrumentation。
- [ ] OTel trace / 告警。
- [ ] 多副本控制面 HA。
- 验收：100 节点/1000 并发 create 压测通过；无单点。

### 13.3 依赖与风险

- 依赖：Firecracker/libkrun、KVM、NBD、uffd、Redis、Postgres、对象存储、K8s（可选）。
- 风险：见第 14 章。

### 13.4 资源估算（建议）

| 角色 | 人数 | 职责 |
|---|---|---|
| 控制面工程师 | 1～2 | API、调度、状态、路由 |
| 数据面工程师 | 1～2 | runtime、网络、存储、准入 |
| SDK/开发者体验 | 1 | Python/TS SDK、文档 |
| 测试/SRE | 1 | e2e、压测、可观测、运维 |

---

## 14. 风险与应对

| 风险 | 影响 | 应对 |
|---|---|---|
| 跨副本超发 | 热点节点拒绝/重试 | 节点侧准入 + 重试 + 可选 Redis 并发租约 |
| 节点视图陈旧 | 放置到已满节点 | 1s 心跳 + in-flight + TTL |
| 模板局部性缺失 | 存储带宽/首创建延迟 | 模板分发控制器 + 软/硬过滤 |
| hugepage 碎片 | 拒绝率上升 | 节点准入 + 评分 + 池监控 |
| Redis 热 key | 大团队创建延迟 | 按 sandbox ID 打 tag、team 分片、限流 |
| 中心队列瓶颈 | 排队延迟/队头阻塞 | 默认无队列；可选队列 + fair queueing |
| 快照兼容性 | 恢复失败 | 元数据校验（CPUID/kernel/VMM/rootfs） |
| 安全边界 | 逃逸/滥用 | microVM、默认 deny、凭证不进 VM、审计 |
| 运维复杂度 | 故障定位慢 | OTel、结构化日志、runbook、演练 |

---

## 15. 关键决策记录（ADR）

### ADR-001：Go 控制面 + Rust 数据面

- **决策**：控制面 Go，数据面 Rust。
- **理由**：Go 的 gRPC/并发/K8s 生态和开发速度；Rust 的内存安全和单二进制适合 runtime/数据面。
- **代价**：两套工具链、FFI/进程边界、CI 复杂度。
- **替代**：全 Go（开发最快，数据面性能弱）；全 Rust（内存安全，开发慢）。

### ADR-002：Monorepo

- **决策**：核心控制面 + 数据面 + proto + 部署放一个 repo。
- **理由**：原子变更、版本一致、proto 生成、本地开发、契约测试。
- **替代**：core + SDK repos；按组件拆 repo（不推荐）。

### ADR-003：默认 best-of-K，可选中心队列

- **决策**：热路径 best-of-K；过载时可选中心队列。
- **理由**：低延迟、无中心瓶颈；队列提供背压但引入排队/队头阻塞。
- **代价**：无全局 bin-packing；过载时需要队列或配额兜底。

### ADR-004：Hub-and-spoke 节点视图

- **决策**：节点 agent 上报控制面，API 副本读共享视图。
- **理由**：避免 O(副本数 × 节点数) 的 gRPC fan-out。
- **代价**：控制面/DB 成为共享枢纽和 SPoF。

### ADR-005：节点侧准入是最终事实源

- **决策**：控制面 in-flight 只做副本内防超发；节点 agent 做最终 CPU/memory/max/semaphore 准入。
- **理由**：跨副本强一致成本高；节点侧准入 + 重试足够。
- **代价**：跨副本可能短暂超发；需要重试/退避。

### ADR-006：Proto 单一事实源

- **决策**：`proto/` 唯一事实源；Go/Rust 都从它生成。
- **理由**：避免 SDK/server 版本漂移。
- **代价**：需要 protoc/buf 工具链和生成代码提交策略。

### ADR-007：Mock runtime 默认，Host runtime opt-in

- **决策**：默认 MockRuntime；HostRuntime 需要显式开启。
- **理由**：安全默认值；避免 clone 后误执行宿主命令。
- **代价**：演示需要额外说明；真实 runtime 是后续里程碑。

### ADR-008：模板局部性软打分起步

- **决策**：先软打分，后续可硬过滤。
- **理由**：避免新节点无模板时 create 全部失败；逐步引入模板分发。
- **代价**：初期仍有冷节点拉模板；需要监控模板命中率。

### ADR-009：Redis 运行态 + Postgres 持久态

- **决策**：Redis 存 running/routing/reservation；Postgres 存 template/build/snapshot/team。
- **理由**：Redis 低延迟、TTL/Lua 适合预约；Postgres 适合持久实体和审计。
- **代价**：两个共享依赖；需要 HA 和备份策略。

### ADR-010：gVisor 作为无 KVM 运行时

- **决策**：`GVisorAdapter` 作为无 KVM 主机的运行时，rootless，运行在每沙箱 netns 内；Firecracker/libkrun 仍是强隔离目标。
- **理由**：当前环境无 `/dev/kvm`，gVisor 可在 rootless 下运行；提供用户态内核隔离、OCI rootfs、`run -detach`/`exec` 生命周期；启动快、密度高。
- **代价**：隔离弱于 microVM；快照/resume 不如 Firecracker 成熟；部分 syscall 兼容性需要验证。
- **替代**：Linux namespace/chroot（隔离弱）；QEMU TCG（慢）；等 KVM 主机（阻塞）。

### ADR-011：每沙箱 netns + egress 代理

- **决策**：gVisor 沙箱放在独立 netns + veth 里，`runsc --network=host` 在 netns 内运行；节点侧代理监听 `10.200.<i>.1:3128`，按 domain/CIDR/port 策略处理 HTTP CONNECT；直连被 netns 路由和尽力而为的 iptables 阻断。
- **理由**：rootless gVisor 不支持 sandbox network；bind-mount Unix socket 在 gVisor 里不可用（连接被拒绝）；netns + veth 给出可控、可验证的 egress 路径。
- **代价**：需要 root/CAP_NET_ADMIN 创建 netns/veth；每沙箱一个代理监听；只支持 CONNECT（plain HTTP 后续）；策略是域名/CIDR/port，暂无 L7。
- **替代**：`--network=host` + 沙箱内代理（可绕过）；`--network=sandbox` + netstack（需要特权/复杂）；Unix socket bind mount（gVisor 不支持）。

### ADR-012：共享只读模板 + 每沙箱 overlay

- **决策**：gVisor 沙箱使用共享只读模板 rootfs，`runsc --overlay2=root:memory`（默认）做每沙箱可写层；可选 `dir` 落盘或 `none` 回退复制。
- **理由**：避免每个沙箱复制 rootfs，创建更快、磁盘更省；overlay 提供写时复制隔离，模板不被修改。
- **代价**：memory 模式可写层占沙箱内存；dir 模式需要清理；模板更新需要版本化/原子切换。
- **替代**：每沙箱复制 rootfs（慢、占磁盘）；宿主 overlayfs（gVisor 不走宿主 overlayfs）；快照 rootfs（后续）。

### ADR-013：Redis 运行态 + Postgres 持久态

- **决策**：Redis 存 `sandbox:<id>`、`sandbox:routing:<id>` 和 `sandboxes` 索引；Postgres 存 template catalog 和 audit_events。
- **理由**：Redis 低延迟，适合运行态/路由；Postgres 适合持久实体、迁移和审计。
- **代价**：两个共享依赖；需要 HA/备份；模板目录需要 migration/seed。
- **替代**：只用内存（无法多副本）；只用 Postgres（运行态延迟/吞吐不合适）。

### ADR-014：Host 路由的 client-proxy

- **决策**：`cmd/client-proxy` 按 `Host: <id>.sandbox.local` 查 Redis `sandbox:routing:<id>`，反向代理到 `http://<sandbox_ip>:<port>`。
- **理由**：无 DNS 依赖；一个 proxy 服务所有沙箱；`httputil.ReverseProxy` 支持 HTTP/WebSocket。
- **代价**：需要路由记录；默认端口 8080；未做 mTLS/TCP 透传。
- **替代**：每沙箱端口映射（端口耗尽）；DNS 泛解析（需要 DNS 控制）。

### ADR-015：Redis 预约/幂等/团队配额

- **决策**：创建走 `Reserve` Lua 脚本，使用 result key + pending zset + running set；`Idempotency-Key` 用 `SETNX` 映射到 sandbox ID；配额统计 running + in-flight，超限返回 429。
- **理由**：多副本下避免重复创建；同 key 并发只创建一次；团队配额在创建前拒绝；pending zset 可清理崩溃残留。
- **代价**：预约状态和沙箱记录是两个写路径，失败时需要 `FinishStart(err)` + 删除 idempotency key；配额是全局 flag，暂无 per-team 动态限额。
- **替代**：只靠节点侧拒绝（会重复创建/浪费资源）；Postgres 行锁（运行态延迟高）；客户端去重（不可靠）。

### ADR-016：心跳上报 sandbox IDs + reconcile 清理

- **决策**：heartbeat 增加 `sandbox_ids` / `reports_sandbox_ids`；reconcile 对比 store 与 registry，孤儿路由删除、缺失路由重建、节点/沙箱失联超过 grace 后清理并释放配额。
- **理由**：控制面只靠心跳计数无法知道某个沙箱是否还在节点上；节点 agent 重启会丢失沙箱状态；需要显式 reconcile 收敛。
- **代价**：心跳 payload 变大（每沙箱一个 UUID）；reconcile 需要 grace 避免心跳抖动误删；清理是单向的（不自动重建）。
- **替代**：节点侧主动上报删除事件（需要额外事件通道）；轮询 NodeService ListSandboxes（更多 RPC）。

### ADR-017：API Key 认证 + 每团队配额

- **决策**：`--auth-mode=apikey` 时用 `X-API-Key` 认证；Postgres `teams` / `api_keys` 存 SHA-256 hash；team 从 key 解析，忽略 `X-Team-ID`；每团队 `concurrency_limit`；沙箱按 team 隔离；`admin` scope 保护 `/v1/admin/*`。
- **理由**：无认证时 `X-Team-ID` 可伪造，团队配额无意义；API key 简单、可轮换、适合服务端集成；hash 存储避免明文泄漏。
- **代价**：需要 Postgres；key 只显示一次；没有 OIDC/mTLS/RBAC；scope 只有 `sandbox` / `admin`。
- **替代**：OIDC（需要 IdP）；mTLS（证书管理复杂）；信任 header（不可接受）。

### ADR-018：内存态 Pause/Resume

- **决策**：pause/resume 直接调用 `runsc pause/resume`，保留内存、tmpfs、overlay；控制面只更新 status，routing 保留，配额继续占用；幂等。
- **理由**：gVisor 的 checkpoint/restore 是实验性；内存态 pause/resume 已能满足“临时挂起、稍后继续”的 agent 场景；实现简单、可验证。
- **代价**：节点 agent 必须存活；不释放资源；不能跨节点迁移；不是持久快照。
- **替代**：`runsc checkpoint/restore`（实验性）；Firecracker snapshot（需要 KVM）；直接删除重建（丢失状态）。

### ADR-019：零依赖 Python SDK

- **决策**：`sdk/python` 只用 stdlib `urllib`，同步 API；`Client` + `Sandbox` + dataclass 模型；错误映射 401/403/404/429/5xx。
- **理由**：agent 运行时环境不一定有 pip/网络；零依赖最容易嵌入；SDK 面很小（create/exec/pause/resume/delete），不需要 httpx/requests。
- **代价**：没有连接池、异步、自动重试；模型手写而非 proto 生成。
- **替代**：httpx（额外依赖、支持异步）；requests（同步但依赖）；proto 生成（工具链复杂）。

### ADR-020：AES-GCM Secrets + 创建时 env 注入

- **决策**：Postgres `secrets` 存 AES-256-GCM 密文；`--secrets-master-key` 提供 32 字节 key；API 按 team 创建/列出/删除；create 时按 `secret_names` 解密并注入 env；明文不进入 API 响应/审计/日志。
- **理由**：agent 需要外部凭证；env 注入实现简单、与现有 `CreateSandboxRequest.env` 兼容；AES-GCM 提供机密性和完整性；团队隔离复用 auth 模型。
- **代价**：secret 明文会进入沙箱进程环境（`ps`/`/proc` 可见）；没有目的地绑定；master key 轮换需要 re-encrypt。
- **替代**：目的地绑定替换（egress proxy，更安全但复杂）；Vault/KMS（外部依赖）；明文 env（不可接受）。

### ADR-021：团队 CPU/内存配额（running + in-flight）

- **决策**：在预约阶段按团队求和 running + pending 资源，与 `cpu_millicores_limit` / `memory_mb_limit` 比较；Redis 用两个 hash 记账，`FinishStart` 从 pending 移到 running，删除/reconcile 清理；超限返回 429。
- **理由**：并发数限制无法防止“少量大沙箱吃光资源”；在预约阶段拒绝比创建后失败更省资源；hash 按沙箱 ID 记账，清理简单、可自愈。
- **代价**：每次 Reserve 需要 `HVALS` 求和，O(running+pending)；hash 与 set/zset 需要同步；没有 per-sandbox burst credit。
- **替代**：只限制并发数（不够）；节点侧准入（无法按团队）；Postgres 聚合（延迟高）。

### ADR-022：Prometheus 指标 + HTTP instrumentation

- **决策**：控制面主 HTTP 端口暴露 `/metrics`（绕过 API key 认证）；使用 client_golang 自定义 registry；HTTP middleware 按 normalized route 记录请求/延迟；GaugeFunc/Collector 暴露 store/registry 指标；reconcile/quota/placement 计数器。
- **理由**：Prometheus 是云原生标准；复用主端口减少端口/配置；按 route 归一化避免 UUID 标签爆炸；GaugeFunc 在 scrape 时读取 store/registry，不需要后台同步。
- **代价**：scrape 时调用 `List`/`ListRouting` 有 O(n) 开销；没有 trace；没有告警规则；metrics 端点需要网络层保护。
- **替代**：OTel metrics（依赖重）；独立 metrics 端口（多端口）；statsd（生态较少）。

### ADR-023：Files API（runsc exec + base64 JSON）

- **决策**：NodeService 增加 `ReadFile` / `WriteFile` / `ListFiles` / `DeleteFile`；gVisor adapter 用 `runsc exec` 执行 `cat` / `sh -c 'cat > ... && chmod ...'` / `find -exec stat` / `rm`；HTTP/JSON 用 base64 承载二进制内容。
- **理由**：复用现有 gVisor `runsc exec` 通道，不需要在沙箱内新增守护进程；base64 保证 JSON 二进制安全；路径校验（绝对路径、拒绝 `..`/NUL/换行/`|`）防止逃逸。
- **代价**：每次文件操作一次 `runsc exec`，延迟较高；大文件走 stdin/stdout；不支持断点续传/流式；`find`/`stat` 输出解析依赖 Alpine/BusyBox。
- **替代**：沙箱内 envd 文件服务（需要常驻进程和更多 RPC）；bind mount 文件交换目录（gVisor 跨 netns/挂载限制）；gRPC 流式文件传输（后续可做）。

---

## 16. 测试与验证

### 16.1 测试分层

| 层级 | 内容 | 工具 |
|---|---|---|
| Unit | 调度算法、registry、admission、store | Go test、cargo test |
| Contract | proto 兼容性、API ↔ NodeAgent | buf breaking、contract test |
| Integration | 控制面 + 节点 agent + mock runtime | e2e 脚本、docker-compose |
| E2E | create/exec/pause/resume/delete/routing | 真实 runtime、curl/SDK |
| Chaos | 节点 down、API down、Redis down、网络分区 | 故障注入 |
| Benchmark | create p50/p99、吞吐、重试率、节点利用率 | 压测工具 |
| Security | egress 绕过、逃逸、凭证泄漏、跨租户 | 安全测试 |

### 16.2 验收标准

- M0：`make test` + `make e2e` 通过（已满足）。
- M1：单节点 create/exec/delete 通过；create p99 < 1s；快照 resume 成功率 > 99%。
- M2：控制面重启后节点自动恢复；路由正确；并发 create 无重复。
- M3：pause/resume 数据不丢；fork 共享只读快照；跨节点恢复成功率 > 99%。
- M4：跨租户隔离测试通过；egress 默认拒绝；secret 不进 VM。
- M5：Python SDK e2e 通过；PyPI 发布待定。
- M6：100 节点/1000 并发 create 压测通过；无单点。

### 16.3 压测场景

- 单团队高并发 create。
- 多团队高并发 create。
- 多模板高并发 create。
- 大集群 + 多 API 副本。
- 高 churn（pause/resume/fork）。
- 过载 burst。

---

## 17. 术语表

| 术语 | 说明 |
|---|---|
| Sandbox | 一个隔离的运行环境（microVM/容器） |
| Template | 可复用的 rootfs/快照模板 |
| Snapshot | 内存 + rootfs 的持久化状态 |
| Node | 数据面节点，运行一个 node agent |
| Node Agent | 节点上的生命周期/准入/网络/存储服务 |
| envd | 沙箱内守护进程，提供 exec/files/pty |
| Best-of-K | 随机抽 K 个候选节点，选最空的 |
| In-flight | 控制面副本内已预留但未完成的 create |
| Reservation | 节点侧资源预留/启动预约 |
| Routing | sandbox → node 的路由记录 |
| envd | 沙箱内守护进程 |
| COW | Copy-on-Write 写层 |
| uffd | userfaultfd，惰性内存加载 |
| NBD | Network Block Device，COW rootfs |
| OCSF | Open Cybersecurity Schema Framework，审计事件格式 |

---

## 附录 A：HTTP API

| 方法 | 路径 | 请求体 | 响应 |
|---|---|---|---|
| `POST` | `/v1/sandboxes` | `{template_id, cpu_millicores, memory_mb, env, command}` | `{sandbox_id, node_id}` |
| `POST` | `/v1/sandboxes/{id}/exec` | `{command, timeout_ms}` | `{exit_code, stdout, stderr}` |
| `GET` | `/v1/sandboxes/{id}` | — | sandbox 对象 |
| `DELETE` | `/v1/sandboxes/{id}` | — | 204 |
| `GET` | `/v1/nodes` | — | 节点列表 |
| `GET` | `/healthz` | — | `{status:"ok"}` |

## 附录 B：gRPC 契约

```text
node.v1.NodeService
  CreateSandbox(CreateSandboxRequest) returns (CreateSandboxResponse)
  Exec(ExecRequest) returns (ExecResponse)
  PauseSandbox(PauseSandboxRequest) returns (PauseSandboxResponse)
  ResumeSandbox(ResumeSandboxRequest) returns (ResumeSandboxResponse)
  DeleteSandbox(DeleteSandboxRequest) returns (DeleteSandboxResponse)

registry.v1.NodeRegistry
  Register(RegisterRequest) returns (RegisterResponse)
  Heartbeat(HeartbeatRequest) returns (HeartbeatResponse)
```

## 附录 C：配置项

| 配置 | 默认 | 说明 |
|---|---|---|
| `--http-addr` | `:8080` | HTTP API |
| `--grpc-addr` | `:9090` | NodeRegistry gRPC |
| `--node-ttl` | `5s` | 心跳 TTL |
| `--scheduler-k` | `3` | best-of-K 采样数 |
| `--cpu-millicores` | `4000` | 节点 CPU 容量 |
| `--memory-mb` | `8192` | 节点内存容量 |
| `--max-sandboxes` | `32` | 节点最大沙箱数 |
| `--max-concurrent-creates` | `8` | 节点最大并发创建 |
| `--templates` | 空 | 节点已缓存模板 |
| `--runtime` | `mock` | `mock` / `host` |

## 附录 D：目录结构

```text
orosbox/
├── proto/
│   ├── node/v1/node.proto
│   └── registry/v1/registry.proto
├── controlplane/
│   ├── cmd/controlplane/
│   ├── cmd/registrycheck/
│   ├── internal/{api,scheduler,noderegistry,nodeclient,store,model,registrygrpc}/
│   └── gen/
├── nodeagent/
│   ├── src/{main,service,admission,runtime,state,pb}.rs
│   ├── build.rs
│   └── Cargo.toml
├── scripts/e2e.sh
├── docs/{DESIGN.md,architecture.md}
├── Makefile
├── go.work
└── buf.yaml
```

## 附录 E：当前实现状态

| 能力 | 状态 |
|---|---|
| Go 控制面 API | ✅ |
| Best-of-K 调度 | ✅ |
| Hub-and-spoke 节点视图 | ✅ |
| 节点侧准入 | ✅ |
| Rust gRPC NodeService | ✅ |
| 心跳/注册 | ✅ |
| Mock runtime | ✅ |
| gVisor runtime（rootless，无 KVM） | ✅ |
| 共享只读模板 + overlay2 | ✅ |
| 每沙箱 netns + veth | ✅ |
| Egress 代理 + domain/CIDR/port 策略 | ✅ |
| Host runtime（opt-in） | ✅ |
| 端到端 create/exec/delete（mock + gVisor） | ✅ |
| Firecracker/libkrun runtime | ⏳ |
| Pause/resume/fork | ⏳ |
| Redis 运行态 store | ✅ |
| 预约/幂等/团队配额 | ✅ |
| Reconcile 循环 | ✅ |
| API Key 认证 + 团队隔离 | ✅ |
| CPU/内存团队配额 | ✅ |
| Secrets（AES-GCM + env 注入） | ✅ |
| Pause/Resume（内存态） | ✅ |
| Prometheus 指标 | ✅ |
| Python SDK | ✅ |
| Files API | ✅ |
| Postgres 模板目录/审计 | ✅ |
| Routing/client-proxy | ✅ |
| Auth/team/配额/网络策略 | ⏳ |
| Python/TS SDK | ⏳ |
| GPU/Windows/K8s operator | ⏳ |

---

## 变更记录

| 版本 | 日期 | 变更 |
|---|---|---|
| 0.14.0 | 2026-12-16 | 增加 Files API（read/write/list/delete）与 Python SDK files；更新 M5 状态与 ADR |
| 0.13.0 | 2026-12-16 | 增加 Prometheus 指标、HTTP instrumentation 与 e2e；更新 M6 状态与 ADR |
| 0.12.0 | 2026-12-16 | 增加团队 CPU/内存配额（running + in-flight 资源记账）；更新 M4 状态与 ADR |
| 0.11.0 | 2026-12-16 | 增加 AES-GCM Secrets、团队隔离与创建时 env 注入；更新 M4 状态与 ADR |
| 0.10.0 | 2026-12-16 | 增加零依赖 Python SDK 与 e2e；更新 M5 状态与 ADR |
| 0.9.0 | 2026-12-16 | 增加内存态 Pause/Resume 与 e2e；更新 M3 状态与 ADR |
| 0.8.0 | 2026-12-16 | 增加 API Key 认证、团队隔离与每团队配额；更新 M4 状态与 ADR |
| 0.7.0 | 2026-12-16 | 增加 reconcile 循环与心跳 sandbox IDs；更新 M2 状态与 ADR |
| 0.6.0 | 2026-12-16 | 增加预约/幂等/团队配额；更新 M2 状态与 ADR |
| 0.5.0 | 2026-12-16 | 增加 Redis/Postgres 状态、routing、client-proxy；更新 M2 状态与 ADR |
| 0.4.0 | 2026-12-16 | 增加共享只读模板 + 每沙箱 overlay（runsc --overlay2）；更新 M1/ADR/实现清单 |
| 0.3.0 | 2026-12-16 | 增加每沙箱 netns/veth、egress 代理与网络策略；更新 M1 状态与 ADR |
| 0.2.0 | 2026-12-16 | 增加 gVisor runtime adapter 与 e2e；更新 M1 状态与实现清单 |
| 0.1.0 | 2026-12-16 | 初稿：MVP 设计与实现计划 |
