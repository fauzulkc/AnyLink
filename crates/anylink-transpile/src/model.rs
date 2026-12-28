//! Canonical `mesh.json` data model and lossless YAML/JSON conversion helpers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;

/// Top-level AnyLink `mesh.json` manifest.
///
/// Accepts both `scripts/manifest_transpiler.py` conventions (`name`, `shared_volumes`,
/// `environment`) and `test_projects/multi_agent_mesh/mesh.json` conventions (`mesh_name`,
/// `volumes` map, `env`). Unknown fields and source-manifest metadata are stored in
/// `_passthrough` for lossless round-trips.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeshManifest {
    #[serde(rename = "$schema", skip_serializing_if = "Option::is_none")]
    pub schema: Option<String>,

    #[serde(default, alias = "mesh_name", skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,

    #[serde(default)]
    pub network: MeshNetwork,

    /// Additional named networks beyond the default mesh network.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub networks: BTreeMap<String, MeshNetwork>,

    /// Canonical shared volume list (`manifest_transpiler.py` format).
    #[serde(default)]
    pub shared_volumes: Vec<MeshVolume>,

    /// Alternate `volumes` map (`test_projects/multi_agent_mesh/mesh.json` format).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volumes: BTreeMap<String, MeshVolume>,

    #[serde(default)]
    pub services: BTreeMap<String, MeshService>,

    /// Lossless passthrough metadata (source-format root keys, `x-*` extensions, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub _passthrough: BTreeMap<String, JsonValue>,
}

impl MeshManifest {
    /// Returns the effective mesh/project name.
    pub fn effective_name(&self) -> &str {
        self.name.as_deref().unwrap_or("mesh_project")
    }

    /// Returns all declared volumes merged from `shared_volumes` and `volumes`.
    pub fn all_volumes(&self) -> BTreeMap<String, MeshVolume> {
        let mut out = BTreeMap::new();
        for vol in &self.shared_volumes {
            out.insert(vol.name.clone(), vol.clone());
        }
        for (k, v) in &self.volumes {
            let mut vol = v.clone();
            if vol.name.is_empty() {
                vol.name = k.clone();
            }
            out.entry(k.clone()).or_insert(vol);
        }
        out
    }
}

/// Network definition in `mesh.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeshNetwork {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    #[serde(default = "default_bridge_driver")]
    pub driver: String,

    /// Subnet is intentionally omitted by default so Docker IPAM allocates cleanly
    /// without colliding with existing host networks (e.g. `172.28.0.0/16`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subnet: Option<String>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub _passthrough: BTreeMap<String, JsonValue>,
}

impl Default for MeshNetwork {
    fn default() -> Self {
        Self {
            name: None,
            driver: default_bridge_driver(),
            subnet: None,
            _passthrough: BTreeMap::new(),
        }
    }
}

fn default_bridge_driver() -> String {
    "bridge".to_string()
}

/// Named ext4 volume entry in `mesh.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeshVolume {
    #[serde(default)]
    pub name: String,

    #[serde(default = "default_local_driver")]
    pub driver: String,

    #[serde(default = "default_mount_path")]
    pub mount_path: String,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub _passthrough: BTreeMap<String, JsonValue>,
}

impl MeshVolume {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            driver: default_local_driver(),
            mount_path: default_mount_path(),
            _passthrough: BTreeMap::new(),
        }
    }
}

fn default_local_driver() -> String {
    "local".to_string()
}

fn default_mount_path() -> String {
    "/shared".to_string()
}

/// Service definition in `mesh.json`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeshService {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    #[serde(default = "default_command")]
    pub command: Vec<String>,

    #[serde(default, alias = "env")]
    pub environment: BTreeMap<String, String>,

    #[serde(default)]
    pub volumes: Vec<String>,

    #[serde(default)]
    pub ports: Vec<String>,

    #[serde(default = "default_cpus")]
    pub cpus: f64,

    #[serde(default = "default_memory")]
    pub memory: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_swap: Option<String>,

    #[serde(default = "default_pids_limit")]
    pub pids_limit: i64,

    #[serde(default = "default_workdir")]
    pub workdir: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub src: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<BuildSpec>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub depends_on: BTreeMap<String, DependsOnSpec>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthcheckSpec>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub networks: Vec<String>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_file: Vec<EnvFileEntry>,

    /// Metadata recorded when `--link-host` is enabled and bind-mounts are converted to
    /// ext4 named volumes so AnyLink can bridge the host directory back in.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub host_links: Vec<HostLink>,

    /// Lossless passthrough metadata (original long-form volumes, probes, labels, extras).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub _passthrough: BTreeMap<String, JsonValue>,
}

