# exec / envd 设计（Firecracker runtime）

| 项目 | 内容 |
|---|---|
| 文档版本 | 0.2.0 |
| 状态 | Draft（FC-1 已实现并通过 `make e2e-firecracker`；FC-2 起未实现） |
| 日期 | 2026-12-24 |
| 适用范围 | Firecracker runtime adapter、沙箱内 envd、exec/files/pty 通道 |
| 关联文档 | `docs/DESIGN.md` §5.2.3 / §5.2.6 / §13.2 M1、ADR-010、ADR-011、ADR-023 |

---

## 1. 背景

gVisor adapter 的 `exec` / files / pty 都靠宿主侧的 `runsc exec` 进入沙箱。
Firecracker 没有 host-side exec：宿主只能看到一根串口、几块 virtio 盘和一张
网卡。要让 `FirecrackerAdapter` 实现同一个 `RuntimeAdapter` trait（`create` /
`exec` / `pause` / `resume` / `delete` / `read_file` / `write_file` / `list_files` /
`delete_file` / `pty_create` / `wait_exit`），沙箱内必须有一个守护进程 envd，
宿主 node agent 通过一条私有通道向它发请求。

目标：

- HTTP API、SDK、控制面对运行时无感知；换 runtime 不换契约。
- exec 延迟接近 gVisor 路径（一次往返 + 进程启动）。
- secrets 通过 env 注入时只在 guest 内存中出现，不落盘、不进 kernel cmdline。
- pause/resume 用 Firecracker 原生 API，为 M3 快照铺路。

非目标：envd 不做鉴权、不做网络策略、不做资源限制。这些在 node agent
（admission、netns、egress proxy）和 VM 边界上完成。

## 2. 冒烟测试结论（2026-12-24，本机）

| 项目 | 结果 |
|---|---|
| `/dev/kvm` 在容器内可用 | ✅ Firecracker v1.16.1，kernel 启动到 init 0.75 s（guest 时间戳） |
| guest 内核 / 设备 | `vmlinux-6.1.188`（Firecracker CI 产物）；`/dev/vda`、`/dev/vsock` 存在 |
| `PATCH /vm {"state":"Paused"}` / `"Resumed"` | ✅ 204，幂等；pause 期间串口输入被缓冲，resume 后继续执行，shell 变量保留 |
| `PUT /snapshot/create`（Full，512 MB） | ✅ 0.38 s；mem 文件 = 内存大小，vmstate 13.6 KB |
| `PUT /snapshot/load` + `PATCH /vm Resumed` | ✅ 新进程 1.03 s 恢复，恢复前设置的 shell 变量仍存在（内存态跨进程存活） |
| vsock exec 往返 | ✅ guest 监听 `AF_VSOCK :1024`，宿主 `connect(uds)` → `CONNECT 1024\n` → `OK 1073741824\n` → 发送 `uname -a\n` → 收到 guest 输出 |
| guest `poweroff -f` | 只得到 `reboot: System halted`，VMM 进程不退出 → delete 必须由宿主结束进程 |
| v1.16.1 pause/resume 后 vsock | ❌ 裸 pause/resume 后宿主发起的连接永远收不到 `OK`（firecracker#6100）；**v1.16.2 已修复**，`scripts/install-firecracker.sh` 固定安装 v1.16.2 |
| qcow2 rootfs | ❌ Firecracker 1.x 只启动 raw 镜像，qcow2 被当作 raw（"Disk size 196616"）→ 改为模板 ext4 的稀疏拷贝 |

Firecracker 1.16 与网上旧文档的差异（实现时以此为准）：

- 状态 API 是 `PATCH /vm`；`GET /vm`、`GET /vm/state` 不存在。
- 快照是 `PUT /snapshot/create` 和 `PUT /snapshot/load`（单数）；`boot-source`
  不再接受 `snapshot_mem_file_path` / `snapshot_vmstate_path`。
- load 之后实例已处于"已启动"状态，`PUT /actions InstanceStart` 返回 400；
  `resume_vm:false` 时用 `PATCH /vm Resumed` 恢复。
- vsock 配置必须有 `uds_path`，并且 **Firecracker 在这个 UDS 上监听**，
  宿主是连接方。
- 串口重定向是 `PUT /serial {"serial_out_path": ...}`；JSON 里的 `log_mode` /
  `path_on_host` 会被静默忽略。VMM 自己的日志走 stdout。
- API 响应带 `Content-Length` 但不按 `Connection: close` 断开，客户端要按
  `Content-Length` 读 body。

## 3. 通道选择

