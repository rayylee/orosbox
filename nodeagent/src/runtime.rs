use async_trait::async_trait;
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug)]
pub enum RuntimeError {
    Internal(String),
}

impl fmt::Display for RuntimeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RuntimeError::Internal(msg) => write!(f, "runtime error: {msg}"),
        }
    }
}

impl std::error::Error for RuntimeError {}

impl From<std::io::Error> for RuntimeError {
    fn from(err: std::io::Error) -> Self {
        RuntimeError::Internal(err.to_string())
    }
}

#[derive(Debug)]
pub struct CreateRequest {
    pub sandbox_id: String,
    pub template_id: String,
    pub cpu_millicores: u32,
    pub memory_mb: u64,
    pub env: HashMap<String, String>,
    pub command: Vec<String>,
    pub network_policy: Option<crate::egress::Policy>,
}

#[derive(Debug, Clone)]
pub struct CreateResponse {
    pub sandbox_ip: String,
    pub proxy_url: Option<String>,
}

#[derive(Debug, Clone)]
pub struct ExecResult {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
}

#[derive(Debug, Clone)]
pub struct PtyReadResult {
    pub data: Vec<u8>,
    pub closed: bool,
    pub exit_code: i32,
}

pub(crate) fn validate_path(path: &str) -> Result<(), RuntimeError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(RuntimeError::Internal("path must be absolute".to_string()));
    }
    if path.len() > 4096 {
        return Err(RuntimeError::Internal("path too long".to_string()));
    }
    if path.contains('\0') || path.contains('\n') || path.contains('|') {
        return Err(RuntimeError::Internal(
            "path contains unsupported characters".to_string(),
        ));
    }
    for component in path.split('/') {
        if component == ".." {
            return Err(RuntimeError::Internal(
                "path traversal is not allowed".to_string(),
            ));
        }
    }
    Ok(())
}

