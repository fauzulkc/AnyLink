//! AnyLink unified CLI binary (`anylink`).

mod daemon_cmd;
mod idem;
mod mesh;
mod sandbox;
mod transpile;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

#[derive(Parser, Debug)]
#[command(
    name = "anylink",
    version,
    about = "Cross-platform isolated Docker sandbox, multi-agent mesh orchestrator, manifest transpiler, and workspace linker."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Manage isolated Docker reverse sandboxes linked to the host OS.
    Sandbox {
        #[command(subcommand)]
        action: SandboxAction,
    },
    /// Orchestrate multi-agent, multi-container development meshes.
    Mesh {
        #[command(subcommand)]
        action: MeshAction,
    },
    /// Bi-directionally transpile Docker Compose / Kubernetes YAML and mesh.json.
    Transpile {
        #[command(subcommand)]
        action: TranspileAction,
    },
    /// Create a direct host link to a container or WSL workspace (cross-platform).
    Link(LinkArgs),
    /// Safely unlink a directory link without deleting target files.
    Unlink(UnlinkArgs),
    /// Classic WSL 2 symlink and command-proxy helper (wsl_linker.py parity).
    Wsl {
        #[command(subcommand)]
        action: WslAction,
    },
    /// Manage the local AnyLink supervisor/IPC daemon.
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Diagnose Docker, WSL2/OrbStack/FUSE, drive type, permissions, and daemon health.
    Doctor {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Copy, Debug, ValueEnum)]
pub enum MountStrategyArg {
    Auto,
    #[value(name = "wsl_sshfs_junction")]
    WslSshfsJunction,
    #[value(name = "linux_sshfs")]
    LinuxSshfs,
    #[value(name = "linux_managed_volume")]
    LinuxManagedVolume,
    #[value(name = "orbstack")]
    Orbstack,
    #[value(name = "sshfs")]
    Sshfs,
    #[value(name = "darwin_managed_bind")]
    DarwinManagedBind,
    #[value(name = "nfs")]
    Nfs,
    #[value(name = "linux_direct")]
    LinuxDirect,
}

impl MountStrategyArg {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::WslSshfsJunction => "wsl_sshfs_junction",
            Self::LinuxSshfs => "linux_sshfs",
            Self::LinuxManagedVolume => "linux_managed_volume",
            Self::Orbstack => "orbstack",
            Self::Sshfs => "sshfs",
            Self::DarwinManagedBind => "darwin_managed_bind",
            Self::Nfs => "nfs",
            Self::LinuxDirect => "linux_direct",
        }
    }
}

