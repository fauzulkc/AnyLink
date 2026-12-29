//! Declarative `mesh.json` topology schema and atomic `.mesh_state.json` persistence.
//!
//! Accepts both canonical `mesh.json` (`volumes` map, `env` map, `mesh_name`) and
//! transpiler-generated `mesh.json` (`shared_volumes` array, `environment` map, `name`).

use crate::error::{MeshError, Result};
use anylink_core::registry::atomic_write_json;
use anylink_docker::cgroups::{
    parse_cpus, parse_memory_bytes, parse_pids_limit, parse_storage_opt, validate_volume_spec,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

/// Supported Docker network drivers for mesh topologies.
pub const ALLOWED_NETWORK_DRIVERS: &[&str] =
    &["bridge", "overlay", "macvlan", "ipvlan", "host", "none"];

/// Default hardcoded subnet emitted by legacy `mesh.json` / `manifest_transpiler.py`.
/// Omitted during network creation so Docker IPAM allocates cleanly without colliding.
pub const DEFAULT_COLLIDING_SUBNET: &str = "172.28.0.0/16";

/// Top-level `mesh.json` topology manifest.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MeshTopology {
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,
    #[serde(default, alias = "name")]
    pub mesh_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default)]
    pub network: NetworkConfig,
    /// Canonical volume map (`{ "mesh_contracts": { "driver": "local", "mount_path": "/shared/contracts" } }`).
    #[serde(default)]
    pub volumes: BTreeMap<String, VolumeConfig>,
    /// Transpiler volume array (`[{ "name": "mesh_contracts", "driver": "local", "mount_path": "/shared" }]`).
    #[serde(default)]
    pub shared_volumes: Vec<SharedVolumeEntry>,
    #[serde(default)]
    pub services: BTreeMap<String, ServiceConfig>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl MeshTopology {
    pub fn resolved_mesh_name(&self) -> String {
        self.mesh_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("multi_agent_mesh")
            .to_string()
    }

    pub fn resolved_network_name(&self) -> String {
        self.network
            .name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{}_net", self.resolved_mesh_name()))
    }

    pub fn resolved_driver(&self) -> &str {
        let d = self.network.driver.trim();
        if d.is_empty() { "bridge" } else { d }
    }

    /// Merges both `volumes` map and `shared_volumes` array into a single canonical map.
    pub fn resolved_volumes(&self) -> BTreeMap<String, VolumeConfig> {
        let mut merged = self.volumes.clone();
        for entry in &self.shared_volumes {
            let name = entry.name.trim();
            if name.is_empty() {
                continue;
            }
            merged
                .entry(name.to_string())
                .or_insert_with(|| VolumeConfig {
                    driver: entry.driver.clone(),
                    mount_path: entry.mount_path.clone(),
                });
        }
        merged
    }

    /// Validates network driver, optional CIDR subnet, non-empty services, and per-service cgroups.
    pub fn validate(&self) -> Result<()> {
        let driver = self.resolved_driver();
        if !ALLOWED_NETWORK_DRIVERS.contains(&driver) {
            return Err(MeshError::InvalidTopology(format!(
                "Invalid network driver: {driver}"
            )));
        }

        if let Some(subnet) = self.network.subnet.as_deref().map(str::trim)
            && !subnet.is_empty()
        {
            validate_cidr(subnet)?;
        }

        if self.services.is_empty() {
            return Err(MeshError::InvalidTopology(
                "Invalid topology: 'services' must be a non-empty dictionary.".to_string(),
            ));
        }

        for (svc_name, svc) in &self.services {
            if let Some(cpus) = svc.cpus {
                parse_cpus(cpus).map_err(|e| {
                    MeshError::InvalidTopology(format!("Service '{svc_name}': {e}"))
                })?;
            }
            if let Some(mem) = svc.memory.as_deref().filter(|s| !s.trim().is_empty()) {
                parse_memory_bytes(mem).map_err(|e| {
                    MeshError::InvalidTopology(format!("Service '{svc_name}': {e}"))
                })?;
            }
            if let Some(swap) = svc.memory_swap.as_deref().filter(|s| !s.trim().is_empty()) {
                parse_memory_bytes(swap).map_err(|e| {
                    MeshError::InvalidTopology(format!("Service '{svc_name}': {e}"))
                })?;
            }
            if let Some(pids) = svc.pids_limit {
                parse_pids_limit(pids).map_err(|e| {
                    MeshError::InvalidTopology(format!("Service '{svc_name}': {e}"))
                })?;
            }
            for v in &svc.volumes {
                if !v.trim().is_empty() {
                    validate_volume_spec(v).map_err(|e| {
                        MeshError::InvalidTopology(format!("Service '{svc_name}': {e}"))
                    })?;
                }
            }
            for sopt in &svc.storage_opt {
                if !sopt.trim().is_empty() {
                    parse_storage_opt(sopt).map_err(|e| {
                        MeshError::InvalidTopology(format!("Service '{svc_name}': {e}"))
                    })?;
                }
            }
            for dep in &svc.depends_on {
                if dep == svc_name {
                    return Err(MeshError::InvalidTopology(format!(
                        "Service '{svc_name}' cannot depend on itself."
                    )));
                }
            }
        }

        Ok(())
    }

    /// Computes topological provisioning tiers (services in the same tier have all
    /// dependencies satisfied by earlier tiers and can start in parallel).
    pub fn dependency_tiers(&self) -> Result<Vec<Vec<String>>> {
        let mut remaining: BTreeMap<String, Vec<String>> = self
            .services
            .iter()
            .map(|(name, cfg)| {
                let deps = cfg
                    .depends_on
                    .iter()
                    .filter(|d| self.services.contains_key(d.as_str()))
                    .cloned()
                    .collect();
                (name.clone(), deps)
            })
            .collect();

        let mut satisfied: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut tiers: Vec<Vec<String>> = Vec::new();

        while !remaining.is_empty() {
            let ready: Vec<String> = remaining
                .iter()
                .filter(|(_, deps)| deps.iter().all(|d| satisfied.contains(d)))
                .map(|(name, _)| name.clone())
                .collect();

            if ready.is_empty() {
                let cycle_nodes: Vec<String> = remaining.keys().cloned().collect();
                return Err(MeshError::InvalidTopology(format!(
                    "Circular depends_on detected among services: {}",
                    cycle_nodes.join(", ")
                )));
            }

            for name in &ready {
                remaining.remove(name);
                satisfied.insert(name.clone());
            }
            tiers.push(ready);
        }

        Ok(tiers)
    }
}

