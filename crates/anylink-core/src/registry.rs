//! Atomic JSON registries compatible with existing `~/.wsl-linker/links.json`
//! (`WSL_LINKER_CONFIG_DIR`) and `~/.wsl-linker-experimental/config.json`
//! (`WSL_LINKER_EXPERIMENTAL_DIR`).

use crate::error::{AnyLinkError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Returns the canonical registry directory (`WSL_LINKER_CONFIG_DIR` or `~/.wsl-linker`).
pub fn canonical_config_dir() -> Result<PathBuf> {
    if let Ok(env_dir) = std::env::var("WSL_LINKER_CONFIG_DIR") {
        if !env_dir.trim().is_empty() {
            return Ok(PathBuf::from(env_dir));
        }
    }
    let home = dirs::home_dir()
        .ok_or_else(|| AnyLinkError::Platform("Could not resolve user home directory.".into()))?;
    Ok(home.join(".wsl-linker"))
}

/// Returns the path to `links.json` in the canonical registry directory.
pub fn canonical_registry_path() -> Result<PathBuf> {
    Ok(canonical_config_dir()?.join("links.json"))
}

/// Returns the experimental registry directory (`WSL_LINKER_EXPERIMENTAL_DIR` or `~/.wsl-linker-experimental`).
pub fn experimental_config_dir() -> Result<PathBuf> {
    if let Ok(env_dir) = std::env::var("WSL_LINKER_EXPERIMENTAL_DIR") {
        if !env_dir.trim().is_empty() {
            return Ok(PathBuf::from(env_dir));
        }
    }
    let home = dirs::home_dir()
        .ok_or_else(|| AnyLinkError::Platform("Could not resolve user home directory.".into()))?;
    Ok(home.join(".wsl-linker-experimental"))
}

/// Returns the path to `config.json` in the experimental registry directory.
pub fn experimental_config_path() -> Result<PathBuf> {
    Ok(experimental_config_dir()?.join("config.json"))
}

/// Resource limit metadata recorded per Docker sandbox in `config.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourceLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pids_limit: Option<u64>,
    #[serde(default)]
    pub volumes: Vec<String>,
    #[serde(default)]
    pub storage_opt: Vec<String>,
}

/// WSL or direct host workspace link entry compatible with `wsl_linker.py` and `sandbox_manager.py`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WslMapping {
    pub name: String,
    #[serde(default)]
    pub windows_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl_distro: Option<String>,
    #[serde(default)]
    pub wsl_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl WslMapping {
    pub fn effective_host_path(&self) -> &str {
        self.host_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&self.windows_path)
    }
}

/// Docker reverse-sandbox mapping entry matching `scripts/sandbox_manager.py`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DockerMapping {
    pub name: String,
    #[serde(default)]
    pub container_name: String,
    #[serde(default)]
    pub image: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_strategy: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ssh_port: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl_distro: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl_mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl_unc_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub windows_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_volume: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_name: Option<String>,
    #[serde(default)]
    pub symlink_created: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resources: Option<ResourceLimits>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

impl DockerMapping {
    pub fn effective_host_path(&self) -> &str {
        self.host_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.windows_path.as_deref())
            .unwrap_or("")
    }
}

/// Schema for `~/.wsl-linker/links.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CanonicalRegistry {
    #[serde(default)]
    pub mappings: Vec<WslMapping>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Schema for `~/.wsl-linker-experimental/config.json`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExperimentalRegistry {
    #[serde(default)]
    pub wsl_mappings: Vec<WslMapping>,
    #[serde(default)]
    pub docker_mappings: Vec<DockerMapping>,
    #[serde(default)]
    pub ssh_mappings: Vec<Value>,
    #[serde(default)]
    pub credentials: BTreeMap<String, Value>,
    #[serde(default)]
    pub env_vars: BTreeMap<String, Value>,
    #[serde(default)]
    pub bridge_active: bool,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Atomically writes JSON to `path` using a sibling temp file + `flush` + `sync_all` + rename.
pub fn atomic_write_json<T: Serialize>(path: &Path, data: &T) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let payload = serde_json::to_vec_pretty(data)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("registry.json");

    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{}.tmp", std::process::id(), seq));

    let write_result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&payload)?;
        file.flush()?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if let Err(err) = write_result {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(AnyLinkError::Io(err));
    }
    Ok(())
}

fn backup_corrupt_file(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| format!("{}.corrupt.bak", n.to_string_lossy()))
        .unwrap_or_else(|| "registry.corrupt.bak".to_string());
    let backup = path.with_file_name(name);
    let _ = std::fs::copy(path, &backup);
    backup
}

fn read_json_object<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<T> {
    let raw = std::fs::read_to_string(path)?;
    let value: Value = match serde_json::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            let backup_path = backup_corrupt_file(path);
            return Err(AnyLinkError::CorruptRegistry {
                path: path.to_path_buf(),
                backup_path,
                message: e.to_string(),
            });
        }
    };
    if !value.is_object() {
        let backup_path = backup_corrupt_file(path);
        return Err(AnyLinkError::CorruptRegistry {
            path: path.to_path_buf(),
            backup_path,
            message: "Root JSON entity must be an object".to_string(),
        });
    }
    serde_json::from_value(value).map_err(|e| {
        let backup_path = backup_corrupt_file(path);
        AnyLinkError::CorruptRegistry {
            path: path.to_path_buf(),
            backup_path,
            message: e.to_string(),
        }
    })
}