| 通道 | 评价 | 结论 |
|---|---|---|
| **virtio-vsock（UDS 桥）** | 每沙箱一根 UDS，无需 guest IP，和 netns/egress 策略解耦；多连接（上限 1023）；原生支持；冒烟已验证 | **采用** |
| 串口 console | 单路、无多路复用、与 `console=ttyS0` 共用、PTY 语义混乱 | 仅调试/应急 |
| virtio-fs | 适合文件交换，但 exec 仍需控制通道，且每沙箱多一个 virtiofsd 进程 | 后续可作为 Files API 加速路径 |
| tap + IP | 需要 IP 分配，和 egress 策略耦合，初始化慢 | 用于沙箱对外流量（已有 ADR-011） |

vsock 的连接语义（`docs/vsock.md`）：

- **宿主发起**（envd 使用的方式）：宿主 `connect()` 到 `uds_path`，发送
  `CONNECT <port>\n`，Firecracker 转发到 guest 监听的 `AF_VSOCK <port>`，
  宿主读到 `OK <host_port>\n` 后，这条连接就是裸字节管道。
- guest 发起（到 CID 2）：Firecracker 去连宿主 `uds_path_<port>`，本设计不用。

## 4. 架构

```text
node agent（宿主）                    firecracker（宿主）                 guest
──────────────────                    ──────────────────                 ──────────────────────
FirecrackerAdapter                    vsock device                        envd（PID 1，AF_VSOCK :1024）
  exec(req)                             uds_path=/run/orosbox/<id>/vsock.sock
  ├─ connect(uds) ──────────────────►
  ├─ "CONNECT 1024\n" ──────────────────────────────────────────────► accept()
  │◄─ "OK 1073741824\n"
  ├─ [len][type=CTRL]{Exec{...}} ───────────────────────────────────► 读请求 → fork/exec
  │◄─ [len][type=STDOUT]chunk ... [len][type=CTRL]{Exited{code}} ◄──  流式回传
  └─ close()
```

- **一次调用一条连接**。exec、每个文件操作、每个 PTY 各自 `CONNECT 1024`，
  请求-响应走完即关闭。简单、无多路复用、连接断开即取消。
- **PTY 是长连接**。`PtyCreate` 的请求发出后，同一连接在 PTY 生命周期内
  承载双向帧：`Data`、`Resize`、`Close`、`Closed{exit_code}`。node agent 维护
  `pty_id → connection` 的 map，把现有的 unary `PtyRead/PtyWrite/PtyResize/PtyClose`
  映射到这条连接上。
- **Init 是第一条连接**。node agent 启动 VM 后先 `CONNECT 1024` 发送
  `Init{env, hostname, network, proxy}`，envd 把 env 设进自己的进程环境并完成
  guest 侧网络配置（`ip addr add`、默认路由、`HTTP_PROXY`），回复 `InitAck`，
  之后才开始接受 exec。这样 secrets 不进 kernel cmdline，也不需要配置盘。

## 5. envd

- **语言/形态**：Rust，静态链接单二进制，放进模板 `/usr/local/bin/envd`，
  以 `init=/usr/local/bin/envd` 作为 PID 1（kernel cmdline）。只用 std +
  `serde`/`serde_json` + `nix`，不引入 tokio：每个连接一个线程足够。
- **PID 1 职责**：挂载 `/proc`、`/sys`、`/dev`（devtmpfs）、`/tmp`（tmpfs）；
  设置 hostname； reap 子进程；处理 `Init`；监听 vsock；收到 `SIGTERM` 时
  杀掉所有子进程并退出。
- **协议**：长度前缀二进制帧 `[u32 BE length][u8 type][payload]`。`type`
  取值：`0 = CTRL`（JSON）、`1 = STDOUT`、`2 = STDERR`、`3 = PTY_DATA`。
  数据块裸字节，无 base64 开销；JSON 只用于控制消息。
- **请求**：
  - `Init{env, hostname, network{addr, gateway}, proxy_url}` → `InitAck{}`
  - `Exec{command, env, timeout_ms}` → `Started{pid}` → `STDOUT*`/`STDERR*` → `Exited{code, signal}`
  - `PtyCreate{command, env, rows, cols}` → `PtyCreated{pty_id}` → 同连接变为 PTY 帧
  - `ReadFile{path}` → `FileData{bytes}` / `Error{code, message}`
  - `WriteFile{path, mode, bytes}` → `Ok{}`
  - `ListFiles{path, recursive}` → `FileList{entries}`
  - `DeleteFile{path, recursive}` → `Ok{}`
  - `Ping` → `Pong`
