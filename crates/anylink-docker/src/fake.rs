//! Zero-Docker in-memory `FakeDockerBackend` for fast, deterministic unit tests.

use crate::backend::{
    BoxFuture, ContainerCreateSpec, ContainerInspectInfo, DockerBackend, DockerInfo, ExecOutput,
    ExecRequest, LogsOptions, MountInfo, NetworkCreateSpec, NetworkInfo, VolumeInfo,
};
use crate::cgroups::{loopback_ssh_port_mapping, parse_port_binding, resolve_cgroups};
use crate::error::{DockerError, Result};
use crate::events::{
    ContainerEventFilter, ContainerLifecycleEvent, EventStream, LifecycleEventKind,
};
use futures_util::StreamExt;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use tokio::sync::broadcast;

/// Optional callback invoked by `FakeDockerBackend::exec` to simulate container command output.
pub type FakeExecHandler = Arc<dyn Fn(&ExecRequest) -> Result<ExecOutput> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct UploadedTar {
    pub container: String,
    pub dest_path: String,
    pub bytes: Vec<u8>,
}

#[derive(Default)]
struct FakeState {
    next_id: u64,
    next_ip_octet: u8,
    containers: HashMap<String, ContainerInspectInfo>,
    container_logs: HashMap<String, String>,
    volumes: HashMap<String, VolumeInfo>,
    networks: HashMap<String, NetworkInfo>,
    images: HashSet<String>,
    overlapping_subnets: HashSet<String>,
    uploaded_tars: Vec<UploadedTar>,
    exec_history: Vec<ExecRequest>,
    fail_start_for: HashSet<String>,
    info: DockerInfo,
}

/// Thread-safe in-memory fake implementing `DockerBackend`.
#[derive(Clone)]
pub struct FakeDockerBackend {
    state: Arc<Mutex<FakeState>>,
    events_tx: broadcast::Sender<ContainerLifecycleEvent>,
    exec_handler: Arc<Mutex<Option<FakeExecHandler>>>,
}

impl Default for FakeDockerBackend {
    fn default() -> Self {
        Self::new()
    }
}

impl FakeDockerBackend {
    pub fn new() -> Self {
        let (events_tx, _) = broadcast::channel(256);
        let mut state = FakeState {
            next_id: 1,
            next_ip_octet: 2,
            info: DockerInfo {
                server_version: "27.0.0-fake".to_string(),
                operating_system: "FakeOS".to_string(),
                architecture: "x86_64".to_string(),
                os_type: "linux".to_string(),
                containers_running: 0,
            },
            ..Default::default()
        };
        state.images.insert("python:3.12-alpine".to_string());
        Self {
            state: Arc::new(Mutex::new(state)),
            events_tx,
            exec_handler: Arc::new(Mutex::new(None)),
        }
    }

    pub fn set_exec_handler(&self, handler: FakeExecHandler) {
        *self.exec_handler.lock().unwrap() = Some(handler);
    }

    pub fn add_overlapping_subnet(&self, subnet: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .overlapping_subnets
            .insert(subnet.into());
    }

    pub fn set_container_logs(&self, name: impl Into<String>, logs: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .container_logs
            .insert(name.into(), logs.into());
    }

    pub fn set_fail_start(&self, name: impl Into<String>) {
        self.state
            .lock()
            .unwrap()
            .fail_start_for
            .insert(name.into());
    }

    pub fn add_image(&self, image: impl Into<String>) {
        self.state.lock().unwrap().images.insert(image.into());
    }

    pub fn uploaded_tars(&self) -> Vec<UploadedTar> {
        self.state.lock().unwrap().uploaded_tars.clone()
    }

    pub fn exec_history(&self) -> Vec<ExecRequest> {
        self.state.lock().unwrap().exec_history.clone()
    }

    pub fn emit_event(&self, event: ContainerLifecycleEvent) {
        let _ = self.events_tx.send(event);
    }

