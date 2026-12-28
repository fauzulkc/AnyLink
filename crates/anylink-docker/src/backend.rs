//! Async `DockerBackend` trait and DTOs shared by `BollardClient` and `FakeDockerBackend`.

use crate::cgroups::CgroupLimits;
use crate::error::Result;
use crate::events::{ContainerEventFilter, EventStream};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;

/// Object-safe boxed future alias so backends can be shared as `Arc<dyn DockerBackend>`.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Specification for creating a Docker container via `DockerBackend::create_container`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContainerCreateSpec {
    pub name: String,
    pub image: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub entrypoint: Option<Vec<String>>,
    pub workdir: Option<String>,
    #[serde(default)]
    pub env: Vec<String>,
    pub network: Option<String>,
    #[serde(default)]
    pub network_aliases: Vec<String>,
    /// General port bindings (validated; any port targeting container 22 must be `127.0.0.1`).
    #[serde(default)]
    pub ports: Vec<String>,
    /// Optional SSH host port to bind strictly on `127.0.0.1:{ssh_port}:22` via `anylink_core::guard`.
    pub ssh_port: Option<u16>,
    #[serde(default)]
    pub cgroups: CgroupLimits,
    pub restart_policy: Option<String>,
    #[serde(default)]
    pub labels: HashMap<String, String>,
}

/// Container mount entry returned by `inspect_container`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MountInfo {
    pub source: String,
    pub destination: String,
    pub rw: bool,
}

/// Typed subset of Docker container inspect output.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerInspectInfo {
    pub id: String,
    pub name: String,
    pub image: String,
    pub running: bool,
    pub status: String,
    pub exit_code: i64,
    pub oom_killed: bool,
    pub ip_address: String,
    #[serde(default)]
    pub network_ips: HashMap<String, String>,
    pub started_at: Option<String>,
    pub nano_cpus: Option<i64>,
    pub memory: Option<i64>,
    pub memory_swap: Option<i64>,
    pub pids_limit: Option<i64>,
    #[serde(default)]
    pub mounts: Vec<MountInfo>,
    #[serde(default)]
    pub ports: HashMap<String, Vec<String>>,
}

/// Request for executing a command inside a running container.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecRequest {
    pub target: String,
    pub cmd: Vec<String>,
    pub user: Option<String>,
    pub workdir: Option<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub detached: bool,
}

/// Captured result of `DockerBackend::exec`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
}

/// Volume metadata returned by `volume_create` / `volume_inspect`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
}

/// Specification for creating a Docker network.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkCreateSpec {
    pub name: String,
    pub driver: String,
    /// Explicit CIDR subnet. Leave `None` to let Docker IPAM pick a non-colliding pool.
    pub subnet: Option<String>,
    #[serde(default)]
    pub labels: HashMap<String, String>,
}

/// Network metadata returned by `network_create` / `network_inspect`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkInfo {
    pub id: String,
    pub name: String,
    pub driver: String,
    #[serde(default)]
    pub subnets: Vec<String>,
}

/// Options for reading container logs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogsOptions {
    pub tail: Option<usize>,
    pub stdout: bool,
    pub stderr: bool,
}

impl Default for LogsOptions {
    fn default() -> Self {
        Self {
            tail: Some(50),
            stdout: true,
            stderr: true,
        }
    }
}

/// Summary metadata from Docker Engine `info` / `version`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerInfo {
    pub server_version: String,
    pub operating_system: String,
    pub architecture: String,
    pub os_type: String,
    pub containers_running: i64,
}

/// Async abstraction over the Docker Engine API.
///
/// Implemented by [`crate::BollardClient`] for production Docker sockets / named pipes
/// and [`crate::FakeDockerBackend`] for zero-Docker unit testing.
pub trait DockerBackend: Send + Sync {
    fn create_container(&self, spec: ContainerCreateSpec) -> BoxFuture<'_, Result<String>>;
    fn start_container<'a>(&'a self, id_or_name: &'a str) -> BoxFuture<'a, Result<()>>;
    fn stop_container<'a>(
        &'a self,
        id_or_name: &'a str,
        timeout_secs: i64,
    ) -> BoxFuture<'a, Result<()>>;
    fn remove_container<'a>(
        &'a self,
        id_or_name: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<()>>;
    fn inspect_container<'a>(
        &'a self,
        id_or_name: &'a str,
    ) -> BoxFuture<'a, Result<ContainerInspectInfo>>;
    fn list_containers<'a>(
        &'a self,
        all: bool,
        name_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ContainerInspectInfo>>>;
    fn exec(&self, req: ExecRequest) -> BoxFuture<'_, Result<ExecOutput>>;
    fn upload_tar<'a>(
        &'a self,
        id_or_name: &'a str,
        dest_path: &'a str,
        tar_bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<()>>;
    fn logs<'a>(&'a self, id_or_name: &'a str, opts: LogsOptions) -> BoxFuture<'a, Result<String>>;
    fn events(&self, filter: ContainerEventFilter) -> BoxFuture<'_, Result<EventStream>>;
    fn volume_create<'a>(
        &'a self,
        name: &'a str,
        driver: &'a str,
    ) -> BoxFuture<'a, Result<VolumeInfo>>;
    fn volume_inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<VolumeInfo>>;
    fn volume_rm<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>>;
    fn network_create(&self, spec: NetworkCreateSpec) -> BoxFuture<'_, Result<NetworkInfo>>;
    fn network_inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<NetworkInfo>>;
    fn network_rm<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>>;
    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<()>>;
    fn image_exists<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<bool>>;
    fn info(&self) -> BoxFuture<'_, Result<DockerInfo>>;
}
