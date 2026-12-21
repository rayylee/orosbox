use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use opentelemetry::trace::{SpanContext, SpanId, TraceContextExt, TraceFlags, TraceId, TraceState};
use opentelemetry::Context;
use tonic::{Request, Response, Status};
use tracing::Instrument;
use tracing_opentelemetry::OpenTelemetrySpanExt;

use crate::admission::Resources;
use crate::pb;
use crate::runtime::CreateRequest;
use crate::state::{AppState, Sandbox};

pub struct NodeService {
    state: Arc<AppState>,
}

impl NodeService {
    pub fn new(state: Arc<AppState>) -> Self {
        Self { state }
    }
}

/// remote_context extracts the W3C traceparent header injected by the
/// control plane's gRPC client.
fn remote_context<T>(request: &Request<T>) -> Context {
    let mut cx = Context::new();
    if let Some(value) = request
        .metadata()
        .get("traceparent")
        .and_then(|value| value.to_str().ok())
    {
        if let Some(span_context) = parse_traceparent(value) {
            cx = cx.with_remote_span_context(span_context);
        }
    }
    cx
}

fn parse_traceparent(value: &str) -> Option<SpanContext> {
    let mut parts = value.split('-');
    if parts.next()? != "00" {
        return None;
    }
    let trace_id = TraceId::from_hex(parts.next()?).ok()?;
    let span_id = SpanId::from_hex(parts.next()?).ok()?;
    let flags = u8::from_str_radix(parts.next()?, 16).ok()?;
    Some(SpanContext::new(
        trace_id,
        span_id,
        TraceFlags::new(flags),
        true,
        TraceState::default(),
    ))
}

#[tonic::async_trait]
impl pb::node::v1::node_service_server::NodeService for NodeService {
    async fn create_sandbox(
        &self,
        request: Request<pb::node::v1::CreateSandboxRequest>,
    ) -> Result<Response<pb::node::v1::CreateSandboxResponse>, Status> {
        let span = tracing::info_span!(
            "node.create_sandbox",
            sandbox_id = %request.get_ref().sandbox_id,
            template_id = %request.get_ref().template_id,
        );
        span.set_parent(remote_context(&request));
        let req = request.into_inner();
        async move {
        if req.sandbox_id.is_empty() {
            return Err(Status::invalid_argument("sandbox_id is required"));
        }

        let mut reservation = match self
            .state
            .admission
            .admit(Resources {
                cpu_millicores: req.cpu_millicores,
                memory_mb: req.memory_mb,
            })
            .await
        {
            Ok(reservation) => reservation,
            Err(err) => {
                return Ok(Response::new(pb::node::v1::CreateSandboxResponse {
                    ok: false,
                    error: err.to_string(),
                    sandbox_ip: String::new(),
                    proxy_url: String::new(),
                }))
            }
        };

        let create_req = CreateRequest {
            sandbox_id: req.sandbox_id.clone(),
            template_id: req.template_id.clone(),
            cpu_millicores: req.cpu_millicores,
            memory_mb: req.memory_mb,
            env: req.env.clone(),
            command: req.command.clone(),
            network_policy: req
                .network_policy
                .as_ref()
                .map(crate::egress::Policy::from_proto),
        };

        match self.state.runtime.create(create_req).await {
            Ok(resp) => {
                reservation.finish_create();
                self.state.sandboxes.insert(
                    req.sandbox_id.clone(),
                    Sandbox {
                        id: req.sandbox_id.clone(),
                        template_id: req.template_id,
                        cpu_millicores: req.cpu_millicores,
                        memory_mb: req.memory_mb,
                        status: "running".to_string(),
                        exit_code: None,
                        env: req.env.clone(),
                        reservation: Some(reservation),
                    },
                );
                spawn_exit_monitor(self.state.clone(), req.sandbox_id.clone());
                Ok(Response::new(pb::node::v1::CreateSandboxResponse {
                    ok: true,
                    error: String::new(),
                    sandbox_ip: resp.sandbox_ip,
                    proxy_url: resp.proxy_url.unwrap_or_default(),
                }))
            }
            Err(err) => {
                reservation.finish_create();
                Ok(Response::new(pb::node::v1::CreateSandboxResponse {
                    ok: false,
                    error: err.to_string(),
                    sandbox_ip: String::new(),
                    proxy_url: String::new(),
                }))
            }
        }
            }
        .instrument(span)
        .await
    }

