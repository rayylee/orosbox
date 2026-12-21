use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use tokio::process::Command;
use tokio::sync::Mutex as AsyncMutex;

use crate::egress::{EgressHandle, EgressManager};
use crate::pty::PtyManager;
use crate::runtime::{
    validate_path, CreateRequest, CreateResponse, ExecResult, FileEntry, PtyReadResult,
    RuntimeAdapter, RuntimeError,
};

#[derive(Clone, Copy, Debug)]
pub enum OverlayMode {
    /// Per-sandbox in-memory overlay over a shared read-only template.
    Memory,
    /// Per-sandbox directory-backed overlay over a shared read-only template.
    Dir,
    /// Copy the template rootfs per sandbox (no overlay).
    None,
}

impl OverlayMode {
    pub fn parse(value: &str) -> Result<Self, RuntimeError> {
        match value {
            "memory" => Ok(Self::Memory),
            "dir" => Ok(Self::Dir),
            "none" => Ok(Self::None),
            _ => Err(RuntimeError::Internal(format!(
                "invalid overlay mode: {value} (expected memory, dir, or none)"
            ))),
        }
    }
}

/// GVisorAdapter runs each sandbox with `runsc` (gVisor) in rootless mode
/// with networking disabled. It is the primary runtime for hosts without
/// `/dev/kvm`, and a high-density option on KVM hosts.
pub struct GVisorAdapter {
    runsc: PathBuf,
    template_dir: PathBuf,
    state_dir: PathBuf,
    runsc_root: PathBuf,
    overlay_mode: OverlayMode,
    egress: Arc<EgressManager>,
    egresses: AsyncMutex<HashMap<String, EgressHandle>>,
    pty: Arc<PtyManager>,
}

impl GVisorAdapter {
    pub fn new(
        runsc: PathBuf,
        template_dir: PathBuf,
        state_dir: PathBuf,
        overlay_mode: OverlayMode,
    ) -> Result<Self, RuntimeError> {
        std::fs::create_dir_all(&state_dir).map_err(|err| {
            RuntimeError::Internal(format!("create state dir {}: {err}", state_dir.display()))
        })?;
        let state_dir = std::fs::canonicalize(&state_dir).map_err(|err| {
            RuntimeError::Internal(format!(
                "canonicalize state dir {}: {err}",
                state_dir.display()
            ))
        })?;
        let template_dir = std::fs::canonicalize(&template_dir).map_err(|err| {
            RuntimeError::Internal(format!(
                "canonicalize template dir {}: {err}",
                template_dir.display()
            ))
        })?;
        let runsc_root = state_dir.join("runsc-root");
        std::fs::create_dir_all(&runsc_root).map_err(|err| {
            RuntimeError::Internal(format!("create runsc root {}: {err}", runsc_root.display()))
        })?;

        let pty = Arc::new(PtyManager::new(
            runsc.clone(),
            runsc_root.clone(),
            state_dir.clone(),
        ));
        Ok(Self {
            runsc,
            template_dir,
            state_dir,
            runsc_root,
            overlay_mode,
            egress: Arc::new(EgressManager::new()),
            egresses: AsyncMutex::new(HashMap::new()),
            pty,
        })
    }

