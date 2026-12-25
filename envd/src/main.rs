//! envd runs as PID 1 inside an Orosbox Firecracker sandbox.
//!
//! It mounts the pseudo-filesystems, listens on AF_VSOCK for the node agent,
//! applies the `Init` environment and network, runs `Exec` requests with
//! streaming stdout/stderr and a real exit code, serves the Files API and
//! owns the PTYs. std only: one thread per connection plus one reaper thread
//! that owns `waitpid(-1)`.

use std::collections::HashMap;
use std::ffi::CString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::{FromRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use envd::{
    read_ctrl, read_frame, write_ctrl, write_frame, Env, ExecRequest, FileEntry, InitNetwork,
    InitRequest, PtyCreateRequest, Request, Response, WriteFileRequest, ENVD_PORT, FRAME_FILE_DATA,
    FRAME_PTY_DATA, FRAME_STDERR, FRAME_STDOUT,
};

// AF_VSOCK is not exposed uniformly by the libc crate, so define the pieces
// we need (linux/vm_sockets.h).
const AF_VSOCK: i32 = 40;
const VMADDR_CID_ANY: u32 = 0xFFFF_FFFF;

#[repr(C)]
struct SockaddrVm {
    svm_family: u16,
    svm_reserved1: u16,
    svm_port: u32,
    svm_cid: u32,
    svm_zero: [u8; 4],
}

/// Once the command itself has exited, its lingering descendants may keep the
/// stdout/stderr pipes (or the PTY slave) open for this long before the
/// process group is killed.
const DRAIN_GRACE: Duration = Duration::from_secs(5);
/// How long a finished PTY command keeps draining if something still holds
/// the slave open.
const PTY_DRAIN_GRACE: Duration = Duration::from_secs(3);
/// Upper bound for a file written through the Files API.
const MAX_WRITE_BYTES: u64 = 256 * 1024 * 1024;
/// Chunk size for reads from a PTY master or a pipe.
const CHUNK: usize = 32 * 1024;

/// `(exit_code, signal)`; a signalled exit reports `128 + signal` like a shell.
type ExitStatus = (i32, Option<i32>);

type Waiters = Arc<Mutex<HashMap<u32, Sender<ExitStatus>>>>;

fn main() {
    if std::env::args().any(|arg| arg == "--version") {
        println!("envd {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    mount_pseudo_filesystems();

    let env: Arc<Mutex<Env>> = Arc::new(Mutex::new(
        [
            (
                "PATH".to_string(),
                "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
            ),
            ("HOME".to_string(), "/root".to_string()),
            ("TERM".to_string(), "xterm-256color".to_string()),
        ]
        .into_iter()
        .collect(),
    ));
    let waiters: Waiters = Arc::new(Mutex::new(HashMap::new()));
    thread::spawn({
        let waiters = waiters.clone();
        move || reap(waiters)
    });

    let listener = match listen_vsock(ENVD_PORT) {
        Ok(fd) => fd,
        Err(err) => {
            eprintln!("envd: listen on vsock port {ENVD_PORT} failed: {err}");
            std::process::exit(1);
        }
    };
    eprintln!("envd: listening on vsock port {ENVD_PORT}");

    loop {
        // SAFETY: plain accept(2) on a listening stream socket.
        let fd = unsafe { libc::accept(listener, std::ptr::null_mut(), std::ptr::null_mut()) };
        if fd < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() != std::io::ErrorKind::Interrupted {
                eprintln!("envd: accept failed: {err}");
            }
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        // SAFETY: `fd` is a fresh, owned, connected socket descriptor.
        let stream = unsafe { UnixStream::from_raw_fd(fd) };
        let env = env.clone();
        let waiters = waiters.clone();
        thread::spawn(move || handle_connection(stream, env, waiters));
    }
}

fn handle_connection(mut stream: UnixStream, env: Arc<Mutex<Env>>, waiters: Waiters) {
    let request = match read_ctrl(&mut stream) {
        Ok(request) => request,
        Err(err) => {
            eprintln!("envd: dropping connection with unreadable request: {err}");
            return;
        }
    };
    match request {
        Request::Init(init) => handle_init(&mut stream, init, &env),
        Request::Exec(exec) => handle_exec(stream, exec, env, waiters),
        Request::Ping => {
            let _ = write_ctrl(&mut stream, &Response::Pong);
        }
        Request::ReadFile { path } => handle_read_file(&mut stream, path),
        Request::WriteFile(write) => handle_write_file(&mut stream, write),
        Request::ListFiles { path, recursive } => handle_list_files(&mut stream, path, recursive),
        Request::DeleteFile { path, recursive } => handle_delete_file(&mut stream, path, recursive),
        Request::PtyCreate(pty) => handle_pty_create(stream, pty, env, waiters),
        Request::PtyResize { .. } | Request::PtyClose => {
            let _ = write_ctrl(
                &mut stream,
                &Response::Error {
                    message: "pty control frames are only valid on a PTY connection".to_string(),
                },
            );
        }
    }
}

fn respond_error(stream: &mut UnixStream, message: impl Into<String>) {
    let _ = write_ctrl(
        stream,
        &Response::Error {
            message: message.into(),
        },
    );
}

// ---------------------------------------------------------------------------
// Init
// ---------------------------------------------------------------------------

fn handle_init(stream: &mut UnixStream, init: InitRequest, env: &Arc<Mutex<Env>>) {
    if !init.hostname.is_empty() {
        if let Ok(name) = CString::new(init.hostname.clone()) {
            // SAFETY: sethostname(2) with a NUL-terminated buffer we own.
            unsafe {
                libc::sethostname(name.as_ptr(), name.as_bytes().len() as libc::size_t);
            }
        }
    }
    let count = {
        let mut guard = env.lock().unwrap_or_else(|err| err.into_inner());
        for (key, value) in init.env {
            guard.insert(key, value);
        }
        if !init.hostname.is_empty() && !guard.contains_key("HOSTNAME") {
            guard.insert("HOSTNAME".to_string(), init.hostname.clone());
        }
        guard.len()
    };
    if let Some(ip) = ip_binary() {
        // The reaper thread may collect this child first; the result is
        // irrelevant, loopback is best-effort.
        let _ = Command::new(ip).args(["link", "set", "lo", "up"]).status();
    }
    if let Some(network) = &init.network {
        configure_network(network);
    }
    eprintln!("envd: initialized with {count} env vars");
    let _ = write_ctrl(stream, &Response::InitAck);
}

fn ip_binary() -> Option<PathBuf> {
    ["/sbin/ip", "/usr/sbin/ip", "/bin/ip"]
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

/// configure_network applies the Init network block: the first virtio NIC
/// gets `addr` (a CIDR such as `10.200.0.3/24`) and `gateway` becomes the
/// default route.
fn configure_network(network: &InitNetwork) {
    let Some(ip) = ip_binary() else {
        eprintln!("envd: no ip binary; cannot configure eth0");
        return;
    };
    let run = |args: &[&str]| -> Result<(), String> {
        let out = Command::new(&ip)
            .args(args)
            .output()
            .map_err(|err| format!("{}: {err}", ip.display()))?;
        if out.status.success() {
            Ok(())
        } else {
            Err(format!(
                "ip {}: {}",
                args.join(" "),
                String::from_utf8_lossy(&out.stderr).trim()
            ))
        }
    };
    let steps: [(&[&str], bool); 4] = [
        (&["link", "set", "lo", "up"], false),
        (&["addr", "add", network.addr.as_str(), "dev", "eth0"], true),
        (&["link", "set", "eth0", "up"], true),
        (&["route", "add", "default", "via", network.gateway.as_str()], true),
    ];
    for (args, required) in steps {
        if let Err(err) = run(args) {
            if required {
                eprintln!("envd: network setup: {err}");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------

/// A child whose exit status is delivered by the reaper thread.
struct TrackedChild {
    child: Child,
    status_rx: Receiver<ExitStatus>,
}

/// Spawns `command` and registers its pid with the reaper before the reaper
/// could possibly see it exit (the registry lock is held across `spawn`).
fn spawn_tracked(mut command: Command, waiters: &Waiters) -> std::io::Result<TrackedChild> {
    let (status_tx, status_rx) = mpsc::channel();
    let mut registered = waiters.lock().unwrap_or_else(|err| err.into_inner());
    let child = command.spawn()?;
    registered.insert(child.id(), status_tx);
    Ok(TrackedChild { child, status_rx })
}

/// Builds the command with the inherited Init environment plus the per-request
/// one. `own_group` puts it in its own process group so a cancel can take the
/// whole tree down; PTY children skip it because their `setsid()` in pre_exec
/// would fail for a group leader.
fn command_for(command: &[String], env: &Env, base_env: &Arc<Mutex<Env>>, own_group: bool) -> Command {
    let mut cmd = Command::new(&command[0]);
    cmd.args(&command[1..]).current_dir("/");
    if own_group {
        cmd.process_group(0);
    }
    {
        let base = base_env.lock().unwrap_or_else(|err| err.into_inner());
        cmd.envs(base.iter());
    }
    cmd.envs(env.iter());
    cmd
}

fn pump<R: Read + Send + 'static>(reader: Option<R>, kind: u8, sender: Sender<(u8, Vec<u8>)>) {
    let Some(reader) = reader else { return };
    thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; CHUNK];
        loop {
            match reader.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sender.send((kind, buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn kill_group(pid: u32) {
    // SAFETY: kill(2) on a process group we created.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

/// The only thread that calls `waitpid(-1)`. It dispatches the status of
/// registered children to their connection thread and silently reaps
/// everything else (orphans reparent to PID 1).
fn reap(waiters: Waiters) {
    loop {
        let mut raw: libc::c_int = 0;
        // SAFETY: waitpid(2) with a writable status pointer.
        let pid = unsafe { libc::waitpid(-1, &mut raw, 0) };
        if pid <= 0 {
            // ECHILD (nothing to wait for) or EINTR; do not spin.
            thread::sleep(Duration::from_millis(50));
            continue;
        }
        let status = decode_status(raw);
        let mut registered = waiters.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(sender) = registered.remove(&(pid as u32)) {
            let _ = sender.send(status);
        }
    }
}

fn decode_status(raw: libc::c_int) -> ExitStatus {
    if libc::WIFEXITED(raw) {
        (libc::WEXITSTATUS(raw), None)
    } else if libc::WIFSIGNALED(raw) {
        let signal = libc::WTERMSIG(raw);
        (128 + signal, Some(signal))
    } else {
        (0, None)
    }
}

// ---------------------------------------------------------------------------
// Exec
// ---------------------------------------------------------------------------

fn handle_exec(mut stream: UnixStream, req: ExecRequest, env: Arc<Mutex<Env>>, waiters: Waiters) {
    if req.command.is_empty() {
        respond_error(&mut stream, "empty command");
        return;
    }
    let mut cmd = command_for(&req.command, &req.env, &env, true);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut tracked = match spawn_tracked(cmd, &waiters) {
        Ok(tracked) => tracked,
        Err(err) => {
            respond_error(&mut stream, format!("spawn {}: {err}", req.command[0]));
            return;
        }
    };
    let pid = tracked.child.id();
    let _ = write_ctrl(&mut stream, &Response::Started { pid });

    let (frames_tx, frames_rx) = mpsc::channel::<(u8, Vec<u8>)>();
    pump(tracked.child.stdout.take(), FRAME_STDOUT, frames_tx.clone());
    pump(tracked.child.stderr.take(), FRAME_STDERR, frames_tx);

    // The node agent closes the connection on timeout or cancel; treat that
    // as "kill the process group".
    if let Ok(mut peer) = stream.try_clone() {
        thread::spawn(move || {
            let mut scratch = [0u8; 256];
            loop {
                match peer.read(&mut scratch) {
                    Ok(0) | Err(_) => {
                        kill_group(pid);
                        break;
                    }
                    Ok(_) => {}
                }
            }
        });
    }

    let mut status: Option<ExitStatus> = None;
    let mut status_at = Instant::now();
    let mut peer_gone = false;
    loop {
        if status.is_some() && status_at.elapsed() > DRAIN_GRACE {
            // Something outside the process group still holds the pipes; the
            // command itself is done, so stop waiting for it.
            kill_group(pid);
            break;
        }
        match frames_rx.recv_timeout(Duration::from_millis(200)) {
            Ok((kind, data)) => {
                if write_frame(&mut stream, kind, &data).is_err() {
                    kill_group(pid);
                    peer_gone = true;
                    break;
                }
            }
            Err(RecvTimeoutError::Timeout) => {}
            // Both pipes hit EOF: every writer has gone away.
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if status.is_none() {
            if let Ok(seen) = tracked.status_rx.try_recv() {
                status = Some(seen);
                status_at = Instant::now();
            }
        }
    }
    if peer_gone {
        return;
    }

    // Do not call Child::wait here: the reaper thread owns waitpid(-1) and
    // delivers the status through the channel below.
    let status = match status {
        Some(status) => Some(status),
        None => tracked.status_rx.recv_timeout(Duration::from_secs(2)).ok(),
    };
    let (exit_code, signal) = status.unwrap_or((-1, None));
    let _ = write_ctrl(&mut stream, &Response::Exited { exit_code, signal });
}

// ---------------------------------------------------------------------------
// Files
// ---------------------------------------------------------------------------

/// validate_path is the guest-side mirror of the node agent's check: absolute
/// paths only, no `..`, no NUL.
fn validate_path(path: &str) -> Result<(), String> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(format!("path must be absolute: {path:?}"));
    }
    if path.contains('\0') {
        return Err("path contains NUL".to_string());
    }
    if Path::new(path).components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(format!("path must not contain '..': {path:?}"));
    }
    Ok(())
}

fn handle_read_file(stream: &mut UnixStream, path: String) {
    if let Err(message) = validate_path(&path) {
        return respond_error(stream, message);
    }
    match std::fs::read(&path) {
        Ok(data) => {
            if write_frame(stream, FRAME_FILE_DATA, &data).is_err() {
                return;
            }
            let _ = write_ctrl(stream, &Response::Done);
        }
        Err(err) => respond_error(stream, format!("read {path}: {err}")),
    }
}

fn handle_write_file(stream: &mut UnixStream, req: WriteFileRequest) {
    if let Err(message) = validate_path(&req.path) {
        return respond_error(stream, message);
    }
    if req.size > MAX_WRITE_BYTES {
        return respond_error(
            stream,
            format!("write {} exceeds {} bytes", req.path, MAX_WRITE_BYTES),
        );
    }
    let mut content = Vec::with_capacity(req.size.min(1 << 20) as usize);
    while (content.len() as u64) < req.size {
        match read_frame(stream) {
            Ok((FRAME_FILE_DATA, chunk)) => content.extend_from_slice(&chunk),
            Ok((kind, _)) => {
                return respond_error(
                    stream,
                    format!("expected file data frame, got kind {kind}"),
                )
            }
            Err(_) => return,
        }
        if content.len() as u64 > req.size {
            return respond_error(stream, "more file data than declared");
        }
    }
    if let Err(err) = std::fs::write(&req.path, &content) {
        return respond_error(stream, format!("write {}: {err}", req.path));
    }
    let mode = if req.mode == 0 { 0o644 } else { req.mode };
    if let Err(err) = std::fs::set_permissions(&req.path, std::fs::Permissions::from_mode(mode)) {
        return respond_error(stream, format!("chmod {}: {err}", req.path));
    }
    let _ = write_ctrl(stream, &Response::Done);
}

fn handle_list_files(stream: &mut UnixStream, path: String, recursive: bool) {
    if let Err(message) = validate_path(&path) {
        return respond_error(stream, message);
    }
    let mut entries = Vec::new();
    if let Err(err) = walk(Path::new(&path), recursive, &mut entries) {
        return respond_error(stream, format!("list {path}: {err}"));
    }
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let _ = write_ctrl(stream, &Response::FileList { entries });
}

/// walk mirrors `find <path> -mindepth 1 [-maxdepth 1]`: the root itself is
/// never listed, symlinks are reported as files, directories are descended
/// into only when `recursive`.
fn walk(root: &Path, recursive: bool, entries: &mut Vec<FileEntry>) -> std::io::Result<()> {
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let metadata = entry.metadata()?;
        let is_dir = metadata.is_dir();
        entries.push(FileEntry {
            path: entry.path().to_string_lossy().into_owned(),
            is_dir,
            size: metadata.len(),
        });
        if recursive && is_dir {
            walk(&entry.path(), recursive, entries)?;
        }
    }
    Ok(())
}

fn handle_delete_file(stream: &mut UnixStream, path: String, recursive: bool) {
    if let Err(message) = validate_path(&path) {
        return respond_error(stream, message);
    }
    if path == "/" {
        return respond_error(stream, "refusing to delete /");
    }
    let result = match std::fs::symlink_metadata(&path) {
        Ok(metadata) if metadata.is_dir() => {
            if recursive {
                std::fs::remove_dir_all(&path)
            } else {
                std::fs::remove_dir(&path)
            }
        }
        Ok(_) => std::fs::remove_file(&path),
        // `rm -f` semantics: a missing file is not an error.
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    };
    match result {
        Ok(()) => {
            let _ = write_ctrl(stream, &Response::Done);
        }
        Err(err) => respond_error(stream, format!("delete {path}: {err}")),
    }
}

// ---------------------------------------------------------------------------
// PTY
// ---------------------------------------------------------------------------

enum PtyEvent {
    Output(Vec<u8>),
    OutputClosed,
    HostInput(Vec<u8>),
    Resize(u16, u16),
    CloseRequested,
    HostGone,
    ChildExit(ExitStatus),
}

fn handle_pty_create(
    mut stream: UnixStream,
    req: PtyCreateRequest,
    env: Arc<Mutex<Env>>,
    waiters: Waiters,
) {
    if req.command.is_empty() {
        respond_error(&mut stream, "empty command");
        return;
    }

    let master = match open_ptmx() {
        Ok(fd) => fd,
        Err(message) => return respond_error(&mut stream, message),
    };
    let slave_path = match pts_name(master) {
        Ok(path) => path,
        Err(message) => {
            // SAFETY: closing the descriptor we just opened.
            unsafe { libc::close(master) };
            return respond_error(&mut stream, message);
        }
    };
    let slave = match open_slave(&slave_path) {
        Ok(fd) => fd,
        Err(message) => {
            // SAFETY: closing the descriptor we just opened.
            unsafe { libc::close(master) };
            return respond_error(&mut stream, message);
        }
    };
    if let Err(err) = set_winsize(master, req.rows, req.cols) {
        eprintln!("envd: initial window size: {err}");
    }

    // SAFETY: both descriptors were just opened and are owned here.
    let mut master_file = unsafe { File::from_raw_fd(master) };
    let master_reader = match master_file.try_clone() {
        Ok(file) => file,
        Err(err) => {
            respond_error(&mut stream, format!("dup ptmx: {err}"));
            return;
        }
    };

    let mut cmd = command_for(&req.command, &req.env, &env, false);
    let stdin = match dup_owned(slave) {
        Ok(fd) => fd,
        Err(err) => return respond_error(&mut stream, format!("dup pts: {err}")),
    };
    let stdout = match dup_owned(slave) {
        Ok(fd) => fd,
        Err(err) => return respond_error(&mut stream, format!("dup pts: {err}")),
    };
    // SAFETY: `slave` is the original descriptor, consumed here.
    let slave_raw = slave;
    let stderr = unsafe { OwnedFd::from_raw_fd(slave) };
    cmd.stdin(Stdio::from(stdin))
        .stdout(Stdio::from(stdout))
        .stderr(Stdio::from(stderr));
    // A private copy for the child: the controlling terminal has to be set
    // up on fds 0-2 inside the forked child, and std runs pre_exec before
    // its own stdio dup2, so the closure installs the slave itself first.
    let control = match dup_owned(slave_raw) {
        Ok(fd) => fd,
        Err(err) => return respond_error(&mut stream, format!("dup pts: {err}")),
    };
    // SAFETY: runs in the forked child: make the slave fds 0-2, start a new
    // session and make the slave its controlling terminal, all before exec.
    unsafe {
        cmd.pre_exec(move || {
            let fd = control.as_raw_fd();
            for target in [libc::STDIN_FILENO, libc::STDOUT_FILENO, libc::STDERR_FILENO] {
                if libc::dup2(fd, target) < 0 {
                    return Err(std::io::Error::last_os_error());
                }
            }
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::ioctl(libc::STDIN_FILENO, libc::TIOCSCTTY, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let tracked = match spawn_tracked(cmd, &waiters) {
        Ok(tracked) => tracked,
        Err(err) => {
            respond_error(&mut stream, format!("spawn {}: {err}", req.command[0]));
            return;
        }
    };
    let pid = tracked.child.id();

    let (events_tx, events_rx) = mpsc::channel::<PtyEvent>();
    let status_rx = tracked.status_rx;
    let master_tx = events_tx.clone();

    thread::spawn(move || {
        let mut reader = master_reader;
        let mut buf = [0u8; CHUNK];
        loop {
            match reader.read(&mut buf) {
                // EIO once the last slave holder is gone.
                Ok(0) | Err(_) => {
                    let _ = master_tx.send(PtyEvent::OutputClosed);
                    break;
                }
                Ok(n) => {
                    if master_tx.send(PtyEvent::Output(buf[..n].to_vec())).is_err() {
                        break;
                    }
                }
            }
        }
    });

    if let Ok(mut reader) = stream.try_clone() {
        let host_tx = events_tx.clone();
        thread::spawn(move || loop {
            match read_frame(&mut reader) {
                Ok((FRAME_PTY_DATA, data)) => {
                    if host_tx.send(PtyEvent::HostInput(data)).is_err() {
                        break;
                    }
                }
                Ok((envd::FRAME_CTRL, payload)) => {
                    match serde_json::from_slice::<Request>(&payload) {
                        Ok(Request::PtyResize { rows, cols }) => {
                            let _ = host_tx.send(PtyEvent::Resize(rows, cols));
                        }
                        Ok(Request::PtyClose) => {
                            let _ = host_tx.send(PtyEvent::CloseRequested);
                        }
                        _ => {}
                    }
                }
                Ok(_) => {}
                Err(_) => {
                    let _ = host_tx.send(PtyEvent::HostGone);
                    break;
                }
            }
        });
    }

    thread::spawn(move || {
        if let Ok(status) = status_rx.recv() {
            let _ = events_tx.send(PtyEvent::ChildExit(status));
        }
    });

    if write_ctrl(&mut stream, &Response::PtyCreated).is_err() {
        kill_group(pid);
        return;
    }

    let mut child_status: Option<ExitStatus> = None;
    let mut exit_at = Instant::now();
    let mut master_closed = false;
    let mut closing_at: Option<Instant> = None;
    let mut host_gone = false;
    loop {
        match events_rx.recv_timeout(Duration::from_millis(100)) {
            Ok(PtyEvent::Output(data)) => {
                if write_frame(&mut stream, FRAME_PTY_DATA, &data).is_err() {
                    host_gone = true;
                    kill_group(pid);
                    closing_at.get_or_insert_with(Instant::now);
                }
            }
            Ok(PtyEvent::HostInput(data)) => {
                let _ = master_file.write_all(&data);
            }
            Ok(PtyEvent::Resize(rows, cols)) => {
                let _ = set_winsize(master_file.as_raw_fd(), rows, cols);
                // SAFETY: SIGWINCH to the process group we created.
                unsafe {
                    libc::kill(-(pid as i32), libc::SIGWINCH);
                }
            }
            Ok(PtyEvent::CloseRequested) => {
                kill_group(pid);
                closing_at.get_or_insert_with(Instant::now);
            }
            Ok(PtyEvent::HostGone) => {
                host_gone = true;
                kill_group(pid);
                closing_at.get_or_insert_with(Instant::now);
            }
            Ok(PtyEvent::OutputClosed) => master_closed = true,
            Ok(PtyEvent::ChildExit(status)) => {
                child_status = Some(status);
                exit_at = Instant::now();
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if child_status.is_some() && (master_closed || exit_at.elapsed() > PTY_DRAIN_GRACE) {
            break;
        }
        if closing_at.is_some_and(|at| at.elapsed() > Duration::from_secs(3)) {
            break;
        }
    }
    let status = child_status;
    kill_group(pid);
    if !host_gone {
        let (exit_code, signal) = status.unwrap_or((-1, None));
        let _ = write_ctrl(&mut stream, &Response::Exited { exit_code, signal });
    }
}

// SAFETY: the open(2)/dup(2)/ioctl(2) wrappers below only touch descriptors
// this process owns.
fn open_ptmx() -> Result<RawFd, String> {
    let path = CString::new("/dev/ptmx").expect("static path");
    let fd = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if fd < 0 {
        return Err(format!("open /dev/ptmx: {}", std::io::Error::last_os_error()));
    }
    unsafe {
        libc::grantpt(fd);
        if libc::unlockpt(fd) != 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(format!("unlockpt: {err}"));
        }
    }
    Ok(fd)
}

/// Resolves the slave side of a ptmx master. `/proc/self/fd/<master>` reads
/// `/dev/pts/ptmx` on current kernels, so ask the kernel for the PTY number.
fn pts_name(master: RawFd) -> Result<PathBuf, String> {
    let mut ptyno: libc::c_uint = 0;
    // SAFETY: TIOCGPTN writes an unsigned int we own.
    let rc = unsafe { libc::ioctl(master, libc::TIOCGPTN, &mut ptyno as *mut libc::c_uint) };
    if rc == 0 {
        return Ok(PathBuf::from(format!("/dev/pts/{ptyno}")));
    }
    // SAFETY: ptsname(3) returns a static buffer; copy it immediately.
    let name = unsafe { libc::ptsname(master) };
    if name.is_null() {
        return Err(format!("ptsname: {}", std::io::Error::last_os_error()));
    }
    let path = PathBuf::from(
        unsafe { std::ffi::CStr::from_ptr(name) }
            .to_string_lossy()
            .into_owned(),
    );
    if path.starts_with("/dev/pts/") {
        Ok(path)
    } else {
        Ok(PathBuf::from("/dev/pts").join(path.file_name().unwrap_or_default()))
    }
}

fn open_slave(path: &Path) -> Result<RawFd, String> {
    let c_path = path
        .to_str()
        .and_then(|p| CString::new(p).ok())
        .ok_or_else(|| "invalid pts path".to_string())?;
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if fd < 0 {
        return Err(format!(
            "open {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(fd)
}

fn dup_owned(fd: RawFd) -> std::io::Result<OwnedFd> {
    let dup = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if dup < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: `dup` is a fresh descriptor we own.
    Ok(unsafe { OwnedFd::from_raw_fd(dup) })
}

fn set_winsize(fd: RawFd, rows: u16, cols: u16) -> std::io::Result<()> {
    let size = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let rc = unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size as *const libc::winsize) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

// ---------------------------------------------------------------------------
// System setup
// ---------------------------------------------------------------------------

fn listen_vsock(port: u32) -> std::io::Result<RawFd> {
    // SAFETY: socket(2)/bind(2)/listen(2) with an initialised sockaddr_vm.
    unsafe {
        let fd = libc::socket(AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let addr = SockaddrVm {
            svm_family: AF_VSOCK as u16,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: VMADDR_CID_ANY,
            svm_zero: [0; 4],
        };
        if libc::bind(
            fd,
            &addr as *const SockaddrVm as *const libc::sockaddr,
            std::mem::size_of::<SockaddrVm>() as libc::socklen_t,
        ) < 0
        {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        if libc::listen(fd, 64) < 0 {
            let err = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }
        Ok(fd)
    }
}

fn mount_pseudo_filesystems() {
    let nosuid_noexec = (libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC) as u64;
    // Errors are expected when the kernel already mounted something (devtmpfs).
    let _ = mount("proc", "/proc", "proc", nosuid_noexec, None);
    let _ = mount("devtmpfs", "/dev", "devtmpfs", libc::MS_NOSUID as u64, None);
    let _ = mount("sysfs", "/sys", "sysfs", nosuid_noexec, None);
    let _ = mount(
        "tmpfs",
        "/tmp",
        "tmpfs",
        (libc::MS_NOSUID | libc::MS_NODEV) as u64,
        Some("mode=1777,size=64m"),
    );
    // PTYs need a devpts instance at /dev/pts for /dev/ptmx to allocate from.
    let _ = std::fs::create_dir_all("/dev/pts");
    let _ = mount(
        "devpts",
        "/dev/pts",
        "devpts",
        (libc::MS_NOSUID | libc::MS_NOEXEC) as u64,
        Some("mode=0620"),
    );
}

fn mount(source: &str, target: &str, fstype: &str, flags: u64, data: Option<&str>) -> std::io::Result<()> {
    let source = CString::new(source)?;
    let target = CString::new(target)?;
    let fstype = CString::new(fstype)?;
    let data = data.map(CString::new).transpose()?;
    // SAFETY: mount(2) with NUL-terminated strings we own.
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            flags,
            data.as_ref()
                .map_or(std::ptr::null(), |value| value.as_ptr() as *const libc::c_void),
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_exit_and_signal_status() {
        let exited = 7 << 8;
        assert_eq!(decode_status(exited), (7, None));
        let signalled = 9;
        assert_eq!(decode_status(signalled), (128 + 9, Some(9)));
    }

    #[test]
    fn sockaddr_vm_layout() {
        let addr = SockaddrVm {
            svm_family: AF_VSOCK as u16,
            svm_reserved1: 0,
            svm_port: 1024,
            svm_cid: VMADDR_CID_ANY,
            svm_zero: [0; 4],
        };
        // linux/vm_sockets.h: family, reserved, port, cid, zero[4].
        assert_eq!(std::mem::size_of::<SockaddrVm>(), 16);
        assert_eq!(addr.svm_family, 40);
    }

    #[test]
    fn path_validation_mirrors_the_node_agent() {
        assert!(validate_path("/tmp/ok.txt").is_ok());
        assert!(validate_path("/").is_ok());
        assert!(validate_path("").is_err());
        assert!(validate_path("relative/x").is_err());
        assert!(validate_path("/tmp/../etc/passwd").is_err());
        assert!(validate_path("/tmp/\0").is_err());
    }

    #[test]
    fn walk_lists_children_and_recurses() {
        let dir = std::env::temp_dir().join(format!("envd-walk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/deeper")).unwrap();
        std::fs::write(dir.join("a.txt"), b"hello").unwrap();
        std::fs::write(dir.join("sub/b.txt"), b"xy").unwrap();

        let mut flat = Vec::new();
        walk(&dir, false, &mut flat).unwrap();
        assert_eq!(flat.len(), 2, "root itself is not listed: {flat:?}");
        assert!(flat.iter().any(|e| e.path.ends_with("a.txt") && e.size == 5 && !e.is_dir));
        assert!(flat.iter().any(|e| e.path.ends_with("sub") && e.is_dir));

        let mut deep = Vec::new();
        walk(&dir, true, &mut deep).unwrap();
        assert_eq!(deep.len(), 4);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
