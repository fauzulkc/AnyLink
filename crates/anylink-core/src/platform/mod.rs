//! Cross-platform bridging & storage driver layer matching `scripts/platform_driver.py`.

pub mod darwin;
pub mod linux;
pub mod windows;

use crate::error::{AnyLinkError, Result};
use crate::guard;
use crate::registry::DockerMapping;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Returns the root directory for AnyLink-managed sandbox workspaces.
pub fn managed_workspaces_dir() -> Result<PathBuf> {
    let dir = match std::env::var("ANYLINK_WORKSPACES_DIR") {
        Ok(val) if !val.trim().is_empty() => PathBuf::from(val),
        _ => dirs::home_dir()
            .ok_or_else(|| AnyLinkError::Platform("Could not resolve home directory.".into()))?
            .join(".devlinker-workspaces"),
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Returns the root directory for SSHFS / FUSE mount points.
pub fn mounts_dir() -> Result<PathBuf> {
    let dir = match std::env::var("ANYLINK_MOUNTS_DIR") {
        Ok(val) if !val.trim().is_empty() => PathBuf::from(val),
        _ => dirs::home_dir()
            .ok_or_else(|| AnyLinkError::Platform("Could not resolve home directory.".into()))?
            .join(".devlinker-mounts"),
    };
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// Detected container runtime & mount capabilities for the host OS.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeInfo {
    pub platform: String,
    pub mount_strategy: String,
    pub has_docker: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_wsl: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_podman: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_colima: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_orbstack: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_nfs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_sshfs: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub has_fuse: Option<bool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub wsl_distros: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_distro: Option<String>,
}

/// Inputs for creating a host-accessible link to a container workspace.
#[derive(Debug, Clone, Default)]
pub struct HostLinkRequest {
    pub alias: String,
    pub host_target: PathBuf,
    pub container_name: String,
    pub bridge_port: u16,
    pub mount_strategy: Option<String>,
    pub distro: Option<String>,
    pub wsl_home: Option<String>,
    pub ssh_key_path: Option<PathBuf>,
    pub managed_workspace: Option<PathBuf>,
    pub mount_point: Option<PathBuf>,
    pub volume_name: Option<String>,
    pub orbstack_root: Option<PathBuf>,
    pub nfs_port: Option<u16>,
    pub volume_path: Option<PathBuf>,
}

/// Metadata returned after establishing a host link.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostLinkResult {
    pub platform: String,
    pub mount_strategy: String,
    pub host_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unc_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub managed_workspace: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl_distro: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wsl_mount_path: Option<String>,
    pub mounted: bool,
    pub is_symlink: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub mount_cmd: Vec<String>,
    pub bridge_port: u16,
}

/// Health snapshot of a sandbox's host link and underlying mount.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkHealth {
    pub healthy: bool,
    pub is_symlink: bool,
    pub platform: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mount_strategy: Option<String>,
    pub host_path: String,
}

/// Abstract platform driver matching `scripts/platform_driver.py::BasePlatformDriver`.
pub trait PlatformDriver: Send + Sync {
    fn platform_name(&self) -> &'static str;
    fn detect_runtime(&self) -> RuntimeInfo;
    fn create_host_link(&self, req: &HostLinkRequest) -> Result<HostLinkResult>;
    fn teardown_host_link(&self, mapping: &DockerMapping) -> Result<bool>;
    fn check_link_health(&self, mapping: &DockerMapping) -> LinkHealth;
}

/// Returns the platform driver for the current OS or an explicit override (`windows`, `darwin`, `linux`).
pub fn get_platform_driver(forced_platform: Option<&str>) -> Box<dyn PlatformDriver> {
    let target = forced_platform
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| std::env::consts::OS.to_ascii_lowercase());
    if target.starts_with("win") {
        Box::new(windows::WindowsPlatformDriver)
    } else if target.starts_with("darwin") || target.starts_with("mac") {
        Box::new(darwin::DarwinPlatformDriver)
    } else {
        Box::new(linux::LinuxPlatformDriver)
    }
}

/// Helper to locate an executable on `PATH` without spawning a subprocess.
pub(crate) fn which_exists(binary: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    #[cfg(windows)]
    let exts: &[&str] = &["", ".exe", ".cmd", ".bat"];
    #[cfg(not(windows))]
    let exts: &[&str] = &[""];

    for dir in std::env::split_paths(&path_var) {
        for ext in exts {
            let candidate = dir.join(format!("{binary}{ext}"));
            if candidate.is_file() {
                return true;
            }
        }
    }
    false
}

/// Creates a directory symlink (replacing only an existing symlink/junction, NEVER a regular dir).
pub(crate) fn create_or_replace_dir_symlink(source: &Path, link_path: &Path) -> bool {
    if guard::is_symlink_or_junction(link_path) {
        let _ = guard::safe_remove_symlink(link_path);
    } else if link_path.exists() {
        return false;
    }
    if let Some(parent) = link_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    #[cfg(windows)]
    {
        std::os::windows::fs::symlink_dir(source, link_path).is_ok()
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, link_path).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn factory_selects_expected_drivers() {
        assert_eq!(
            get_platform_driver(Some("windows")).platform_name(),
            "windows"
        );
        assert_eq!(
            get_platform_driver(Some("win32")).platform_name(),
            "windows"
        );
        assert_eq!(
            get_platform_driver(Some("darwin")).platform_name(),
            "darwin"
        );
        assert_eq!(get_platform_driver(Some("macos")).platform_name(), "darwin");
        assert_eq!(get_platform_driver(Some("linux")).platform_name(), "linux");
    }
}
