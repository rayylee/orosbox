//! FirecrackerAdapter: one `firecracker` process per sandbox, a per-sandbox
//! rootfs image derived from the shared template, and exec over virtio-vsock
//! to `envd` inside the guest (see `docs/exec-envd.md`).
//!
//! FC-1 scope: create / exec / pause / resume / delete / wait_exit with no
//! guest network (loopback only). Files and PTY arrive with FC-2.
//!
//! Firecracker 1.x only boots raw disk images, so the per-sandbox rootfs is a
//! sparse copy of the template ext4 (`cp --sparse=always --reflink=auto`).
//! A vhost-user/NBD copy-on-write backend is the FC-4 replacement.

use std::collections::HashMap;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{watch, Mutex as AsyncMutex};

use crate::runtime::{
    validate_id, validate_path, CreateRequest, CreateResponse, ExecResult, FileEntry, PtyReadResult,
    RuntimeAdapter, RuntimeError,
};
use envd::{self as protocol, Env, ExecRequest, InitRequest, Request, Response};

/// CIDs 0–2 are reserved (hypervisor, reserved, host); guests start at 3.
const FIRST_GUEST_CID: u32 = 3;
/// Budget from `firecracker` spawn to envd accepting the `Init` connection.
const BOOT_DEADLINE: Duration = Duration::from_secs(10);
/// Firecracker refuses to start a microVM below this size.
const MIN_MEM_MB: u64 = 128;

const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=-1 pci=off root=/dev/vda rw quiet init=/usr/local/bin/envd";

pub struct FirecrackerAdapter {
    firecracker: PathBuf,
    kernel: PathBuf,
    template_dir: PathBuf,
    state_dir: PathBuf,
    next_cid: AtomicU32,
    vms: AsyncMutex<HashMap<String, VmHandle>>,
}

#[derive(Clone)]
struct VmHandle {
    pid: u32,
    dir: PathBuf,
    api_sock: PathBuf,
    uds_path: PathBuf,
    /// Resolves to the firecracker process exit code once it has exited.
    exit: watch::Receiver<Option<i32>>,
}

impl FirecrackerAdapter {
    pub fn new(
        firecracker: PathBuf,
        kernel: PathBuf,
        template_dir: PathBuf,
        state_dir: PathBuf,
    ) -> Result<Self, RuntimeError> {
        std::fs::create_dir_all(&state_dir).map_err(|err| {
            RuntimeError::Internal(format!("create state dir {}: {err}", state_dir.display()))
        })?;
        let state_dir = std::fs::canonicalize(&state_dir).map_err(|err| {
            RuntimeError::Internal(format!("canonicalize state dir {}: {err}", state_dir.display()))
        })?;
        let template_dir = std::fs::canonicalize(&template_dir).map_err(|err| {
            RuntimeError::Internal(format!(
                "canonicalize template dir {}: {err}",
                template_dir.display()
            ))
        })?;
        let kernel = std::fs::canonicalize(&kernel).map_err(|err| {
            RuntimeError::Internal(format!("kernel {}: {err}", kernel.display()))
        })?;
        Ok(Self {
            firecracker,
            kernel,
            template_dir,
            state_dir,
            next_cid: AtomicU32::new(FIRST_GUEST_CID),
            vms: AsyncMutex::new(HashMap::new()),
        })
    }

