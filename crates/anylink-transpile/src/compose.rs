//! Bi-directional Docker Compose v2/v3 <-> AnyLink `mesh.json` transpiler.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value as JsonValue;
use serde_yaml_ng::Value as YamlValue;

use crate::TranspilerOptions;
use crate::env::{UnresolvedMode, interpolate_with_mode, load_env_files, parse_env_file};
use crate::error::{Result, TranspileError};
use crate::model::{
    BuildSpec, DependsOnSpec, EnvFileEntry, HealthcheckSpec, HealthcheckTest, HostLink,
    MeshManifest, MeshNetwork, MeshService, MeshVolume, json_to_yaml, yaml_to_json,
};
use crate::units::{format_cpu, yaml_value_to_cpu, yaml_value_to_memory};

const PASSTHROUGH_COMPOSE_EXTRA: &str = "compose_extra";
const PASSTHROUGH_COMPOSE_NETWORK_CONFIG: &str = "compose_network_config";
const PASSTHROUGH_COMPOSE_WORKDIR: &str = "compose_workdir";
const PASSTHROUGH_COMPOSE_PORTS: &str = "compose_ports_long";
const PASSTHROUGH_COMPOSE_VOLUMES: &str = "compose_volumes_long";
const PASSTHROUGH_COMPOSE_DEFAULT_NETWORK_KEY: &str = "compose_default_network_key";

/// Docker Compose v2/v3 root document with lossless `#[serde(flatten)]` preservation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeFile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,

    #[serde(default)]
    pub services: BTreeMap<String, ComposeService>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub volumes: BTreeMap<String, Option<ComposeNamedVolume>>,

    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub networks: BTreeMap<String, Option<ComposeNetworkDef>>,

    /// Lossless catch-all for `version`, `x-*` extensions, `configs`, `secrets`, etc.
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Top-level Compose named volume declaration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeNamedVolume {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<YamlValue>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Top-level Compose network declaration.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeNetworkDef {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipam: Option<YamlValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external: Option<YamlValue>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Docker Compose service specification.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeService {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_name: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build: Option<ComposeBuild>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<ComposeCommand>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub working_dir: Option<String>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<ComposeEnv>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub env_file: Option<ComposeEnvFile>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ports: Vec<ComposePortEntry>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub volumes: Vec<ComposeVolumeEntry>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub depends_on: Option<ComposeDependsOn>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub networks: Option<ComposeServiceNetworks>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deploy: Option<ComposeDeploy>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<YamlValue>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mem_limit: Option<YamlValue>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_limit: Option<i64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthcheck: Option<HealthcheckSpec>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<String>,

    /// Lossless catch-all for `labels`, `entrypoint`, `cap_add`, `user`, `logging`, `x-*`, etc.
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Compose `build` (string context or object).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeBuild {
    Context(String),
    Detailed {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dockerfile: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        args: Option<YamlValue>,
        #[serde(flatten)]
        extra: BTreeMap<String, YamlValue>,
    },
}

/// Compose `command` (shell string or argv list).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeCommand {
    String(String),
    Args(Vec<String>),
}

/// Compose `environment` (map or `KEY=VAL` list).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeEnv {
    Map(BTreeMap<String, Option<YamlValue>>),
    List(Vec<String>),
}

/// Compose `env_file` (single path or list of strings / objects).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeEnvFile {
    Single(String),
    List(Vec<EnvFileEntry>),
}

/// Compose `ports` entry (short string, bare integer, or long object syntax).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposePortEntry {
    Short(String),
    Number(u16),
    Long {
        target: u16,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        published: Option<YamlValue>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host_ip: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        #[serde(flatten)]
        extra: BTreeMap<String, YamlValue>,
    },
}

/// Compose `volumes` entry (short string or long object syntax).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeVolumeEntry {
    Short(String),
    Long {
        #[serde(default, rename = "type")]
        vol_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        read_only: Option<bool>,
        #[serde(flatten)]
        extra: BTreeMap<String, YamlValue>,
    },
}

/// Compose `depends_on` (service list or condition map).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeDependsOn {
    List(Vec<String>),
    Map(BTreeMap<String, DependsOnSpec>),
}

/// Service-level `networks` (list of names or map of per-network config).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum ComposeServiceNetworks {
    List(Vec<String>),
    Map(BTreeMap<String, Option<YamlValue>>),
}

/// Compose `deploy` block (preserving unknown subfields).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeDeploy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ComposeResources>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Compose `deploy.resources`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeResources {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<ComposeResourceLimits>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Compose `deploy.resources.limits`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct ComposeResourceLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<YamlValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<YamlValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids: Option<i64>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, YamlValue>,
}

