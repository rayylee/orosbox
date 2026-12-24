mod admission;
mod egress;
mod firecracker;
mod gvisor;
mod pb;
mod pty;
mod runtime;
mod service;
mod state;
mod tracing_setup;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Parser;
use tonic::transport::Server;

use crate::admission::{AdmissionController, Resources};
use crate::state::AppState;

#[derive(Parser, Debug)]
#[command(name = "nodeagent", about = "Orosbox data-plane node agent")]
struct Args {
    /// gRPC listen address for NodeService.
    #[arg(long, default_value = "127.0.0.1:9091")]
    listen: String,

    /// Control-plane node registry address.
    #[arg(long, default_value = "127.0.0.1:9090")]
    controlplane: String,

    #[arg(long, default_value = "node-1")]
    node_id: String,

    #[arg(long, default_value_t = 4000)]
    cpu_millicores: u32,

    #[arg(long, default_value_t = 8192)]
    memory_mb: u64,

    #[arg(long, default_value_t = 32)]
    max_sandboxes: u32,

    #[arg(long, default_value_t = 8)]
    max_concurrent_creates: u32,

    /// Template IDs already cached on this node (comma-separated).
    #[arg(long, value_delimiter = ',')]
    templates: Vec<String>,

    /// Runtime adapter: mock (default, safe), host (development only), gvisor, or firecracker.
    #[arg(long, default_value = "mock")]
    runtime: String,

    /// Path to the gVisor runsc binary (used by --runtime gvisor).
    #[arg(long, default_value = "runsc")]
    runsc_path: String,

    /// Path to the firecracker binary (used by --runtime firecracker).
    #[arg(long, default_value = "firecracker")]
    firecracker_bin: String,

    /// Path to the uncompressed guest kernel (vmlinux) for --runtime firecracker.
    #[arg(long, default_value = "bin/vmlinux-6.1")]
    kernel_path: String,

    /// Directory containing templates/<id>/rootfs (gVisor) or templates/<id>/rootfs.ext4 (firecracker).
    #[arg(long, default_value = "templates")]
    template_dir: String,

    /// Directory for per-sandbox bundles and runtime state.
    #[arg(long, default_value = "/tmp/orosbox/sandboxes")]
    state_dir: String,

    /// gVisor template overlay: memory (default), dir, or none.
    #[arg(long, default_value = "memory")]
    overlay_mode: String,

    /// OTLP gRPC endpoint for trace export (http://host:port); empty disables tracing.
    #[arg(long, default_value = "")]
    otel_endpoint: String,
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let _tracing = tracing_setup::Tracing::init(&args.otel_endpoint)
        .map_err(|err| format!("tracing init: {err}"))?;

    // Reap orphaned `runsc exec` children so PTY sessions can report the
    // sandbox process exit code.
    // SAFETY: prctl(PR_SET_CHILD_SUBREAPER) only changes this process's
    // child-reparenting behavior.
    unsafe {
        libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0);
    }

    // For real runtimes, prefer the templates actually present on disk. The
    // CLI list remains a fallback for mock/host and for hosts without a
    // template dir.
    let templates = match args.runtime.as_str() {
        "gvisor" => {
            let scanned = gvisor::GVisorAdapter::scan_templates(Path::new(&args.template_dir));
            if scanned.is_empty() {
                args.templates.clone()
            } else {
                scanned
            }
        }
        "firecracker" => {
            let scanned = firecracker::FirecrackerAdapter::scan_templates(Path::new(&args.template_dir));
            if scanned.is_empty() {
                args.templates.clone()
            } else {
                scanned
            }
        }
        _ => args.templates.clone(),
    };

    let runtime: Arc<dyn runtime::RuntimeAdapter> = match args.runtime.as_str() {
        "firecracker" => {
            let adapter = firecracker::FirecrackerAdapter::new(
                PathBuf::from(&args.firecracker_bin),
                PathBuf::from(&args.kernel_path),
                PathBuf::from(&args.template_dir),
                PathBuf::from(&args.state_dir),
            )
            .unwrap_or_else(|err| {
                eprintln!("failed to initialize firecracker adapter: {err}");
                std::process::exit(1);
            });
            tracing::info!(
                firecracker = %args.firecracker_bin,
                kernel = %args.kernel_path,
                template_dir = %args.template_dir,
                state_dir = %args.state_dir,
                templates = ?templates,
                "Firecracker runtime enabled"
            );
            Arc::new(adapter)
        }
        "gvisor" => {
            let overlay_mode =
                gvisor::OverlayMode::parse(&args.overlay_mode).unwrap_or_else(|err| {
                    eprintln!("invalid --overlay-mode: {err}");
                    std::process::exit(1);
                });
            let adapter = gvisor::GVisorAdapter::new(
                PathBuf::from(&args.runsc_path),
                PathBuf::from(&args.template_dir),
                PathBuf::from(&args.state_dir),
                overlay_mode,
            )
            .unwrap_or_else(|err| {
                eprintln!("failed to initialize gVisor adapter: {err}");
                std::process::exit(1);
            });
            tracing::info!(
                runsc = %args.runsc_path,
                template_dir = %args.template_dir,
                state_dir = %args.state_dir,
                overlay = ?overlay_mode,
                templates = ?templates,
                "gVisor runtime enabled"
            );
            Arc::new(adapter)
        }
        "host" => {
            tracing::warn!("host runtime is enabled; commands run directly on the host");
            Arc::new(runtime::HostRuntime)
        }
        _ => Arc::new(runtime::MockRuntime::new()),
    };

    let capacity = Resources {
        cpu_millicores: args.cpu_millicores,
        memory_mb: args.memory_mb,
    };
    let admission = Arc::new(AdmissionController::new(
        capacity,
        args.max_sandboxes,
        args.max_concurrent_creates,
    ));

    let state = Arc::new(AppState {
        node_id: args.node_id.clone(),
        listen_address: args.listen.clone(),
        templates,
        sandboxes: dashmap::DashMap::new(),
        admission,
        runtime,
    });

    let addr: std::net::SocketAddr = args.listen.parse()?;
    let node_service = pb::node::v1::node_service_server::NodeServiceServer::new(
        service::NodeService::new(state.clone()),
    );

    tokio::spawn(service::run_heartbeat(
        state.clone(),
        args.controlplane.clone(),
    ));

    tracing::info!(
        node_id = %args.node_id,
        listen = %args.listen,
        controlplane = %args.controlplane,
        "node agent listening"
    );

    Server::builder()
        .add_service(node_service)
        .serve(addr)
        .await?;

    Ok(())
}