    /// scan_templates returns template IDs that have a built `rootfs.ext4`.
    pub fn scan_templates(template_dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(template_dir) {
            for entry in entries.flatten() {
                if entry.path().join("rootfs.ext4").is_file() {
                    if let Some(name) = entry.file_name().to_str() {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }

    async fn vm(&self, sandbox_id: &str) -> Result<VmHandle, RuntimeError> {
        self.vms
            .lock()
            .await
            .get(sandbox_id)
            .cloned()
            .ok_or_else(|| RuntimeError::Internal(format!("sandbox not running: {sandbox_id}")))
    }

    /// init_envd connects over vsock until envd accepts the `Init` message.
    /// Connections made before the guest is up are dropped by Firecracker,
    /// so this is a bounded retry loop.
    async fn init_envd(&self, handle: &VmHandle, env: Env, hostname: &str) -> Result<(), RuntimeError> {
        let deadline = Instant::now() + BOOT_DEADLINE;
        loop {
            if let Some(code) = *handle.exit.borrow() {
                let log = std::fs::read_to_string(handle.dir.join("firecracker.log")).unwrap_or_default();
                return Err(RuntimeError::Internal(format!(
                    "firecracker exited with code {code} before envd was ready; log: {}",
                    log.trim()
                )));
            }
            if Instant::now() > deadline {
                return Err(RuntimeError::Internal(
                    "envd did not accept Init within the boot deadline".to_string(),
                ));
            }

            match connect_envd(&handle.uds_path).await {
                Ok(mut stream) => {
                    let request = Request::Init(InitRequest {
                        env: env.clone(),
                        hostname: hostname.to_string(),
                    });
                    if write_ctrl(&mut stream, &request).await.is_err() {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                    match read_response(&mut stream).await {
                        Ok(Response::InitAck) => return Ok(()),
                        Ok(other) => {
                            return Err(RuntimeError::Internal(format!(
                                "unexpected envd reply to Init: {other:?}"
                            )))
                        }
                        Err(_) => {
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
                Err(_) => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        }
    }

    /// terminate stops the firecracker process: SIGTERM, then SIGKILL.
    async fn terminate(&self, handle: &VmHandle) {
        // SAFETY: signalling a child process this adapter spawned.
        unsafe {
            libc::kill(handle.pid as libc::pid_t, libc::SIGTERM);
        }
        let mut exit = handle.exit.clone();
        if tokio::time::timeout(Duration::from_secs(3), exit.wait_for(|code| code.is_some()))
            .await
            .is_err()
        {
            tracing::warn!(pid = handle.pid, "firecracker did not exit on SIGTERM; killing");
            // SAFETY: as above.
            unsafe {
                libc::kill(handle.pid as libc::pid_t, libc::SIGKILL);
            }
            let _ = tokio::time::timeout(Duration::from_secs(2), exit.wait_for(|code| code.is_some())).await;
        }
    }

    async fn set_vm_state(&self, handle: &VmHandle, state: &str) -> Result<(), RuntimeError> {
        let body = format!("{{\"state\":\"{state}\"}}");
        let (code, text) = fc_api(&handle.api_sock, "PATCH", "/vm", &body).await?;
        if (200..300).contains(&code) {
            Ok(())
        } else {
            Err(RuntimeError::Internal(format!(
                "firecracker PATCH /vm {state} returned HTTP {code}: {}",
                text.trim()
            )))
        }
    }

    /// configure_and_start waits for the API socket, configures every device
    /// and boots the microVM.
    async fn configure_and_start(
        &self,
        handle: &VmHandle,
        req: &CreateRequest,
        rootfs: &Path,
    ) -> Result<(), RuntimeError> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.api_sock.exists() {
            if let Some(code) = *handle.exit.borrow() {
                return Err(RuntimeError::Internal(format!(
                    "firecracker exited with code {code} before its API socket came up"
                )));
            }
            if Instant::now() > deadline {
                return Err(RuntimeError::Internal(
                    "firecracker API socket did not appear".to_string(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let sock = handle.api_sock.as_path();
        self.fc_put(
            sock,
            "/serial",
            &FcSerial {
                serial_out_path: handle.dir.join("console.log").to_string_lossy().into_owned(),
            },
        )
        .await?;
        self.fc_put(
            sock,
            "/boot-source",
            &FcBootSource {
                kernel_image_path: self.kernel.to_string_lossy().into_owned(),
                boot_args: BOOT_ARGS.to_string(),
            },
        )
        .await?;
        self.fc_put(
            sock,
            "/drives/rootfs",
            &FcDrive {
                drive_id: "rootfs".to_string(),
                path_on_host: rootfs.to_string_lossy().into_owned(),
                is_root_device: true,
                is_read_only: false,
            },
        )
        .await?;
        self.fc_put(
            sock,
            "/machine-config",
            &FcMachineConfig {
                vcpu_count: vcpus_for(req.cpu_millicores),
                mem_size_mib: req.memory_mb.max(MIN_MEM_MB),
                smt: false,
            },
        )
        .await?;
        self.fc_put(
            sock,
            "/vsock",
            &FcVsock {
                guest_cid: self.next_cid.fetch_add(1, Ordering::Relaxed),
                uds_path: handle.uds_path.to_string_lossy().into_owned(),
            },
        )
        .await?;
        self.fc_put(
            sock,
            "/actions",
            &FcAction {
                action_type: "InstanceStart".to_string(),
            },
        )
        .await?;
        Ok(())
    }

    async fn fc_put<M: Serialize>(&self, sock: &Path, path: &str, body: &M) -> Result<(), RuntimeError> {
        let body = serde_json::to_vec(body)
            .map_err(|err| RuntimeError::Internal(format!("encode PUT {path}: {err}")))?;
        let body = String::from_utf8(body)
            .map_err(|_| RuntimeError::Internal(format!("encode PUT {path}")))?;
        let (code, text) = fc_api(sock, "PUT", path, &body).await?;
        if (200..300).contains(&code) {
            Ok(())
        } else {
            Err(RuntimeError::Internal(format!(
                "firecracker PUT {path} returned HTTP {code}: {}",
                text.trim()
            )))
        }
    }
}

/// connect_envd opens a host-initiated vsock channel: Firecracker listens on
/// `uds_path`, we ask for the guest port, and the socket then carries raw
/// frames.
async fn connect_envd(uds_path: &Path) -> Result<UnixStream, RuntimeError> {
    let mut stream = UnixStream::connect(uds_path)
        .await
        .map_err(|err| RuntimeError::Internal(format!("connect vsock uds: {err}")))?;
    stream
        .write_all(format!("CONNECT {}\n", protocol::ENVD_PORT).as_bytes())
        .await?;
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(RuntimeError::Internal(
                "vsock connection closed before envd answered the handshake".to_string(),
            ));
        }
        if byte[0] == b'\n' {
            break;
        }
        line.push(byte[0]);
        if line.len() > 64 {
            return Err(RuntimeError::Internal("vsock handshake line too long".to_string()));
        }
    }
    let line = String::from_utf8_lossy(&line).to_string();
    if !line.starts_with("OK") {
        return Err(RuntimeError::Internal(format!(
            "vsock handshake rejected: {}",
            line.trim()
        )));
    }
    Ok(stream)
}

async fn read_frame(stream: &mut UnixStream) -> Result<(u8, Vec<u8>), RuntimeError> {
    let mut header = [0u8; 5];
    stream.read_exact(&mut header).await?;
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len > protocol::MAX_FRAME_BYTES {
        return Err(RuntimeError::Internal("envd frame too large".to_string()));
    }
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).await?;
    Ok((header[4], payload))
}

async fn read_response(stream: &mut UnixStream) -> Result<Response, RuntimeError> {
    let (kind, payload) = read_frame(stream).await?;
    if kind != protocol::FRAME_CTRL {
        return Err(RuntimeError::Internal(format!(
            "expected control frame from envd, got kind {kind}"
        )));
    }
    serde_json::from_slice(&payload)
        .map_err(|err| RuntimeError::Internal(format!("decode envd response: {err}")))
}

/// Async counterpart of `envd::write_ctrl` for tokio's UnixStream.
async fn write_ctrl<M: Serialize>(stream: &mut UnixStream, message: &M) -> Result<(), RuntimeError> {
    let payload = serde_json::to_vec(message)
        .map_err(|err| RuntimeError::Internal(format!("encode envd request: {err}")))?;
    stream
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    stream.write_all(&[protocol::FRAME_CTRL]).await?;
    stream.write_all(&payload).await?;
    Ok(())
}

/// fc_api is the minimal HTTP/1.1 client Firecracker's API socket needs. It
/// returns the status code and the response body (for error messages).
/// Firecracker keeps connections alive regardless of `Connection: close`, so
/// the body length comes from `Content-Length` instead of waiting for EOF.
async fn fc_api(sock: &Path, method: &str, path: &str, body: &str) -> Result<(u16, String), RuntimeError> {
    let mut stream = UnixStream::connect(sock)
        .await
        .map_err(|err| RuntimeError::Internal(format!("connect firecracker api socket: {err}")))?;
    let request = format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;

    let exchange = async {
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        // Headers end at the first empty line.
        let header_end = loop {
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
            if raw.len() > 64 * 1024 {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "headers too large"));
            }
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "no response"));
            }
            raw.extend_from_slice(&buf[..n]);
        };
        let head = String::from_utf8_lossy(&raw[..header_end]).to_string();
        let content_length = head
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.trim().eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_length {
            let n = stream.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            raw.extend_from_slice(&buf[..n]);
        }
        Ok::<(String, Vec<u8>), std::io::Error>((head, raw[header_end..].to_vec()))
    };
    let (head, body) = tokio::time::timeout(Duration::from_secs(5), exchange)
        .await
        .map_err(|_| RuntimeError::Internal(format!("firecracker API timed out on {method} {path}")))?
        .map_err(|err| RuntimeError::Internal(format!("read firecracker API response: {err}")))?;

    let code = head
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| {
            RuntimeError::Internal(format!(
                "malformed firecracker API status line: {}",
                head.lines().next().unwrap_or("")
            ))
        })?;
    Ok((code, String::from_utf8_lossy(&body).to_string()))
}

fn vcpus_for(cpu_millicores: u32) -> u32 {
    ((cpu_millicores + 999) / 1000).max(1)
}

fn base_env(req: &CreateRequest) -> Env {
    let mut env = Env::new();
    env.insert(
        "PATH".to_string(),
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
    );
    env.insert("HOME".to_string(), "/root".to_string());
    for (key, value) in &req.env {
        env.insert(key.clone(), value.clone());
    }
    env
}

#[async_trait]
impl RuntimeAdapter for FirecrackerAdapter {
    async fn create(&self, req: CreateRequest) -> Result<CreateResponse, RuntimeError> {
        let started = Instant::now();
        validate_id(&req.sandbox_id)?;
        validate_id(&req.template_id)?;
        if req.network_policy.is_some() {
            tracing::warn!(
                sandbox_id = %req.sandbox_id,
                "network_policy is ignored by the firecracker runtime until FC-2"
            );
        }

        let template_image = self.template_dir.join(&req.template_id).join("rootfs.ext4");
        if !template_image.is_file() {
            return Err(RuntimeError::Internal(format!(
                "template {} not built: {} missing (run scripts/build-template-ext4.sh)",
                req.template_id,
                template_image.display()
            )));
        }

        let dir = self.state_dir.join(&req.sandbox_id);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|err| {
                RuntimeError::Internal(format!("clean sandbox dir {}: {err}", dir.display()))
            })?;
        }
        std::fs::create_dir_all(&dir).map_err(|err| {
            RuntimeError::Internal(format!("create sandbox dir {}: {err}", dir.display()))
        })?;
        let dir = std::fs::canonicalize(&dir).map_err(|err| {
            RuntimeError::Internal(format!("canonicalize sandbox dir {}: {err}", dir.display()))
        })?;

        // Per-sandbox writable rootfs. Firecracker boots raw images only, so
        // this is a sparse copy of the template (reflink when the filesystem
        // supports it); the template itself is never written to.
        let rootfs = dir.join("rootfs.ext4");
        let copy = Command::new("cp")
            .arg("--sparse=always")
            .arg("--reflink=auto")
            .arg(&template_image)
            .arg(&rootfs)
            .output()
            .await
            .map_err(|err| RuntimeError::Internal(format!("run cp: {err}")))?;
        if !copy.status.success() {
            let _ = std::fs::remove_dir_all(&dir);
            return Err(RuntimeError::Internal(format!(
                "rootfs copy failed: {}",
                String::from_utf8_lossy(&copy.stderr).trim()
            )));
        }

        let api_sock = dir.join("api.sock");
        let uds_path = dir.join("vsock.sock");
        let log_path = dir.join("firecracker.log");
        let log = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
        {
            Ok(log) => log,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(RuntimeError::Internal(format!("open firecracker log: {err}")));
            }
        };
        // Firecracker writes its own logs to stdout; the guest serial console
        // is redirected to console.log through PUT /serial below.
        let log_stdout = match log.try_clone() {
            Ok(log) => log,
            Err(err) => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(RuntimeError::Internal(format!("clone firecracker log: {err}")));
            }
        };

        // Start the VMM unconfigured and drive it through the API. Besides
        // keeping console.log separate from the VMM log, this is the path
        // snapshot restore (FC-3) has to take anyway.
        let mut child = Command::new(&self.firecracker)
            .arg("--api-sock")
            .arg(&api_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_stdout))
            .stderr(Stdio::from(log))
            .spawn()
            .map_err(|err| {
                let _ = std::fs::remove_dir_all(&dir);
                RuntimeError::Internal(format!("spawn {}: {err}", self.firecracker.display()))
            })?;
        let pid = match child.id() {
            Some(pid) => pid,
            None => {
                let _ = std::fs::remove_dir_all(&dir);
                return Err(RuntimeError::Internal(
                    "firecracker spawned without a pid".to_string(),
                ));
            }
        };