- **取消语义**：连接断开 = 调用取消；envd 对该连接的子进程组发 `SIGKILL`。
  node agent 的 `exec(timeout_ms)` 超时时直接断开连接。
- **路径校验**：与 ADR-023 相同 —— 绝对路径、拒绝 `..`、NUL、换行；在 envd 里做，
  因为它是对 guest 文件系统唯一的写入口。
- **安全**：只监听 `AF_VSOCK`；UDS 位于 `/run/orosbox/<id>/`（0700，仅 node agent
  可访问）；协议无鉴权，信任边界 = VM 边界 + 宿主文件权限；不记录 env 到日志。

## 6. FirecrackerAdapter（宿主侧）

- **进程模型**：每沙箱一个 `firecracker` 进程，以 `--api-sock` 启动、不带
  预置配置，然后通过 API 配置：`PUT /serial` → `/boot-source` →
  `/drives/rootfs` → `/machine-config` → `/vsock` → `/actions InstanceStart`。
  这条路径也是 FC-3 快照恢复必须走的路径。jailer 留到 FC-4。
- **模板与写层**：模板由 `scripts/build-template-ext4.sh` 从
  `templates/<id>/rootfs` 生成 `templates/<id>/rootfs.ext4`（`mkfs.ext4 -d`，
  内含 envd）。Firecracker 1.x 只能启动 raw 镜像，所以每沙箱用
  `cp --sparse=always --reflink=auto` 做一份模板的稀疏拷贝作为可写 rootfs
  （Alpine 模板 512 MB 镜像实际只占 ~23 MB）。模板本身永远不被写入。
  vhost-user/NBD 的 COW 后端是 FC-4 的替换目标。
- **内核**：`scripts/fetch-firecracker-kernel.sh` 下载 Firecracker CI 的
  `vmlinux-6.1.188`（S3 `spec.ccfc.min`，本机可达），校验并记录 sha256，
  安装为 `bin/vmlinux-6.1`。
- **Firecracker 版本**：`scripts/install-firecracker.sh` 固定安装 v1.16.2 到
  `bin/firecracker`；v1.16.1 及更早版本在 pause/resume 后 vsock 失效（见 §2）。
- **文件布局**：`<state-dir>/<sandbox-id>/{rootfs.ext4, api.sock, vsock.sock,
  console.log, firecracker.log}`。`console.log` 是 guest 串口，
  `firecracker.log` 是 VMM 日志。
- **配置**：
  - `boot_args`: `console=ttyS0 reboot=k panic=-1 pci=off root=/dev/vda rw quiet init=/usr/local/bin/envd`
  - `machine-config`: `vcpu_count = max(1, ceil(cpu_millicores/1000))`，`mem_size_mib`
    （下限 128 MB），`smt=false`；`cpu_template` 先留空，做快照时再固定（见 §8）。
  - `drives`: rootfs 稀疏拷贝。
  - `network-interfaces`: FC-1 为空；FC-2 加 tap（在沙箱 netns 内）。
  - `vsock`: `guest_cid` 从 3 起按沙箱递增，`uds_path` 如上。
- **create**：admission（已有）→ 拷贝 rootfs → spawn firecracker → 等
  `api.sock` → API 配置并启动 → `CONNECT 1024` 发 `Init` → 返回
  sandbox_ip / proxy_url。本机实测 create（spawn → guest 启动 → envd ready）
  685 ms。
- **exec/files/pty**：§4 的连接流程。
- **pause/resume**：`PATCH /vm`，幂等；routing 与配额语义与 gVisor 路径一致。
- **delete**：`SIGTERM` → 等 3 s → `SIGKILL`；清理整个沙箱目录。不依赖 guest poweroff。
- **wait_exit**：等待 firecracker 子进程退出，退出码来自进程；与现有 heartbeat
  `exited_sandboxes` 上报兼容。
- **快照（M3）**：`PATCH Paused` → `PUT /snapshot/create{Full}`；恢复：新进程
  `--api-sock` → `PUT /snapshot/load{snapshot_path, mem_backend{File|Uffd},
  resume_vm:false}` → `PATCH /vm Resumed`。恢复后的设备配置来自快照，所以
  rootfs 路径、`uds_path`、tap 名必须可预测或用 `snapshot-editor` 重写。

## 7. 与现有代码的对接

