use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io::{IoSliceMut, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags};
use tokio::io::unix::AsyncFd;
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use uuid::Uuid;

use crate::runtime::{PtyReadResult, RuntimeError};

pub struct PtySession {
    sandbox_id: String,
    runsc: PathBuf,
    runsc_root: PathBuf,
    fd: Arc<AsyncFd<File>>,
    /// Host PID of the detached `runsc exec` child, killed on close.
    pid: AtomicI32,
    /// Sandbox-internal PID of the exec'd process, used for `runsc kill`.
    internal_pid: AtomicI32,
    /// Set once the exit code has been published (or the waiter gave up).
    wait_done: Arc<AtomicBool>,
    buffer: Arc<Mutex<VecDeque<Vec<u8>>>>,
    notify: Arc<Notify>,
    closed: Arc<AtomicBool>,
    exit_code: Arc<AtomicI32>,
}

pub struct PtyManager {
    runsc: PathBuf,
    runsc_root: PathBuf,
    state_dir: PathBuf,
    sessions: AsyncMutex<HashMap<String, Arc<PtySession>>>,
}

impl PtyManager {
    pub fn new(runsc: PathBuf, runsc_root: PathBuf, state_dir: PathBuf) -> Self {
        Self {
            runsc,
            runsc_root,
            state_dir,
            sessions: AsyncMutex::new(HashMap::new()),
        }
    }

    pub async fn create(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        rows: u16,
        cols: u16,
    ) -> Result<String, RuntimeError> {
        if command.is_empty() {
            return Err(RuntimeError::Internal("PTY command is empty".to_string()));
        }

        let pty_id = format!("pty-{}", Uuid::new_v4());
        let dir = self.state_dir.join(sandbox_id);
        std::fs::create_dir_all(&dir)
            .map_err(|err| RuntimeError::Internal(format!("create PTY dir: {err}")))?;
        // Unix socket paths are limited to SUN_LEN (108 bytes); a state dir
        // with a long prefix plus a sandbox UUID can exceed it, so bind the
        // console socket in a short temp path instead.
        let socket_path = std::env::temp_dir().join(format!("orosbox-{pty_id}.sock"));
        let pid_path = dir.join(format!("{pty_id}.pid"));
        let internal_pid_path = dir.join(format!("{pty_id}.ipid"));
        let _ = std::fs::remove_file(&socket_path);
        let _ = std::fs::remove_file(&pid_path);
        let _ = std::fs::remove_file(&internal_pid_path);
        let listener = UnixListener::bind(&socket_path)
            .map_err(|err| RuntimeError::Internal(format!("bind PTY socket: {err}")))?;

        // runsc only wires the console socket in detach mode: the re-executed
        // child creates the PTY pair, dials the socket, and sends the master fd.
        let mut cmd = Command::new(&self.runsc);
        cmd.arg("--rootless")
            .arg("--root")
            .arg(&self.runsc_root)
            .arg("exec")
            .arg("-detach")
            .arg("-console-socket")
            .arg(&socket_path)
            .arg("-pid-file")
            .arg(&pid_path)
            .arg("-internal-pid-file")
            .arg(&internal_pid_path);
        let mut keys: Vec<String> = env.keys().cloned().collect();
        keys.sort();
        for key in keys {
            cmd.arg("-env").arg(format!("{key}={}", env[&key]));
        }
        cmd.arg(sandbox_id).args(command);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|err| RuntimeError::Internal(format!("spawn PTY: {err}")))?;

        let accepted = tokio::time::timeout(Duration::from_secs(10), listener.accept()).await;
        let (stream, _) = match accepted {
            Ok(Ok(pair)) => pair,
            Ok(Err(err)) => {
                let _ = child.start_kill();
                let _ = std::fs::remove_file(&socket_path);
                return Err(RuntimeError::Internal(format!("accept PTY socket: {err}")));
            }
            Err(_) => {
                let _ = child.start_kill();
                let _ = std::fs::remove_file(&socket_path);
                return Err(RuntimeError::Internal(
                    "PTY socket accept timed out".to_string(),
                ));
            }
        };
        let _ = std::fs::remove_file(&socket_path);

