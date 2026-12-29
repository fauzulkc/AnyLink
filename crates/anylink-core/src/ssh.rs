//! SSH key generation, loopback port allocation, and container sshd bootstrap scripts.

use crate::error::{AnyLinkError, Result};
use crate::registry::ExperimentalRegistry;
use crate::spawn;
use std::collections::HashSet;
use std::net::TcpListener;
use std::path::PathBuf;

/// Default Ed25519 key name used across AnyLink sandboxes.
pub const SSH_KEY_NAME: &str = "devlinker_ed25519";

/// Inclusive start of loopback SSH tunnel port range.
pub const PORT_RANGE_START: u16 = 2222;

/// Exclusive end of loopback SSH tunnel port range (`2222..2322`).
pub const PORT_RANGE_END: u16 = 2322;

/// Ensures an Ed25519 keypair exists locally under `~/.ssh/<key_name>`.
/// Returns `(private_key_path, public_key_text)`.
pub fn ensure_local_ssh_key(key_name: &str) -> Result<(PathBuf, String)> {
    let home = dirs::home_dir()
        .ok_or_else(|| AnyLinkError::Platform("Could not resolve user home directory.".into()))?;
    let ssh_dir = home.join(".ssh");
    std::fs::create_dir_all(&ssh_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&ssh_dir, std::fs::Permissions::from_mode(0o700));
    }

    let key_path = ssh_dir.join(key_name);
    let pub_path = ssh_dir.join(format!("{key_name}.pub"));
    if !key_path.exists() || !pub_path.exists() {
        let out = spawn::command("ssh-keygen")
            .args([
                "-q",
                "-t",
                "ed25519",
                "-N",
                "",
                "-f",
                &key_path.to_string_lossy(),
            ])
            .output()?;
        if !out.status.success() {
            return Err(AnyLinkError::CommandFailed {
                program: "ssh-keygen".to_string(),
                code: out.status.code(),
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
            });
        }
    }

    let pub_key = std::fs::read_to_string(&pub_path)?.trim().to_string();
    if !pub_key.starts_with("ssh-") {
        return Err(AnyLinkError::Validation(format!(
            "Invalid SSH public key at '{}'.",
            pub_path.display()
        )));
    }
    Ok((key_path, pub_key))
}

/// Ensures an Ed25519 keypair exists inside the given WSL distro under `$HOME/.ssh/<key_name>`.
/// Returns the public key text.
pub fn ensure_wsl_ssh_key(distro: &str, key_name: &str) -> Result<String> {
    let key = format!("$HOME/.ssh/{key_name}");
    let script = format!(
        "mkdir -p \"$HOME/.ssh\" && chmod 700 \"$HOME/.ssh\" && \
         [ -f \"{key}\" ] || ssh-keygen -q -t ed25519 -N \"\" -f \"{key}\" >/dev/null; \
         cat \"{key}.pub\""
    );
    let out = spawn::command("wsl")
        .args(["-d", distro, "--cd", "~", "-e", "bash", "-c", &script])
        .output()?;
    let pub_key = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if !out.status.success() || !pub_key.starts_with("ssh-") {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        return Err(AnyLinkError::CommandFailed {
            program: "wsl".to_string(),
            code: out.status.code(),
            stderr: if stderr.is_empty() { pub_key } else { stderr },
        });
    }
    Ok(pub_key)
}

/// Finds the first available port in `2222..2322` by binding strictly to `127.0.0.1`.
pub fn find_free_port(used_ports: &[u16]) -> Result<u16> {
    let used: HashSet<u16> = used_ports.iter().copied().collect();
    for port in PORT_RANGE_START..PORT_RANGE_END {
        if used.contains(&port) {
            continue;
        }
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return Ok(port);
        }
    }
    Err(AnyLinkError::PortExhausted {
        start: PORT_RANGE_START,
        end: PORT_RANGE_END - 1,
    })
}

/// Finds a free loopback SSH port avoiding ports already registered in `reg`.
pub fn find_free_port_for_registry(reg: &ExperimentalRegistry) -> Result<u16> {
    let used: Vec<u16> = reg
        .docker_mappings
        .iter()
        .filter_map(|m| m.ssh_port)
        .collect();
    find_free_port(&used)
}

/// Shell script executed inside a container (with `PUBKEY` in env) to install/configure
/// OpenSSH and start `/usr/sbin/sshd`. Matches `scripts/sandbox_manager.py`.
pub fn container_sshd_bootstrap_script() -> &'static str {
    r#"
set -e
if ! command -v sshd >/dev/null 2>&1 && [ ! -x /usr/sbin/sshd ]; then
  if command -v apk >/dev/null 2>&1; then apk add --no-cache openssh >/dev/null
  elif command -v apt-get >/dev/null 2>&1; then apt-get update >/dev/null && DEBIAN_FRONTEND=noninteractive apt-get install -y openssh-server >/dev/null
  else echo "Unsupported base image (need apk or apt-get)" >&2; exit 3; fi