/// Parses a Docker Compose YAML string and transpiles it to a [`MeshManifest`].
pub fn compose_to_mesh(
    compose_yaml: &str,
    project_name: &str,
    options: &TranspilerOptions,
    base_dir: Option<&Path>,
) -> Result<MeshManifest> {
    let compose: ComposeFile = serde_yaml_ng::from_str(compose_yaml)?;
    compose_file_to_mesh(compose, project_name, options, base_dir)
}

/// Transpiles a parsed [`ComposeFile`] into a [`MeshManifest`].
pub fn compose_file_to_mesh(
    compose: ComposeFile,
    project_name: &str,
    options: &TranspilerOptions,
    base_dir: Option<&Path>,
) -> Result<MeshManifest> {
    if compose.services.is_empty() {
        return Err(TranspileError::InvalidManifest(
            "Docker Compose file must contain at least one service under 'services'".to_string(),
        ));
    }

    // Load optional `.env` from `base_dir` for Compose variable interpolation.
    let dotenv_vars = match base_dir {
        Some(dir) => {
            let dotenv_path = dir.join(".env");
            if dotenv_path.exists() {
                parse_env_file(&dotenv_path)?
            } else {
                BTreeMap::new()
            }
        }
        None => BTreeMap::new(),
    };

    let effective_name = compose
        .name
        .clone()
        .unwrap_or_else(|| project_name.to_string());

    // Network mapping: never inject a hardcoded colliding subnet (e.g. 172.28.0.0/16).
    let mut primary_network = MeshNetwork {
        name: Some(format!("{project_name}_net")),
        driver: "bridge".to_string(),
        subnet: None,
        _passthrough: BTreeMap::new(),
    };
    let mut mesh_networks = BTreeMap::new();
    let mut root_passthrough = BTreeMap::new();

    if !compose.networks.is_empty() {
        let primary_key = if compose.networks.contains_key("default") {
            "default".to_string()
        } else {
            compose.networks.keys().next().cloned().unwrap_or_default()
        };
        root_passthrough.insert(
            PASSTHROUGH_COMPOSE_DEFAULT_NETWORK_KEY.to_string(),
            JsonValue::String(primary_key.clone()),
        );

        for (net_key, maybe_def) in &compose.networks {
            let def = maybe_def.clone().unwrap_or_default();
            let mut net_extra = BTreeMap::new();
            let subnet = extract_ipam_subnet(def.ipam.as_ref());
            if let Some(ipam) = &def.ipam {
                net_extra.insert("ipam".to_string(), yaml_to_json(ipam));
            }
            if let Some(external) = &def.external {
                net_extra.insert("external".to_string(), yaml_to_json(external));
            }
            if !def.extra.is_empty() {
                net_extra.insert(
                    PASSTHROUGH_COMPOSE_EXTRA.to_string(),
                    extra_yaml_to_json(&def.extra),
                );
            }
            let mesh_net = MeshNetwork {
                name: def.name.clone().or_else(|| Some(net_key.clone())),
                driver: def.driver.clone().unwrap_or_else(|| "bridge".to_string()),
                subnet,
                _passthrough: net_extra,
            };
            if net_key == &primary_key {
                primary_network = mesh_net;
            } else {
                mesh_networks.insert(net_key.clone(), mesh_net);
            }
        }
    }

    if !compose.extra.is_empty() {
        root_passthrough.insert(
            PASSTHROUGH_COMPOSE_EXTRA.to_string(),
            extra_yaml_to_json(&compose.extra),
        );
    }

    // Track declared and active named volumes.
    let mut volume_defs: BTreeMap<String, MeshVolume> = BTreeMap::new();
    for (vname, maybe_def) in &compose.volumes {
        let mut vol = MeshVolume::new(vname.clone());
        if let Some(def) = maybe_def {
            if let Some(drv) = &def.driver {
                vol.driver = drv.clone();
            }
            let mut v_pass = BTreeMap::new();
            if let Some(real_name) = &def.name {
                v_pass.insert("name".to_string(), JsonValue::String(real_name.clone()));
            }
            if let Some(ext) = &def.external {
                v_pass.insert("external".to_string(), yaml_to_json(ext));
            }
            if !def.extra.is_empty() {
                v_pass.insert(
                    PASSTHROUGH_COMPOSE_EXTRA.to_string(),
                    extra_yaml_to_json(&def.extra),
                );
            }
            vol._passthrough = v_pass;
        }
        volume_defs.insert(vname.clone(), vol);
    }

    let mut active_volumes: BTreeSet<String> = BTreeSet::new();
    let mut mesh_services: BTreeMap<String, MeshService> = BTreeMap::new();

    for (svc_name, svc) in compose.services {
        let mut svc_passthrough = BTreeMap::new();

        // env_file
        let env_file_entries: Vec<EnvFileEntry> = match svc.env_file {
            Some(ComposeEnvFile::Single(p)) => vec![EnvFileEntry::Path(p)],
            Some(ComposeEnvFile::List(entries)) => entries,
            None => Vec::new(),
        };

        let mut env_map = if !env_file_entries.is_empty() {
            load_env_files(base_dir, &env_file_entries, &dotenv_vars)?
        } else {
            BTreeMap::new()
        };

        // Explicit environment overrides env_file values.
        if let Some(raw_env) = svc.environment {
            match raw_env {
                ComposeEnv::Map(map) => {
                    for (k, v) in map {
                        let raw_val = yaml_option_to_env_string(v);
                        let interpolated = interpolate_with_mode(
                            &raw_val,
                            &dotenv_vars,
                            UnresolvedMode::Preserve,
                        )?;
                        env_map.insert(k, interpolated);
                    }
                }
                ComposeEnv::List(list) => {
                    for item in list {
                        if let Some((k, v)) = item.split_once('=') {
                            let interpolated =
                                interpolate_with_mode(v, &dotenv_vars, UnresolvedMode::Preserve)?;
                            env_map.insert(k.trim().to_string(), interpolated);
                        } else if let Some(val) = dotenv_vars.get(item.trim()) {
                            env_map.insert(item.trim().to_string(), val.clone());
                        }
                    }
                }
            }
        }

        // command
        let command = match svc.command {
            Some(ComposeCommand::String(s)) => {
                let s = interpolate_with_mode(&s, &dotenv_vars, UnresolvedMode::Preserve)?;
                split_command_string(&s)
            }
            Some(ComposeCommand::Args(args)) => args
                .into_iter()
                .map(|a| interpolate_with_mode(&a, &dotenv_vars, UnresolvedMode::Preserve))
                .collect::<Result<Vec<_>>>()?,
            None => vec![
                "tail".to_string(),
                "-f".to_string(),
                "/dev/null".to_string(),
            ],
        };

        // image
        let image = match svc.image {
            Some(img) => Some(interpolate_with_mode(
                &img,
                &dotenv_vars,
                UnresolvedMode::Preserve,
            )?),
            None if svc.build.is_some() => None,
            None => Some(options.default_base_image.clone()),
        };

        // build
        let build = svc.build.map(compose_build_to_spec);

        // ports
        let mut ports = Vec::new();
        let mut long_ports = Vec::new();
        for p in svc.ports {
            match p {
                ComposePortEntry::Short(s) => {
                    ports.push(interpolate_with_mode(
                        &s,
                        &dotenv_vars,
                        UnresolvedMode::Preserve,
                    )?);
                }
                ComposePortEntry::Number(n) => {
                    ports.push(n.to_string());
                }
                ComposePortEntry::Long {
                    target,
                    published,
                    host_ip,
                    protocol,
                    mode,
                    extra,
                } => {
                    let pub_str = published.as_ref().map(yaml_scalar_to_string);
                    let proto_suffix = protocol
                        .as_deref()
                        .filter(|pr| !pr.eq_ignore_ascii_case("tcp"))
                        .map(|pr| format!("/{pr}"))
                        .unwrap_or_default();
                    let short = match (&host_ip, &pub_str) {
                        (Some(ip), Some(pub_p)) => format!("{ip}:{pub_p}:{target}{proto_suffix}"),
                        (None, Some(pub_p)) => format!("{pub_p}:{target}{proto_suffix}"),
                        _ => format!("{target}{proto_suffix}"),
                    };
                    ports.push(short);
                    let mut entry = serde_json::Map::new();
                    entry.insert("target".to_string(), JsonValue::Number(target.into()));
                    if let Some(p) = published {
                        entry.insert("published".to_string(), yaml_to_json(&p));
                    }
                    if let Some(ip) = host_ip {
                        entry.insert("host_ip".to_string(), JsonValue::String(ip));
                    }
                    if let Some(pr) = protocol {
                        entry.insert("protocol".to_string(), JsonValue::String(pr));
                    }
                    if let Some(m) = mode {
                        entry.insert("mode".to_string(), JsonValue::String(m));
                    }
                    for (k, v) in extra {
                        entry.insert(k, yaml_to_json(&v));
                    }
                    long_ports.push(JsonValue::Object(entry));
                }
            }
        }
        if !long_ports.is_empty() {
            svc_passthrough.insert(
                PASSTHROUGH_COMPOSE_PORTS.to_string(),
                JsonValue::Array(long_ports),
            );
        }

        // deploy.resources.limits + top-level fallbacks
        let limits = svc
            .deploy
            .as_ref()
            .and_then(|d| d.resources.as_ref())
            .and_then(|r| r.limits.as_ref());

        let cpus = limits
            .and_then(|l| l.cpus.as_ref())
            .and_then(yaml_value_to_cpu)
            .or_else(|| svc.cpus.as_ref().and_then(yaml_value_to_cpu))
            .unwrap_or(1.0);

        let memory = limits
            .and_then(|l| l.memory.as_ref())
            .and_then(yaml_value_to_memory)
            .or_else(|| svc.mem_limit.as_ref().and_then(yaml_value_to_memory))
            .unwrap_or_else(|| "512m".to_string());

        let pids_limit = limits
            .and_then(|l| l.pids)
            .or(svc.pids_limit)
            .unwrap_or(128);

        if let Some(deploy) = &svc.deploy {
            let mut deploy_extra = serde_json::Map::new();
            for (k, v) in &deploy.extra {
                deploy_extra.insert(k.clone(), yaml_to_json(v));
            }
            if let Some(resources) = &deploy.resources {
                if !resources.extra.is_empty() {
                    deploy_extra.insert(
                        "resources_extra".to_string(),
                        extra_yaml_to_json(&resources.extra),
                    );
                }
                if let Some(l) = &resources.limits {
                    if !l.extra.is_empty() {
                        deploy_extra
                            .insert("limits_extra".to_string(), extra_yaml_to_json(&l.extra));
                    }
                }
            }
            if !deploy_extra.is_empty() {
                svc_passthrough.insert(
                    "compose_deploy_extra".to_string(),
                    JsonValue::Object(deploy_extra),
                );
            }
        }

        // volumes & bind-mount -> ext4 named volume optimization
        let mut service_volumes = Vec::new();
        let mut host_links = Vec::new();
        let mut used_bind_vol_names: BTreeSet<String> = BTreeSet::new();
        let mut bind_count = 0usize;
        let mut long_volumes = Vec::new();

        for v in svc.volumes {
            match v {
                ComposeVolumeEntry::Short(raw) => {
                    let s = interpolate_with_mode(&raw, &dotenv_vars, UnresolvedMode::Preserve)?;
                    if let Some((src, dst, mode)) = parse_short_volume(&s) {
                        if is_host_bind_source(&src) && options.optimize_volumes {
                            let safe_name = next_bind_volume_name(
                                &svc_name,
                                &dst,
                                bind_count,
                                &mut used_bind_vol_names,
                            );
                            bind_count += 1;
                            active_volumes.insert(safe_name.clone());
                            service_volumes.push(format!("{safe_name}:{dst}:{mode}"));
                            if options.link_host {
                                host_links.push(HostLink {
                                    source: src,
                                    volume: safe_name,
                                    target: dst,
                                    read_only: mode == "ro",
                                });
                            }
                        } else if is_host_bind_source(&src) {
                            // Optimization disabled: preserve host bind mount verbatim.
                            service_volumes.push(format!("{src}:{dst}:{mode}"));
                        } else {
                            active_volumes.insert(src.clone());
                            service_volumes.push(format!("{src}:{dst}:{mode}"));
                        }
                    } else {
                        // Anonymous volume mount like `/var/lib/data`
                        service_volumes.push(s);
                    }
                }
                ComposeVolumeEntry::Long {
                    vol_type,
                    source,
                    target,
                    read_only,
                    extra,
                } => {
                    let vtype = vol_type.as_deref().unwrap_or("volume");
                    let src = source.clone().unwrap_or_default();
                    let dst = target.clone().unwrap_or_default();
                    let is_ro = read_only.unwrap_or(false);
                    let mode = if is_ro { "ro" } else { "rw" };

                    // Record original long-form volume for lossless round-trip when not optimizing.
                    let mut long_obj = serde_json::Map::new();
                    if let Some(vt) = &vol_type {
                        long_obj.insert("type".to_string(), JsonValue::String(vt.clone()));
                    }
                    if let Some(s) = &source {
                        long_obj.insert("source".to_string(), JsonValue::String(s.clone()));
                    }
                    if let Some(t) = &target {
                        long_obj.insert("target".to_string(), JsonValue::String(t.clone()));
                    }
                    if let Some(ro) = read_only {
                        long_obj.insert("read_only".to_string(), JsonValue::Bool(ro));
                    }
                    for (k, v) in &extra {
                        long_obj.insert(k.clone(), yaml_to_json(v));
                    }
                    long_volumes.push(JsonValue::Object(long_obj));

                    if vtype == "bind" && options.optimize_volumes && !dst.is_empty() {
                        let safe_name = next_bind_volume_name(
                            &svc_name,
                            &dst,
                            bind_count,
                            &mut used_bind_vol_names,
                        );
                        bind_count += 1;
                        active_volumes.insert(safe_name.clone());
                        service_volumes.push(format!("{safe_name}:{dst}:{mode}"));
                        if options.link_host {
                            host_links.push(HostLink {
                                source: src,
                                volume: safe_name,
                                target: dst,
                                read_only: is_ro,
                            });
                        }
                    } else if !src.is_empty() && !dst.is_empty() {
                        if vtype != "bind" && vtype != "tmpfs" {
                            active_volumes.insert(src.clone());
                        }
                        service_volumes.push(format!("{src}:{dst}:{mode}"));
                    } else if !dst.is_empty() {
                        service_volumes.push(dst);
                    }
                }
            }
        }
        if !long_volumes.is_empty() {
            svc_passthrough.insert(
                PASSTHROUGH_COMPOSE_VOLUMES.to_string(),
                JsonValue::Array(long_volumes),
            );
        }

        // depends_on
        let depends_on = match svc.depends_on {
            Some(ComposeDependsOn::List(list)) => list
                .into_iter()
                .map(|dep| (dep, DependsOnSpec::default()))
                .collect(),
            Some(ComposeDependsOn::Map(map)) => map,
            None => BTreeMap::new(),
        };

        // networks
        let networks = match svc.networks {
            Some(ComposeServiceNetworks::List(list)) => list,
            Some(ComposeServiceNetworks::Map(map)) => {
                let mut net_cfg = serde_json::Map::new();
                let mut names = Vec::new();
                for (n, cfg) in map {
                    names.push(n.clone());
                    net_cfg.insert(n, cfg.as_ref().map(yaml_to_json).unwrap_or(JsonValue::Null));
                }
                svc_passthrough.insert(
                    PASSTHROUGH_COMPOSE_NETWORK_CONFIG.to_string(),
                    JsonValue::Object(net_cfg),
                );
                names
            }
            None => Vec::new(),
        };

        // working_dir
        let workdir = match svc.working_dir {
            Some(wd) => {
                svc_passthrough.insert(
                    PASSTHROUGH_COMPOSE_WORKDIR.to_string(),
                    JsonValue::String(wd.clone()),
                );
                wd
            }
            None => "/workspace".to_string(),
        };

        // Unknown service fields preserved losslessly.
        if !svc.extra.is_empty() {
            svc_passthrough.insert(
                PASSTHROUGH_COMPOSE_EXTRA.to_string(),
                extra_yaml_to_json(&svc.extra),
            );
        }

        let container_name = svc
            .container_name
            .unwrap_or_else(|| format!("mesh-{svc_name}"));

        mesh_services.insert(
            svc_name,
            MeshService {
                container_name: Some(container_name),
                image,
                command,
                environment: env_map,
                volumes: service_volumes,
                ports,
                cpus,
                memory,
                memory_swap: None,
                pids_limit,
                workdir,
                src: None,
                build,
                depends_on,
                healthcheck: svc.healthcheck,
                restart: svc.restart,
                networks,
                env_file: env_file_entries,
                host_links,
                _passthrough: svc_passthrough,
            },
        );
    }

    // Build shared_volumes list combining active and declared volumes.
    let mut all_vol_names: BTreeSet<String> = active_volumes;
    for k in volume_defs.keys() {
        all_vol_names.insert(k.clone());
    }
    let shared_volumes = all_vol_names
        .into_iter()
        .map(|name| {
            volume_defs
                .remove(&name)
                .unwrap_or_else(|| MeshVolume::new(name))
        })
        .collect();

    Ok(MeshManifest {
        schema: Some("http://json-schema.org/draft-07/schema#".to_string()),
        name: Some(effective_name),
        description: Some(format!(
            "Transpiled AnyLink ext4 development mesh from Docker Compose ({project_name})"
        )),
        version: Some("1.0.0".to_string()),
        network: primary_network,
        networks: mesh_networks,
        shared_volumes,
        volumes: BTreeMap::new(),
        services: mesh_services,
        _passthrough: root_passthrough,
    })
}

