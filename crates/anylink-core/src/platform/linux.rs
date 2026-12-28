//! Native Linux platform driver: `linux_sshfs` -> `linux_managed_volume`,
//! plus explicit `linux_direct` volume symlink mode.

use crate::error::Result;
use crate::guard;
use crate::platform::{
    HostLinkRequest, HostLinkResult, LinkHealth, PlatformDriver, RuntimeInfo,
    create_or_replace_dir_symlink, managed_workspaces_dir, mounts_dir, which_exists,
};
use crate::registry::DockerMapping;
use crate::spawn;
use std::path::{Path, PathBuf};

/// Pure strategy selector: `linux_sshfs` (when sshfs & `/dev/fuse` available) -> `linux_managed_volume`.
pub fn select_linux_strategy(has_sshfs: bool, has_fuse: bool) -> &'static str {
    if has_sshfs && has_fuse {
        "linux_sshfs"
    } else {
        "linux_managed_volume"
    }
}

pub struct LinuxPlatformDriver;

impl PlatformDriver for LinuxPlatformDriver {
    fn platform_name(&self) -> &'static str {
        "linux"
    }

    fn detect_runtime(&self) -> RuntimeInfo {
        let has_sshfs = which_exists("sshfs");
        let has_fuse = {
            let fuse = Path::new("/dev/fuse");
            fuse.exists()
                && std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(fuse)
                    .is_ok()
        };
        let strategy = select_linux_strategy(has_sshfs, has_fuse);
        RuntimeInfo {
            platform: "linux".to_string(),
            mount_strategy: strategy.to_string(),
            has_docker: which_exists("docker"),
            has_podman: Some(which_exists("podman")),
            has_sshfs: Some(has_sshfs),
            has_fuse: Some(has_fuse),
            ..Default::default()
        }
    }

    fn create_host_link(&self, req: &HostLinkRequest) -> Result<HostLinkResult> {
        guard::validate_alias(&req.alias)?;
        if let Some(parent) = req.host_target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let target_str = req.host_target.to_string_lossy().into_owned();

        if req.mount_strategy.as_deref() == Some("linux_direct")
            || (req.mount_strategy.is_none() && req.volume_path.is_some())
        {
            let vol_path = req.volume_path.clone().unwrap_or_else(|| {
                PathBuf::from(format!("/var/lib/docker/volumes/{}_data/_data", req.alias))
            });
            let link_ok = create_or_replace_dir_symlink(&vol_path, &req.host_target);
            return Ok(HostLinkResult {
                platform: "linux".to_string(),
                mount_strategy: "linux_direct".to_string(),
                host_path: target_str,
                target_source: Some(vol_path.to_string_lossy().into_owned()),
                mounted: link_ok,
                is_symlink: link_ok,
                bridge_port: req.bridge_port,
                ..Default::default()
            });
        }

        let strategy = req
            .mount_strategy
            .clone()
            .unwrap_or_else(|| self.detect_runtime().mount_strategy);

        if strategy == "linux_sshfs" {
            let mount_point = match &req.mount_point {
                Some(p) => p.clone(),
                None => mounts_dir()?.join(&req.alias),
            };
            std::fs::create_dir_all(&mount_point)?;
            let key = req
                .ssh_key_path
                .clone()
                .unwrap_or_else(|| {
                    dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join(".ssh")
                        .join(crate::ssh::SSH_KEY_NAME)
                })
                .to_string_lossy()
                .into_owned();
            let opts = format!(
                "IdentityFile={key},StrictHostKeyChecking=no,UserKnownHostsFile=/dev/null,\
                 reconnect,ServerAliveInterval=10,ServerAliveCountMax=3,\
                 idmap=user,BatchMode=yes,kernel_cache,auto_cache"
            );
            let mount_point_str = mount_point.to_string_lossy().into_owned();
            let mount_cmd = vec![
                "sshfs".to_string(),
                "-p".to_string(),
                req.bridge_port.to_string(),
                "root@127.0.0.1:/workspace".to_string(),
                mount_point_str.clone(),
                "-o".to_string(),
                opts.clone(),
            ];
            let mut mounted = false;
            if cfg!(target_os = "linux") && which_exists("sshfs") {
                for _ in 0..5 {
                    if let Ok(out) = spawn::command("sshfs")
                        .args([
                            "-p",
                            &req.bridge_port.to_string(),
                            "root@127.0.0.1:/workspace",
                            &mount_point_str,
                            "-o",
                            &opts,
                        ])
                        .output()
                    {
                        if out.status.success() {
                            mounted = true;
                            break;
                        }
                    }
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
            }
            let link_ok = if mount_point != req.host_target {
                create_or_replace_dir_symlink(&mount_point, &req.host_target)
            } else {
                false
            };
            return Ok(HostLinkResult {
                platform: "linux".to_string(),
                mount_strategy: "linux_sshfs".to_string(),
                host_path: target_str,
                mount_path: Some(mount_point_str),
                target_source: Some(format!("127.0.0.1:{}:/workspace", req.bridge_port)),
                mounted,
                is_symlink: link_ok,
                mount_cmd,
                bridge_port: req.bridge_port,
                ..Default::default()
            });
        }

        // Default: linux_managed_volume
        let managed_dir = match &req.managed_workspace {
            Some(p) => p.clone(),
            None => managed_workspaces_dir()?.join(&req.alias),
        };
        std::fs::create_dir_all(&managed_dir)?;
        let link_ok = create_or_replace_dir_symlink(&managed_dir, &req.host_target);
        let managed_str = managed_dir.to_string_lossy().into_owned();
        Ok(HostLinkResult {
            platform: "linux".to_string(),
            mount_strategy: "linux_managed_volume".to_string(),
            host_path: target_str,
            managed_workspace: Some(managed_str.clone()),
            target_source: Some(managed_str),
            mounted: link_ok,
            is_symlink: link_ok,
            bridge_port: req.bridge_port,
            ..Default::default()
        })
    }

    fn teardown_host_link(&self, mapping: &DockerMapping) -> Result<bool> {
        let host_path = mapping.effective_host_path();
        if !host_path.is_empty() && guard::is_symlink_or_junction(Path::new(host_path)) {
            let _ = guard::safe_remove_symlink(Path::new(host_path));
        }
        if mapping.mount_strategy.as_deref() == Some("linux_sshfs") {
            if let Some(mnt) = &mapping.mount_path {
                if cfg!(target_os = "linux") {
                    let first = spawn::command("fusermount3").args(["-uz", mnt]).output();
                    let ok = first.map(|o| o.status.success()).unwrap_or(false);
                    if !ok {
                        let _ = spawn::command("fusermount").args(["-uz", mnt]).output();
                    }
                }
                let _ = std::fs::remove_dir(mnt);
            }
        }
        Ok(true)
    }

    fn check_link_health(&self, mapping: &DockerMapping) -> LinkHealth {
        let host_path = mapping.effective_host_path().to_string();
        let p = Path::new(&host_path);
        let is_symlink = guard::is_symlink_or_junction(p);
        let mut healthy = !host_path.is_empty() && p.exists();
        match mapping.mount_strategy.as_deref() {
            Some("linux_sshfs") => {
                if let Some(mnt) = &mapping.mount_path {
                    healthy = std::fs::read_dir(mnt).is_ok();
                }
            }
            Some("linux_managed_volume") => {
                if let Some(mw) = &mapping.managed_workspace {
                    healthy = healthy && Path::new(mw).is_dir();
                }
            }
            _ => {}
        }
        LinkHealth {
            healthy,
            is_symlink,
            platform: "linux".to_string(),
            mount_strategy: mapping.mount_strategy.clone(),
            host_path,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_strategy_priority_order() {
        assert_eq!(select_linux_strategy(true, true), "linux_sshfs");
        assert_eq!(select_linux_strategy(true, false), "linux_managed_volume");
        assert_eq!(select_linux_strategy(false, true), "linux_managed_volume");
        assert_eq!(select_linux_strategy(false, false), "linux_managed_volume");
    }
}
