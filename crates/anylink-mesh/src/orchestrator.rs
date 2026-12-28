//! Native multi-container mesh orchestrator powered by `anylink-docker`.
//!
//! Features:
//! - Concurrent provisioning via `tokio::task::JoinSet` (respecting `depends_on` tiers)
//! - Safe Docker IPAM handling (omits default colliding `172.28.0.0/16` subnet and
//!   auto-falls back to Docker IPAM on pool overlap errors)
//! - Zero-shell `src` upload using in-memory `tar` + `upload_tar`
//! - Reverse-dependency teardown (`down`)
//! - Rollback of in-flight resources on partial failure
//! - Atomic `.mesh_state.json` persistence

use crate::archive::build_tar_from_path;
use crate::error::{MeshError, Result};
use crate::schema::{
    ContainerStateEntry, MeshState, MeshTopology, ServiceConfig, load_state, load_topology,
    remove_state, resolve_network_subnet, save_state,
};
use anylink_docker::backend::{
    ContainerCreateSpec, DockerBackend, ExecRequest, LogsOptions, NetworkCreateSpec,
};
use anylink_docker::cgroups::CgroupLimits;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::task::JoinSet;
use tracing::warn;

/// Result JSON schema for `mesh up --json` (matches `scripts/mesh_orchestrator.py`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshUpReport {
    pub status: String,
    pub mesh: String,
    pub network: String,
    pub volumes: Vec<String>,
    pub containers: BTreeMap<String, String>,
    pub duration_seconds: f64,
}

/// Result JSON schema for `mesh down --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshDownReport {
    pub status: String,
    pub mesh: String,
    pub removed_containers: Vec<String>,
    pub removed_volumes: Vec<String>,
    pub removed_networks: Vec<String>,
}

/// Result JSON schema for `mesh exec --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshExecReport {
    pub status: String,
    pub service: String,
    pub container: String,
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: f64,
}

/// Per-service status entry inside `MeshStatusReport`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub container: String,
    pub running: bool,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_address: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nano_cpus: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids_limit: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Result JSON schema for `mesh status --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshStatusReport {
    pub mesh: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub network: Option<String>,
    pub network_active: bool,
    pub services: BTreeMap<String, ServiceStatus>,
    pub healthy: bool,
}

/// Result JSON schema for `mesh heal --json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeshHealReport {
    pub status: String,
    pub healed: Vec<String>,
}

/// Orchestrates multi-container AnyLink meshes over any [`DockerBackend`].
#[derive(Clone)]
pub struct MeshOrchestrator {
    backend: Arc<dyn DockerBackend>,
}

impl MeshOrchestrator {
    pub fn new(backend: Arc<dyn DockerBackend>) -> Self {
        Self { backend }
    }

    pub fn backend(&self) -> &Arc<dyn DockerBackend> {
        &self.backend
    }