/// Exports a [`MeshManifest`] back into a canonical, lossless [`ComposeFile`].
pub fn mesh_to_compose(mesh: &MeshManifest) -> Result<ComposeFile> {
    let mut extra = match mesh._passthrough.get(PASSTHROUGH_COMPOSE_EXTRA) {
        Some(JsonValue::Object(map)) => json_map_to_yaml_map(map),
        _ => BTreeMap::new(),
    };

    // Keep any non-compose passthrough keys safe if needed (none leaked to top level).
    let default_net_key = mesh
        ._passthrough
        .get(PASSTHROUGH_COMPOSE_DEFAULT_NETWORK_KEY)
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();

    // Networks
    let mut networks = BTreeMap::new();
    let primary_def = mesh_network_to_compose(&mesh.network);
    networks.insert(default_net_key, Some(primary_def));
    for (k, net) in &mesh.networks {
        networks.insert(k.clone(), Some(mesh_network_to_compose(net)));
    }

    // Volumes
    let mut volumes = BTreeMap::new();
    for (vname, vol) in mesh.all_volumes() {
        let mut vdef = ComposeNamedVolume {
            driver: Some(vol.driver.clone()),
            ..Default::default()
        };
        if let Some(JsonValue::String(real_name)) = vol._passthrough.get("name") {
            vdef.name = Some(real_name.clone());
        }
        if let Some(ext) = vol._passthrough.get("external") {
            vdef.external = Some(json_to_yaml(ext));
        }
        if let Some(JsonValue::Object(v_extra)) = vol._passthrough.get(PASSTHROUGH_COMPOSE_EXTRA) {
            vdef.extra = json_map_to_yaml_map(v_extra);
        }
        volumes.insert(vname, Some(vdef));
    }

    // Services
    let mut services = BTreeMap::new();
    for (svc_name, svc) in &mesh.services {
        let mut svc_extra = match svc._passthrough.get(PASSTHROUGH_COMPOSE_EXTRA) {
            Some(JsonValue::Object(map)) => json_map_to_yaml_map(map),
            _ => BTreeMap::new(),
        };

        let working_dir = svc
            ._passthrough
            .get(PASSTHROUGH_COMPOSE_WORKDIR)
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| {
                let wd = svc.workdir.trim();
                if !wd.is_empty() && wd != "/workspace" {
                    Some(wd.to_string())
                } else {
                    None
                }
            });

        let build = svc.build.clone().map(build_spec_to_compose);

        let environment = if svc.environment.is_empty() {
            None
        } else {
            Some(ComposeEnv::Map(
                svc.environment
                    .iter()
                    .map(|(k, v)| (k.clone(), Some(YamlValue::String(v.clone()))))
                    .collect(),
            ))
        };

        let env_file = if svc.env_file.is_empty() {
            None
        } else {
            Some(ComposeEnvFile::List(svc.env_file.clone()))
        };

        let ports = svc
            .ports
            .iter()
            .map(|p| ComposePortEntry::Short(p.clone()))
            .collect();

        let volumes_entries = svc
            .volumes
            .iter()
            .map(|v| ComposeVolumeEntry::Short(v.clone()))
            .collect();

        let depends_on = if svc.depends_on.is_empty() {
            None
        } else if svc.depends_on.values().all(|spec| {
            spec.condition.is_none()
                && spec.restart.is_none()
                && spec.required.is_none()
                && spec.extra.is_empty()
        }) {
            Some(ComposeDependsOn::List(
                svc.depends_on.keys().cloned().collect(),
            ))
        } else {
            Some(ComposeDependsOn::Map(svc.depends_on.clone()))
        };

        let networks_field = match svc._passthrough.get(PASSTHROUGH_COMPOSE_NETWORK_CONFIG) {
            Some(JsonValue::Object(map)) => Some(ComposeServiceNetworks::Map(
                map.iter()
                    .map(|(k, v)| {
                        let yv = if v.is_null() {
                            None
                        } else {
                            Some(json_to_yaml(v))
                        };
                        (k.clone(), yv)
                    })
                    .collect(),
            )),
            _ if !svc.networks.is_empty() => {
                Some(ComposeServiceNetworks::List(svc.networks.clone()))
            }
            _ => None,
        };

        // Restore deploy.resources.limits + any extra deploy fields.
        let mut deploy_extra = BTreeMap::new();
        let mut resources_extra = BTreeMap::new();
        let mut limits_extra = BTreeMap::new();
        if let Some(JsonValue::Object(d_map)) = svc._passthrough.get("compose_deploy_extra") {
            for (k, v) in d_map {
                if k == "resources_extra" {
                    if let JsonValue::Object(rm) = v {
                        resources_extra = json_map_to_yaml_map(rm);
                    }
                } else if k == "limits_extra" {
                    if let JsonValue::Object(lm) = v {
                        limits_extra = json_map_to_yaml_map(lm);
                    }
                } else {
                    deploy_extra.insert(k.clone(), json_to_yaml(v));
                }
            }
        }

        let deploy = Some(ComposeDeploy {
            resources: Some(ComposeResources {
                limits: Some(ComposeResourceLimits {
                    cpus: Some(YamlValue::String(format_cpu(svc.cpus))),
                    memory: Some(YamlValue::String(svc.memory.clone())),
                    pids: Some(svc.pids_limit),
                    extra: limits_extra,
                }),
                extra: resources_extra,
            }),
            extra: deploy_extra,
        });

        // Ensure host_links are not silently lost if exported to Compose.
        if !svc.host_links.is_empty() {
            svc_extra.insert(
                "x-anylink-host-links".to_string(),
                json_to_yaml(&serde_json::to_value(&svc.host_links)?),
            );
        }

        services.insert(
            svc_name.clone(),
            ComposeService {
                container_name: svc
                    .container_name
                    .clone()
                    .or_else(|| Some(format!("mesh-{svc_name}"))),
                image: svc.image.clone(),
                build,
                command: Some(ComposeCommand::Args(svc.command.clone())),
                working_dir,
                environment,
                env_file,
                ports,
                volumes: volumes_entries,
                depends_on,
                networks: networks_field,
                deploy,
                cpus: None,
                mem_limit: None,
                pids_limit: None,
                healthcheck: svc.healthcheck.clone(),
                restart: svc.restart.clone(),
                extra: svc_extra,
            },
        );
    }

    // Clear accidental empty extra keys.
    extra.retain(|k, _| !k.is_empty());

    Ok(ComposeFile {
        name: Some(mesh.effective_name().to_string()),
        services,
        volumes,
        networks,
        extra,
    })
}