    async fn exec(
        &self,
        request: Request<pb::node::v1::ExecRequest>,
    ) -> Result<Response<pb::node::v1::ExecResponse>, Status> {
        let span = tracing::info_span!(
            "node.exec",
            sandbox_id = %request.get_ref().sandbox_id,
            command = ?request.get_ref().command,
        );
        span.set_parent(remote_context(&request));
        let req = request.into_inner();
        async move {
        if req.command.is_empty() {
            return Err(Status::invalid_argument("command is required"));
        }

        let (sandbox_id, env) = {
            let entry = self
                .state
                .sandboxes
                .get(&req.sandbox_id)
                .ok_or_else(|| Status::not_found("sandbox not found"))?;
            (entry.id.clone(), entry.env.clone())
        };

        let timeout = Duration::from_millis(req.timeout_ms.max(1_000) as u64);
        match self
            .state
            .runtime
            .exec(&sandbox_id, &req.command, &env, timeout)
            .await
        {
            Ok(result) => Ok(Response::new(pb::node::v1::ExecResponse {
                exit_code: result.exit_code,
                stdout: result.stdout,
                stderr: result.stderr,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::ExecResponse {
                exit_code: -1,
                stdout: String::new(),
                stderr: String::new(),
                error: err.to_string(),
            })),
        }
            }
        .instrument(span)
        .await
    }

    async fn pause_sandbox(
        &self,
        request: Request<pb::node::v1::PauseSandboxRequest>,
    ) -> Result<Response<pb::node::v1::PauseSandboxResponse>, Status> {
        let req = request.into_inner();
        if !self.state.sandboxes.contains_key(&req.sandbox_id) {
            return Err(Status::not_found("sandbox not found"));
        }

        match self.state.runtime.pause(&req.sandbox_id).await {
            Ok(()) => {
                self.state
                    .sandboxes
                    .entry(req.sandbox_id.clone())
                    .and_modify(|sandbox| sandbox.status = "paused".to_string());
                Ok(Response::new(pb::node::v1::PauseSandboxResponse {
                    ok: true,
                    error: String::new(),
                }))
            }
            Err(err) => Ok(Response::new(pb::node::v1::PauseSandboxResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn resume_sandbox(
        &self,
        request: Request<pb::node::v1::ResumeSandboxRequest>,
    ) -> Result<Response<pb::node::v1::ResumeSandboxResponse>, Status> {
        let req = request.into_inner();
        if !self.state.sandboxes.contains_key(&req.sandbox_id) {
            return Err(Status::not_found("sandbox not found"));
        }

        match self.state.runtime.resume(&req.sandbox_id).await {
            Ok(()) => {
                self.state
                    .sandboxes
                    .entry(req.sandbox_id.clone())
                    .and_modify(|sandbox| sandbox.status = "running".to_string());
                Ok(Response::new(pb::node::v1::ResumeSandboxResponse {
                    ok: true,
                    error: String::new(),
                }))
            }
            Err(err) => Ok(Response::new(pb::node::v1::ResumeSandboxResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn delete_sandbox(
        &self,
        request: Request<pb::node::v1::DeleteSandboxRequest>,
    ) -> Result<Response<pb::node::v1::DeleteSandboxResponse>, Status> {
        let req = request.into_inner();
        // Removing the entry drops its reservation and returns the capacity.
        if let Some((_, _sandbox)) = self.state.sandboxes.remove(&req.sandbox_id) {
            drop(_sandbox);
        }

        match self.state.runtime.delete(&req.sandbox_id).await {
            Ok(()) => Ok(Response::new(pb::node::v1::DeleteSandboxResponse {
                ok: true,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::DeleteSandboxResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn read_file(
        &self,
        request: Request<pb::node::v1::ReadFileRequest>,
    ) -> Result<Response<pb::node::v1::ReadFileResponse>, Status> {
        let req = request.into_inner();
        match self
            .state
            .runtime
            .read_file(&req.sandbox_id, &req.path)
            .await
        {
            Ok(content) => Ok(Response::new(pb::node::v1::ReadFileResponse {
                ok: true,
                error: String::new(),
                content,
            })),
            Err(err) => Ok(Response::new(pb::node::v1::ReadFileResponse {
                ok: false,
                error: err.to_string(),
                content: Vec::new(),
            })),
        }
    }

    async fn write_file(
        &self,
        request: Request<pb::node::v1::WriteFileRequest>,
    ) -> Result<Response<pb::node::v1::WriteFileResponse>, Status> {
        let req = request.into_inner();
        match self
            .state
            .runtime
            .write_file(&req.sandbox_id, &req.path, &req.content, req.mode)
            .await
        {
            Ok(()) => Ok(Response::new(pb::node::v1::WriteFileResponse {
                ok: true,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::WriteFileResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn list_files(
        &self,
        request: Request<pb::node::v1::ListFilesRequest>,
    ) -> Result<Response<pb::node::v1::ListFilesResponse>, Status> {
        let req = request.into_inner();
        match self
            .state
            .runtime
            .list_files(&req.sandbox_id, &req.path, req.recursive)
            .await
        {
            Ok(entries) => Ok(Response::new(pb::node::v1::ListFilesResponse {
                ok: true,
                error: String::new(),
                entries: entries
                    .into_iter()
                    .map(|entry| pb::node::v1::FileEntry {
                        path: entry.path,
                        is_dir: entry.is_dir,
                        size: entry.size,
                    })
                    .collect(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::ListFilesResponse {
                ok: false,
                error: err.to_string(),
                entries: Vec::new(),
            })),
        }
    }

    async fn delete_file(
        &self,
        request: Request<pb::node::v1::DeleteFileRequest>,
    ) -> Result<Response<pb::node::v1::DeleteFileResponse>, Status> {
        let req = request.into_inner();
        match self
            .state
            .runtime
            .delete_file(&req.sandbox_id, &req.path, req.recursive)
            .await
        {
            Ok(()) => Ok(Response::new(pb::node::v1::DeleteFileResponse {
                ok: true,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::DeleteFileResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn pty_create(
        &self,
        request: Request<pb::node::v1::PtyCreateRequest>,
    ) -> Result<Response<pb::node::v1::PtyCreateResponse>, Status> {
        let span = tracing::info_span!(
            "node.pty_create",
            sandbox_id = %request.get_ref().sandbox_id,
        );
        span.set_parent(remote_context(&request));
        let req = request.into_inner();
        async move {
        if req.command.is_empty() {
            return Err(Status::invalid_argument("command is required"));
        }

        let (sandbox_id, env) = {
            let entry = self
                .state
                .sandboxes
                .get(&req.sandbox_id)
                .ok_or_else(|| Status::not_found("sandbox not found"))?;
            (entry.id.clone(), entry.env.clone())
        };

        let rows = req.rows.clamp(1, 500) as u16;
        let cols = req.cols.clamp(1, 1000) as u16;
        match self
            .state
            .runtime
            .pty_create(&sandbox_id, &req.command, &env, rows, cols)
            .await
        {
            Ok(pty_id) => Ok(Response::new(pb::node::v1::PtyCreateResponse {
                ok: true,
                error: String::new(),
                pty_id,
            })),
            Err(err) => Ok(Response::new(pb::node::v1::PtyCreateResponse {
                ok: false,
                error: err.to_string(),
                pty_id: String::new(),
            })),
        }
            }
        .instrument(span)
        .await
    }

    async fn pty_read(
        &self,
        request: Request<pb::node::v1::PtyReadRequest>,
    ) -> Result<Response<pb::node::v1::PtyReadResponse>, Status> {
        let req = request.into_inner();
        if req.pty_id.is_empty() {
            return Err(Status::invalid_argument("pty_id is required"));
        }

        let timeout = Duration::from_millis(req.timeout_ms.min(30_000) as u64);
        match self
            .state
            .runtime
            .pty_read(&req.sandbox_id, &req.pty_id, timeout)
            .await
        {
            Ok(result) => Ok(Response::new(pb::node::v1::PtyReadResponse {
                ok: true,
                error: String::new(),
                data: result.data,
                closed: result.closed,
                exit_code: result.exit_code,
            })),
            Err(err) => Ok(Response::new(pb::node::v1::PtyReadResponse {
                ok: false,
                error: err.to_string(),
                data: Vec::new(),
                closed: false,
                exit_code: 0,
            })),
        }
    }

    async fn pty_write(
        &self,
        request: Request<pb::node::v1::PtyWriteRequest>,
    ) -> Result<Response<pb::node::v1::PtyWriteResponse>, Status> {
        let req = request.into_inner();
        if req.pty_id.is_empty() {
            return Err(Status::invalid_argument("pty_id is required"));
        }

        match self
            .state
            .runtime
            .pty_write(&req.sandbox_id, &req.pty_id, &req.data)
            .await
        {
            Ok(()) => Ok(Response::new(pb::node::v1::PtyWriteResponse {
                ok: true,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::PtyWriteResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn pty_resize(
        &self,
        request: Request<pb::node::v1::PtyResizeRequest>,
    ) -> Result<Response<pb::node::v1::PtyResizeResponse>, Status> {
        let req = request.into_inner();
        if req.pty_id.is_empty() {
            return Err(Status::invalid_argument("pty_id is required"));
        }

        let rows = req.rows.clamp(1, 500) as u16;
        let cols = req.cols.clamp(1, 1000) as u16;
        match self
            .state
            .runtime
            .pty_resize(&req.sandbox_id, &req.pty_id, rows, cols)
            .await
        {
            Ok(()) => Ok(Response::new(pb::node::v1::PtyResizeResponse {
                ok: true,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::PtyResizeResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }

    async fn pty_close(
        &self,
        request: Request<pb::node::v1::PtyCloseRequest>,
    ) -> Result<Response<pb::node::v1::PtyCloseResponse>, Status> {
        let req = request.into_inner();
        if req.pty_id.is_empty() {
            return Err(Status::invalid_argument("pty_id is required"));
        }

        match self
            .state
            .runtime
            .pty_close(&req.sandbox_id, &req.pty_id)
            .await
        {
            Ok(()) => Ok(Response::new(pb::node::v1::PtyCloseResponse {
                ok: true,
                error: String::new(),
            })),
            Err(err) => Ok(Response::new(pb::node::v1::PtyCloseResponse {
                ok: false,
                error: err.to_string(),
            })),
        }
    }
}

/// spawn_exit_monitor records the sandbox init process exit code once it
/// exits. The heartbeat carries it to the control plane.
fn spawn_exit_monitor(state: Arc<AppState>, sandbox_id: String) {
    tokio::spawn(async move {
        let code = match state.runtime.wait_exit(&sandbox_id).await {
            Ok(code) => code,
            Err(err) => {
                tracing::debug!(sandbox_id = %sandbox_id, error = %err, "exit monitor stopped");
                return;
            }
        };
        if let Some(mut entry) = state.sandboxes.get_mut(&sandbox_id) {
            entry.status = "exited".to_string();
            entry.exit_code = Some(code);
        }
        tracing::info!(sandbox_id = %sandbox_id, exit_code = code, "sandbox init exited");
    });
}

/// run_heartbeat pushes the node view to the control plane every second. If
/// the control plane has restarted and forgotten the node, the next heartbeat
/// is rejected and the agent re-registers itself.
pub async fn run_heartbeat(state: Arc<AppState>, controlplane: String) {
    // tonic requires an absolute URI; accept a bare host:port from the CLI.
    let controlplane = if controlplane.contains("://") {
        controlplane
    } else {
        format!("http://{controlplane}")
    };

    let mut client: Option<
        pb::registry::v1::node_registry_client::NodeRegistryClient<tonic::transport::Channel>,
    > = None;

    loop {
        if client.is_none() {
            match pb::registry::v1::node_registry_client::NodeRegistryClient::connect(
                controlplane.clone(),
            )
            .await
            {
                Ok(connected) => client = Some(connected),
                Err(err) => {
                    let mut chain = Vec::new();
                    let mut source = std::error::Error::source(&err);
                    while let Some(err) = source {
                        chain.push(format!("{err:?}"));
                        source = err.source();
                    }
                    tracing::warn!(error = ?err, chain = ?chain, "node registry connect failed");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            }
        }

        let registry = client.as_mut().expect("client is set above");
        let (alloc_cpu, alloc_memory, alloc_slots) = state.admission.allocatable();
        let cap = state.admission.capacity();
        let capacity = pb::registry::v1::NodeCapacity {
            cpu_millicores: cap.cpu_millicores,
            memory_mb: cap.memory_mb,
            max_sandboxes: state.admission.max_sandboxes(),
            max_concurrent_creates: state.admission.max_concurrent_creates(),
        };
        let allocatable = pb::registry::v1::NodeAllocatable {
            cpu_millicores: alloc_cpu,
            memory_mb: alloc_memory,
            sandboxes: alloc_slots,
            concurrent_creates: state.admission.max_concurrent_creates(),
        };

        let mut sandbox_ids: Vec<String> = Vec::new();
        let mut exited_sandboxes: HashMap<String, i32> = HashMap::new();
        for entry in state.sandboxes.iter() {
            sandbox_ids.push(entry.key().clone());
            if entry.status == "exited" {
                if let Some(code) = entry.exit_code {
                    exited_sandboxes.insert(entry.id.clone(), code);
                }
            }
        }
        sandbox_ids.sort();

        let heartbeat = pb::registry::v1::HeartbeatRequest {
            node_id: state.node_id.clone(),
            status: pb::registry::v1::NodeStatus::Healthy as i32,
            capacity: Some(capacity.clone()),
            allocatable: Some(allocatable),
            sandboxes_running: state.sandboxes.len() as u64,
            in_flight_creates: state.admission.in_flight_creates(),
            templates: state.templates.clone(),
            address: state.listen_address.clone(),
            sandbox_ids,
            reports_sandbox_ids: true,
            exited_sandboxes,
        };

        match registry.heartbeat(heartbeat).await {
            Ok(resp) => {
                if !resp.into_inner().accepted {
                    let register = pb::registry::v1::RegisterRequest {
                        node_id: state.node_id.clone(),
                        address: state.listen_address.clone(),
                        capacity: Some(capacity),
                        labels: HashMap::new(),
                        templates: state.templates.clone(),
                    };
                    match registry.register(register).await {
                        Ok(resp) => {
                            if !resp.into_inner().ok {
                                client = None;
                            }
                        }
                        Err(_) => {
                            client = None;
                        }
                    }
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "heartbeat failed");
                client = None;
            }
        }

        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