/// Validates an IPv4 CIDR string like `172.30.0.0/16`.
pub fn validate_cidr(cidr: &str) -> Result<()> {
    let (ip_str, prefix_str) = cidr.split_once('/').ok_or_else(|| {
        MeshError::InvalidTopology(format!("Invalid subnet CIDR '{cidr}': missing '/prefix'."))
    })?;
    let _ip: Ipv4Addr = ip_str.parse().map_err(|_| {
        MeshError::InvalidTopology(format!(
            "Invalid subnet CIDR '{cidr}': invalid IPv4 address."
        ))
    })?;
    let prefix: u8 = prefix_str.parse().map_err(|_| {
        MeshError::InvalidTopology(format!(
            "Invalid subnet CIDR '{cidr}': invalid prefix length."
        ))
    })?;
    if prefix > 32 {
        return Err(MeshError::InvalidTopology(format!(
            "Invalid subnet CIDR '{cidr}': prefix length must be 0..=32."
        )));
    }
    Ok(())
}

/// Resolves whether a configured subnet should be passed to Docker `network_create`.
///
/// Omits `None`, empty strings, and the hardcoded colliding default `172.28.0.0/16`
/// so Docker IPAM allocates a clean pool automatically.
pub fn resolve_network_subnet(configured: Option<&str>) -> Option<String> {
    let raw = configured?.trim();
    if raw.is_empty() || raw == DEFAULT_COLLIDING_SUBNET {
        return None;
    }
    Some(raw.to_string())
}

/// Bridge/overlay network declaration in `mesh.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NetworkConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default = "default_network_driver")]
    pub driver: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subnet: Option<String>,
}

fn default_network_driver() -> String {
    "bridge".to_string()
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            name: None,
            driver: default_network_driver(),
            subnet: None,
        }
    }
}

/// Volume configuration entry inside `mesh.json`'s `volumes` map.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VolumeConfig {
    #[serde(default = "default_volume_driver")]
    pub driver: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
}

fn default_volume_driver() -> String {
    "local".to_string()
}

/// Volume configuration entry inside transpiler-emitted `shared_volumes` array.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SharedVolumeEntry {
    pub name: String,
    #[serde(default = "default_volume_driver")]
    pub driver: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
}

/// Command field accepting either a JSON array or a single string.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CommandSpec {
    Args(Vec<String>),
    Single(String),
}

impl CommandSpec {
    pub fn to_args(&self) -> Vec<String> {
        match self {
            Self::Args(v) => v.clone(),
            Self::Single(s) => vec![s.clone()],
        }
    }
}