/// Exports a [`MeshManifest`] to a serialized Docker Compose YAML string.
pub fn mesh_to_compose_yaml(mesh: &MeshManifest) -> Result<String> {
    let compose = mesh_to_compose(mesh)?;
    Ok(serde_yaml_ng::to_string(&compose)?)
}

fn mesh_network_to_compose(net: &MeshNetwork) -> ComposeNetworkDef {
    let mut def = ComposeNetworkDef {
        name: net.name.clone().or_else(|| Some("mesh_net".to_string())),
        driver: Some(net.driver.clone()),
        ..Default::default()
    };
    if let Some(ipam) = net._passthrough.get("ipam") {
        def.ipam = Some(json_to_yaml(ipam));
    } else if let Some(subnet) = &net.subnet {
        // Reconstruct minimal IPAM only when the mesh explicitly specifies a subnet.
        let mut cfg = serde_yaml_ng::Mapping::new();
        cfg.insert(
            YamlValue::String("subnet".to_string()),
            YamlValue::String(subnet.clone()),
        );
        let mut ipam = serde_yaml_ng::Mapping::new();
        ipam.insert(
            YamlValue::String("config".to_string()),
            YamlValue::Sequence(vec![YamlValue::Mapping(cfg)]),
        );
        def.ipam = Some(YamlValue::Mapping(ipam));
    }
    if let Some(ext) = net._passthrough.get("external") {
        def.external = Some(json_to_yaml(ext));
    }
    if let Some(JsonValue::Object(extra)) = net._passthrough.get(PASSTHROUGH_COMPOSE_EXTRA) {
        def.extra = json_map_to_yaml_map(extra);
    }
    def
}