    /// Ensures a bridge/overlay network exists, omitting the default colliding subnet
    /// (`172.28.0.0/16`) and retrying with Docker IPAM if an explicit subnet overlaps.
    async fn ensure_network(
        &self,
        net_name: &str,
        driver: &str,
        configured_subnet: Option<&str>,
    ) -> Result<bool> {
        if self.backend.network_inspect(net_name).await.is_ok() {
            return Ok(false);
        }

        let subnet = resolve_network_subnet(configured_subnet);
        if configured_subnet
            .map(str::trim)
            .is_some_and(|s| s == crate::schema::DEFAULT_COLLIDING_SUBNET)
        {
            warn!(
                network = net_name,
                subnet = crate::schema::DEFAULT_COLLIDING_SUBNET,
                "Omitting default colliding subnet; letting Docker IPAM allocate automatically"
            );
        }

        let spec = NetworkCreateSpec {
            name: net_name.to_string(),
            driver: driver.to_string(),
            subnet: subnet.clone(),
            labels: HashMap::new(),
        };

        match self.backend.network_create(spec).await {
            Ok(_) => Ok(true),
            Err(err) if subnet.is_some() && err.is_ipam_overlap() => {
                warn!(
                    network = net_name,
                    subnet = subnet.as_deref().unwrap_or(""),
                    error = %err,
                    "Configured subnet overlaps existing Docker network; retrying with automatic Docker IPAM"
                );
                let fallback = NetworkCreateSpec {
                    name: net_name.to_string(),
                    driver: driver.to_string(),
                    subnet: None,
                    labels: HashMap::new(),
                };
                self.backend.network_create(fallback).await?;
                Ok(true)
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Provisions network, shared named volumes, and all mesh containers concurrently.
    pub async fn up(&self, mesh_file: &Path) -> Result<MeshUpReport> {
        let topology = load_topology(mesh_file)?;
        topology.validate()?;

        let mesh_name = topology.resolved_mesh_name();
        let net_name = topology.resolved_network_name();
        let driver = topology.resolved_driver().to_string();
        let volumes = topology.resolved_volumes();
        let tiers = topology.dependency_tiers()?;
        let mesh_dir = mesh_file
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();

        let t0 = Instant::now();
        let mut created_volumes: Vec<String> = Vec::new();
        let mut created_containers: Vec<String> = Vec::new();

        // 1. Network
        let created_network = self
            .ensure_network(&net_name, &driver, topology.network.subnet.as_deref())
            .await?;

        // 2. Named Volumes (concurrent)
        let mut vol_names: Vec<String> = Vec::with_capacity(volumes.len());
        let mut vol_set = JoinSet::new();
        for (vol_name, vol_cfg) in volumes {
            let backend = Arc::clone(&self.backend);
            let vol_driver = vol_cfg.driver;
            vol_set.spawn(async move {
                let existed = backend.volume_inspect(&vol_name).await.is_ok();
                if !existed {
                    backend.volume_create(&vol_name, &vol_driver).await?;
                }
                Ok::<(String, bool), MeshError>((vol_name, !existed))
            });
        }
        while let Some(joined) = vol_set.join_next().await {
            match joined {
                Ok(Ok((vname, newly_created))) => {
                    if newly_created {
                        created_volumes.push(vname.clone());
                    }
                    vol_names.push(vname);
                }
                Ok(Err(e)) => {
                    self.rollback(
                        &created_containers,
                        &created_volumes,
                        created_network,
                        &net_name,
                    )
                    .await;
                    return Err(e);
                }
                Err(je) => {
                    self.rollback(
                        &created_containers,
                        &created_volumes,
                        created_network,
                        &net_name,
                    )
                    .await;
                    return Err(MeshError::ServiceError(format!(
                        "Volume task panicked: {je}"
                    )));
                }
            }
        }
        vol_names.sort();

        // 3. Provision services tier-by-tier, parallelizing within each tier via JoinSet
        let mut container_map: BTreeMap<String, ContainerStateEntry> = BTreeMap::new();
        for tier in tiers {
            let mut svc_set = JoinSet::new();
            for svc_name in tier {
                let svc_cfg = topology.services[&svc_name].clone();
                let backend = Arc::clone(&self.backend);
                let mesh_name = mesh_name.clone();
                let net_name = net_name.clone();
                let mesh_dir = mesh_dir.clone();

                svc_set.spawn(async move {
                    provision_single_service(
                        &backend, &mesh_name, &net_name, &mesh_dir, &svc_name, &svc_cfg,
                    )
                    .await
                });
            }

            while let Some(joined) = svc_set.join_next().await {
                match joined {
                    Ok(Ok(entry)) => {
                        created_containers.push(entry.name.clone());
                        container_map.insert(entry.service.clone(), entry);
                    }
                    Ok(Err(e)) => {
                        self.rollback(
                            &created_containers,
                            &created_volumes,
                            created_network,
                            &net_name,
                        )
                        .await;
                        return Err(e);
                    }
                    Err(je) => {
                        self.rollback(
                            &created_containers,
                            &created_volumes,
                            created_network,
                            &net_name,
                        )
                        .await;
                        return Err(MeshError::ServiceError(format!(
                            "Service provisioning task panicked: {je}"
                        )));
                    }
                }
            }
        }

        let duration = round_decimals(t0.elapsed().as_secs_f64(), 3);

        // 4. Atomic .mesh_state.json write
        let state = MeshState {
            mesh_name: mesh_name.clone(),
            mesh_file: mesh_file.display().to_string(),
            network: net_name.clone(),
            volumes: vol_names.clone(),
            containers: container_map.clone(),
            created_at: Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        };
        save_state(mesh_file, &state)?;

        let containers_summary = container_map
            .into_iter()
            .map(|(k, v)| (k, v.name))
            .collect();

        Ok(MeshUpReport {
            status: "success".to_string(),
            mesh: mesh_name,
            network: net_name,
            volumes: vol_names,
            containers: containers_summary,
            duration_seconds: duration,
        })
    }

    /// Best-effort rollback of newly created resources when `up` fails mid-flight.
    async fn rollback(
        &self,
        containers: &[String],
        volumes: &[String],
        created_network: bool,
        net_name: &str,
    ) {
        for cname in containers {
            let _ = self.backend.remove_container(cname, true).await;
        }
        for vol in volumes {
            let _ = self.backend.volume_rm(vol).await;
        }
        if created_network {
            let _ = self.backend.network_rm(net_name).await;
        }
    }

    /// Tears down containers (in reverse dependency order), shared volumes (unless
    /// `keep_volumes` is true), bridge network, and `.mesh_state.json`.
    pub async fn down(&self, mesh_file: &Path, keep_volumes: bool) -> Result<MeshDownReport> {
        let state = load_state(mesh_file);
        let topology = load_topology(mesh_file).ok();

        let mesh_name = state
            .as_ref()
            .map(|s| s.mesh_name.clone())
            .or_else(|| topology.as_ref().map(MeshTopology::resolved_mesh_name))
            .unwrap_or_else(|| "multi_agent_mesh".to_string());

        let net_name = state
            .as_ref()
            .map(|s| s.network.clone())
            .or_else(|| topology.as_ref().map(MeshTopology::resolved_network_name));

        // Build reverse-dependency container order
        let mut ordered_containers: Vec<String> = Vec::new();
        let mut seen_containers: BTreeSet<String> = BTreeSet::new();

        if let Some(topo) = &topology {
            if let Ok(tiers) = topo.dependency_tiers() {
                for tier in tiers.into_iter().rev() {
                    for svc_name in tier {
                        let cname = state
                            .as_ref()
                            .and_then(|s| s.containers.get(&svc_name))
                            .map(|e| e.name.clone())
                            .unwrap_or_else(|| {
                                topo.services[&svc_name]
                                    .resolved_container_name(&mesh_name, &svc_name)
                            });
                        if seen_containers.insert(cname.clone()) {
                            ordered_containers.push(cname);
                        }
                    }
                }
            } else {
                for (svc_name, svc_cfg) in &topo.services {
                    let cname = svc_cfg.resolved_container_name(&mesh_name, svc_name);
                    if seen_containers.insert(cname.clone()) {
                        ordered_containers.push(cname);
                    }
                }
            }
        }

        if let Some(st) = &state {
            for entry in st.containers.values() {
                if seen_containers.insert(entry.name.clone()) {
                    ordered_containers.push(entry.name.clone());
                }
            }
        }

        // 1. Stop & remove containers in reverse-dependency order
        let mut removed_containers = Vec::new();
        for cname in ordered_containers {
            let _ = self.backend.stop_container(&cname, 3).await;
            if self.backend.remove_container(&cname, true).await.is_ok() {
                removed_containers.push(cname);
            }
        }

        // 2. Remove shared volumes
        let mut removed_volumes = Vec::new();
        if !keep_volumes {
            let mut vols_to_remove: BTreeSet<String> = BTreeSet::new();
            if let Some(st) = &state {
                for v in &st.volumes {
                    vols_to_remove.insert(v.clone());
                }
            }
            if let Some(topo) = &topology {
                for v in topo.resolved_volumes().keys() {
                    vols_to_remove.insert(v.clone());
                }
            }
            for vol in vols_to_remove {
                if self.backend.volume_rm(&vol).await.is_ok() {
                    removed_volumes.push(vol);
                }
            }
        }

        // 3. Remove network
        let mut removed_networks = Vec::new();
        if let Some(net) = net_name {
            if !net.is_empty() && self.backend.network_rm(&net).await.is_ok() {
                removed_networks.push(net);
            }
        }

        // 4. Remove state file
        remove_state(mesh_file);

        Ok(MeshDownReport {
            status: "success".to_string(),
            mesh: mesh_name,
            removed_containers,
            removed_volumes,
            removed_networks,
        })
    }

    /// Executes a command inside a mesh service container, capturing stdout, stderr, and exit code.
    pub async fn exec(
        &self,
        mesh_file: &Path,
        service: &str,
        mut cmd: Vec<String>,
        user: Option<String>,
        workdir: Option<String>,
    ) -> Result<MeshExecReport> {
        if cmd.first().map(String::as_str) == Some("--") {
            cmd.remove(0);
        }
        if cmd.is_empty() {
            return Err(MeshError::ServiceError(
                "No command specified to execute.".to_string(),
            ));
        }

        let cname = resolve_target_container(mesh_file, service);
        let t0 = Instant::now();
        let output = self
            .backend
            .exec(ExecRequest {
                target: cname.clone(),
                cmd,
                user,
                workdir,
                env: Vec::new(),
                detached: false,
            })
            .await?;
        let duration_ms = round_decimals(t0.elapsed().as_secs_f64() * 1000.0, 2);

        Ok(MeshExecReport {
            status: if output.exit_code == 0 {
                "success".to_string()
            } else {
                "error".to_string()
            },
            service: service.to_string(),
            container: cname,
            exit_code: output.exit_code,
            stdout: output.stdout,
            stderr: output.stderr,
            duration_ms,
        })
    }

    /// Inspects the health of the mesh network and every configured service.
    pub async fn status(&self, mesh_file: &Path) -> Result<MeshStatusReport> {
        let state = load_state(mesh_file);
        let topology = load_topology(mesh_file).ok();

        let mesh_name = state
            .as_ref()
            .map(|s| s.mesh_name.clone())
            .or_else(|| topology.as_ref().map(MeshTopology::resolved_mesh_name))
            .unwrap_or_else(|| "multi_agent_mesh".to_string());

        let net_name = state
            .as_ref()
            .map(|s| s.network.clone())
            .or_else(|| topology.as_ref().map(MeshTopology::resolved_network_name));

        let network_active = match net_name.as_deref() {
            Some(n) if !n.is_empty() => self.backend.network_inspect(n).await.is_ok(),
            _ => false,
        };

        let mut targets: BTreeMap<String, String> = BTreeMap::new();
        if let Some(st) = &state {
            for (svc, entry) in &st.containers {
                targets.insert(svc.clone(), entry.name.clone());
            }
        } else if let Some(topo) = &topology {
            for (svc, cfg) in &topo.services {
                targets.insert(svc.clone(), cfg.resolved_container_name(&mesh_name, svc));
            }
        }

        let mut services = BTreeMap::new();
        let mut all_healthy = !targets.is_empty();

        for (svc_name, cname) in targets {
            let svc_status = match self.backend.inspect_container(&cname).await {
                Ok(info) => {
                    if !info.running {
                        all_healthy = false;
                    }
                    ServiceStatus {
                        container: cname,
                        running: info.running,
                        status: info.status,
                        exit_code: Some(info.exit_code),
                        ip_address: Some(info.ip_address),
                        started_at: info.started_at,
                        nano_cpus: info.nano_cpus,
                        memory: info.memory,
                        pids_limit: info.pids_limit,
                        error: None,
                    }
                }
                Err(e) => {
                    all_healthy = false;
                    let status = if e.is_not_found() {
                        "not_found".to_string()
                    } else {
                        "error".to_string()
                    };
                    let err_msg = if e.is_not_found() {
                        None
                    } else {
                        Some(e.to_string())
                    };
                    ServiceStatus {
                        container: cname,
                        running: false,
                        status,
                        exit_code: None,
                        ip_address: None,
                        started_at: None,
                        nano_cpus: None,
                        memory: None,
                        pids_limit: None,
                        error: err_msg,
                    }
                }
            };
            services.insert(svc_name, svc_status);
        }

        Ok(MeshStatusReport {
            mesh: mesh_name,
            network: net_name,
            network_active,
            services,
            healthy: all_healthy,
        })
    }

    /// Repairs missing mesh network and restarts (or reprovisions) dead/stopped containers.
    pub async fn heal(
        &self,
        mesh_file: &Path,
        target_service: Option<&str>,
    ) -> Result<MeshHealReport> {
        let state = load_state(mesh_file);
        let topology = load_topology(mesh_file).ok();

        let net_name = state
            .as_ref()
            .map(|s| s.network.clone())
            .or_else(|| topology.as_ref().map(MeshTopology::resolved_network_name));

        let mut healed = Vec::new();

        if let Some(net) = net_name.as_deref() {
            if !net.is_empty() && self.backend.network_inspect(net).await.is_err() {
                let driver = topology
                    .as_ref()
                    .map(MeshTopology::resolved_driver)
                    .unwrap_or("bridge");
                let subnet = topology.as_ref().and_then(|t| t.network.subnet.as_deref());
                let _ = self.ensure_network(net, driver, subnet).await?;
                healed.push(format!("recreated_network:{net}"));
            }
        }

        let Some(st) = state else {
            return Ok(MeshHealReport {
                status: "success".to_string(),
                healed,
            });
        };

        for (svc_name, entry) in &st.containers {
            if let Some(target) = target_service {
                if svc_name != target {
                    continue;
                }
            }
            let is_running = self
                .backend
                .inspect_container(&entry.name)
                .await
                .map(|i| i.running)
                .unwrap_or(false);

            if !is_running {
                if self.backend.start_container(&entry.name).await.is_ok() {
                    healed.push(format!("restarted_container:{}", entry.name));
                } else if topology
                    .as_ref()
                    .is_some_and(|t| t.services.contains_key(svc_name))
                {
                    self.up(mesh_file).await?;
                    healed.push("reprovisioned_mesh".to_string());
                    break;
                }
            }
        }

        Ok(MeshHealReport {
            status: "success".to_string(),
            healed,
        })
    }
}

async fn provision_single_service(
    backend: &Arc<dyn DockerBackend>,
    mesh_name: &str,
    net_name: &str,
    mesh_dir: &Path,
    svc_name: &str,
    svc_cfg: &ServiceConfig,
) -> Result<ContainerStateEntry> {
    let cname = svc_cfg.resolved_container_name(mesh_name, svc_name);
    let image = svc_cfg.resolved_image();
    let workdir = svc_cfg.resolved_workdir();
    let command = svc_cfg.resolved_command();

    // Clean up prior instance if it exists
    if backend.inspect_container(&cname).await.is_ok() {
        let _ = backend.remove_container(&cname, true).await;
    }

    // Auto-pull missing image before creating the container
    if !backend.image_exists(&image).await? {
        tracing::info!(service = svc_name, image = %image, "Image not present locally; pulling");
        backend.pull_image(&image).await?;
    }

    let env: Vec<String> = svc_cfg
        .env
        .iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();

    let spec = ContainerCreateSpec {
        name: cname.clone(),
        image: image.clone(),
        command,
        entrypoint: None,
        workdir: Some(workdir.clone()),
        env,
        network: Some(net_name.to_string()),
        network_aliases: vec![svc_name.to_string(), cname.clone()],
        ports: svc_cfg.ports.clone(),
        ssh_port: None,
        cgroups: CgroupLimits {
            cpus: svc_cfg.cpus,
            memory: svc_cfg.memory.clone(),
            memory_swap: svc_cfg.memory_swap.clone(),
            pids_limit: svc_cfg.pids_limit,
            volumes: svc_cfg.volumes.clone(),
            storage_opt: svc_cfg.storage_opt.clone(),
        },
        restart_policy: None,
        labels: HashMap::new(),
    };

    let cid = backend.create_container(spec).await?;

    // Resolve optional `src` directory and upload via in-memory tar (no `docker cp` shelling)
    let src_candidate = match svc_cfg.src.as_deref() {
        Some(raw) if !raw.trim().is_empty() => {
            let p = Path::new(raw);
            let resolved = if p.is_absolute() {
                p.to_path_buf()
            } else {
                mesh_dir.join(p)
            };
            resolved.exists().then_some(resolved)
        }
        _ => {
            let sibling = mesh_dir.join(svc_name);
            sibling.is_dir().then_some(sibling)
        }
    };

    if let Some(src_path) = src_candidate {
        let tar_bytes = build_tar_from_path(&src_path)?;
        backend.upload_tar(&cname, &workdir, tar_bytes).await?;
    }

    backend.start_container(&cname).await?;

    // Verify container stays running (up to 20 x 50ms = 1s)
    let mut running = false;
    for _ in 0..20 {
        if let Ok(info) = backend.inspect_container(&cname).await {
            if info.running {
                running = true;
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    if !running {
        let logs = backend
            .logs(
                &cname,
                LogsOptions {
                    tail: Some(20),
                    stdout: true,
                    stderr: true,
                },
            )
            .await
            .unwrap_or_default();
        return Err(MeshError::ServiceError(format!(
            "Container {cname} failed to stay running. Logs:\n{logs}"
        )));
    }

    let short_id: String = cid.chars().take(12).collect();
    Ok(ContainerStateEntry {
        id: short_id,
        name: cname,
        image,
        service: svc_name.to_string(),
        cpus: svc_cfg.cpus,
        memory: svc_cfg.memory.clone(),
        pids_limit: svc_cfg.pids_limit,
    })
}

fn resolve_target_container(mesh_file: &Path, target: &str) -> String {
    if let Some(st) = load_state(mesh_file) {
        if let Some(entry) = st.containers.get(target) {
            return entry.name.clone();
        }
        if st.containers.values().any(|e| e.name == target) {
            return target.to_string();
        }
    }
    if let Ok(topo) = load_topology(mesh_file) {
        if let Some(cfg) = topo.services.get(target) {
            return cfg.resolved_container_name(&topo.resolved_mesh_name(), target);
        }
    }
    target.to_string()
}

pub(crate) fn round_decimals(val: f64, places: u32) -> f64 {
    let factor = 10f64.powi(places as i32);
    (val * factor).round() / factor
}

#[cfg(test)]
mod tests {
    use super::*;
    use anylink_docker::{ExecOutput, FakeDockerBackend};

    fn write_test_mesh(dir: &Path, subnet: &str) -> std::path::PathBuf {
        let prod_dir = dir.join("producer");
        std::fs::create_dir_all(&prod_dir).unwrap();
        std::fs::write(prod_dir.join("producer.py"), "print('prod')\n").unwrap();

        let mesh_file = dir.join("mesh.json");
        let content = serde_json::json!({
            "mesh_name": "unit_mesh",
            "network": {
                "name": "unit_net",
                "driver": "bridge",
                "subnet": subnet
            },
            "volumes": {
                "unit_contracts": {
                    "driver": "local",
                    "mount_path": "/shared/contracts"
                }
            },
            "services": {
                "producer": {
                    "image": "python:3.12-alpine",
                    "container_name": "unit-producer",
                    "command": ["python3", "-u", "/app/producer.py"],
                    "workdir": "/app",
                    "src": "./producer",
                    "cpus": 0.5,
                    "memory": "256m",
                    "memory_swap": "256m",
                    "pids_limit": 64,
                    "volumes": ["unit_contracts:/shared/contracts"],
                    "env": { "ROLE": "producer" }
                },
                "consumer": {
                    "image": "python:3.12-alpine",
                    "container_name": "unit-consumer",
                    "depends_on": ["producer"],
                    "cpus": 0.5,
                    "memory": "256m",
                    "pids_limit": 64,
                    "volumes": ["unit_contracts:/shared/contracts"],
                    "environment": { "ROLE": "consumer" }
                }
            }
        });
        std::fs::write(&mesh_file, serde_json::to_string_pretty(&content).unwrap()).unwrap();
        mesh_file
    }

    #[tokio::test]
    async fn up_uploads_tar_avoids_default_subnet_collision_and_down_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let mesh_file = write_test_mesh(dir.path(), "172.28.0.0/16");

        let fake = FakeDockerBackend::new();
        fake.add_overlapping_subnet("172.28.0.0/16");

        let orch = MeshOrchestrator::new(Arc::new(fake.clone()));
        let up = orch.up(&mesh_file).await.unwrap();
        assert_eq!(up.status, "success");
        assert_eq!(up.network, "unit_net");
        assert_eq!(up.volumes, vec!["unit_contracts"]);
        assert_eq!(
            up.containers.get("producer").map(String::as_str),
            Some("unit-producer")
        );
        assert_eq!(
            up.containers.get("consumer").map(String::as_str),
            Some("unit-consumer")
        );

        // Verify src directory uploaded via in-memory tar
        let tars = fake.uploaded_tars();
        assert_eq!(tars.len(), 1);
        assert_eq!(tars[0].container, "unit-producer");
        assert_eq!(tars[0].dest_path, "/app");
        assert!(!tars[0].bytes.is_empty());

        // Verify .mesh_state.json written atomically
        let state = load_state(&mesh_file).unwrap();
        assert_eq!(state.mesh_name, "unit_mesh");
        assert_eq!(state.containers.len(), 2);

        // Status healthy
        let status = orch.status(&mesh_file).await.unwrap();
        assert!(status.healthy);
        assert!(status.network_active);

        // Exec
        let exec = orch
            .exec(
                &mesh_file,
                "producer",
                vec!["--".into(), "echo".into(), "mesh_alive".into()],
                None,
                None,
            )
            .await
            .unwrap();
        assert_eq!(exec.status, "success");
        assert_eq!(exec.exit_code, 0);
        assert_eq!(exec.stdout.trim(), "mesh_alive");

        // Down cleans up everything
        let down = orch.down(&mesh_file, false).await.unwrap();
        assert_eq!(down.status, "success");
        // Consumer depends on producer, so consumer must be removed before producer
        assert_eq!(
            down.removed_containers,
            vec!["unit-consumer", "unit-producer"]
        );
        assert_eq!(down.removed_volumes, vec!["unit_contracts"]);
        assert_eq!(down.removed_networks, vec!["unit_net"]);
        assert!(load_state(&mesh_file).is_none());
    }

    #[tokio::test]
    async fn explicit_non_default_subnet_falls_back_to_ipam_on_overlap() {
        let dir = tempfile::tempdir().unwrap();
        let mesh_file = write_test_mesh(dir.path(), "172.30.0.0/16");

        let fake = FakeDockerBackend::new();
        fake.add_overlapping_subnet("172.30.0.0/16");

        let orch = MeshOrchestrator::new(Arc::new(fake.clone()));
        let up = orch.up(&mesh_file).await.unwrap();
        assert_eq!(up.status, "success");
        let net = fake.network_inspect("unit_net").await.unwrap();
        assert!(!net.subnets.contains(&"172.30.0.0/16".to_string()));
    }

    #[tokio::test]
    async fn heal_restarts_stopped_container_and_down_keep_volumes() {
        let dir = tempfile::tempdir().unwrap();
        let mesh_file = write_test_mesh(dir.path(), "172.32.0.0/16");
        let fake = FakeDockerBackend::new();
        fake.set_exec_handler(Arc::new(|_| {
            Ok(ExecOutput {
                exit_code: 0,
                stdout: "ok\n".to_string(),
                stderr: String::new(),
            })
        }));

        let orch = MeshOrchestrator::new(Arc::new(fake.clone()));
        orch.up(&mesh_file).await.unwrap();

        fake.stop_container("unit-producer", 1).await.unwrap();
        assert!(!orch.status(&mesh_file).await.unwrap().healthy);

        let heal = orch.heal(&mesh_file, Some("producer")).await.unwrap();
        assert!(
            heal.healed
                .contains(&"restarted_container:unit-producer".to_string())
        );
        assert!(orch.status(&mesh_file).await.unwrap().healthy);

        let down = orch.down(&mesh_file, true).await.unwrap();
        assert!(down.removed_volumes.is_empty());
        assert!(fake.volume_inspect("unit_contracts").await.is_ok());
    }

    #[tokio::test]
    async fn up_auto_pulls_missing_image() {
        let dir = tempfile::tempdir().unwrap();
        let mesh_file = dir.path().join("mesh.json");
        let missing_image = "ghcr.io/example/unpulled:1.0.0";
        let content = serde_json::json!({
            "mesh_name": "pull_mesh",
            "network": { "name": "pull_net", "driver": "bridge" },
            "services": {
                "worker": {
                    "image": missing_image,
                    "container_name": "pull-worker"
                }
            }
        });
        std::fs::write(&mesh_file, serde_json::to_string_pretty(&content).unwrap()).unwrap();

        let fake = FakeDockerBackend::new();
        assert!(!fake.image_exists(missing_image).await.unwrap());

        let orch = MeshOrchestrator::new(Arc::new(fake.clone()));
        let up = orch.up(&mesh_file).await.unwrap();
        assert_eq!(up.status, "success");
        assert!(fake.image_exists(missing_image).await.unwrap());
        let info = fake.inspect_container("pull-worker").await.unwrap();
        assert_eq!(info.image, missing_image);
        assert!(info.running);

        orch.down(&mesh_file, false).await.unwrap();
    }
}