        let (exit_tx, exit_rx) = watch::channel(None);
        tokio::spawn(async move {
            let status = child.wait().await;
            let code = status
                .ok()
                .and_then(|status| status.code().or_else(|| status.signal().map(|sig| 128 + sig)))
                .unwrap_or(-1);
            let _ = exit_tx.send(Some(code));
        });

        let handle = VmHandle {
            pid,
            dir: dir.clone(),
            api_sock,
            uds_path,
            exit: exit_rx,
        };

        if let Err(err) = self.configure_and_start(&handle, &req, &rootfs).await {
            self.terminate(&handle).await;
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }

        if let Err(err) = self
            .init_envd(&handle, base_env(&req), &req.sandbox_id)
            .await
        {
            self.terminate(&handle).await;
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }

        self.vms
            .lock()
            .await
            .insert(req.sandbox_id.clone(), handle);

        tracing::info!(
            sandbox_id = %req.sandbox_id,
            template = %req.template_id,
            pid,
            ready_ms = started.elapsed().as_millis() as u64,
            "firecracker sandbox started"
        );

        // FC-1 has no guest network; FC-2 replaces this with the veth peer IP
        // and the egress proxy URL, as the gVisor adapter does.
        Ok(CreateResponse {
            sandbox_ip: "127.0.0.1".to_string(),
            proxy_url: None,
        })
    }

    async fn exec(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecResult, RuntimeError> {
        if command.is_empty() {
            return Err(RuntimeError::Internal("empty command".to_string()));
        }
        let handle = self.vm(sandbox_id).await?;

        let run = async {
            let mut stream = connect_envd(&handle.uds_path).await?;
            let request = Request::Exec(ExecRequest {
                command: command.to_vec(),
                env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            });
            write_ctrl(&mut stream, &request).await?;
            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            loop {
                match read_frame(&mut stream).await? {
                    (protocol::FRAME_STDOUT, data) => stdout.extend_from_slice(&data),
                    (protocol::FRAME_STDERR, data) => stderr.extend_from_slice(&data),
                    (protocol::FRAME_CTRL, payload) => {
                        let response: Response = serde_json::from_slice(&payload)
                            .map_err(|err| RuntimeError::Internal(format!("decode envd response: {err}")))?;
                        match response {
                            Response::Exited { exit_code, signal } => {
                                if let Some(signal) = signal {
                                    stderr.extend_from_slice(
                                        format!("\n[process killed by signal {signal}]\n").as_bytes(),
                                    );
                                }
                                return Ok(ExecResult {
                                    exit_code,
                                    stdout: String::from_utf8_lossy(&stdout).to_string(),
                                    stderr: String::from_utf8_lossy(&stderr).to_string(),
                                    stdout_bytes: stdout,
                                });
                            }
                            Response::Error { message } => {
                                return Err(RuntimeError::Internal(message));
                            }
                            Response::Started { .. } | Response::InitAck | Response::Pong => {}
                        }
                    }
                    (kind, _) => {
                        return Err(RuntimeError::Internal(format!(
                            "unexpected envd frame kind {kind}"
                        )))
                    }
                }
            }
        };

        match tokio::time::timeout(timeout, run).await {
            Ok(result) => result,
            // Dropping the connection makes envd kill the process group.
            Err(_) => Err(RuntimeError::Internal("firecracker exec timed out".to_string())),
        }
    }

    async fn pause(&self, sandbox_id: &str) -> Result<(), RuntimeError> {
        let handle = self.vm(sandbox_id).await?;
        self.set_vm_state(&handle, "Paused").await
    }

    async fn resume(&self, sandbox_id: &str) -> Result<(), RuntimeError> {
        let handle = self.vm(sandbox_id).await?;
        self.set_vm_state(&handle, "Resumed").await
    }

    async fn delete(&self, sandbox_id: &str) -> Result<(), RuntimeError> {
        let handle = self.vms.lock().await.remove(sandbox_id);
        if let Some(handle) = handle {
            self.terminate(&handle).await;
        }
        // Also cleans up after a create that failed half-way.
        let dir = self.state_dir.join(sandbox_id);
        if dir.exists() {
            std::fs::remove_dir_all(&dir).map_err(|err| {
                RuntimeError::Internal(format!("remove sandbox dir {}: {err}", dir.display()))
            })?;
        }
        Ok(())
    }

    async fn wait_exit(&self, sandbox_id: &str) -> Result<i32, RuntimeError> {
        let handle = self.vm(sandbox_id).await?;
        let mut exit = handle.exit.clone();
        let code = exit
            .wait_for(|code| code.is_some())
            .await
            .map_err(|_| RuntimeError::Internal("firecracker exit watcher closed".to_string()))?;
        Ok((*code).unwrap_or(-1))
    }

    async fn read_file(&self, _sandbox_id: &str, path: &str) -> Result<Vec<u8>, RuntimeError> {
        validate_path(path)?;
        Err(unsupported("read_file"))
    }

    async fn write_file(
        &self,
        _sandbox_id: &str,
        path: &str,
        _content: &[u8],
        _mode: u32,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        Err(unsupported("write_file"))
    }

    async fn list_files(
        &self,
        _sandbox_id: &str,
        path: &str,
        _recursive: bool,
    ) -> Result<Vec<FileEntry>, RuntimeError> {
        validate_path(path)?;
        Err(unsupported("list_files"))
    }

    async fn delete_file(
        &self,
        _sandbox_id: &str,
        path: &str,
        _recursive: bool,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        Err(unsupported("delete_file"))
    }

    async fn pty_create(
        &self,
        _sandbox_id: &str,
        _command: &[String],
        _env: &HashMap<String, String>,
        _rows: u16,
        _cols: u16,
    ) -> Result<String, RuntimeError> {
        Err(unsupported("pty"))
    }

    async fn pty_read(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError> {
        Err(unsupported("pty"))
    }

    async fn pty_write(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _data: &[u8],
    ) -> Result<(), RuntimeError> {
        Err(unsupported("pty"))
    }

    async fn pty_resize(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _rows: u16,
        _cols: u16,
    ) -> Result<(), RuntimeError> {
        Err(unsupported("pty"))
    }

    async fn pty_close(&self, _sandbox_id: &str, _pty_id: &str) -> Result<(), RuntimeError> {
        Err(unsupported("pty"))
    }
}

fn unsupported(what: &str) -> RuntimeError {
    RuntimeError::Internal(format!(
        "{what} is not supported by the firecracker runtime yet (FC-2)"
    ))
}

#[derive(Serialize)]
struct FcBootSource {
    #[serde(rename = "kernel_image_path")]
    kernel_image_path: String,
    #[serde(rename = "boot_args")]
    boot_args: String,
}

#[derive(Serialize)]
struct FcDrive {
    #[serde(rename = "drive_id")]
    drive_id: String,
    #[serde(rename = "path_on_host")]
    path_on_host: String,
    #[serde(rename = "is_root_device")]
    is_root_device: bool,
    #[serde(rename = "is_read_only")]
    is_read_only: bool,
}

#[derive(Serialize)]
struct FcMachineConfig {
    #[serde(rename = "vcpu_count")]
    vcpu_count: u32,
    #[serde(rename = "mem_size_mib")]
    mem_size_mib: u64,
    smt: bool,
}

#[derive(Serialize)]
struct FcVsock {
    #[serde(rename = "guest_cid")]
    guest_cid: u32,
    #[serde(rename = "uds_path")]
    uds_path: String,
}

#[derive(Serialize)]
struct FcSerial {
    /// Firecracker 1.x writes the guest serial console to this file.
    #[serde(rename = "serial_out_path")]
    serial_out_path: String,
}

#[derive(Serialize)]
struct FcAction {
    #[serde(rename = "action_type")]
    action_type: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_templates_finds_built_images() {
        let dir = std::env::temp_dir().join(format!("orosbox-fc-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("alpine")).unwrap();
        std::fs::write(dir.join("alpine/rootfs.ext4"), b"fake").unwrap();
        std::fs::create_dir_all(dir.join("source-only/rootfs")).unwrap();

        let templates = FirecrackerAdapter::scan_templates(&dir);
        assert_eq!(templates, vec!["alpine".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vcpu_rounding_and_floor() {
        assert_eq!(vcpus_for(0), 1);
        assert_eq!(vcpus_for(1), 1);
        assert_eq!(vcpus_for(1000), 1);
        assert_eq!(vcpus_for(1001), 2);
        assert_eq!(vcpus_for(2500), 3);
    }

    #[test]
    fn requests_use_firecracker_field_names() {
        let boot = serde_json::to_value(FcBootSource {
            kernel_image_path: "/k".into(),
            boot_args: BOOT_ARGS.into(),
        })
        .unwrap();
        assert_eq!(boot["kernel_image_path"], "/k");
        assert!(boot["boot_args"]
            .as_str()
            .unwrap()
            .contains(&format!("init={}", protocol::ENVD_BIN)));

        let machine = serde_json::to_value(FcMachineConfig {
            vcpu_count: 2,
            mem_size_mib: 512,
            smt: false,
        })
        .unwrap();
        assert_eq!(machine["vcpu_count"], 2);
        assert_eq!(machine["mem_size_mib"], 512);
        assert_eq!(machine["smt"], false);

        let drive = serde_json::to_value(FcDrive {
            drive_id: "rootfs".into(),
            path_on_host: "/r.ext4".into(),
            is_root_device: true,
            is_read_only: false,
        })
        .unwrap();
        assert_eq!(drive["path_on_host"], "/r.ext4");
        assert_eq!(drive["is_root_device"], true);

        let vsock = serde_json::to_value(FcVsock {
            guest_cid: 3,
            uds_path: "/v.sock".into(),
        })
        .unwrap();
        assert_eq!(vsock["guest_cid"], 3);
        assert_eq!(vsock["uds_path"], "/v.sock");

        let serial = serde_json::to_value(FcSerial {
            serial_out_path: "/console.log".into(),
        })
        .unwrap();
        assert_eq!(serial["serial_out_path"], "/console.log");

        let action = serde_json::to_value(FcAction {
            action_type: "InstanceStart".into(),
        })
        .unwrap();
        assert_eq!(action["action_type"], "InstanceStart");
    }
}