    /// scan_templates returns the template IDs that have a rootfs on disk.
    pub fn scan_templates(template_dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(template_dir) {
            for entry in entries.flatten() {
                if entry.path().join("rootfs").is_dir() {
                    if let Some(name) = entry.file_name().to_str() {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }

    fn runsc_cmd(&self) -> Command {
        let mut cmd = Command::new(self.runsc.as_os_str());
        cmd.arg("--rootless")
            .arg("--root")
            .arg(self.runsc_root.as_os_str());
        cmd
    }

    fn bundle_dir(&self, sandbox_id: &str) -> PathBuf {
        self.state_dir.join(sandbox_id)
    }

    async fn run_checked(&self, args: &[&str], what: &str) -> Result<(), RuntimeError> {
        let mut cmd = self.runsc_cmd();
        cmd.args(args);
        let output = cmd
            .output()
            .await
            .map_err(|err| RuntimeError::Internal(format!("{what}: {err}")))?;
        if !output.status.success() {
            return Err(RuntimeError::Internal(format!(
                "{what} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            )));
        }
        Ok(())
    }
}

impl GVisorAdapter {
    async fn exec_raw(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        stdin: Option<&[u8]>,
        timeout: Duration,
    ) -> Result<ExecResult, RuntimeError> {
        if command.is_empty() {
            return Err(RuntimeError::Internal("empty command".to_string()));
        }

        let mut cmd = self.runsc_cmd();
        cmd.arg("exec");
        let mut keys: Vec<String> = env.keys().cloned().collect();
        keys.sort();
        for key in keys {
            cmd.arg("-env").arg(format!("{key}={}", env[&key]));
        }
        cmd.arg(sandbox_id).args(command);
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        } else {
            cmd.stdin(Stdio::null());
        }

        let mut child = cmd
            .spawn()
            .map_err(|err| RuntimeError::Internal(format!("spawn runsc exec: {err}")))?;

        if let Some(input) = stdin {
            let input = input.to_vec();
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| RuntimeError::Internal("runsc stdin unavailable".to_string()))?;
            tokio::spawn(async move {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(&input).await;
                let _ = stdin.shutdown().await;
            });
        }

        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => Ok(ExecResult {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                stdout_bytes: output.stdout,
            }),
            Ok(Err(err)) => Err(RuntimeError::Internal(format!("runsc exec: {err}"))),
            Err(_) => Err(RuntimeError::Internal("runsc exec timed out".to_string())),
        }
    }
}

#[async_trait]
impl RuntimeAdapter for GVisorAdapter {
    async fn create(&self, req: CreateRequest) -> Result<CreateResponse, RuntimeError> {
        validate_id(&req.sandbox_id)?;
        validate_id(&req.template_id)?;

        let template_rootfs = self.template_dir.join(&req.template_id).join("rootfs");
        if !template_rootfs.is_dir() {
            return Err(RuntimeError::Internal(format!(
                "template {} not found at {}",
                req.template_id,
                template_rootfs.display()
            )));
        }

        let bundle = self.bundle_dir(&req.sandbox_id);
        if bundle.exists() {
            std::fs::remove_dir_all(&bundle).map_err(|err| {
                RuntimeError::Internal(format!("clean bundle {}: {err}", bundle.display()))
            })?;
        }
        std::fs::create_dir_all(&bundle).map_err(|err| {
            RuntimeError::Internal(format!("create bundle {}: {err}", bundle.display()))
        })?;

        // With overlay enabled the template rootfs is shared read-only and
        // every sandbox gets its own writable upper layer. This avoids a
        // per-sandbox rootfs copy and keeps large templates cheap.
        let (rootfs_path, readonly, overlay_flag) = match self.overlay_mode {
            OverlayMode::None => {
                let rootfs = bundle.join("rootfs");
                let status = Command::new("cp")
                    .arg("-a")
                    .arg(&template_rootfs)
                    .arg(&rootfs)
                    .status()
                    .await
                    .map_err(|err| RuntimeError::Internal(format!("copy rootfs: {err}")))?;
                if !status.success() {
                    let _ = std::fs::remove_dir_all(&bundle);
                    return Err(RuntimeError::Internal("copy rootfs failed".to_string()));
                }
                (rootfs, true, None)
            }
            OverlayMode::Memory => (
                template_rootfs.clone(),
                false,
                Some("--overlay2=root:memory".to_string()),
            ),
            OverlayMode::Dir => {
                let overlay_dir = bundle.join("overlay");
                std::fs::create_dir_all(&overlay_dir).map_err(|err| {
                    RuntimeError::Internal(format!(
                        "create overlay dir {}: {err}",
                        overlay_dir.display()
                    ))
                })?;
                (
                    template_rootfs.clone(),
                    false,
                    Some(format!("--overlay2=root:dir={}", overlay_dir.display())),
                )
            }
        };

        let policy = req.network_policy.clone().unwrap_or_default();
        let egress = self.egress.start(&req.sandbox_id, policy).await?;
        let proxy_url = egress.proxy_url.clone();
        let netns_pid = egress.netns_pid;
        let peer_ip = egress.peer_ip;

        let spec = build_spec(&req, Some(&proxy_url), &rootfs_path, readonly);
        let config_path = bundle.join("config.json");
        let config = match serde_json::to_vec_pretty(&spec) {
            Ok(config) => config,
            Err(err) => {
                egress.stop().await;
                let _ = std::fs::remove_dir_all(&bundle);
                return Err(RuntimeError::Internal(format!("encode OCI spec: {err}")));
            }
        };
        if let Err(err) = std::fs::write(&config_path, config) {
            egress.stop().await;
            let _ = std::fs::remove_dir_all(&bundle);
            return Err(RuntimeError::Internal(format!("write OCI spec: {err}")));
        }

        // Detached start: redirect stdio so the caller does not wait on the
        // long-lived sandbox process. runsc create does not support rootless
        // mode, so `run -detach` is the rootless lifecycle entry point.
        let log_path = bundle.join("runsc.log");
        let log = match std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&log_path)
        {
            Ok(log) => log,
            Err(err) => {
                egress.stop().await;
                let _ = std::fs::remove_dir_all(&bundle);
                return Err(RuntimeError::Internal(format!("open runsc log: {err}")));
            }
        };

        let mut cmd = Command::new("nsenter");
        cmd.arg(format!("--net=/proc/{netns_pid}/ns/net"))
            .arg(self.runsc.as_os_str())
            .arg("--rootless")
            .arg("--network=host")
            .arg("--root")
            .arg(self.runsc_root.as_os_str());
        if let Some(flag) = &overlay_flag {
            cmd.arg(flag);
        }
        cmd.arg("run")
            .arg("-detach")
            .arg("--bundle")
            .arg(bundle.as_os_str())
            .arg(&req.sandbox_id)
            .stdout(Stdio::null())
            .stderr(Stdio::from(log));

        let status = match cmd.status().await {
            Ok(status) => status,
            Err(err) => {
                egress.stop().await;
                let _ = std::fs::remove_dir_all(&bundle);
                return Err(RuntimeError::Internal(format!("run runsc: {err}")));
            }
        };

        if !status.success() {
            let detail = std::fs::read_to_string(&log_path).unwrap_or_default();
            egress.stop().await;
            let _ = std::fs::remove_dir_all(&bundle);
            return Err(RuntimeError::Internal(format!(
                "runsc run failed: {status}; {detail}"
            )));
        }

        self.egresses
            .lock()
            .await
            .insert(req.sandbox_id.clone(), egress);

        tracing::info!(
            sandbox_id = %req.sandbox_id,
            template = %req.template_id,
            proxy = %proxy_url,
            "gVisor sandbox started"
        );

        Ok(CreateResponse {
            sandbox_ip: peer_ip.to_string(),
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
        self.exec_raw(sandbox_id, command, env, None, timeout).await
    }

    async fn read_file(&self, sandbox_id: &str, path: &str) -> Result<Vec<u8>, RuntimeError> {
        validate_path(path)?;
        let command = vec!["/bin/cat".to_string(), "--".to_string(), path.to_string()];
        let result = self
            .exec_raw(
                sandbox_id,
                &command,
                &HashMap::new(),
                None,
                Duration::from_secs(30),
            )
            .await?;
        if result.exit_code != 0 {
            return Err(RuntimeError::Internal(format!(
                "read {path}: {}",
                result.stderr.trim()
            )));
        }
        Ok(result.stdout_bytes)
    }

    async fn write_file(
        &self,
        sandbox_id: &str,
        path: &str,
        content: &[u8],
        mode: u32,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        let mode = if mode == 0 { 0o644 } else { mode };
        let script = "cat > \"$1\" && chmod \"$2\" \"$1\"".to_string();
        let command = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            script,
            "--".to_string(),
            path.to_string(),
            format!("{mode:o}"),
        ];
        let result = self
            .exec_raw(
                sandbox_id,
                &command,
                &HashMap::new(),
                Some(content),
                Duration::from_secs(30),
            )
            .await?;
        if result.exit_code != 0 {
            return Err(RuntimeError::Internal(format!(
                "write {path}: {}",
                result.stderr.trim()
            )));
        }
        Ok(())
    }

    async fn list_files(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<Vec<FileEntry>, RuntimeError> {
        validate_path(path)?;
        let script = if recursive {
            "find \"$1\" -mindepth 1 -exec stat -c '%F|%s|%n' {} \\;"
        } else {
            "find \"$1\" -mindepth 1 -maxdepth 1 -exec stat -c '%F|%s|%n' {} \\;"
        };
        let command = vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            script.to_string(),
            "--".to_string(),
            path.to_string(),
        ];
        let result = self
            .exec_raw(
                sandbox_id,
                &command,
                &HashMap::new(),
                None,
                Duration::from_secs(30),
            )
            .await?;
        if result.exit_code != 0 {
            return Err(RuntimeError::Internal(format!(
                "list {path}: {}",
                result.stderr.trim()
            )));
        }
        let stdout = String::from_utf8_lossy(&result.stdout_bytes);
        let mut entries = Vec::new();
        for line in stdout.lines() {
            let mut parts = line.splitn(3, '|');
            let kind = parts.next().unwrap_or("");
            let size = parts.next().unwrap_or("0");
            let entry_path = parts.next().unwrap_or("");
            entries.push(FileEntry {
                path: entry_path.to_string(),
                is_dir: kind == "directory",
                size: size.parse().unwrap_or(0),
            });
        }
        Ok(entries)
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
        let flag = if recursive { "-rf" } else { "-f" };
        let command = vec![
            "/bin/rm".to_string(),
            flag.to_string(),
            "--".to_string(),
            path.to_string(),
        ];
        let result = self
            .exec_raw(
                sandbox_id,
                &command,
                &HashMap::new(),
                None,
                Duration::from_secs(30),
            )
            .await?;
        if result.exit_code != 0 {
            return Err(RuntimeError::Internal(format!(
                "delete {path}: {}",
                result.stderr.trim()
            )));
        }
        Ok(())
    }

    async fn pty_create(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        rows: u16,
        cols: u16,
    ) -> Result<String, RuntimeError> {
        self.pty.create(sandbox_id, command, env, rows, cols).await
    }

    async fn pty_read(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError> {
        self.pty.read(sandbox_id, pty_id, timeout).await
    }

    async fn pty_write(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        data: &[u8],
    ) -> Result<(), RuntimeError> {
        self.pty.write(sandbox_id, pty_id, data).await
    }

    async fn pty_resize(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), RuntimeError> {
        self.pty.resize(sandbox_id, pty_id, rows, cols).await
    }

    async fn pty_close(&self, sandbox_id: &str, pty_id: &str) -> Result<(), RuntimeError> {
        self.pty.close(sandbox_id, pty_id).await
    }

    async fn wait_exit(&self, sandbox_id: &str) -> Result<i32, RuntimeError> {
        let mut cmd = self.runsc_cmd();
        cmd.arg("wait").arg(sandbox_id);
        let output = cmd
            .output()
            .await
            .map_err(|err| RuntimeError::Internal(format!("runsc wait: {err}")))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(RuntimeError::Internal(format!(
                "runsc wait failed: {stderr}"
            )));
        }

        // The sandbox process tree is gone, so its netns/veth can go too.
        if let Some(handle) = self.egresses.lock().await.remove(sandbox_id) {
            handle.stop().await;
        }

        let stdout = String::from_utf8_lossy(&output.stdout);
        for line in stdout.lines().rev() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                if let Some(code) = value.get("exitStatus").and_then(|v| v.as_i64()) {
                    return Ok(code as i32);
                }
            }
        }
        Ok(0)
    }

    async fn pause(&self, sandbox_id: &str) -> Result<(), RuntimeError> {
        self.run_checked(&["pause", sandbox_id], "pause").await
    }

    async fn resume(&self, sandbox_id: &str) -> Result<(), RuntimeError> {
        self.run_checked(&["resume", sandbox_id], "resume").await
    }

    async fn delete(&self, sandbox_id: &str) -> Result<(), RuntimeError> {
        self.pty.close_sandbox(sandbox_id).await;
        let mut cmd = self.runsc_cmd();
        cmd.arg("delete").arg("-force").arg(sandbox_id);
        let output = cmd
            .output()
            .await
            .map_err(|err| RuntimeError::Internal(format!("runsc delete: {err}")))?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !stderr.contains("does not exist") && !stderr.contains("not found") {
                tracing::warn!(sandbox = %sandbox_id, error = %stderr, "runsc delete failed");
                return Err(RuntimeError::Internal(format!(
                    "runsc delete failed: {stderr}"
                )));
            }
        }

        if let Some(handle) = self.egresses.lock().await.remove(sandbox_id) {
            handle.stop().await;
        }

        // Only remove the bundle when the runtime state is gone (or was
        // already gone), so a failed delete can be retried.
        let _ = std::fs::remove_dir_all(self.bundle_dir(sandbox_id));
        Ok(())
    }
}

fn validate_id(id: &str) -> Result<(), RuntimeError> {
    let valid = !id.is_empty()
        && id != "."
        && id != ".."
        && id.len() <= 64
        && id
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.');
    if valid {
        Ok(())
    } else {
        Err(RuntimeError::Internal(format!("invalid id: {id:?}")))
    }
}

fn build_spec(
    req: &CreateRequest,
    proxy_url: Option<&str>,
    rootfs_path: &Path,
    readonly: bool,
) -> OciSpec {
    let mut env = vec![
        "PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".to_string(),
        "HOME=/root".to_string(),
    ];
    for (key, value) in &req.env {
        env.push(format!("{key}={value}"));
    }
    if let Some(proxy) = proxy_url {
        for key in ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy"] {
            env.push(format!("{key}={proxy}"));
        }
        env.push("NO_PROXY=127.0.0.1,localhost".to_string());
        env.push("no_proxy=127.0.0.1,localhost".to_string());
    }