/// Loads `~/.wsl-linker/links.json` (or `WSL_LINKER_CONFIG_DIR/links.json`).
/// Creates a `.corrupt.bak` copy and returns `CorruptRegistry` on invalid JSON.
pub fn load_canonical_registry_at(path: &Path) -> Result<CanonicalRegistry> {
    if !path.exists() {
        return Ok(CanonicalRegistry::default());
    }
    read_json_object(path)
}

/// Loads the canonical registry from the resolved environment/home path.
pub fn load_canonical_registry() -> Result<CanonicalRegistry> {
    let path = canonical_registry_path()?;
    load_canonical_registry_at(&path)
}

/// Saves the canonical registry atomically to the resolved environment/home path.
pub fn save_canonical_registry(reg: &CanonicalRegistry) -> Result<()> {
    let path = canonical_registry_path()?;
    atomic_write_json(&path, reg)
}

/// Loads an experimental config JSON file at an explicit path.
pub fn load_experimental_registry_at(path: &Path) -> Result<ExperimentalRegistry> {
    if !path.exists() {
        return Ok(ExperimentalRegistry::default());
    }
    read_json_object(path)
}

/// Loads the merged registry matching `scripts/sandbox_manager.py::load_registry`.
pub fn load_registry() -> Result<ExperimentalRegistry> {
    let exp_path = experimental_config_path()?;
    let mut reg = load_experimental_registry_at(&exp_path)?;

    let canon_path = canonical_registry_path()?;
    if canon_path.exists() {
        let canon = load_canonical_registry_at(&canon_path)?;
        let mut seen: std::collections::HashSet<String> = reg
            .wsl_mappings
            .iter()
            .map(|m| m.name.to_ascii_lowercase())
            .collect();
        for cm in canon.mappings {
            if seen.insert(cm.name.to_ascii_lowercase()) {
                reg.wsl_mappings.push(cm);
            }
        }
    }
    Ok(reg)
}

/// Saves both the experimental registry and canonical `links.json` atomically.
/// Existing top-level unknown fields in `links.json` are preserved.
pub fn save_registry(reg: &ExperimentalRegistry) -> Result<()> {
    let exp_path = experimental_config_path()?;
    atomic_write_json(&exp_path, reg)?;

    let canon_path = canonical_registry_path()?;
    let existing_extra = if canon_path.exists() {
        load_canonical_registry_at(&canon_path)
            .map(|c| c.extra)
            .unwrap_or_default()
    } else {
        BTreeMap::new()
    };
    let canon = CanonicalRegistry {
        mappings: reg.wsl_mappings.clone(),
        extra: existing_extra,
    };
    if let Err(err) = atomic_write_json(&canon_path, &canon) {
        tracing::warn!(path = %canon_path.display(), error = %err, "Failed to sync canonical links.json");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn atomic_write_and_round_trip_canonical_registry() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("links.json");
        let reg = CanonicalRegistry {
            mappings: vec![WslMapping {
                name: "demo".into(),
                windows_path: r"D:\code\demo".into(),
                wsl_distro: Some("Ubuntu-24.04".into()),
                wsl_path: "/home/dev/demo".into(),
                created_at: Some("2026-01-01T00:00:00".into()),
                ..Default::default()
            }],
            ..Default::default()
        };
        atomic_write_json(&path, &reg).unwrap();
        let loaded = load_canonical_registry_at(&path).unwrap();
        assert_eq!(loaded, reg);
    }

    #[test]
    fn corrupt_registry_creates_bak_and_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, "{not valid json").unwrap();

        let err = load_experimental_registry_at(&path).unwrap_err();
        assert!(matches!(err, AnyLinkError::CorruptRegistry { .. }));
        let bak = dir.path().join("config.json.corrupt.bak");
        assert!(bak.exists());
        assert_eq!(std::fs::read_to_string(&bak).unwrap(), "{not valid json");
    }

    #[test]
    fn non_object_json_root_creates_bak_and_errors() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("links.json");
        std::fs::write(&path, "[]").unwrap();

        let err = load_canonical_registry_at(&path).unwrap_err();
        assert!(matches!(err, AnyLinkError::CorruptRegistry { .. }));
        assert!(dir.path().join("links.json.corrupt.bak").exists());
    }

    #[test]
    fn experimental_registry_preserves_unknown_fields() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let raw = r#"{
            "wsl_mappings": [],
            "docker_mappings": [{
                "name": "box1",
                "container_name": "devlink_container_box1",
                "image": "alpine:latest",
                "ssh_port": 2222,
                "custom_future_field": 42
            }],
            "future_top_level": true
        }"#;
        std::fs::write(&path, raw).unwrap();
        let reg = load_experimental_registry_at(&path).unwrap();
        assert_eq!(reg.docker_mappings.len(), 1);
        assert_eq!(reg.docker_mappings[0].ssh_port, Some(2222));
        assert_eq!(
            reg.docker_mappings[0].extra.get("custom_future_field"),
            Some(&Value::from(42))
        );
        assert_eq!(reg.extra.get("future_top_level"), Some(&Value::from(true)));
    }
}