fn compose_build_to_spec(build: ComposeBuild) -> BuildSpec {
    match build {
        ComposeBuild::Context(c) => BuildSpec::Context(c),
        ComposeBuild::Detailed {
            context,
            dockerfile,
            target,
            args,
            extra,
        } => BuildSpec::Detailed {
            context,
            dockerfile,
            target,
            args: args.as_ref().map(yaml_to_json),
            extra: extra
                .into_iter()
                .map(|(k, v)| (k, yaml_to_json(&v)))
                .collect(),
        },
    }
}

fn build_spec_to_compose(spec: BuildSpec) -> ComposeBuild {
    match spec {
        BuildSpec::Context(c) => ComposeBuild::Context(c),
        BuildSpec::Detailed {
            context,
            dockerfile,
            target,
            args,
            extra,
        } => ComposeBuild::Detailed {
            context,
            dockerfile,
            target,
            args: args.as_ref().map(json_to_yaml),
            extra: extra
                .into_iter()
                .map(|(k, v)| (k, json_to_yaml(&v)))
                .collect(),
        },
    }
}

fn extract_ipam_subnet(ipam: Option<&YamlValue>) -> Option<String> {
    let config = ipam?.get("config")?.as_sequence()?;
    for item in config {
        if let Some(subnet) = item.get("subnet").and_then(YamlValue::as_str) {
            return Some(subnet.to_string());
        }
    }
    None
}

