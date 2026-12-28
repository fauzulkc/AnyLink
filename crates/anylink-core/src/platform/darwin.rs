//! macOS (Darwin) platform driver: `orbstack` -> `sshfs` -> `darwin_managed_bind`,
//! plus explicit opt-in `nfs` (`/sbin/mount_nfs -o resvport`).

use crate::error::Result;
use crate::guard;
use crate::platform::{
    HostLinkRequest, HostLinkResult, LinkHealth, PlatformDriver, RuntimeInfo,
    create_or_replace_dir_symlink, managed_workspaces_dir, mounts_dir, which_exists,
};
use crate::registry::DockerMapping;
use crate::spawn;
use std::path::{Path, PathBuf};

/// Pure strategy selector: `orbstack` -> `sshfs` -> `darwin_managed_bind`.
pub fn select_darwin_strategy(has_orbstack: bool, has_sshfs: bool) -> &'static str {
    if has_orbstack {
        "orbstack"
    } else if has_sshfs {
        "sshfs"
    } else {
        "darwin_managed_bind"
    }
}

pub struct DarwinPlatformDriver;

impl PlatformDriver for DarwinPlatformDriver {
    fn platform_name(&self) -> &'static str {
        "darwin"
    }

    fn detect_runtime(&self) -> RuntimeInfo {
        let home = dirs::home_dir();
        let has_orbstack = home
            .as_ref()
            .is_some_and(|h| h.join("OrbStack").exists() || h.join(".orbstack").exists());
        let has_sshfs = which_exists("sshfs");
        let has_nfs = Path::new("/sbin/mount_nfs").exists() || which_exists("mount_nfs");
        let strategy = select_darwin_strategy(has_orbstack, has_sshfs);
        RuntimeInfo {
            platform: "darwin".to_string(),
            mount_strategy: strategy.to_string(),
            has_docker: which_exists("docker"),
            has_colima: Some(which_exists("colima")),
            has_orbstack: Some(has_orbstack),
            has_nfs: Some(has_nfs),
            has_sshfs: Some(has_sshfs),
            ..Default::default()
        }
    }

    fn create_host_link(&self, req: &HostLinkRequest) -> Result<HostLinkResult> {
        guard::validate_alias(&req.alias)?;
        let strategy = req
            .mount_strategy
            .clone()
            .unwrap_or_else(|| self.detect_runtime().mount_strategy);
        if let Some(parent) = req.host_target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let target_str = req.host_target.to_string_lossy().into_owned();

        match strategy.as_str() {
            "orbstack" => {
                let vol_name = req
                    .volume_name
                    .clone()
                    .unwrap_or_else(|| format!("{}_data", req.alias));
                let orb_root = req.orbstack_root.clone().unwrap_or_else(|| {
                    dirs::home_dir()
                        .unwrap_or_else(|| PathBuf::from("."))
                        .join("OrbStack")
                });
                let orb_vol_path = orb_root.join("docker").join("volumes").join(&vol_name);
                let link_ok = create_or_replace_dir_symlink(&orb_vol_path, &req.host_target);
                Ok(HostLinkResult {
                    platform: "darwin".to_string(),
                    mount_strategy: "orbstack".to_string(),
                    host_path: target_str,
                    target_source: Some(orb_vol_path.to_string_lossy().into_owned()),
                    volume_name: Some(vol_name),
                    mounted: link_ok,
                    is_symlink: link_ok || guard::is_symlink_or_junction(&req.host_target),
                    bridge_port: req.bridge_port,
                    ..Default::default()
                })
            }
            "nfs" => {
                std::fs::create_dir_all(&req.host_target)?;
                let nfs_port = req.nfs_port.unwrap_or(req.bridge_port);
                let opts = format!(
                    "port={nfs_port},mountport={nfs_port},resvport,rw,noatime,nolocks,locallocks"
                );
                let mount_cmd = vec![
                    "/sbin/mount_nfs".to_string(),
                    "-o".to_string(),
                    opts.clone(),
                    "127.0.0.1:/workspace".to_string(),
                    target_str.clone(),
                ];
                let mut mounted = false;
                if cfg!(target_os = "macos") {
                    if let Ok(out) = spawn::command("/sbin/mount_nfs")
                        .args(["-o", &opts, "127.0.0.1:/workspace", &target_str])
                        .output()
                    {
                        mounted = out.status.success();
                    }
                }
                Ok(HostLinkResult {
                    platform: "darwin".to_string(),
                    mount_strategy: "nfs".to_string(),
                    host_path: target_str.clone(),
                    mount_path: Some(target_str),
                    target_source: Some(format!("127.0.0.1:{nfs_port}/workspace")),
                    mounted,
                    mount_cmd,
                    bridge_port: req.bridge_port,
                    ..Default::default()
                })
            }
            "darwin_managed_bind" => {
                let managed_dir = match &req.managed_workspace {
                    Some(p) => p.clone(),
                    None => managed_workspaces_dir()?.join(&req.alias),
                };
                std::fs::create_dir_all(&managed_dir)?;
                let link_ok = create_or_replace_dir_symlink(&managed_dir, &req.host_target);
                let managed_str = managed_dir.to_string_lossy().into_owned();
                Ok(HostLinkResult {
                    platform: "darwin".to_string(),
                    mount_strategy: "darwin_managed_bind".to_string(),
                    host_path: target_str,
                    managed_workspace: Some(managed_str.clone()),
                    target_source: Some(managed_str),
                    mounted: link_ok,
                    is_symlink: link_ok,
                    bridge_port: req.bridge_port,
                    ..Default::default()
                })
            }
            _ => {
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
                     reconnect,ServerAliveInterval=10,ServerAliveCountMax=3,defer_permissions"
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
                if cfg!(target_os = "macos") && which_exists("sshfs") {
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
                Ok(HostLinkResult {
                    platform: "darwin".to_string(),
                    mount_strategy: "sshfs".to_string(),
                    host_path: target_str,
                    mount_path: Some(mount_point_str),
                    target_source: Some(format!("127.0.0.1:{}:/workspace", req.bridge_port)),
                    mounted,
                    is_symlink: link_ok,
                    mount_cmd,
                    bridge_port: req.bridge_port,
                    ..Default::default()
                })
            }
        }
    }

    fn teardown_host_link(&self, mapping: &DockerMapping) -> Result<bool> {
        let host_path = mapping.effective_host_path();
        if !host_path.is_empty() && guard::is_symlink_or_junction(Path::new(host_path)) {
            let _ = guard::safe_remove_symlink(Path::new(host_path));
        }
        let strategy = mapping.mount_strategy.as_deref().unwrap_or("nfs");
        if matches!(strategy, "orbstack" | "darwin_managed_bind") {
            return Ok(true);
        }
        let mnt = mapping
            .mount_path
            .as_deref()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                (!host_path.is_empty() && !guard::is_symlink_or_junction(Path::new(host_path)))
                    .then_some(host_path)
            });
        if let Some(m) = mnt {
            if Path::new(m).exists() {
                if cfg!(target_os = "macos") {
                    let _ = spawn::command("/sbin/umount").arg(m).output();
                    if Path::new(m).exists() {
                        let _ = spawn::command("diskutil")
                            .args(["unmount", "force", m])
                            .output();
                    }
                }
                let _ = std::fs::remove_dir(m);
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
            Some("sshfs") => {
                if let Some(mnt) = &mapping.mount_path {
                    healthy = std::fs::read_dir(mnt).is_ok();
                }
            }
            Some("darwin_managed_bind") => {
                if let Some(mw) = &mapping.managed_workspace {
                    healthy = healthy && Path::new(mw).is_dir();
                }
            }
            _ => {}
        }
        LinkHealth {
            healthy,
            is_symlink,
            platform: "darwin".to_string(),
            mount_strategy: mapping.mount_strategy.clone(),
            host_path,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_strategy_priority_order() {
        assert_eq!(select_darwin_strategy(true, true), "orbstack");
        assert_eq!(select_darwin_strategy(true, false), "orbstack");
        assert_eq!(select_darwin_strategy(false, true), "sshfs");
        assert_eq!(select_darwin_strategy(false, false), "darwin_managed_bind");
    }

    #[test]
    fn darwin_nfs_opt_in_builds_resvport_command() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nfs_box");
        let req = HostLinkRequest {
            alias: "nfs-box".into(),
            host_target: target.clone(),
            bridge_port: 2230,
            mount_strategy: Some("nfs".into()),
            ..Default::default()
        };
        let res = DarwinPlatformDriver.create_host_link(&req).unwrap();
        assert_eq!(res.mount_strategy, "nfs");
        assert!(res.mount_cmd.iter().any(|a| a.contains("resvport")));
        assert!(res.mount_cmd.iter().any(|a| a.contains("port=2230")));
    }
}