    let args = if req.command.is_empty() {
        vec![
            "/bin/sh".to_string(),
            "-c".to_string(),
            "while true; do sleep 3600; done".to_string(),
        ]
    } else {
        req.command.clone()
    };

    OciSpec {
        oci_version: "1.2.0".to_string(),
        process: OciProcess {
            terminal: false,
            user: OciUser { uid: 0, gid: 0 },
            args,
            env,
            cwd: "/".to_string(),
        },
        root: OciRoot {
            path: rootfs_path.to_string_lossy().to_string(),
            readonly,
        },
        hostname: req.sandbox_id.clone(),
        mounts: vec![
            OciMount {
                destination: "/proc".to_string(),
                typ: "proc".to_string(),
                source: "proc".to_string(),
            },
            OciMount {
                destination: "/dev".to_string(),
                typ: "tmpfs".to_string(),
                source: "tmpfs".to_string(),
            },
            OciMount {
                destination: "/sys".to_string(),
                typ: "sysfs".to_string(),
                source: "sysfs".to_string(),
            },
            OciMount {
                destination: "/tmp".to_string(),
                typ: "tmpfs".to_string(),
                source: "tmpfs".to_string(),
            },
        ],
        linux: OciLinux {
            namespaces: vec![
                OciNamespace {
                    typ: "pid".to_string(),
                },
                OciNamespace {
                    typ: "ipc".to_string(),
                },
                OciNamespace {
                    typ: "uts".to_string(),
                },
                OciNamespace {
                    typ: "mount".to_string(),
                },
            ],
        },
    }
}