fn extra_yaml_to_json(map: &BTreeMap<String, YamlValue>) -> JsonValue {
    let obj = map
        .iter()
        .map(|(k, v)| (k.clone(), yaml_to_json(v)))
        .collect();
    JsonValue::Object(obj)
}

fn json_map_to_yaml_map(map: &serde_json::Map<String, JsonValue>) -> BTreeMap<String, YamlValue> {
    map.iter()
        .map(|(k, v)| (k.clone(), json_to_yaml(v)))
        .collect()
}

fn yaml_option_to_env_string(v: Option<YamlValue>) -> String {
    match v {
        None | Some(YamlValue::Null) => String::new(),
        Some(other) => yaml_scalar_to_string(&other),
    }
}

fn yaml_scalar_to_string(v: &YamlValue) -> String {
    match v {
        YamlValue::String(s) => s.clone(),
        YamlValue::Bool(b) => b.to_string(),
        YamlValue::Number(n) => n.to_string(),
        YamlValue::Null => String::new(),
        other => serde_yaml_ng::to_string(other)
            .unwrap_or_default()
            .trim()
            .to_string(),
    }
}

/// Splits a short Compose volume string (`src:dst[:mode]`), properly handling Windows
/// drive prefixes such as `C:\Users\dev\app:/workspace:rw`.
pub(crate) fn parse_short_volume(raw: &str) -> Option<(String, String, String)> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    let has_win_drive = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/');

    let search_start = if has_win_drive { 3 } else { 0 };
    let mut colon_positions = Vec::new();
    for (idx, b) in bytes.iter().enumerate().skip(search_start) {
        if *b == b':' {
            colon_positions.push(idx);
        }
    }

    if colon_positions.is_empty() {
        return None;
    }

    let src = s[..colon_positions[0]].to_string();
    let (dst, mode) = if colon_positions.len() >= 2 {
        let d = s[colon_positions[0] + 1..colon_positions[1]].to_string();
        let m = s[colon_positions[1] + 1..].to_string();
        (d, if m.is_empty() { "rw".to_string() } else { m })
    } else {
        (s[colon_positions[0] + 1..].to_string(), "rw".to_string())
    };

    Some((src, dst, mode))
}