| 位置 | 改动 | 状态 |
|---|---|---|
| `nodeagent/src/firecracker.rs` | `FirecrackerAdapter`，实现 `RuntimeAdapter`；API 客户端、vsock 握手、帧读写 | ✅ FC-1 |
| `nodeagent/src/main.rs` | `--runtime firecracker`、`--firecracker-bin`（默认 `firecracker`）、`--kernel-path`（默认 `bin/vmlinux-6.1`）；模板扫描 `templates/<id>/rootfs.ext4` | ✅ FC-1 |
| `nodeagent/src/runtime.rs` | `validate_id` 提升为 `pub(crate)`，gVisor / Firecracker 共用 | ✅ FC-1 |
| `envd/`（新 crate） | `lib.rs` 帧协议 + 请求/响应类型（node agent 通过 path 依赖复用）；`main.rs` PID 1 守护进程，`x86_64-unknown-linux-musl` 静态编译，约 560 KB | ✅ FC-1（Init / Exec / Ping） |
| `nodeagent/src/gvisor.rs` / `egress.rs` | 把 netns + veth + egress proxy 的创建/销毁抽到 `net.rs`，两个 adapter 共用 | FC-2 |
| `scripts/install-firecracker.sh` | 下载并校验 Firecracker v1.16.2 到 `bin/`（含 jailer、snapshot-editor） | ✅ FC-1 |
| `scripts/fetch-firecracker-kernel.sh` | 下载并校验 `vmlinux-6.1.188` 到 `bin/vmlinux-6.1` | ✅ FC-1 |
| `scripts/build-template-ext4.sh` | `templates/<id>/rootfs` + envd → `templates/<id>/rootfs.ext4` | ✅ FC-1 |
| `scripts/e2e-firecracker.sh`、`Makefile` | `make e2e-firecracker`、`make envd`、`make template-ext4`、`make test` 含 envd 单测 | ✅ FC-1 |
| `docs/DESIGN.md` | §5.2.6 指向本文档 | ✅ |

## 8. 切片与验收

| 切片 | 内容 | 验收 | 状态 |
|---|---|---|---|
| FC-1 | envd：`Init` / `Exec` / `Ping`；adapter：无网络（只有 loopback）的 create / exec / pause / resume / delete / wait_exit | `make e2e-firecracker` 通过；create（boot 到 envd ready）< 1.5 s，实测 685 ms；`uname -r` 为 guest 内核 `6.1.188`；PID 1 为 envd；exec 的 stdout / stderr / 退出码 / 超时杀进程 / env 注入；pause/resume 后 exec 可用；两沙箱 rootfs 隔离；delete 后进程与目录清理 | ✅ 2026-12-24 |
| FC-2 | 复用 netns + tap + egress；envd files / PTY；wait_exit 与 heartbeat exited 上报的联调 | `e2e-firecracker` 覆盖 files、pty、pause 后数据保留、egress 允许/拒绝 | 计划 |
| FC-3 | snapshot / restore（M3）：Full 快照、恢复放置、兼容性元数据、GC | 跨进程恢复成功率 > 99%；create-from-snapshot p99 < 1 s | 计划 |
| FC-4 | jailer、uffd、vhost-user/NBD COW 后端、`cpu_template`、模板 LRU | 生产硬化 | 计划 |

## 9. 风险与开放问题

- **rootfs 拷贝成本**：稀疏拷贝对 Alpine（23 MB 实际数据）约几十毫秒；模板到
  GB 级（python/ubuntu）时拷贝会成为 create 延迟的大头，FC-4 的 vhost-user/NBD
  COW 后端是解法。
- **快照可移植性**：跨节点恢复要求 CPU 兼容；需要决定 `cpu_template`（T2 /
  C3 / None）并在快照元数据里记录 CPUID、kernel 版本、VMM 版本。
- **vsock 在 restore 后重置**：连接会断，node agent 需要重连并重发 `Init`
  以外的状态；PTY 会话在快照恢复后视为关闭。
- **Firecracker 版本依赖**：pause/resume 依赖 ≥ 1.16.2；`install-firecracker.sh`
  固定版本并校验 sha256，`e2e-firecracker.sh` 会拒绝旧版本。
- **envd 的 PID 1 语义**：sandbox 的"退出"= envd 退出 = VM 进程退出；
  exec 子进程的退出码走 `Exited` 帧，两者不要混淆。
- **内核来源**：CI 产物方便但版本会漂移；固定版本 + sha256，长期自建。
- **Secrets 在 guest 内存**：与现有 env 注入等价；目的地绑定替换（M4）仍是
  后续目标。
- **1023 vsock 连接上限**：每沙箱足够；PTY 数量受 `max_sandboxes` 之外的
  参数约束时再考虑。
- **exec 取消依赖连接断开**：node agent 超时后关闭 UDS，envd 的监听线程据此
  `SIGKILL` 进程组；若宿主进程本身被杀，guest 内的进程会一直运行到 VM 销毁。
