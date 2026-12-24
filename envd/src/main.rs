//! envd runs as PID 1 inside an Orosbox Firecracker sandbox.
//!
//! It mounts the pseudo-filesystems, listens on AF_VSOCK for the node agent,
//! applies the `Init` environment so every exec inherits it, and runs `Exec`
//! requests with streaming stdout/stderr and a real exit code. std only: one
//! thread per connection plus one reaper thread that owns `waitpid(-1)`.

use std::collections::HashMap;
use std::ffi::CString;
use std::io::Read;
use std::os::unix::io::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use envd::{
    read_ctrl, write_ctrl, write_frame, Env, ExecRequest, InitRequest, Request, Response, ENVD_PORT,
    FRAME_STDERR, FRAME_STDOUT,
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
/// stdout/stderr pipes open for this long before the process group is killed.
const DRAIN_GRACE: Duration = Duration::from_secs(5);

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
    }
}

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
    bring_up_loopback();
    eprintln!("envd: initialized with {count} env vars");
    let _ = write_ctrl(stream, &Response::InitAck);
}

fn bring_up_loopback() {
    for ip in ["/sbin/ip", "/usr/sbin/ip", "/bin/ip"] {
        if std::path::Path::new(ip).exists() {
            // The reaper thread may collect this child first; the result is
            // irrelevant, loopback is best-effort in FC-1.
            let _ = Command::new(ip).args(["link", "set", "lo", "up"]).status();
            return;
        }
    }
}

fn handle_exec(
    mut stream: UnixStream,
    req: ExecRequest,
    env: Arc<Mutex<Env>>,
    waiters: Waiters,
) {
    if req.command.is_empty() {
        let _ = write_ctrl(
            &mut stream,
            &Response::Error {
                message: "empty command".to_string(),
            },
        );
        return;
    }

    let mut command = Command::new(&req.command[0]);
    command
        .args(&req.command[1..])
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        // Own process group, so a cancel can take down the whole tree.
        .process_group(0);
    {
        let base = env.lock().unwrap_or_else(|err| err.into_inner());
        command.envs(base.iter());
    }
    command.envs(req.env.iter());

    // Register the waiter while holding the lock so the reaper cannot reap
    // the child before its pid is known here.
    let (status_tx, status_rx) = mpsc::channel();
    let mut child = {
        let mut registered = waiters.lock().unwrap_or_else(|err| err.into_inner());
        match command.spawn() {
            Ok(child) => {
                registered.insert(child.id(), status_tx);
                child
            }
            Err(err) => {
                let _ = write_ctrl(
                    &mut stream,
                    &Response::Error {
                        message: format!("spawn {}: {err}", req.command[0]),
                    },
                );
                return;
            }
        }
    };
    let pid = child.id();
    let _ = write_ctrl(&mut stream, &Response::Started { pid });

    let (frames_tx, frames_rx) = mpsc::channel::<(u8, Vec<u8>)>();
    pump(child.stdout.take(), FRAME_STDOUT, frames_tx.clone());
    pump(child.stderr.take(), FRAME_STDERR, frames_tx);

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
            kill_group(pid);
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
            if let Ok(seen) = status_rx.try_recv() {
                status = Some(seen);
                status_at = Instant::now();
            }
        }
    }
    if peer_gone {
        return;
    }

    let status = match status {
        Some(status) => Some(status),
        None => status_rx.recv_timeout(Duration::from_secs(2)).ok(),
    };
    let (exit_code, signal) = status.unwrap_or((-1, None));
    let _ = write_ctrl(
        &mut stream,
        &Response::Exited { exit_code, signal },
    );
}

fn pump<R: Read + Send + 'static>(reader: Option<R>, kind: u8, sender: Sender<(u8, Vec<u8>)>) {
    let Some(reader) = reader else { return };
    thread::spawn(move || {
        let mut reader = reader;
        let mut buf = [0u8; 32 * 1024];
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
/// registered children to their exec thread and silently reaps everything
/// else (orphans reparent to PID 1).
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
        // Build waitpid status words the way the kernel does.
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
}