        let fd = tokio::task::spawn_blocking(move || -> Result<i32, RuntimeError> {
            let std_stream = stream
                .into_std()
                .map_err(|err| RuntimeError::Internal(format!("PTY stream: {err}")))?;
            std_stream
                .set_nonblocking(false)
                .map_err(|err| RuntimeError::Internal(format!("PTY blocking: {err}")))?;
            let mut buf = [0u8; 1];
            let mut iov = [IoSliceMut::new(&mut buf)];
            let mut cmsgspace = nix::cmsg_space!([std::os::unix::io::RawFd; 1]);
            let msg = recvmsg::<()>(
                std_stream.as_raw_fd(),
                &mut iov,
                Some(&mut cmsgspace),
                MsgFlags::empty(),
            )
            .map_err(|err| RuntimeError::Internal(format!("recvmsg PTY fd: {err}")))?;
            for cmsg in msg
                .cmsgs()
                .map_err(|err| RuntimeError::Internal(format!("PTY cmsgs: {err}")))?
            {
                if let ControlMessageOwned::ScmRights(fds) = cmsg {
                    if let Some(fd) = fds.first() {
                        set_nonblocking(*fd)?;
                        tracing::debug!(fd = *fd, "PTY received master fd");
                        return Ok(*fd);
                    }
                }
            }
            Err(RuntimeError::Internal(
                "PTY console socket sent no fd".to_string(),
            ))
        })
        .await
        .map_err(|err| RuntimeError::Internal(format!("PTY fd task: {err}")))??;

        // The detached parent exits once the exec child is running; its pid
        // file then holds the child's host pid.
        let waited = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        match waited {
            Ok(Ok(status)) if status.success() => {}
            Ok(Ok(status)) => {
                kill_pid_file(&pid_path);
                return Err(RuntimeError::Internal(format!(
                    "runsc exec exited with {status}"
                )));
            }
            Ok(Err(err)) => {
                kill_pid_file(&pid_path);
                return Err(RuntimeError::Internal(format!("wait PTY exec: {err}")));
            }
            Err(_) => {
                let _ = child.start_kill();
                kill_pid_file(&pid_path);
                return Err(RuntimeError::Internal(
                    "runsc exec did not exit".to_string(),
                ));
            }
        }
        let pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|raw| raw.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let _ = std::fs::remove_file(&pid_path);
        let internal_pid = std::fs::read_to_string(&internal_pid_path)
            .ok()
            .and_then(|raw| raw.trim().parse::<i32>().ok())
            .unwrap_or(-1);
        let _ = std::fs::remove_file(&internal_pid_path);

        // SAFETY: runsc sent us a fresh master fd over SCM_RIGHTS.
        let file = unsafe { File::from_raw_fd(fd) };
        // SAFETY: set_nonblocking put the master fd into non-blocking mode before registration.
        let async_fd = unsafe { AsyncFd::register(file) }
            .map_err(|err| RuntimeError::Internal(format!("PTY AsyncFd: {err}")))?;
        set_winsize(&async_fd, rows, cols)?;

