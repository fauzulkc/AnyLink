//! Windows platform driver: non-waking `wsl --list --verbose` parsing,
//! WSL SSHFS flags, and NTFS directory symlink / junction creation.

use crate::error::Result;
use crate::guard;
use crate::platform::{
    HostLinkRequest, HostLinkResult, LinkHealth, PlatformDriver, RuntimeInfo,
    create_or_replace_dir_symlink, which_exists,
};
use crate::registry::DockerMapping;
use crate::spawn;
use std::path::Path;

/// Parsed entry from `wsl --list --verbose` (non-waking inspection).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslDistroInfo {
    pub name: String,
    pub state: String,
    pub version: u8,
    pub is_default: bool,
}

/// Decodes raw stdout from `wsl --list --verbose`, handling UTF-16LE (with/without BOM)
/// and UTF-8 outputs cleanly.
pub fn decode_wsl_output(bytes: &[u8]) -> String {
    if bytes.is_empty() {
        return String::new();
    }
    // UTF-16LE BOM
    let is_utf16le = bytes.starts_with(&[0xFF, 0xFE])
        || (bytes.len() >= 2
            && bytes.len().is_multiple_of(2)
            && bytes.iter().skip(1).step_by(2).take(16).any(|&b| b == 0));

    if is_utf16le {
        let slice = bytes.strip_prefix(&[0xFF, 0xFE]).unwrap_or(bytes);
        let units: Vec<u16> = slice
            .as_chunks::<2>()
            .0
            .iter()
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        String::from_utf16_lossy(&units)
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    }
}

/// Parses `wsl --list --verbose` bytes into structured distro records without waking any distro.
pub fn parse_wsl_list_verbose(bytes: &[u8]) -> Vec<WslDistroInfo> {
    let text = decode_wsl_output(bytes);
    let mut distros = Vec::new();
    for line in text.lines() {
        let cleaned = line.replace('\0', "").trim().to_string();
        if cleaned.is_empty() {
            continue;
        }
        let (is_default, rest) = match cleaned.strip_prefix('*') {
            Some(r) => (true, r.trim()),
            None => (false, cleaned.as_str()),
        };
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() < 3 {
            continue;
        }
        // Skip header line (e.g. "NAME STATE VERSION")
        if parts[0].eq_ignore_ascii_case("NAME") && parts[1].eq_ignore_ascii_case("STATE") {
            continue;
        }
        let version = match parts[parts.len() - 1].parse::<u8>() {
            Ok(v) => v,
            Err(_) => continue,
        };
        let state = parts[parts.len() - 2].to_string();
        let name = parts[..parts.len() - 2].join(" ");
        distros.push(WslDistroInfo {
            name,
            state,
            version,
            is_default,
        });
    }
    distros
}

/// Filters out Docker Desktop helper distros (`docker-desktop`, `docker-desktop-data`).
pub fn filter_user_distros(distros: &[WslDistroInfo]) -> Vec<String> {
    distros
        .iter()
        .filter(|d| !d.name.to_ascii_lowercase().starts_with("docker-desktop"))
        .map(|d| d.name.clone())
        .collect()
}