/// validate_id rejects anything that could escape a path built from an id.
pub(crate) fn validate_id(id: &str) -> Result<(), RuntimeError> {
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

#[async_trait]
pub trait RuntimeAdapter: Send + Sync {
    async fn create(&self, req: CreateRequest) -> Result<CreateResponse, RuntimeError>;
    async fn exec(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        timeout: Duration,
    ) -> Result<ExecResult, RuntimeError>;
    async fn pause(&self, sandbox_id: &str) -> Result<(), RuntimeError>;
    async fn resume(&self, sandbox_id: &str) -> Result<(), RuntimeError>;
    async fn delete(&self, sandbox_id: &str) -> Result<(), RuntimeError>;
    async fn read_file(&self, sandbox_id: &str, path: &str) -> Result<Vec<u8>, RuntimeError>;
    async fn write_file(
        &self,
        sandbox_id: &str,
        path: &str,
        content: &[u8],
        mode: u32,
    ) -> Result<(), RuntimeError>;
    async fn list_files(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<Vec<FileEntry>, RuntimeError>;
    async fn delete_file(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<(), RuntimeError>;
    /// wait_exit resolves once the sandbox's init process exits and returns
    /// its exit code. Runtimes that cannot observe process exit return an
    /// error immediately.
    async fn wait_exit(&self, _sandbox_id: &str) -> Result<i32, RuntimeError> {
        Err(RuntimeError::Internal(
            "exit monitoring is not supported by this runtime".to_string(),
        ))
    }
    async fn pty_create(
        &self,
        sandbox_id: &str,
        command: &[String],
        env: &HashMap<String, String>,
        rows: u16,
        cols: u16,
    ) -> Result<String, RuntimeError>;
    async fn pty_read(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError>;
    async fn pty_write(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        data: &[u8],
    ) -> Result<(), RuntimeError>;
    async fn pty_resize(
        &self,
        sandbox_id: &str,
        pty_id: &str,
        rows: u16,
        cols: u16,
    ) -> Result<(), RuntimeError>;
    async fn pty_close(&self, sandbox_id: &str, pty_id: &str) -> Result<(), RuntimeError>;
}

/// MockRuntime is the default adapter. It never touches the host and is safe
/// to run anywhere; it exists to exercise the control/data-plane contract.
pub struct MockRuntime {
    files: Mutex<HashMap<String, Vec<u8>>>,
}

impl MockRuntime {
    pub fn new() -> Self {
        Self {
            files: Mutex::new(HashMap::new()),
        }
    }

    fn key(sandbox_id: &str, path: &str) -> String {
        format!("{sandbox_id}\0{path}")
    }
}

impl Default for MockRuntime {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl RuntimeAdapter for MockRuntime {
    async fn create(&self, req: CreateRequest) -> Result<CreateResponse, RuntimeError> {
        tracing::debug!(
            sandbox_id = %req.sandbox_id,
            template_id = %req.template_id,
            cpu = req.cpu_millicores,
            memory = req.memory_mb,
            env = ?req.env,
            command = ?req.command,
            "mock create"
        );
        Ok(CreateResponse {
            sandbox_ip: "127.0.0.1".to_string(),
            proxy_url: None,
        })
    }

    async fn exec(
        &self,
        _sandbox_id: &str,
        command: &[String],
        _env: &HashMap<String, String>,
        _timeout: Duration,
    ) -> Result<ExecResult, RuntimeError> {
        let stdout = format!("mock exec: {}\n", command.join(" "));
        Ok(ExecResult {
            exit_code: 0,
            stdout_bytes: stdout.clone().into_bytes(),
            stdout,
            stderr: String::new(),
        })
    }

    async fn pause(&self, _sandbox_id: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn resume(&self, _sandbox_id: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn delete(&self, _sandbox_id: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn read_file(&self, sandbox_id: &str, path: &str) -> Result<Vec<u8>, RuntimeError> {
        validate_path(path)?;
        let files = self
            .files
            .lock()
            .map_err(|_| RuntimeError::Internal("file lock".to_string()))?;
        files
            .get(&Self::key(sandbox_id, path))
            .cloned()
            .ok_or_else(|| RuntimeError::Internal(format!("no such file: {path}")))
    }

    async fn write_file(
        &self,
        sandbox_id: &str,
        path: &str,
        content: &[u8],
        _mode: u32,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        let mut files = self
            .files
            .lock()
            .map_err(|_| RuntimeError::Internal("file lock".to_string()))?;
        files.insert(Self::key(sandbox_id, path), content.to_vec());
        Ok(())
    }

    async fn list_files(
        &self,
        sandbox_id: &str,
        path: &str,
        recursive: bool,
    ) -> Result<Vec<FileEntry>, RuntimeError> {
        validate_path(path)?;
        let prefix = Self::key(sandbox_id, path.trim_end_matches('/'));
        let files = self
            .files
            .lock()
            .map_err(|_| RuntimeError::Internal("file lock".to_string()))?;
        let mut out = Vec::new();
        for (key, content) in files.iter() {
            if !key.starts_with(&prefix) {
                continue;
            }
            let rest = &key[prefix.len()..];
            if rest.is_empty() {
                continue;
            }
            let rest = rest.trim_start_matches('/');
            if rest.is_empty() {
                continue;
            }
            if !recursive && rest.contains('/') {
                continue;
            }
            out.push(FileEntry {
                path: format!("{}/{}", path.trim_end_matches('/'), rest),
                is_dir: false,
                size: content.len() as u64,
            });
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    async fn delete_file(
        &self,
        sandbox_id: &str,
        path: &str,
        _recursive: bool,
    ) -> Result<(), RuntimeError> {
        validate_path(path)?;
        let mut files = self
            .files
            .lock()
            .map_err(|_| RuntimeError::Internal("file lock".to_string()))?;
        files
            .remove(&Self::key(sandbox_id, path))
            .map(|_| ())
            .ok_or_else(|| RuntimeError::Internal(format!("no such file: {path}")))
    }

    /// wait_exit resolves once the sandbox's init process exits and returns
    /// its exit code. Runtimes that cannot observe process exit return an
    /// error immediately.
    async fn wait_exit(&self, _sandbox_id: &str) -> Result<i32, RuntimeError> {
        Err(RuntimeError::Internal(
            "exit monitoring is not supported by this runtime".to_string(),
        ))
    }
    async fn pty_create(
        &self,
        _sandbox_id: &str,
        _command: &[String],
        _env: &HashMap<String, String>,
        _rows: u16,
        _cols: u16,
    ) -> Result<String, RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by mock runtime".to_string(),
        ))
    }

    async fn pty_read(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by mock runtime".to_string(),
        ))
    }

    async fn pty_write(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _data: &[u8],
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by mock runtime".to_string(),
        ))
    }

    async fn pty_resize(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _rows: u16,
        _cols: u16,
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by mock runtime".to_string(),
        ))
    }

    async fn pty_close(&self, _sandbox_id: &str, _pty_id: &str) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by mock runtime".to_string(),
        ))
    }
}