        let wait_done = Arc::new(AtomicBool::new(false));
        let session = Arc::new(PtySession {
            sandbox_id: sandbox_id.to_string(),
            runsc: self.runsc.clone(),
            runsc_root: self.runsc_root.clone(),
            fd: Arc::new(async_fd),
            pid: AtomicI32::new(pid),
            internal_pid: AtomicI32::new(internal_pid),
            buffer: Arc::new(Mutex::new(VecDeque::new())),
            notify: Arc::new(Notify::new()),
            closed: Arc::new(AtomicBool::new(false)),
            exit_code: Arc::new(AtomicI32::new(-1)),
            wait_done: wait_done.clone(),
        });
        if pid > 0 {
            spawn_waiter(session.clone(), pid);
        } else {
            wait_done.store(true, Ordering::SeqCst);
        }
        spawn_reader(session.clone());
        self.sessions.lock().await.insert(pty_id.clone(), session);
        Ok(pty_id)
    }

    async fn get(&self, sandbox_id: &str, pty_id: &str) -> Result<Arc<PtySession>, RuntimeError> {
        let session = self
            .sessions
            .lock()
            .await
            .get(pty_id)
            .cloned()
            .ok_or_else(|| RuntimeError::Internal(format!("PTY not found: {pty_id}")))?;
        if session.sandbox_id != sandbox_id {
            return Err(RuntimeError::Internal(format!(
                "PTY {pty_id} does not belong to sandbox {sandbox_id}"
            )));
        }
        Ok(session)
    }

    pub async fn read(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError> {
        let session = self.get(sandbox_id, pty_id).await?;
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(chunk) = session.buffer.lock().ok().and_then(|mut b| b.pop_front()) {
                return Ok(PtyReadResult {
                    data: chunk,
                    closed: false,
                    exit_code: 0,
                });
            }
            if session.closed.load(Ordering::SeqCst) {
                return Ok(PtyReadResult {
                    data: Vec::new(),
                    closed: true,
                    exit_code: session.exit_code.load(Ordering::SeqCst),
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
            let _ = tokio::time::timeout(remaining, session.notify.notified()).await;
        }
    }

    pub async fn write(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        data: &[u8],
    ) -> Result<(), RuntimeError> {
        let session = self.get(sandbox_id, pty_id).await?;
        tracing::debug!(
            fd = session.fd.get_ref().as_raw_fd(),
            len = data.len(),
            "PTY writing to master"
        );
        let mut offset = 0;
        while offset < data.len() {
            let mut guard = session
                .fd
                .writable()
                .await
                .map_err(|err| RuntimeError::Internal(format!("PTY writable: {err}")))?;
            match guard.try_io(|inner| inner.get_ref().write(&data[offset..])) {
                Ok(Ok(0)) => {
                    return Err(RuntimeError::Internal("PTY write returned 0".to_string()))
                }
                Ok(Ok(n)) => offset += n,
                Ok(Err(err)) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Ok(Err(err)) => return Err(RuntimeError::Internal(format!("PTY write: {err}"))),
                Err(_) => continue,
            }
        }
        Ok(())
    }

    pub async fn resize(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), RuntimeError> {
        let session = self.get(sandbox_id, pty_id).await?;
        set_winsize(&session.fd, rows, cols)
    }

    /// close_sandbox kills every PTY that belongs to a sandbox, used when the
    /// sandbox itself is deleted.
    pub async fn close_sandbox(&self, sandbox_id: &str) {
        let mut sessions = self.sessions.lock().await;
        let ids: Vec<String> = sessions
            .iter()
            .filter(|(_, session)| session.sandbox_id == sandbox_id)
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Some(session) = sessions.remove(&id) {
                terminate(&session).await;
            }
        }
    }

    pub async fn close(&self, sandbox_id: &str, pty_id: &str) -> Result<(), RuntimeError> {
        let session = {
            let mut sessions = self.sessions.lock().await;
            let session = sessions.get(pty_id).cloned();
            match session {
                Some(session) if session.sandbox_id == sandbox_id => sessions.remove(pty_id),
                Some(_) => {
                    return Err(RuntimeError::Internal(format!(
                        "PTY {pty_id} does not belong to sandbox {sandbox_id}"
                    )))
                }
                None => return Err(RuntimeError::Internal(format!("PTY not found: {pty_id}"))),
            }
        };
        if let Some(session) = session {
            terminate(&session).await;
        }
        Ok(())
    }
}

async fn terminate(session: &Arc<PtySession>) {
    session.closed.store(true, Ordering::SeqCst);
    session.notify.notify_waiters();

    // Kill the sandbox-internal process first: killing only the host
    // `runsc-exec` helper leaves the process running inside the sandbox.
    let internal_pid = session.internal_pid.load(Ordering::SeqCst);
    if internal_pid > 0 {
        let mut cmd = Command::new(&session.runsc);
        cmd.arg("--rootless")
            .arg("--root")
            .arg(&session.runsc_root)
            .arg("kill")
            .arg("-pid")
            .arg(internal_pid.to_string())
            .arg(&session.sandbox_id)
            .arg("KILL")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let _ = tokio::time::timeout(Duration::from_secs(5), cmd.status()).await;
    }

    let pid = session.pid.load(Ordering::SeqCst);
    if pid > 0 {
        // SAFETY: kill(2) only sends a signal to a pid we own.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

fn kill_pid_file(path: &std::path::Path) {
    if let Ok(pid) = std::fs::read_to_string(path) {
        if let Ok(pid) = pid.trim().parse::<i32>() {
            if pid > 0 {
                // SAFETY: kill(2) only sends a signal to a pid we own.
                unsafe {
                    libc::kill(pid, libc::SIGKILL);
                }
            }
        }
    }
}

fn set_nonblocking(fd: std::os::fd::RawFd) -> Result<(), RuntimeError> {
    // SAFETY: fcntl with F_GETFL/F_SETFL only touches the open file description flags.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0 {
            return Err(RuntimeError::Internal(format!(
                "set PTY nonblocking: {}",
                std::io::Error::last_os_error()
            )));
        }
    }
    Ok(())
}

fn set_winsize(fd: &AsyncFd<File>, rows: u16, cols: u16) -> Result<(), RuntimeError> {
    let winsize = libc::winsize {
        ws_row: rows,
        ws_col: cols,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: TIOCSWINSZ takes a pointer to a valid winsize struct.
    let result = unsafe { libc::ioctl(fd.get_ref().as_raw_fd(), libc::TIOCSWINSZ, &winsize) };
    if result != 0 {
        return Err(RuntimeError::Internal(format!(
            "TIOCSWINSZ failed: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(())
}

/// DSR is the ANSI "cursor position report" query. Line editors like ash send
/// it on startup and block until the terminal answers, so the PTY master
/// answers on their behalf and strips the query from the delivered output.
const DSR_QUERY: &[u8] = b"\x1b[6n";
const DSR_RESPONSE: &[u8] = b"\x1b[1;1R";

fn partial_query_len(data: &[u8]) -> usize {
    for len in (1..DSR_QUERY.len().min(data.len())).rev() {
        if data[data.len() - len..] == DSR_QUERY[..len] {
            return len;
        }
    }
    0
}

fn spawn_reader(session: Arc<PtySession>) {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        let mut carry: Vec<u8> = Vec::new();
        loop {
            let mut guard = match session.fd.readable().await {
                Ok(guard) => guard,
                Err(err) => {
                    tracing::debug!(error = %err, "PTY readable failed");
                    break;
                }
            };
            match guard.try_io(|inner| inner.get_ref().read(&mut buf)) {
                Ok(Ok(0)) => break,
                Ok(Ok(n)) => {
                    carry.extend_from_slice(&buf[..n]);
                    while let Some(pos) = carry
                        .windows(DSR_QUERY.len())
                        .position(|window| window == DSR_QUERY)
                    {
                        let head = carry[..pos].to_vec();
                        if !head.is_empty() {
                            push_chunk(&session, head);
                        }
                        carry.drain(..pos + DSR_QUERY.len());
                        let _ = session.fd.get_ref().write(DSR_RESPONSE);
                    }
                    let keep = partial_query_len(&carry);
                    let deliver = carry.len() - keep;
                    if deliver > 0 {
                        let chunk = carry[..deliver].to_vec();
                        carry.drain(..deliver);
                        push_chunk(&session, chunk);
                    }
                }
                Ok(Err(err)) if err.kind() == std::io::ErrorKind::WouldBlock => continue,
                Ok(Err(err)) => {
                    tracing::debug!(error = %err, "PTY read failed");
                    break;
                }
                Err(_) => continue,
            }
        }
        // Give the wait task a chance to publish the real exit code.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !session.wait_done.load(Ordering::SeqCst) && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        session.closed.store(true, Ordering::SeqCst);
        session.notify.notify_waiters();
    });
}

/// spawn_waiter reaps the detached `runsc-exec` child and publishes the
/// sandbox process exit code. The node agent is a child subreaper, so the
/// child is reparented to us when its `runsc exec` parent exits.
fn spawn_waiter(session: Arc<PtySession>, host_pid: i32) {
    tokio::task::spawn_blocking(move || {
        let mut status: libc::c_int = 0;
        loop {
            let result = unsafe { libc::waitpid(host_pid, &mut status, 0) };
            if result == host_pid {
                if libc::WIFEXITED(status) {
                    session
                        .exit_code
                        .store(libc::WEXITSTATUS(status), Ordering::SeqCst);
                }
                break;
            }
            if result < 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            tracing::debug!(
                pid = host_pid,
                error = %std::io::Error::last_os_error(),
                "PTY waitpid failed"
            );
            break;
        }
        session.wait_done.store(true, Ordering::SeqCst);
        session.notify.notify_waiters();
    });
}

fn push_chunk(session: &Arc<PtySession>, chunk: Vec<u8>) {
    if let Ok(mut buffer) = session.buffer.lock() {
        buffer.push_back(chunk);
    }
    session.notify.notify_waiters();
}
