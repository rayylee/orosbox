//! FirecrackerAdapter: one `firecracker` process per sandbox inside the
//! sandbox's own netns, a per-sandbox rootfs image derived from the shared
//! template, and exec / files / PTY over virtio-vsock to `envd` inside the
//! guest (see `docs/exec-envd.md`).
//!
//! Networking reuses the gVisor path's per-sandbox netns + veth + egress proxy
//! (`egress.rs`); `attach_tap` adds a tap the microVM boots with, so the guest
//! sits on the same 10.200.<n>.0/24 as a gVisor sandbox would.
//!
//! Firecracker 1.x only boots raw disk images, so the per-sandbox rootfs is a
//! sparse copy of the template ext4 (`cp --sparse=always --reflink=auto`).
//! A vhost-user/NBD copy-on-write backend is the FC-4 replacement.

use std::collections::{HashMap, VecDeque};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::{de::DeserializeOwned, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::sync::{watch, Mutex as AsyncMutex, Notify};

use crate::egress::{EgressHandle, EgressManager};
use crate::runtime::{
    validate_id, validate_path, CreateRequest, CreateResponse, ExecResult, FileEntry, PtyReadResult,
    RuntimeAdapter, RuntimeError,
};
use envd::{self as protocol, Env, ExecRequest, InitNetwork, InitRequest, PtyCreateRequest, Request,
    Response, WriteFileRequest};
use uuid::Uuid;

/// CIDs 0–2 are reserved (hypervisor, reserved, host); guests start at 3.
const FIRST_GUEST_CID: u32 = 3;
/// Budget from `firecracker` spawn to envd accepting the `Init` connection.
const BOOT_DEADLINE: Duration = Duration::from_secs(10);
/// Firecracker refuses to start a microVM below this size.
const MIN_MEM_MB: u64 = 128;
/// Fixed guest MAC; every sandbox has its own tap so collisions are impossible.
const GUEST_MAC: &str = "06:00:AC:10:00:02";
/// Largest PTY chunk sent per frame.
const PTY_CHUNK: usize = 64 * 1024;

const BOOT_ARGS: &str = "console=ttyS0 reboot=k panic=-1 pci=off root=/dev/vda rw quiet init=/usr/local/bin/envd";

pub struct FirecrackerAdapter {
    firecracker: PathBuf,
    kernel: PathBuf,
    template_dir: PathBuf,
    state_dir: PathBuf,
    egress: AsyncMutex<HashMap<String, EgressHandle>>,
    egress_manager: std::sync::Arc<EgressManager>,
    ptys: AsyncMutex<HashMap<String, PtySession>>,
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

/// State shared between the PTY reader task and the adapter: the reader
/// fills the buffer, `pty_read` drains it.
#[derive(Clone)]
struct PtyShared {
    sandbox_id: String,
    buffer: std::sync::Arc<AsyncMutex<VecDeque<Vec<u8>>>>,
    notify: std::sync::Arc<Notify>,
    closed: std::sync::Arc<AtomicBool>,
    exit_code: std::sync::Arc<AtomicI32>,
}

/// One live PTY: the vsock connection is the terminal. Only the adapter side
/// holds the writer, so dropping (or shutting down) it is what tells envd the
/// terminal is gone.
#[derive(Clone)]
struct PtySession {
    shared: PtyShared,
    writer: std::sync::Arc<AsyncMutex<OwnedWriteHalf>>,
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
            egress: AsyncMutex::new(HashMap::new()),
            egress_manager: std::sync::Arc::new(EgressManager::new()),
            ptys: AsyncMutex::new(HashMap::new()),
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

    async fn pty(&self, sandbox_id: &str, pty_id: &str) -> Result<PtySession, RuntimeError> {
        let session = self
            .ptys
            .lock()
            .await
            .get(pty_id)
            .cloned()
            .ok_or_else(|| RuntimeError::Internal(format!("PTY not found: {pty_id}")))?;
        if session.shared.sandbox_id != sandbox_id {
            return Err(RuntimeError::Internal(format!(
                "PTY {pty_id} does not belong to sandbox {sandbox_id}"
            )));
        }
        Ok(session)
    }

    /// Shuts the terminal down: FIN to envd (which kills the child's process
    /// group), then wake any pending `pty_read` with `closed`.
    async fn shutdown_pty(session: &PtySession) {
        {
            let mut writer = session.writer.lock().await;
            let _ = writer.shutdown().await;
        }
        finish_pty(&session.shared);
    }

    /// init_envd connects over vsock until envd accepts the `Init` message.
    /// Connections made before the guest is up are dropped by Firecracker,
    /// so this is a bounded retry loop.
    async fn init_envd(&self, handle: &VmHandle, init: InitRequest) -> Result<(), RuntimeError> {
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
                    if write_ctrl(&mut stream, &Request::Init(init.clone())).await.is_err() {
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

    async fn stop_egress(&self, sandbox_id: &str) {
        if let Some(handle) = self.egress.lock().await.remove(sandbox_id) {
            handle.stop().await;
        }
    }

    async fn close_sandbox_ptys(&self, sandbox_id: &str) {
        let mut ptys = self.ptys.lock().await;
        let ids: Vec<String> = ptys
            .iter()
            .filter(|(_, session)| session.shared.sandbox_id == sandbox_id)
            .map(|(id, _)| id.clone())
            .collect();
        let removed: Vec<PtySession> = ids.iter().filter_map(|id| ptys.remove(id)).collect();
        drop(ptys);
        for session in removed {
            Self::shutdown_pty(&session).await;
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
        tap: &str,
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
            "/network-interfaces/eth0",
            &FcNetworkInterface {
                iface_id: "eth0".to_string(),
                guest_mac: GUEST_MAC.to_string(),
                host_dev_name: tap.to_string(),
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

    /// Runs one request/response exchange on a fresh vsock connection and
    /// returns the stream positioned after the first control reply.
    async fn request(&self, sandbox_id: &str, request: &Request) -> Result<UnixStream, RuntimeError> {
        let handle = self.vm(sandbox_id).await?;
        let mut stream = connect_envd(&handle.uds_path).await?;
        write_ctrl(&mut stream, request).await?;
        Ok(stream)
    }

    /// Reads frames until a control reply arrives; file data frames are
    /// appended to `sink`.
    async fn collect_until_reply(
        &self,
        stream: &mut UnixStream,
        sink: &mut Vec<u8>,
    ) -> Result<Response, RuntimeError> {
        loop {
            match read_frame(stream).await? {
                (protocol::FRAME_FILE_DATA, data) => sink.extend_from_slice(&data),
                (protocol::FRAME_CTRL, payload) => {
                    return serde_json::from_slice(&payload)
                        .map_err(|err| RuntimeError::Internal(format!("decode envd response: {err}")))
                }
                (kind, _) => {
                    return Err(RuntimeError::Internal(format!(
                        "unexpected envd frame kind {kind}"
                    )))
                }
            }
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

async fn read_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(u8, Vec<u8>), RuntimeError> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header).await?;
    let len = u32::from_be_bytes([header[0], header[1], header[2], header[3]]) as usize;
    if len > protocol::MAX_FRAME_BYTES {
        return Err(RuntimeError::Internal("envd frame too large".to_string()));
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok((header[4], payload))
}

async fn write_frame<W: AsyncWrite + Unpin>(writer: &mut W, kind: u8, payload: &[u8]) -> Result<(), RuntimeError> {
    writer
        .write_all(&(payload.len() as u32).to_be_bytes())
        .await?;
    writer.write_all(&[kind]).await?;
    writer.write_all(payload).await?;
    Ok(())
}

async fn read_response<R: AsyncRead + Unpin>(reader: &mut R) -> Result<Response, RuntimeError> {
    let (kind, payload) = read_frame(reader).await?;
    if kind != protocol::FRAME_CTRL {
        return Err(RuntimeError::Internal(format!(
            "expected control frame from envd, got kind {kind}"
        )));
    }
    serde_json::from_slice(&payload)
        .map_err(|err| RuntimeError::Internal(format!("decode envd response: {err}")))
}

/// Async counterpart of `envd::write_ctrl` for tokio streams.
async fn write_ctrl<W: AsyncWrite + Unpin, M: Serialize>(
    writer: &mut W,
    message: &M,
) -> Result<(), RuntimeError> {
    let payload = serde_json::to_vec(message)
        .map_err(|err| RuntimeError::Internal(format!("encode envd request: {err}")))?;
    write_frame(writer, protocol::FRAME_CTRL, &payload).await
}

/// Parses a control payload that has already been read.
fn parse_response<M: DeserializeOwned>(payload: &[u8]) -> Result<M, RuntimeError> {
    serde_json::from_slice(payload).map_err(|err| RuntimeError::Internal(format!("decode envd response: {err}")))
}

fn finish_pty(shared: &PtyShared) {
    shared.closed.store(true, Ordering::SeqCst);
    shared.notify.notify_waiters();
}

fn spawn_pty_reader(shared: PtyShared, mut reader: OwnedReadHalf) {
    tokio::spawn(async move {
        loop {
            match read_frame(&mut reader).await {
                Ok((protocol::FRAME_PTY_DATA, data)) => {
                    shared.buffer.lock().await.push_back(data);
                    shared.notify.notify_one();
                }
                Ok((protocol::FRAME_CTRL, payload)) => match parse_response::<Response>(&payload) {
                    Ok(Response::Exited { exit_code, .. }) => {
                        shared.exit_code.store(exit_code, Ordering::SeqCst);
                        finish_pty(&shared);
                        break;
                    }
                    Ok(Response::Error { message }) => {
                        tracing::warn!(pty = %shared.sandbox_id, error = %message, "envd pty failed");
                        shared.exit_code.store(-1, Ordering::SeqCst);
                        finish_pty(&shared);
                        break;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        tracing::debug!(error = %err, "ignoring malformed envd pty frame");
                    }
                },
                Ok(_) => {}
                Err(err) => {
                    if !shared.closed.load(Ordering::SeqCst) {
                        tracing::debug!(error = %err, "envd pty connection closed");
                    }
                    finish_pty(&shared);
                    break;
                }
            }
        }
    });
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
                name.trim()
                    .eq_ignore_ascii_case("content-length")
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

/// Adds the proxy variables a gVisor sandbox gets from its OCI spec, so code
/// inside the sandbox uses the egress proxy transparently.
fn apply_proxy_env(env: &mut Env, proxy_url: &str) {
    if proxy_url.is_empty() {
        return;
    }
    for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
        env.insert(key.to_string(), proxy_url.to_string());
    }
    env.insert("NO_PROXY".to_string(), "127.0.0.1,localhost".to_string());
    env.insert("no_proxy".to_string(), "127.0.0.1,localhost".to_string());
}

#[async_trait]
impl RuntimeAdapter for FirecrackerAdapter {
    async fn create(&self, req: CreateRequest) -> Result<CreateResponse, RuntimeError> {
        let started = Instant::now();
        validate_id(&req.sandbox_id)?;
        validate_id(&req.template_id)?;

        let template_image = self.template_dir.join(&req.template_id).join("rootfs.ext4");
        if !template_image.is_file() {
            return Err(RuntimeError::Internal(format!(
                "template {} not built: {} missing (run scripts/build-template-ext4.sh)",
                req.template_id,
                template_image.display()
            )));
        }

        // Same per-sandbox network as the gVisor path: netns + veth + egress
        // proxy, plus a tap for the microVM.
        let policy = req.network_policy.clone().unwrap_or_default();
        let egress = self.egress_manager.start(&req.sandbox_id, policy).await?;
        let tap = match egress.attach_tap().await {
            Ok(tap) => tap,
            Err(err) => {
                egress.stop().await;
                return Err(err);
            }
        };
        let proxy_url = egress.proxy_url.clone();
        let netns_pid = egress.netns_pid;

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
            egress.stop().await;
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
                egress.stop().await;
                let _ = std::fs::remove_dir_all(&dir);
                return Err(RuntimeError::Internal(format!("open firecracker log: {err}")));
            }
        };
        // Firecracker writes its own logs to stdout; the guest serial console
        // is redirected to console.log through PUT /serial below.
        let log_stdout = match log.try_clone() {
            Ok(log) => log,
            Err(err) => {
                egress.stop().await;
                let _ = std::fs::remove_dir_all(&dir);
                return Err(RuntimeError::Internal(format!("clone firecracker log: {err}")));
            }
        };

        // Start the VMM unconfigured inside the sandbox netns and drive it
        // through the API. Besides keeping console.log separate from the VMM
        // log, this is the path snapshot restore (FC-3) has to take anyway.
        let spawned = Command::new("nsenter")
            .arg(format!("--net=/proc/{netns_pid}/ns/net"))
            .arg(&self.firecracker)
            .arg("--api-sock")
            .arg(&api_sock)
            .stdin(Stdio::null())
            .stdout(Stdio::from(log_stdout))
            .stderr(Stdio::from(log))
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(err) => {
                egress.stop().await;
                let _ = std::fs::remove_dir_all(&dir);
                return Err(RuntimeError::Internal(format!(
                    "spawn {}: {err}",
                    self.firecracker.display()
                )));
            }
        };
        let pid = match child.id() {
            Some(pid) => pid,
            None => {
                egress.stop().await;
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

        if let Err(err) = self.configure_and_start(&handle, &req, &rootfs, &tap.tap).await {
            self.terminate(&handle).await;
            egress.stop().await;
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }

        let mut env = base_env(&req);
        apply_proxy_env(&mut env, &proxy_url);
        let init = InitRequest {
            env,
            hostname: req.sandbox_id.clone(),
            network: Some(InitNetwork {
                addr: tap.guest_cidr.clone(),
                gateway: tap.gateway.to_string(),
            }),
        };
        if let Err(err) = self.init_envd(&handle, init).await {
            self.terminate(&handle).await;
            egress.stop().await;
            let _ = std::fs::remove_dir_all(&dir);
            return Err(err);
        }

        self.vms
            .lock()
            .await
            .insert(req.sandbox_id.clone(), handle);
        self.egress
            .lock()
            .await
            .insert(req.sandbox_id.clone(), egress);

        tracing::info!(
            sandbox_id = %req.sandbox_id,
            template = %req.template_id,
            pid,
            guest_ip = %tap.guest_ip,
            ready_ms = started.elapsed().as_millis() as u64,
            "firecracker sandbox started"
        );

        Ok(CreateResponse {
            sandbox_ip: tap.guest_ip.to_string(),
            proxy_url: Some(proxy_url),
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
                        let response: Response = parse_response(&payload)?;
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
                            other => {
                                return Err(RuntimeError::Internal(format!(
                                    "unexpected envd reply during exec: {other:?}"
                                )))
                            }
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
        self.close_sandbox_ptys(sandbox_id).await;
        let handle = self.vms.lock().await.remove(sandbox_id);
        if let Some(handle) = handle {
            self.terminate(&handle).await;
        }
        self.stop_egress(sandbox_id).await;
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
            .map(|code| (*code).unwrap_or(-1))
            .map_err(|_| RuntimeError::Internal("firecracker exit watcher closed".to_string()))?;
        // The VM is gone, so its netns/veth/tap can go too.
        self.close_sandbox_ptys(sandbox_id).await;
        self.stop_egress(sandbox_id).await;
        Ok(code)
    }

    async fn read_file(&self, sandbox_id: &str, path: &str) -> Result<Vec<u8>, RuntimeError> {
        validate_path(path)?;
        let mut stream = self.request(sandbox_id, &Request::ReadFile { path: path.to_string() }).await?;
        let mut data = Vec::new();
        match self.collect_until_reply(&mut stream, &mut data).await? {
            Response::Done => Ok(data),
            Response::Error { message } => Err(RuntimeError::Internal(message)),
            other => Err(RuntimeError::Internal(format!("unexpected envd reply: {other:?}"))),
        }
    }

    async fn write_file(
        &self,
        sandbox_id: &str,
        path: &str,
        content: &[u8],
        mode: u32,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        let mut stream = self
            .request(
                sandbox_id,
                &Request::WriteFile(WriteFileRequest {
                    path: path.to_string(),
                    mode,
                    size: content.len() as u64,
                }),
            )
            .await?;
        for chunk in content.chunks(PTY_CHUNK) {
            write_frame(&mut stream, protocol::FRAME_FILE_DATA, chunk).await?;
        }
        let mut sink = Vec::new();
        match self.collect_until_reply(&mut stream, &mut sink).await? {
            Response::Done => Ok(()),
            Response::Error { message } => Err(RuntimeError::Internal(message)),
            other => Err(RuntimeError::Internal(format!("unexpected envd reply: {other:?}"))),
        }
    }

    async fn list_files(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<Vec<FileEntry>, RuntimeError> {
        validate_path(path)?;
        let mut stream = self
            .request(
                sandbox_id,
                &Request::ListFiles {
                    path: path.to_string(),
                    recursive,
                },
            )
            .await?;
        let mut sink = Vec::new();
        match self.collect_until_reply(&mut stream, &mut sink).await? {
            Response::FileList { entries } => Ok(entries
                .into_iter()
                .map(|entry| FileEntry {
                    path: entry.path,
                    is_dir: entry.is_dir,
                    size: entry.size,
                })
                .collect()),
            Response::Error { message } => Err(RuntimeError::Internal(message)),
            other => Err(RuntimeError::Internal(format!("unexpected envd reply: {other:?}"))),
        }
    }

    async fn delete_file(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        if path == "/" {
            return Err(RuntimeError::Internal("refusing to delete /".to_string()));
        }
        let mut stream = self
            .request(
                sandbox_id,
                &Request::DeleteFile {
                    path: path.to_string(),
                    recursive,
                },
            )
            .await?;
        let mut sink = Vec::new();
        match self.collect_until_reply(&mut stream, &mut sink).await? {
            Response::Done => Ok(()),
            Response::Error { message } => Err(RuntimeError::Internal(message)),
            other => Err(RuntimeError::Internal(format!("unexpected envd reply: {other:?}"))),
        }
    }

    async fn pty_create(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        rows: u16,
        cols: u16,
    ) -> Result<String, RuntimeError> {
        if command.is_empty() {
            return Err(RuntimeError::Internal("empty command".to_string()));
        }
        let handle = self.vm(sandbox_id).await?;
        let mut stream = connect_envd(&handle.uds_path).await?;
        write_ctrl(
            &mut stream,
            &Request::PtyCreate(PtyCreateRequest {
                command: command.to_vec(),
                env: env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
                rows,
                cols,
            }),
        )
        .await?;
        // The ack is the last plain control reply on this connection; after it
        // the socket is the terminal.
        match read_response(&mut stream).await? {
            Response::PtyCreated => {}
            Response::Error { message } => return Err(RuntimeError::Internal(message)),
            other => {
                return Err(RuntimeError::Internal(format!(
                    "unexpected envd reply to PtyCreate: {other:?}"
                )))
            }
        }

        let pty_id = format!("pty-{}", Uuid::new_v4());
        let (reader, writer) = stream.into_split();
        let shared = PtyShared {
            sandbox_id: sandbox_id.to_string(),
            buffer: std::sync::Arc::new(AsyncMutex::new(VecDeque::new())),
            notify: std::sync::Arc::new(Notify::new()),
            closed: std::sync::Arc::new(AtomicBool::new(false)),
            exit_code: std::sync::Arc::new(AtomicI32::new(0)),
        };
        // Only the shared half goes to the reader task; the writer stays with
        // the session so a close can still send the FIN.
        spawn_pty_reader(shared.clone(), reader);
        let session = PtySession {
            shared,
            writer: std::sync::Arc::new(AsyncMutex::new(writer)),
        };
        self.ptys.lock().await.insert(pty_id.clone(), session);
        Ok(pty_id)
    }

    async fn pty_read(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError> {
        let session = self.pty(sandbox_id, pty_id).await?;
        let shared = session.shared.clone();
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(chunk) = shared.buffer.lock().await.pop_front() {
                return Ok(PtyReadResult {
                    data: chunk,
                    closed: false,
                    exit_code: 0,
                });
            }
            if shared.closed.load(Ordering::SeqCst) {
                return Ok(PtyReadResult {
                    data: Vec::new(),
                    closed: true,
                    exit_code: shared.exit_code.load(Ordering::SeqCst),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(PtyReadResult {
                    data: Vec::new(),
                    closed: false,
                    exit_code: 0,
                });
            }
            let _ = tokio::time::timeout(remaining, shared.notify.notified()).await;
        }
    }

    async fn pty_write(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        data: &[u8],
    ) -> Result<(), RuntimeError> {
        let session = self.pty(sandbox_id, pty_id).await?;
        let mut writer = session.writer.lock().await;
        for chunk in data.chunks(PTY_CHUNK) {
            write_frame(&mut *writer, protocol::FRAME_PTY_DATA, chunk).await?;
        }
        Ok(())
    }

    async fn pty_resize(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), RuntimeError> {
        let session = self.pty(sandbox_id, pty_id).await?;
        let mut writer = session.writer.lock().await;
        write_ctrl(&mut *writer, &Request::PtyResize { rows, cols }).await
    }

    async fn pty_close(&self, sandbox_id: &str, pty_id: &str) -> Result<(), RuntimeError> {
        let session = {
            let mut sessions = self.ptys.lock().await;
            match sessions.get(pty_id).cloned() {
                Some(session) if session.shared.sandbox_id == sandbox_id => sessions.remove(pty_id),
                Some(_) => {
                    return Err(RuntimeError::Internal(format!(
                        "PTY {pty_id} does not belong to sandbox {sandbox_id}"
                    )))
                }
                None => return Err(RuntimeError::Internal(format!("PTY not found: {pty_id}"))),
            }
        };
        if let Some(session) = session {
            Self::shutdown_pty(&session).await;
        }
        Ok(())
    }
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
struct FcNetworkInterface {
    #[serde(rename = "iface_id")]
    iface_id: String,
    #[serde(rename = "guest_mac")]
    guest_mac: String,
    #[serde(rename = "host_dev_name")]
    host_dev_name: String,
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
    fn proxy_env_matches_the_gvisor_spec() {
        let mut env = Env::new();
        apply_proxy_env(&mut env, "http://10.200.0.1:3128");
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            assert_eq!(env[key], "http://10.200.0.1:3128");
        }
        assert_eq!(env["NO_PROXY"], "127.0.0.1,localhost");
        let mut empty = Env::new();
        apply_proxy_env(&mut empty, "");
        assert!(empty.is_empty());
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

        let nic = serde_json::to_value(FcNetworkInterface {
            iface_id: "eth0".into(),
            guest_mac: GUEST_MAC.into(),
            host_dev_name: "tap-xsbx-7".into(),
        })
        .unwrap();
        assert_eq!(nic["iface_id"], "eth0");
        assert_eq!(nic["guest_mac"], GUEST_MAC);
        assert_eq!(nic["host_dev_name"], "tap-xsbx-7");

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