fi
ssh-keygen -A >/dev/null
mkdir -p /run/sshd /root/.ssh /workspace
chmod 777 /workspace
chmod 700 /root/.ssh
printf '%s\n' "$PUBKEY" > /root/.ssh/authorized_keys
chmod 600 /root/.ssh/authorized_keys
# Unlock root (Alpine root is locked by default)
sed -i 's/^root:![^:]*:/root:*:/' /etc/shadow 2>/dev/null || true
sed -i -E 's/^#?PermitRootLogin.*/PermitRootLogin prohibit-password/; s/^#?PasswordAuthentication.*/PasswordAuthentication no/' /etc/ssh/sshd_config
grep -q '^PermitRootLogin' /etc/ssh/sshd_config || echo 'PermitRootLogin prohibit-password' >> /etc/ssh/sshd_config
grep -q '^Subsystem.*sftp' /etc/ssh/sshd_config || echo 'Subsystem sftp internal-sftp' >> /etc/ssh/sshd_config
/usr/sbin/sshd 2>/dev/null || true
"#
}

/// Minimal POSIX single-quoting helper for shell commands.
pub fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\"'\"'"))
}

/// Generates the WSL SSHFS mount command script with FUSE 3 compatibility fallback
/// and automatic `allow_other` omission when `/etc/fuse.conf` lacks `user_allow_other`.
pub fn wsl_sshfs_mount_script(port: u16, mount_path: &str, key_name: &str) -> String {
    let key = format!("$HOME/.ssh/{key_name}");
    let opts_allow =
        crate::platform::windows::wsl_sshfs_flags_with_options(&key, port, false, true);
    let opts_allow_compat =
        crate::platform::windows::wsl_sshfs_flags_with_options(&key, port, true, true);
    let opts_user =
        crate::platform::windows::wsl_sshfs_flags_with_options(&key, port, false, false);
    let opts_user_compat =
        crate::platform::windows::wsl_sshfs_flags_with_options(&key, port, true, false);
    let q_mount = shell_quote(mount_path);
    format!(
        "M={q_mount}; mkdir -p \"$M\"; \
         (fusermount3 -uz \"$M\" || fusermount -uz \"$M\") >/dev/null 2>&1; \
         if grep -qE '^[[:space:]]*user_allow_other' /etc/fuse.conf 2>/dev/null; then \
           sshfs -o {opts_allow} root@127.0.0.1:/ \"$M\" 2>/dev/null || \
           sshfs -o {opts_allow_compat} root@127.0.0.1:/ \"$M\" 2>/dev/null || \
           sshfs -o {opts_user} root@127.0.0.1:/ \"$M\" 2>/dev/null || \
           sshfs -o {opts_user_compat} root@127.0.0.1:/ \"$M\"; \
         else \
           sshfs -o {opts_user} root@127.0.0.1:/ \"$M\" 2>/dev/null || \
           sshfs -o {opts_user_compat} root@127.0.0.1:/ \"$M\"; \
         fi"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn find_free_port_skips_used_ports_and_stays_in_range() {
        let port = find_free_port(&[2222, 2223]).unwrap();
        assert!((PORT_RANGE_START..PORT_RANGE_END).contains(&port));
        assert_ne!(port, 2222);
        assert_ne!(port, 2223);
    }

    #[test]
    fn find_free_port_reports_exhausted_when_all_reserved() {
        let all: Vec<u16> = (PORT_RANGE_START..PORT_RANGE_END).collect();
        let err = find_free_port(&all).unwrap_err();
        assert!(matches!(err, AnyLinkError::PortExhausted { .. }));
    }

    #[test]
    fn sshd_bootstrap_script_covers_alpine_and_debian_and_disables_password_auth() {
        let script = container_sshd_bootstrap_script();
        assert!(script.contains("apk add --no-cache openssh"));
        assert!(script.contains("apt-get install -y openssh-server"));
        assert!(script.contains("PermitRootLogin prohibit-password"));
        assert!(script.contains("PasswordAuthentication no"));
        assert!(script.contains("internal-sftp"));
    }

    #[test]
    fn wsl_sshfs_script_quotes_mount_path_and_has_fuse3_and_allow_other_fallback() {
        let script =
            wsl_sshfs_mount_script(2225, "/home/dev/.devlinker-mounts/my app", SSH_KEY_NAME);
        assert!(script.contains("'/home/dev/.devlinker-mounts/my app'"));
        assert!(script.contains("big_writes"));
        assert!(script.contains("port=2225"));
        assert!(script.contains("user_allow_other"));
        assert!(script.contains("/etc/fuse.conf"));
        assert!(script.contains("else "));
        let else_branch = script.split("else ").nth(1).unwrap();
        assert!(!else_branch.contains("allow_other"));
        assert!(else_branch.contains("idmap=user"));
    }
}