    pub fn emit_lifecycle(
        &self,
        kind: LifecycleEventKind,
        container_id: &str,
        container_name: &str,
        exit_code: Option<i64>,
    ) {
        let _ = self.events_tx.send(ContainerLifecycleEvent {
            kind,
            container_id: container_id.to_string(),
            container_name: Some(container_name.to_string()),
            image: None,
            exit_code,
            timestamp: 0,
            attributes: HashMap::new(),
        });
    }

    fn find_key(state: &FakeState, id_or_name: &str) -> Option<String> {
        if state.containers.contains_key(id_or_name) {
            return Some(id_or_name.to_string());
        }
        state
            .containers
            .iter()
            .find(|(_, c)| c.id == id_or_name || c.id.starts_with(id_or_name))
            .map(|(k, _)| k.clone())
    }
}

impl DockerBackend for FakeDockerBackend {
    fn create_container(&self, spec: ContainerCreateSpec) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let resolved = resolve_cgroups(&spec.cgroups)?;

            let mut ports_map: HashMap<String, Vec<String>> = HashMap::new();
            if let Some(ssh_port) = spec.ssh_port {
                let pm = loopback_ssh_port_mapping(ssh_port)?;
                ports_map.insert(
                    pm.container_key(),
                    vec![format!("{}:{}", pm.host_ip.unwrap_or_default(), ssh_port)],
                );
            }
            for raw in &spec.ports {
                let pm = parse_port_binding(raw)?;
                if let Some(hp) = pm.host_port {
                    let entry = ports_map.entry(pm.container_key()).or_default();
                    let bind = match pm.host_ip {
                        Some(ip) => format!("{ip}:{hp}"),
                        None => hp.to_string(),
                    };
                    entry.push(bind);
                }
            }

            let mut state = self.state.lock().unwrap();
            if state.containers.contains_key(&spec.name) {
                return Err(DockerError::Conflict(format!(
                    "Container name '/{}' is already in use.",
                    spec.name
                )));
            }

            let id = format!("{:064x}", state.next_id);
            state.next_id += 1;