/// Per-service configuration in `mesh.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ServiceConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<CommandSpec>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cpus: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_swap: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pids_limit: Option<i64>,
    #[serde(default)]
    pub ports: Vec<String>,
    #[serde(default)]
    pub volumes: Vec<String>,
    /// Accepts both `"env"` and `"environment"` keys.
    #[serde(default, alias = "environment")]
    pub env: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_depends_on")]
    pub depends_on: Vec<String>,
    #[serde(default)]
    pub storage_opt: Vec<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

impl ServiceConfig {
    pub fn resolved_container_name(&self, mesh_name: &str, svc_name: &str) -> String {
        self.container_name
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("{mesh_name}_{svc_name}"))
    }

    pub fn resolved_image(&self) -> String {
        self.image
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("python:3.12-alpine")
            .to_string()
    }

    pub fn resolved_workdir(&self) -> String {
        self.workdir
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("/app")
            .to_string()
    }

    pub fn resolved_command(&self) -> Vec<String> {
        match &self.command {
            Some(spec) => spec.to_args(),
            None => Vec::new(),
        }
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum DependsOnInput {
    List(Vec<String>),
    Map(BTreeMap<String, serde_json::Value>),
}

fn deserialize_depends_on<'de, D>(deserializer: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match DependsOnInput::deserialize(deserializer)? {
        DependsOnInput::List(list) => Ok(list),
        DependsOnInput::Map(map) => Ok(map.into_keys().collect()),
    }
}

/// Container record persisted inside `.mesh_state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContainerStateEntry {
    pub id: String,
    pub name: String,
    pub image: String,
    pub service: String,
    pub cpus: Option<f64>,
    pub memory: Option<String>,
    pub pids_limit: Option<i64>,
}

/// Isolated runtime state stored alongside `mesh.json` in `.mesh_state.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MeshState {
    pub mesh_name: String,
    pub mesh_file: String,
    pub network: String,
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub containers: BTreeMap<String, ContainerStateEntry>,
    pub created_at: String,
}

/// Resolves `mesh.json` matching `scripts/mesh_orchestrator.py::find_mesh_file`.
pub fn find_mesh_file(file_arg: Option<&Path>) -> Result<PathBuf> {
    if let Some(arg) = file_arg {
        if !arg.exists() {
            return Err(MeshError::TopologyNotFound(arg.display().to_string()));
        }
        return Ok(std::fs::canonicalize(arg).unwrap_or_else(|_| arg.to_path_buf()));
    }

    let cwd = std::env::current_dir()?;
    let candidates = [
        cwd.join("mesh.json"),
        cwd.join("test_projects")
            .join("multi_agent_mesh")
            .join("mesh.json"),
    ];
    for c in candidates {
        if c.exists() {
            return Ok(std::fs::canonicalize(&c).unwrap_or(c));
        }
    }

    Ok(cwd.join("mesh.json"))
}

/// Returns the `.mesh_state.json` path adjacent to `mesh_file`.
pub fn state_file_path(mesh_file: &Path) -> PathBuf {
    mesh_file
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".mesh_state.json")
}