#[derive(Subcommand, Debug)]
pub enum SandboxAction {
    /// Provision an isolated Docker sandbox linked to the host OS.
    Create(SandboxCreateArgs),
    /// Execute a command inside the isolated container workspace.
    Exec(SandboxExecArgs),
    /// List all registered sandboxes and workspace links.
    List {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Inspect health of container, mount, and host link.
    Status {
        /// Sandbox alias.
        name: String,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Auto-reconnect stale mounts, restore links, and restart stopped containers.
    Heal {
        /// Optional sandbox alias to heal (default: all).
        name: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cleanly unmount, remove host symlink, and destroy container.
    Teardown(SandboxTeardownArgs),
}

#[derive(clap::Args, Debug)]
pub struct SandboxCreateArgs {
    /// Unique sandbox alias/name.
    #[arg(short = 'n', long = "name", alias = "alias")]
    pub name: String,
    /// Docker base image.
    #[arg(short = 'i', long = "image", default_value = "alpine:latest")]
    pub image: String,
    /// Host parent folder to project symlink (default: current working directory).
    #[arg(short = 'p', long = "parent")]
    pub parent: Option<PathBuf>,
    /// WSL 2 distribution for SSHFS bridge on Windows.
    #[arg(short = 'd', long = "distro")]
    pub distro: Option<String>,
    /// Host-link mount strategy (default: auto-detect for current OS).
    #[arg(long = "mount-strategy", value_enum, default_value_t = MountStrategyArg::Auto)]
    pub mount_strategy: MountStrategyArg,
    /// Limit CPU cores available to container (e.g. 1.5, 2.0).
    #[arg(long = "cpus")]
    pub cpus: Option<f64>,
    /// Limit container RAM ceiling (e.g. 512m, 2g, 4g).
    #[arg(short = 'm', long = "memory")]
    pub memory: Option<String>,
    /// Limit maximum container process IDs to prevent fork bombs.
    #[arg(long = "pids-limit")]
    pub pids_limit: Option<i64>,
    /// Mount Docker volume (e.g. my_vol:/workspace or named_vol:/data), repeatable.
    #[arg(short = 'v', long = "volume")]
    pub volume: Vec<String>,
    /// Storage driver options (e.g. size=10G), repeatable.
    #[arg(long = "storage-opt")]
    pub storage_opt: Vec<String>,
    /// Environment variables (KEY=VALUE), repeatable.
    #[arg(short = 'e', long = "env")]
    pub env: Vec<String>,
    /// Output machine-readable JSON.
    #[arg(long)]
    pub json: bool,
    /// Optional idempotency key to deduplicate concurrent/retried create calls.
    #[arg(long = "idempotency-key")]
    pub idempotency_key: Option<String>,
}

#[derive(clap::Args, Debug)]
pub struct SandboxExecArgs {
    /// Sandbox alias.
    pub name: String,
    /// User inside container (default: root).
    #[arg(short = 'u', long = "user")]
    pub user: Option<String>,
    /// Working directory inside container.
    #[arg(short = 'w', long = "workdir", default_value = "/workspace")]
    pub workdir: String,
    /// Output machine-readable JSON.
    #[arg(long)]
    pub json: bool,
    /// Command and arguments to execute (use `--` before command flags).
    #[arg(last = true, required = true)]
    pub cmd: Vec<String>,
}

#[derive(clap::Args, Debug)]
pub struct SandboxTeardownArgs {
    /// Sandbox alias.
    pub name: String,
    /// Keep the Docker container alive, only remove bridge & symlink.
    #[arg(long = "keep-container")]
    pub keep_container: bool,
    /// Output machine-readable JSON.
    #[arg(long)]
    pub json: bool,
    /// Optional idempotency key to deduplicate concurrent/retried teardown calls.
    #[arg(long = "idempotency-key")]
    pub idempotency_key: Option<String>,
}

#[derive(Subcommand, Debug)]
pub enum MeshAction {
    /// Provision and start mesh containers, networks, and volumes.
    Up {
        /// Path to mesh.json topology file.
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Run containers in background (default: true).
        #[arg(short = 'd', long = "detach", default_value_t = true)]
        detach: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Optional idempotency key to deduplicate concurrent/retried up calls.
        #[arg(long = "idempotency-key")]
        idempotency_key: Option<String>,
    },
    /// Tear down all mesh containers, networks, and volumes.
    Down {
        /// Path to mesh.json topology file.
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Preserve shared named volumes.
        #[arg(long = "keep-volumes")]
        keep_volumes: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Optional idempotency key to deduplicate concurrent/retried down calls.
        #[arg(long = "idempotency-key")]
        idempotency_key: Option<String>,
    },
    /// Execute a command inside a mesh service container.
    Exec {
        /// Service name or container name.
        service: String,
        /// Path to mesh.json topology file.
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Username or UID inside container.
        #[arg(short = 'u', long = "user")]
        user: Option<String>,
        /// Working directory inside container.
        #[arg(short = 'w', long = "workdir")]
        workdir: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
        /// Command and arguments to execute.
        #[arg(last = true, required = true)]
        cmd: Vec<String>,
    },
    /// Inspect status and health of mesh services.
    Status {
        /// Path to mesh.json topology file.
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Repair dead or disconnected mesh containers and networks.
    Heal {
        /// Path to mesh.json topology file.
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Target specific service to heal.
        #[arg(short = 's', long = "service")]
        service: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run native performance benchmark and verification harness.
    Benchmark {
        /// Path to mesh.json topology file.
        #[arg(short = 'f', long = "file")]
        file: Option<PathBuf>,
        /// Path to output BENCHMARK_REPORT.json.
        #[arg(short = 'o', long = "output")]
        output: Option<PathBuf>,
        /// Run quick benchmark pass.
        #[arg(long)]
        quick: bool,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand, Debug)]
pub enum TranspileAction {
    /// Transpile docker-compose.yml to mesh.json.
    #[command(name = "compose-to-mesh")]
    ComposeToMesh {
        /// Path to docker-compose.yml.
        #[arg(short = 'i', long = "input", default_value = "docker-compose.yml")]
        input: PathBuf,
        /// Output path for mesh.json.
        #[arg(short = 'o', long = "output", default_value = "mesh.json")]
        output: PathBuf,
        /// Do not convert host bind-mounts to ext4 named volumes.
        #[arg(long = "no-optimize")]
        no_optimize: bool,
        /// Emit host_links metadata for AnyLink host-link bridges.
        #[arg(long = "link-host")]
        link_host: bool,
    },
    /// Transpile Kubernetes YAML manifests to mesh.json.
    #[command(name = "k8s-to-mesh")]
    K8sToMesh {
        /// Path to Kubernetes YAML manifest file.
        #[arg(short = 'i', long = "input")]
        input: PathBuf,
        /// Output path for mesh.json.
        #[arg(short = 'o', long = "output", default_value = "mesh.json")]
        output: PathBuf,
        /// Do not convert host bind-mounts to ext4 named volumes.
        #[arg(long = "no-optimize")]
        no_optimize: bool,
        /// Emit host_links metadata for AnyLink host-link bridges.
        #[arg(long = "link-host")]
        link_host: bool,
    },
    /// Export mesh.json to docker-compose.yml.
    #[command(name = "mesh-to-compose")]
    MeshToCompose {
        /// Path to mesh.json.
        #[arg(short = 'i', long = "input", default_value = "mesh.json")]
        input: PathBuf,
        /// Output path for docker-compose.yml.
        #[arg(short = 'o', long = "output", default_value = "docker-compose.yml")]
        output: PathBuf,
    },
    /// Export mesh.json to Kubernetes YAML manifests.
    #[command(name = "mesh-to-k8s")]
    MeshToK8s {
        /// Path to mesh.json.
        #[arg(short = 'i', long = "input", default_value = "mesh.json")]
        input: PathBuf,
        /// Output path for kubernetes.yaml.
        #[arg(short = 'o', long = "output", default_value = "kubernetes.yaml")]
        output: PathBuf,
    },
}

#[derive(clap::Args, Debug)]
pub struct LinkArgs {
    /// Workspace alias.
    #[arg(short = 'n', long = "name")]
    pub name: String,
    /// Target path inside container / Linux / WSL.
    #[arg(short = 't', long = "target")]
    pub target: String,
    /// Host parent directory.
    #[arg(short = 'p', long = "parent")]
    pub parent: Option<PathBuf>,
    /// WSL distribution (Windows only).
    #[arg(short = 'd', long = "distro")]
    pub distro: Option<String>,
    /// Output machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(clap::Args, Debug)]
pub struct UnlinkArgs {
    /// Workspace alias.
    pub name: String,
    /// Output machine-readable JSON.
    #[arg(long)]
    pub json: bool,
}

#[derive(Subcommand, Debug)]
pub enum WslAction {
    /// Link a Windows folder path to a WSL path.
    Add {
        /// Local Windows folder path (must not exist yet).
        windows_path: PathBuf,
        /// Target WSL Linux directory path (e.g. /home/user/code).
        wsl_path: String,
        /// WSL target distribution name (defaults to 'Ubuntu-24.04').
        #[arg(short = 'd', long = "distro")]
        distro: Option<String>,
        /// Custom alias name for the mapping registry.
        #[arg(short = 'n', long = "name")]
        name: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Safely remove a symbolic link and its registry mapping.
    Remove {
        /// Registry alias name or local Windows folder path.
        name_or_path: String,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// List all registered WSL mappings.
    List {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Proxy execution of a terminal command inside the linked WSL folder.
    Run {
        /// Command and arguments to run (e.g., npm install).
        #[arg(required = true, trailing_var_arg = true, allow_hyphen_values = true)]
        cmd_args: Vec<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum DaemonAction {
    /// Start the local AnyLink daemon.
    Start {
        /// Run in the foreground instead of spawning a detached background daemon.
        #[arg(long)]
        foreground: bool,
        /// Override local IPC endpoint (pipe name or Unix socket path).
        #[arg(long)]
        endpoint: Option<String>,
        /// Override SQLite WAL idempotency database path.
        #[arg(long)]
        db: Option<PathBuf>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Stop the running local AnyLink daemon.
    Stop {
        /// Override local IPC endpoint.
        #[arg(long)]
        endpoint: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Query status of the local AnyLink daemon.
    Status {
        /// Override local IPC endpoint.
        #[arg(long)]
        endpoint: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Register a Docker container for event-driven daemon supervision.
    Register {
        /// Logical service name.
        name: String,
        /// Docker container name or ID.
        #[arg(long = "container")]
        container: String,
        /// Automatically restart the container on unexpected die/oom events.
        #[arg(long = "auto-heal")]
        auto_heal: bool,
        /// Optional idle timeout in seconds before draining the container.
        #[arg(long = "idle-timeout-secs")]
        idle_timeout_secs: Option<u64>,
        /// Override local IPC endpoint.
        #[arg(long)]
        endpoint: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Unregister a supervised Docker service from the local daemon.
    Unregister {
        /// Logical service name.
        name: String,
        /// Override local IPC endpoint.
        #[arg(long)]
        endpoint: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Wake a stopped supervised service or Docker container.
    Wake {
        /// Logical service name.
        name: String,
        /// Override local IPC endpoint.
        #[arg(long)]
        endpoint: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Drain and cleanly stop a supervised service or Docker container.
    Drain {
        /// Logical service name.
        name: String,
        /// Override local IPC endpoint.
        #[arg(long)]
        endpoint: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn")),
        )
        .with_writer(std::io::stderr)
        .try_init();

    let _ = anylink_core::job::adopt_current_process();

    let cli = Cli::parse();
    let code = match cli.command {
        Commands::Sandbox { action } => sandbox::handle_sandbox(action).await,
        Commands::Mesh { action } => mesh::handle_mesh(action).await,
        Commands::Transpile { action } => transpile::handle_transpile(action),
        Commands::Link(args) => sandbox::handle_link(args),
        Commands::Unlink(args) => sandbox::handle_unlink(args),
        Commands::Wsl { action } => sandbox::handle_wsl(action),
        Commands::Daemon { action } => daemon_cmd::handle_daemon(action).await,
        Commands::Doctor { json } => daemon_cmd::handle_doctor(json).await,
    };

    ExitCode::from(code.clamp(0, 255) as u8)
}