fn default_command() -> Vec<String> {
    vec![
        "tail".to_string(),
        "-f".to_string(),
        "/dev/null".to_string(),
    ]
}

fn default_cpus() -> f64 {
    1.0
}

fn default_memory() -> String {
    "512m".to_string()
}

fn default_pids_limit() -> i64 {
    128
}

fn default_workdir() -> String {
    "/workspace".to_string()
}

/// Host directory link metadata emitted for `--link-host`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HostLink {
    pub source: String,
    pub volume: String,
    pub target: String,
    #[serde(default)]
    pub read_only: bool,
}

/// Docker Compose `build` specification (short string or detailed object).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum BuildSpec {
    Context(String),
    Detailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dockerfile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<JsonValue>,
        #[serde(flatten)]
        extra: BTreeMap<String, JsonValue>,
    },
}

/// Normalized `depends_on` condition entry.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct DependsOnSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub condition: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, JsonValue>,
}

/// Docker Compose `healthcheck` specification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct HealthcheckSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test: Option<HealthcheckTest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retries: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_period: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_interval: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disable: Option<bool>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, JsonValue>,
}

/// Healthcheck `test` field (shell string or argv list).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(untagged)]
pub enum HealthcheckTest {
    Command(String),
    Args(Vec<String>),
}

/// Docker Compose `env_file` entry (short path string or detailed object).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum EnvFileEntry {
    Path(String),
    Detailed {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        required: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        format: Option<String>,
        #[serde(flatten)]
        extra: BTreeMap<String, JsonValue>,
    },
}

impl EnvFileEntry {
    pub fn path(&self) -> &str {
        match self {
            Self::Path(p) => p,
            Self::Detailed { path, .. } => path,
        }
    }

    pub fn is_required(&self) -> bool {
        match self {
            Self::Path(_) => true,
            Self::Detailed { required, .. } => required.unwrap_or(true),
        }
    }
}

/// Converts a `serde_yaml_ng::Value` into a `serde_json::Value` losslessly.
pub fn yaml_to_json(v: &YamlValue) -> JsonValue {
    match v {
        YamlValue::Null => JsonValue::Null,
        YamlValue::Bool(b) => JsonValue::Bool(*b),
        YamlValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                JsonValue::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                JsonValue::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(JsonValue::Number)
                    .unwrap_or(JsonValue::Null)
            } else {
                JsonValue::Null
            }
        }
        YamlValue::String(s) => JsonValue::String(s.clone()),
        YamlValue::Sequence(seq) => JsonValue::Array(seq.iter().map(yaml_to_json).collect()),
        YamlValue::Mapping(map) => {
            let mut obj = serde_json::Map::new();
            for (k, val) in map {
                let key = match k {
                    YamlValue::String(s) => s.clone(),
                    YamlValue::Bool(b) => b.to_string(),
                    YamlValue::Number(n) => n.to_string(),
                    YamlValue::Null => "null".to_string(),
                    other => serde_yaml_ng::to_string(other)
                        .unwrap_or_default()
                        .trim()
                        .to_string(),
                };
                obj.insert(key, yaml_to_json(val));
            }
            JsonValue::Object(obj)
        }
        YamlValue::Tagged(tagged) => yaml_to_json(&tagged.value),
    }
}

/// Converts a `serde_json::Value` into a `serde_yaml_ng::Value` losslessly.
pub fn json_to_yaml(v: &JsonValue) -> YamlValue {
    match v {
        JsonValue::Null => YamlValue::Null,
        JsonValue::Bool(b) => YamlValue::Bool(*b),
        JsonValue::Number(n) => {
            if let Some(i) = n.as_i64() {
                YamlValue::Number(i.into())
            } else if let Some(u) = n.as_u64() {
                YamlValue::Number(u.into())
            } else if let Some(f) = n.as_f64() {
                YamlValue::Number(serde_yaml_ng::Number::from(f))
            } else {
                YamlValue::Null
            }
        }
        JsonValue::String(s) => YamlValue::String(s.clone()),
        JsonValue::Array(arr) => YamlValue::Sequence(arr.iter().map(json_to_yaml).collect()),
        JsonValue::Object(map) => {
            let mut m = serde_yaml_ng::Mapping::new();
            for (k, val) in map {
                m.insert(YamlValue::String(k.clone()), json_to_yaml(val));
            }
            YamlValue::Mapping(m)
        }
    }
}