/// Loads `.mesh_state.json` if present and valid; returns `None` otherwise.
pub fn load_state(mesh_file: &Path) -> Option<MeshState> {
    let path = state_file_path(mesh_file);
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Atomically persists `.mesh_state.json` (temp file + flush + fsync + replace).
pub fn save_state(mesh_file: &Path, state: &MeshState) -> Result<()> {
    let path = state_file_path(mesh_file);
    atomic_write_json(&path, state)?;
    Ok(())
}

/// Removes `.mesh_state.json` if present.
pub fn remove_state(mesh_file: &Path) {
    let path = state_file_path(mesh_file);
    let _ = std::fs::remove_file(path);
}

/// Loads and parses a `mesh.json` topology file from disk.
pub fn load_topology(mesh_file: &Path) -> Result<MeshTopology> {
    if !mesh_file.exists() {
        return Err(MeshError::TopologyNotFound(mesh_file.display().to_string()));
    }
    let raw = std::fs::read_to_string(mesh_file)?;
    let topo: MeshTopology = serde_json::from_str(&raw)?;
    Ok(topo)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_and_transpiled_mesh_formats() {
        let canonical = r#"{
            "mesh_name": "multi_agent_mesh",
            "network": { "name": "mesh_net", "driver": "bridge", "subnet": "172.28.0.0/16" },
            "volumes": { "mesh_contracts": { "driver": "local", "mount_path": "/shared/contracts" } },
            "services": {
                "producer": {
                    "image": "python:3.12-alpine",
                    "container_name": "mesh-producer",
                    "command": ["python3", "-u", "/app/producer.py"],
                    "cpus": 0.5,
                    "memory": "256m",
                    "pids_limit": 64,
                    "env": { "ROLE": "producer" }
                }
            }
        }"#;
        let topo: MeshTopology = serde_json::from_str(canonical).unwrap();
        topo.validate().unwrap();
        assert_eq!(topo.resolved_mesh_name(), "multi_agent_mesh");
        assert_eq!(topo.resolved_network_name(), "mesh_net");
        assert!(topo.resolved_volumes().contains_key("mesh_contracts"));
        assert_eq!(topo.services["producer"].env["ROLE"], "producer");
        // Default colliding subnet 172.28.0.0/16 must be omitted
        assert_eq!(resolve_network_subnet(topo.network.subnet.as_deref()), None);

        let transpiled = r#"{
            "name": "compose_app",
            "network": { "name": "compose_net", "driver": "bridge", "subnet": "172.30.0.0/16" },
            "shared_volumes": [{ "name": "app_vol", "driver": "local", "mount_path": "/shared" }],
            "services": {
                "api": {
                    "image": "node:20-alpine",
                    "command": "npm start",
                    "environment": { "NODE_ENV": "dev" },
                    "depends_on": ["db"]
                },
                "db": {
                    "image": "postgres:16-alpine"
                }
            }
        }"#;
        let topo2: MeshTopology = serde_json::from_str(transpiled).unwrap();
        topo2.validate().unwrap();
        assert_eq!(topo2.resolved_mesh_name(), "compose_app");
        assert!(topo2.resolved_volumes().contains_key("app_vol"));
        assert_eq!(topo2.services["api"].env["NODE_ENV"], "dev");
        assert_eq!(
            resolve_network_subnet(topo2.network.subnet.as_deref()).as_deref(),
            Some("172.30.0.0/16")
        );

        let tiers = topo2.dependency_tiers().unwrap();
        assert_eq!(tiers, vec![vec!["db".to_string()], vec!["api".to_string()]]);
    }

    #[test]
    fn rejects_invalid_topology_and_cycles() {
        let bad_driver: MeshTopology = serde_json::from_str(
            r#"{ "network": { "driver": "invalid_xyz", "subnet": "bad_cidr" }, "services": {} }"#,
        )
        .unwrap();
        assert!(bad_driver.validate().is_err());

        let bad_limits: MeshTopology = serde_json::from_str(
            r#"{ "services": { "p": { "cpus": -2.0, "memory": "invalid_mem" } } }"#,
        )
        .unwrap();
        assert!(bad_limits.validate().is_err());

        let cycle: MeshTopology = serde_json::from_str(
            r#"{ "services": { "a": { "depends_on": ["b"] }, "b": { "depends_on": ["a"] } } }"#,
        )
        .unwrap();
        assert!(cycle.dependency_tiers().is_err());
    }

    #[test]
    fn parses_map_depends_on_and_preserves_empty_command() {
        let json = r#"{
            "name": "shop",
            "services": {
                "postgres": { "image": "postgres:16-alpine" },
                "redis": { "image": "redis:7-alpine" },
                "api": {
                    "image": "python:3.12-alpine",
                    "depends_on": {
                        "postgres": { "condition": "service_healthy" },
                        "redis": {}
                    }
                }
            }
        }"#;
        let topo: MeshTopology = serde_json::from_str(json).unwrap();
        topo.validate().unwrap();
        assert!(topo.services["postgres"].resolved_command().is_empty());
        assert_eq!(
            topo.services["api"].depends_on,
            vec!["postgres".to_string(), "redis".to_string()]
        );
        let tiers = topo.dependency_tiers().unwrap();
        assert_eq!(
            tiers,
            vec![
                vec!["postgres".to_string(), "redis".to_string()],
                vec!["api".to_string()]
            ]
        );
    }

    #[test]
    fn atomic_state_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let mesh_file = dir.path().join("mesh.json");
        let state = MeshState {
            mesh_name: "demo".to_string(),
            mesh_file: mesh_file.display().to_string(),
            network: "demo_net".to_string(),
            volumes: vec!["demo_vol".to_string()],
            containers: BTreeMap::new(),
            created_at: "2026-01-01T00:00:00Z".to_string(),
        };
        save_state(&mesh_file, &state).unwrap();
        let loaded = load_state(&mesh_file).unwrap();
        assert_eq!(loaded.mesh_name, "demo");
        assert_eq!(loaded.volumes, vec!["demo_vol"]);
        remove_state(&mesh_file);
        assert!(load_state(&mesh_file).is_none());
    }
}