/// HostRuntime is an opt-in development adapter that runs the command on the
/// host. It is not a security boundary and must never be used in production.
pub struct HostRuntime;

#[async_trait]
impl RuntimeAdapter for HostRuntime {
    async fn create(&self, req: CreateRequest) -> Result<CreateResponse, RuntimeError> {
        tracing::debug!(
            sandbox_id = %req.sandbox_id,
            template_id = %req.template_id,
            "host create"
        );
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

        let mut cmd = tokio::process::Command::new(&command[0]);
        cmd.args(&command[1..]);
        for (key, value) in env {
            cmd.env(key, value);
        }

        let output = tokio::time::timeout(timeout, cmd.output())
            .await
            .map_err(|_| RuntimeError::Internal("exec timed out".to_string()))?
            .map_err(|err| RuntimeError::Internal(err.to_string()))?;

        tracing::debug!(sandbox = %sandbox_id, exit = ?output.status.code(), "host exec finished");

        Ok(ExecResult {
            exit_code: output.status.code().unwrap_or(-1),
            stdout: String::from_utf8_lossy(&output.stdout).to_string(),
            stderr: String::from_utf8_lossy(&output.stderr).to_string(),
            stdout_bytes: output.stdout,
        })
    }

    async fn pause(&self, _sandbox_id: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn resume(&self, _sandbox_id: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn delete(&self, _sandbox_id: &str) -> Result<(), RuntimeError> {
        Ok(())
    }

    async fn read_file(&self, _sandbox_id: &str, _path: &str) -> Result<Vec<u8>, RuntimeError> {
        Err(RuntimeError::Internal(
            "file operations are not supported by host runtime".to_string(),
        ))
    }

    async fn write_file(
        &self,
        _sandbox_id: &str,
        _path: &str,
        _content: &[u8],
        _mode: u32,
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "file operations are not supported by host runtime".to_string(),
        ))
    }

    async fn list_files(
        &self,
        _sandbox_id: &str,
        _path: &str,
        _recursive: bool,
    ) -> Result<Vec<FileEntry>, RuntimeError> {
        Err(RuntimeError::Internal(
            "file operations are not supported by host runtime".to_string(),
        ))
    }

    async fn delete_file(
        &self,
        _sandbox_id: &str,
        _path: &str,
        _recursive: bool,
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "file operations are not supported by host runtime".to_string(),
        ))
    }

    /// wait_exit resolves once the sandbox's init process exits and returns
    /// its exit code. Runtimes that cannot observe process exit return an
    /// error immediately.
    async fn wait_exit(&self, _sandbox_id: &str) -> Result<i32, RuntimeError> {
        Err(RuntimeError::Internal(
            "exit monitoring is not supported by this runtime".to_string(),
        ))
    }
    async fn pty_create(
        &self,
        _sandbox_id: &str,
        _command: &[String],
        _env: &HashMap<String, String>,
        _rows: u16,
        _cols: u16,
    ) -> Result<String, RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by host runtime".to_string(),
        ))
    }

    async fn pty_read(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _timeout: Duration,
    ) -> Result<PtyReadResult, RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by host runtime".to_string(),
        ))
    }

    async fn pty_write(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _data: &[u8],
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by host runtime".to_string(),
        ))
    }

    async fn pty_resize(
        &self,
        _sandbox_id: &str,
        _pty_id: &str,
        _rows: u16,
        _cols: u16,
    ) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by host runtime".to_string(),
        ))
    }

    async fn pty_close(&self, _sandbox_id: &str, _pty_id: &str) -> Result<(), RuntimeError> {
        Err(RuntimeError::Internal(
            "PTY is not supported by host runtime".to_string(),
        ))
    }
}