            let mut network_ips = HashMap::new();
            let mut ip_address = String::new();
            if let Some(net) = &spec.network {
                let octet = state.next_ip_octet;
                state.next_ip_octet = state.next_ip_octet.wrapping_add(1).max(2);
                let subnet_prefix = state
                    .networks
                    .get(net)
                    .and_then(|n| n.subnets.first())
                    .and_then(|s| s.split('.').take(2).collect::<Vec<_>>().join(".").into())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "172.31".to_string());
                ip_address = format!("{subnet_prefix}.0.{octet}");
                network_ips.insert(net.clone(), ip_address.clone());
            }

            let mounts = resolved
                .binds
                .iter()
                .filter_map(|b| {
                    let mut it = b.splitn(3, ':');
                    let src = it.next()?;
                    let dst = it.next()?;
                    let mode = it.next().unwrap_or("rw");
                    Some(MountInfo {
                        source: src.to_string(),
                        destination: dst.to_string(),
                        rw: !mode.split(',').any(|t| t == "ro"),
                    })
                })
                .collect();

            state.containers.insert(
                spec.name.clone(),
                ContainerInspectInfo {
                    id: id.clone(),
                    name: spec.name,
                    image: spec.image,
                    running: false,
                    status: "created".to_string(),
                    exit_code: 0,
                    oom_killed: false,
                    ip_address,
                    network_ips,
                    started_at: None,
                    nano_cpus: resolved.nano_cpus,
                    memory: resolved.memory_bytes,
                    memory_swap: resolved.memory_swap_bytes,
                    pids_limit: resolved.pids_limit,
                    mounts,
                    ports: ports_map,
                },
            );

            Ok(id)
        })
    }

    fn start_container<'a>(&'a self, id_or_name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (id, name) = {
                let mut state = self.state.lock().unwrap();
                let key = Self::find_key(&state, id_or_name)
                    .ok_or_else(|| DockerError::NotFound(id_or_name.to_string()))?;
                if state.fail_start_for.contains(&key) {
                    return Err(DockerError::Api(format!(
                        "Simulated start failure for '{key}'"
                    )));
                }
                let c = state.containers.get_mut(&key).unwrap();
                c.running = true;
                c.status = "running".to_string();
                c.started_at = Some("2026-01-01T00:00:00Z".to_string());
                (c.id.clone(), c.name.clone())
            };
            self.emit_lifecycle(LifecycleEventKind::Start, &id, &name, None);
            Ok(())
        })
    }

    fn stop_container<'a>(
        &'a self,
        id_or_name: &'a str,
        _timeout_secs: i64,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let (id, name) = {
                let mut state = self.state.lock().unwrap();
                let key = Self::find_key(&state, id_or_name)
                    .ok_or_else(|| DockerError::NotFound(id_or_name.to_string()))?;
                let c = state.containers.get_mut(&key).unwrap();
                c.running = false;
                c.status = "exited".to_string();
                (c.id.clone(), c.name.clone())
            };
            self.emit_lifecycle(LifecycleEventKind::Stop, &id, &name, Some(0));
            Ok(())
        })
    }

    fn remove_container<'a>(
        &'a self,
        id_or_name: &'a str,
        force: bool,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let key = Self::find_key(&state, id_or_name)
                .ok_or_else(|| DockerError::NotFound(id_or_name.to_string()))?;
            if !force && state.containers.get(&key).is_some_and(|c| c.running) {
                return Err(DockerError::Conflict(format!(
                    "Cannot remove running container '{key}' without force."
                )));
            }
            state.containers.remove(&key);
            state.container_logs.remove(&key);
            Ok(())
        })
    }

    fn inspect_container<'a>(
        &'a self,
        id_or_name: &'a str,
    ) -> BoxFuture<'a, Result<ContainerInspectInfo>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            let key = Self::find_key(&state, id_or_name)
                .ok_or_else(|| DockerError::NotFound(id_or_name.to_string()))?;
            Ok(state.containers[&key].clone())
        })
    }

    fn list_containers<'a>(
        &'a self,
        all: bool,
        name_prefix: Option<&'a str>,
    ) -> BoxFuture<'a, Result<Vec<ContainerInspectInfo>>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            let out = state
                .containers
                .values()
                .filter(|c| all || c.running)
                .filter(|c| name_prefix.map(|p| c.name.starts_with(p)).unwrap_or(true))
                .cloned()
                .collect();
            Ok(out)
        })
    }

    fn exec(&self, req: ExecRequest) -> BoxFuture<'_, Result<ExecOutput>> {
        Box::pin(async move {
            if req.cmd.is_empty() {
                return Err(DockerError::Validation(
                    "Exec command must not be empty.".to_string(),
                ));
            }
            {
                let mut state = self.state.lock().unwrap();
                let key = Self::find_key(&state, &req.target)
                    .ok_or_else(|| DockerError::NotFound(req.target.clone()))?;
                if !state.containers[&key].running {
                    return Err(DockerError::Conflict(format!(
                        "Container '{key}' is not running."
                    )));
                }
                state.exec_history.push(req.clone());
            }

            let handler = self.exec_handler.lock().unwrap().clone();
            if let Some(h) = handler {
                return h(&req);
            }

            // Default echo support for smoke tests
            if req.cmd.first().map(String::as_str) == Some("echo") {
                let text = req.cmd[1..].join(" ");
                return Ok(ExecOutput {
                    exit_code: 0,
                    stdout: format!("{text}\n"),
                    stderr: String::new(),
                });
            }

            Ok(ExecOutput {
                exit_code: 0,
                stdout: String::new(),
                stderr: String::new(),
            })
        })
    }

    fn upload_tar<'a>(
        &'a self,
        id_or_name: &'a str,
        dest_path: &'a str,
        tar_bytes: Vec<u8>,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let key = Self::find_key(&state, id_or_name)
                .ok_or_else(|| DockerError::NotFound(id_or_name.to_string()))?;
            state.uploaded_tars.push(UploadedTar {
                container: key,
                dest_path: dest_path.to_string(),
                bytes: tar_bytes,
            });
            Ok(())
        })
    }

    fn logs<'a>(
        &'a self,
        id_or_name: &'a str,
        _opts: LogsOptions,
    ) -> BoxFuture<'a, Result<String>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            let key = Self::find_key(&state, id_or_name)
                .ok_or_else(|| DockerError::NotFound(id_or_name.to_string()))?;
            Ok(state.container_logs.get(&key).cloned().unwrap_or_default())
        })
    }

    fn events(&self, filter: ContainerEventFilter) -> BoxFuture<'_, Result<EventStream>> {
        Box::pin(async move {
            let rx = self.events_tx.subscribe();
            let stream = futures_util::stream::unfold(rx, move |mut rx| {
                let filter = filter.clone();
                async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                if filter.matches(&ev) {
                                    return Some((Ok(ev), rx));
                                }
                            }
                            Err(broadcast::error::RecvError::Closed) => return None,
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        }
                    }
                }
            });
            Ok(Box::pin(stream.boxed()) as EventStream)
        })
    }

    fn volume_create<'a>(
        &'a self,
        name: &'a str,
        driver: &'a str,
    ) -> BoxFuture<'a, Result<VolumeInfo>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            let info = VolumeInfo {
                name: name.to_string(),
                driver: if driver.is_empty() {
                    "local".to_string()
                } else {
                    driver.to_string()
                },
                mountpoint: format!("/var/lib/docker/volumes/{name}/_data"),
            };
            state.volumes.insert(name.to_string(), info.clone());
            Ok(info)
        })
    }

    fn volume_inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<VolumeInfo>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            state
                .volumes
                .get(name)
                .cloned()
                .ok_or_else(|| DockerError::NotFound(format!("volume '{name}' not found")))
        })
    }

    fn volume_rm<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state
                .volumes
                .remove(name)
                .map(|_| ())
                .ok_or_else(|| DockerError::NotFound(format!("volume '{name}' not found")))
        })
    }

    fn network_create(&self, spec: NetworkCreateSpec) -> BoxFuture<'_, Result<NetworkInfo>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            if let Some(subnet) = &spec.subnet {
                if state.overlapping_subnets.contains(subnet) {
                    return Err(DockerError::IpamOverlap(format!(
                        "Pool overlaps with other one on this address space ({subnet})"
                    )));
                }
            }
            if state.networks.contains_key(&spec.name) {
                return Err(DockerError::Conflict(format!(
                    "network with name {} already exists",
                    spec.name
                )));
            }
            let id = format!("net_{:012x}", state.next_id);
            state.next_id += 1;
            let subnet = spec
                .subnet
                .unwrap_or_else(|| format!("172.31.{}.0/24", (state.next_id % 200) + 1));
            let info = NetworkInfo {
                id,
                name: spec.name.clone(),
                driver: spec.driver,
                subnets: vec![subnet],
            };
            state.networks.insert(spec.name, info.clone());
            Ok(info)
        })
    }

    fn network_inspect<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<NetworkInfo>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            state
                .networks
                .get(name)
                .cloned()
                .ok_or_else(|| DockerError::NotFound(format!("network '{name}' not found")))
        })
    }

    fn network_rm<'a>(&'a self, name: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let mut state = self.state.lock().unwrap();
            state
                .networks
                .remove(name)
                .map(|_| ())
                .ok_or_else(|| DockerError::NotFound(format!("network '{name}' not found")))
        })
    }

    fn pull_image<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.state.lock().unwrap().images.insert(image.to_string());
            Ok(())
        })
    }

    fn image_exists<'a>(&'a self, image: &'a str) -> BoxFuture<'a, Result<bool>> {
        Box::pin(async move { Ok(self.state.lock().unwrap().images.contains(image)) })
    }

    fn info(&self) -> BoxFuture<'_, Result<DockerInfo>> {
        Box::pin(async move {
            let state = self.state.lock().unwrap();
            let mut info = state.info.clone();
            info.containers_running =
                state.containers.values().filter(|c| c.running).count() as i64;
            Ok(info)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cgroups::CgroupLimits;

    #[tokio::test]
    async fn fake_backend_full_lifecycle_and_events() {
        let backend = FakeDockerBackend::new();
        let mut events = backend
            .events(ContainerEventFilter {
                containers: vec!["sb-test".to_string()],
                kinds: vec![],
            })
            .await
            .unwrap();

        backend
            .network_create(NetworkCreateSpec {
                name: "test_net".to_string(),
                driver: "bridge".to_string(),
                subnet: None,
                labels: HashMap::new(),
            })
            .await
            .unwrap();
        backend.volume_create("test_vol", "local").await.unwrap();

        let cid = backend
            .create_container(ContainerCreateSpec {
                name: "sb-test".to_string(),
                image: "python:3.12-alpine".to_string(),
                command: vec![
                    "tail".to_string(),
                    "-f".to_string(),
                    "/dev/null".to_string(),
                ],
                network: Some("test_net".to_string()),
                ssh_port: Some(2222),
                cgroups: CgroupLimits {
                    cpus: Some(0.5),
                    memory: Some("256m".to_string()),
                    pids_limit: Some(64),
                    volumes: vec!["test_vol:/workspace".to_string()],
                    ..Default::default()
                },
                ..Default::default()
            })
            .await
            .unwrap();

        assert!(!cid.is_empty());
        backend.start_container("sb-test").await.unwrap();

        let ev_start = events.next().await.unwrap().unwrap();
        assert_eq!(ev_start.kind, LifecycleEventKind::Start);
        assert_eq!(ev_start.container_name.as_deref(), Some("sb-test"));

        let info = backend.inspect_container("sb-test").await.unwrap();
        assert!(info.running);
        assert_eq!(info.nano_cpus, Some(500_000_000));
        assert_eq!(info.memory, Some(268_435_456));
        assert_eq!(info.memory_swap, Some(268_435_456));
        assert_eq!(info.pids_limit, Some(64));
        assert_eq!(
            info.ports.get("22/tcp").unwrap(),
            &vec!["127.0.0.1:2222".to_string()]
        );

        let out = backend
            .exec(ExecRequest {
                target: "sb-test".to_string(),
                cmd: vec!["echo".to_string(), "hello".to_string()],
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(out.exit_code, 0);
        assert_eq!(out.stdout.trim(), "hello");

        backend.stop_container("sb-test", 1).await.unwrap();
        let ev_stop = events.next().await.unwrap().unwrap();
        assert_eq!(ev_stop.kind, LifecycleEventKind::Stop);

        backend.remove_container("sb-test", true).await.unwrap();
        backend.volume_rm("test_vol").await.unwrap();
        backend.network_rm("test_net").await.unwrap();
    }

    #[tokio::test]
    async fn fake_backend_rejects_non_loopback_ssh_and_reports_ipam_overlap() {
        let backend = FakeDockerBackend::new();
        let res = backend
            .create_container(ContainerCreateSpec {
                name: "bad-ssh".to_string(),
                image: "python:3.12-alpine".to_string(),
                ports: vec!["0.0.0.0:2222:22".to_string()],
                ..Default::default()
            })
            .await;
        assert!(res.is_err());

        backend.add_overlapping_subnet("172.28.0.0/16");
        let net_res = backend
            .network_create(NetworkCreateSpec {
                name: "overlap_net".to_string(),
                driver: "bridge".to_string(),
                subnet: Some("172.28.0.0/16".to_string()),
                labels: HashMap::new(),
            })
            .await;
        assert!(net_res.unwrap_err().is_ipam_overlap());
    }
}