/// Returns true if a volume source refers to a host filesystem bind-mount path rather
/// than a named Docker volume.
pub(crate) fn is_host_bind_source(src: &str) -> bool {
    let s = src.trim();
    if s.is_empty() {
        return false;
    }
    let bytes = s.as_bytes();
    let is_win_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    s.starts_with('.') || s.starts_with('~') || s.contains('/') || s.contains('\\') || is_win_drive
}

fn next_bind_volume_name(
    svc_name: &str,
    target: &str,
    bind_index: usize,
    used: &mut BTreeSet<String>,
) -> String {
    let base = if bind_index == 0 {
        format!("{svc_name}_data_vol")
    } else {
        let sanitized: String = target
            .trim_matches('/')
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        let sanitized = sanitized.trim_matches('_');
        if sanitized.is_empty() {
            format!("{svc_name}_data_{bind_index}_vol")
        } else {
            format!("{svc_name}_{sanitized}_vol")
        }
    };

    if used.insert(base.clone()) {
        return base;
    }
    let mut n = 2usize;
    loop {
        let candidate = format!("{base}_{n}");
        if used.insert(candidate.clone()) {
            return candidate;
        }
        n += 1;
    }
}

/// Simple shell-aware command splitter handling single and double quotes.
pub(crate) fn split_command_string(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut in_token = false;
    let mut chars = cmd.chars().peekable();

    while let Some(c) = chars.next() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else if q == '"' && c == '\\' {
                    if let Some(next) = chars.next() {
                        current.push(next);
                    }
                } else {
                    current.push(c);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_token = true;
                }
                ' ' | '\t' | '\n' | '\r' => {
                    if in_token {
                        args.push(std::mem::take(&mut current));
                        in_token = false;
                    }
                }
                _ => {
                    current.push(c);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        args.push(current);
    }
    args
}

#[allow(dead_code)]
fn _ensure_healthcheck_types_linked(_: &HealthcheckTest) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn volume_parser_handles_unix_and_windows_paths() {
        assert_eq!(
            parse_short_volume("./src:/workspace:ro").unwrap(),
            ("./src".into(), "/workspace".into(), "ro".into())
        );
        assert_eq!(
            parse_short_volume("redis_data:/data").unwrap(),
            ("redis_data".into(), "/data".into(), "rw".into())
        );
        assert_eq!(
            parse_short_volume(r"C:\code\app:/workspace:rw").unwrap(),
            (r"C:\code\app".into(), "/workspace".into(), "rw".into())
        );
        assert!(is_host_bind_source("./src"));
        assert!(is_host_bind_source("/host/dir"));
        assert!(is_host_bind_source(r"C:\code\app"));
        assert!(!is_host_bind_source("redis_data"));
    }

    #[test]
    fn split_command_respects_quotes() {
        assert_eq!(
            split_command_string("sh -c \"echo hello world\""),
            vec!["sh", "-c", "echo hello world"]
        );
        assert_eq!(
            split_command_string("python server.py --port 8000"),
            vec!["python", "server.py", "--port", "8000"]
        );
    }
}