/// Runs `wsl --list --verbose` (non-waking) and returns parsed distro metadata.
pub fn list_wsl_distros() -> Vec<WslDistroInfo> {
    if !which_exists("wsl") {
        return Vec::new();
    }
    let Ok(out) = spawn::command("wsl").args(["--list", "--verbose"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    parse_wsl_list_verbose(&out.stdout)
}

/// Builds the tuned WSL SSHFS mount flags. When `compat_fuse3` is `true`, strips
/// deprecated `big_writes` for Ubuntu 22.04+ / FUSE 3 compatibility. When `allow_other`
/// is `false`, omits `allow_other` so mounts succeed even when `/etc/fuse.conf` does
/// not enable `user_allow_other`.
pub fn wsl_sshfs_flags_with_options(
    key_path: &str,
    port: u16,
    compat_fuse3: bool,
    allow_other: bool,
) -> String {
    let mut parts = vec![
        format!("IdentityFile={key_path}"),
        format!("port={port}"),
        "StrictHostKeyChecking=no".to_string(),
        "UserKnownHostsFile=/dev/null".to_string(),
        "reconnect".to_string(),
        "ServerAliveInterval=10".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "idmap=user".to_string(),
    ];
    if allow_other {
        parts.push("allow_other".to_string());
    }
    parts.extend([
        "BatchMode=yes".to_string(),
        "kernel_cache".to_string(),
        "auto_cache".to_string(),
        "entry_timeout=60".to_string(),
        "attr_timeout=60".to_string(),
    ]);
    if !compat_fuse3 {
        parts.push("big_writes".to_string());
    }
    parts.push("max_read=131072".to_string());
    parts.push("max_write=131072".to_string());
    parts.push("compression=no".to_string());
    parts.join(",")
}

/// Builds the tuned WSL SSHFS mount flags (with `allow_other` enabled). When
/// `compat_fuse3` is `true`, strips deprecated `big_writes` for Ubuntu 22.04+ / FUSE 3.
pub fn wsl_sshfs_flags(key_path: &str, port: u16, compat_fuse3: bool) -> String {
    wsl_sshfs_flags_with_options(key_path, port, compat_fuse3, true)
}

/// Converts an absolute WSL path into the UNC path Windows opens it with.
pub fn wsl_unc_path(distro: &str, wsl_path: &str) -> String {
    let normalized = wsl_path.replace('\\', "/");
    let trimmed = normalized.trim_matches('/').replace('/', r"\");
    format!(r"\\wsl.localhost\{distro}\{trimmed}")
}

/// Normalizes a WSL mount path into a Windows `\\wsl.localhost\<distro>\...` UNC path.
pub fn format_wsl_unc_path(distro: &str, wsl_mount_path: &str) -> String {
    let normalized = format!(
        "/{}/workspace",
        wsl_mount_path.replace('\\', "/").trim_matches('/')
    );
    format!(r"\\wsl.localhost\{distro}{}", normalized.replace('/', r"\"))
}

/// Windows platform driver backed by WSL 2, SSHFS FUSE, and NTFS symlinks/junctions.
pub struct WindowsPlatformDriver;

impl PlatformDriver for WindowsPlatformDriver {
    fn platform_name(&self) -> &'static str {
        "windows"
    }

    fn detect_runtime(&self) -> RuntimeInfo {
        let has_wsl = which_exists("wsl");
        let has_docker = which_exists("docker");
        let parsed = if has_wsl {
            list_wsl_distros()
        } else {
            Vec::new()
        };
        let distros = filter_user_distros(&parsed);
        let default_distro = distros
            .iter()
            .find(|d| d.to_ascii_lowercase().contains("ubuntu"))
            .or_else(|| distros.first())
            .cloned();
        RuntimeInfo {
            platform: "windows".to_string(),
            mount_strategy: "wsl_sshfs_junction".to_string(),
            has_docker,
            has_wsl: Some(has_wsl),
            wsl_distros: distros,
            default_distro,
            ..Default::default()
        }
    }

    fn create_host_link(&self, req: &HostLinkRequest) -> Result<HostLinkResult> {
        guard::validate_alias(&req.alias)?;
        let distro = req
            .distro
            .clone()
            .or_else(|| filter_user_distros(&list_wsl_distros()).into_iter().next())
            .unwrap_or_else(|| "Ubuntu-24.04".to_string());
        let wsl_home = req.wsl_home.clone().unwrap_or_else(|| {
            let user = std::env::var("USERNAME")
                .unwrap_or_else(|_| "user".to_string())
                .to_ascii_lowercase();
            format!("/home/{user}")
        });
        let wsl_mount_path = format!("{wsl_home}/.devlinker-mounts/{}", req.alias);
        let unc_path = format_wsl_unc_path(&distro, &wsl_mount_path);

        let link_created = create_or_replace_dir_symlink(Path::new(&unc_path), &req.host_target);
        let host_path = if link_created {
            req.host_target.to_string_lossy().into_owned()
        } else {
            unc_path.clone()
        };

        Ok(HostLinkResult {
            platform: "windows".to_string(),
            mount_strategy: "wsl_sshfs_junction".to_string(),
            host_path,
            unc_path: Some(unc_path),
            wsl_distro: Some(distro),
            wsl_mount_path: Some(wsl_mount_path),
            mounted: link_created,
            is_symlink: link_created,
            bridge_port: req.bridge_port,
            ..Default::default()
        })
    }

    fn teardown_host_link(&self, mapping: &DockerMapping) -> Result<bool> {
        let host_path = mapping.effective_host_path();
        if !host_path.is_empty() && guard::is_symlink_or_junction(Path::new(host_path)) {
            let _ = guard::safe_remove_symlink(Path::new(host_path));
        }
        Ok(true)
    }

    fn check_link_health(&self, mapping: &DockerMapping) -> LinkHealth {
        let host_path = mapping.effective_host_path().to_string();
        let p = Path::new(&host_path);
        let is_symlink = guard::is_symlink_or_junction(p);
        let healthy = !host_path.is_empty() && p.exists();
        LinkHealth {
            healthy,
            is_symlink,
            platform: "windows".to_string(),
            mount_strategy: mapping.mount_strategy.clone(),
            host_path,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_utf16le_bytes(s: &str, with_bom: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if with_bom {
            out.extend_from_slice(&[0xFF, 0xFE]);
        }
        for unit in s.encode_utf16() {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out
    }

    #[test]
    fn plain_link_path_points_at_the_folder_itself() {
        assert_eq!(
            wsl_unc_path("Ubuntu-24.04", "/home/dev/code/shop/"),
            r"\\wsl.localhost\Ubuntu-24.04\home\dev\code\shop"
        );
    }

    #[test]
    fn parses_utf16le_with_and_without_bom_and_utf8() {
        let sample = "  NAME                   STATE           VERSION\r\n\
                      * Ubuntu-24.04           Running         2\r\n\
                        docker-desktop         Stopped         2\r\n\
                        Debian                 Stopped         2\r\n";

        for bytes in [
            to_utf16le_bytes(sample, true),
            to_utf16le_bytes(sample, false),
            sample.as_bytes().to_vec(),
        ] {
            let parsed = parse_wsl_list_verbose(&bytes);
            assert_eq!(parsed.len(), 3);
            assert_eq!(parsed[0].name, "Ubuntu-24.04");
            assert!(parsed[0].is_default);
            assert_eq!(parsed[0].state, "Running");
            assert_eq!(parsed[0].version, 2);
            assert_eq!(filter_user_distros(&parsed), vec!["Ubuntu-24.04", "Debian"]);
        }
    }

    #[test]
    fn wsl_sshfs_flags_toggle_big_writes_for_fuse3() {
        let f2 = wsl_sshfs_flags("$HOME/.ssh/devlinker_ed25519", 2222, false);
        let f3 = wsl_sshfs_flags("$HOME/.ssh/devlinker_ed25519", 2222, true);
        let no_allow =
            wsl_sshfs_flags_with_options("$HOME/.ssh/devlinker_ed25519", 2222, true, false);
        assert!(f2.contains("big_writes"));
        assert!(!f3.contains("big_writes"));
        assert!(f3.contains("port=2222"));
        assert!(f3.contains("allow_other"));
        assert!(!no_allow.contains("allow_other"));
        assert!(!no_allow.contains("big_writes"));
        assert!(no_allow.contains("idmap=user"));
    }

    #[test]
    fn unc_path_normalizes_slashes() {
        assert_eq!(
            format_wsl_unc_path("Ubuntu-24.04", "/home/dev/.devlinker-mounts/box1"),
            r"\\wsl.localhost\Ubuntu-24.04\home\dev\.devlinker-mounts\box1\workspace"
        );
    }
}