#[derive(Serialize)]
struct OciSpec {
    #[serde(rename = "ociVersion")]
    oci_version: String,
    process: OciProcess,
    root: OciRoot,
    hostname: String,
    mounts: Vec<OciMount>,
    linux: OciLinux,
}

#[derive(Serialize)]
struct OciProcess {
    terminal: bool,
    user: OciUser,
    args: Vec<String>,
    env: Vec<String>,
    cwd: String,
}

#[derive(Serialize)]
struct OciUser {
    uid: u32,
    gid: u32,
}

#[derive(Serialize)]
struct OciRoot {
    path: String,
    readonly: bool,
}

#[derive(Serialize)]
struct OciMount {
    destination: String,
    #[serde(rename = "type")]
    typ: String,
    source: String,
}

#[derive(Serialize)]
struct OciLinux {
    namespaces: Vec<OciNamespace>,
}

#[derive(Serialize)]
struct OciNamespace {
    #[serde(rename = "type")]
    typ: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_templates_finds_rootfs() {
        let dir = std::env::temp_dir().join(format!("orosbox-scan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("alpine/rootfs")).unwrap();
        std::fs::create_dir_all(dir.join("empty")).unwrap();

        let templates = GVisorAdapter::scan_templates(&dir);
        assert_eq!(templates, vec!["alpine".to_string()]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_path_traversal() {
        assert!(validate_id("..").is_err());
        assert!(validate_id(".").is_err());
        assert!(validate_id("alpine").is_ok());
        assert!(validate_id("python-3.12").is_ok());
    }
}
