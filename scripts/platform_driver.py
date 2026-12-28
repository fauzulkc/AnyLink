#!/usr/bin/env python3
"""
Cross-Platform Bridging & Storage Driver Layer for AnyLink & Sandbox Linker

Supports:
- Windows (via WSL 2 + SSHFS + NTFS Directory Junctions / symlinks)
- macOS / Darwin (via OrbStack volume symlinks, FUSE-T/SSHFS, managed bind-mounts, or opt-in NFS)
- Linux (via SSHFS when available, managed ext4 workspace mounts, or direct volume symlinks)
"""

import os
import sys
import json
import time
import shutil
import subprocess
from abc import ABC, abstractmethod
from pathlib import Path
from typing import Dict, Any, List, Optional, Tuple


def get_managed_workspaces_dir() -> Path:
    """Returns the root directory for AnyLink-managed sandbox workspaces."""
    env_dir = os.environ.get("ANYLINK_WORKSPACES_DIR")
    p = Path(env_dir) if env_dir else Path.home() / ".devlinker-workspaces"
    p.mkdir(parents=True, exist_ok=True)
    return p


def get_mounts_dir() -> Path:
    """Returns the root directory for SSHFS / FUSE mount points."""
    env_dir = os.environ.get("ANYLINK_MOUNTS_DIR")
    p = Path(env_dir) if env_dir else Path.home() / ".devlinker-mounts"
    p.mkdir(parents=True, exist_ok=True)
    return p


def ensure_local_ssh_key(key_name: str = "devlinker_ed25519") -> Tuple[Path, str]:
    """
    Ensures an Ed25519 SSH keypair exists locally under ~/.ssh/<key_name>.
    Returns (private_key_path, public_key_text).
    """
    ssh_dir = Path.home() / ".ssh"
    ssh_dir.mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(ssh_dir, 0o700)
    except OSError:
        pass

    key_path = ssh_dir / key_name
    pub_path = ssh_dir / f"{key_name}.pub"

    if not key_path.exists() or not pub_path.exists():
        r = subprocess.run(
            ["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(key_path)],
            capture_output=True,
            text=True,
            timeout=60,
        )
        if r.returncode != 0:
            raise RuntimeError(
                f"Could not generate SSH key '{key_path}': {r.stderr.strip() or r.stdout.strip()}"
            )

    pub = pub_path.read_text(encoding="utf-8").strip()
    if not pub.startswith("ssh-"):
        raise RuntimeError(f"Invalid SSH public key at '{pub_path}'")
    return key_path, pub


def _safe_unlink_symlink(path: str) -> bool:
    """Removes a symlink safely without ever deleting regular files or directories."""
    if not path or not os.path.islink(path):
        return False
    try:
        if sys.platform == "win32":
            try:
                os.rmdir(path)
            except OSError:
                os.unlink(path)
        else:
            os.unlink(path)
        return True
    except OSError:
        return False


def _create_or_replace_symlink(source: str, link_path: Path) -> bool:
    """Creates a directory symlink, replacing only an existing symlink (never a regular dir)."""
    target_str = str(link_path)
    if os.path.islink(target_str):
        _safe_unlink_symlink(target_str)
    elif os.path.exists(target_str):
        return False
    link_path.parent.mkdir(parents=True, exist_ok=True)
    try:
        os.symlink(source, target_str, target_is_directory=True)
        return True
    except OSError:
        return False


class BasePlatformDriver(ABC):
    """Abstract base platform driver for container workspace host-bridging."""

    @property
    @abstractmethod
    def platform_name(self) -> str:
        """Returns normalized platform name: 'windows', 'darwin', or 'linux'."""
        pass

    @abstractmethod
    def detect_runtime(self) -> Dict[str, Any]:
        """Detects available container runtimes and bridge capabilities."""
        pass

    @abstractmethod
    def create_host_link(
        self,
        alias: str,
        host_target: Path,
        container_name: str,
        bridge_port: int,
        **kwargs
    ) -> Dict[str, Any]:
        """
        Creates a host-accessible path linking to the container's isolated ext4 workspace.
        Returns metadata dict containing link details for registry storage.
        """
        pass

    @abstractmethod
    def teardown_host_link(self, mapping: Dict[str, Any]) -> bool:
        """Safely untethers and unmounts the host-link without destroying container data."""
        pass

    @abstractmethod
    def check_link_health(self, mapping: Dict[str, Any]) -> Dict[str, Any]:
        """Inspects whether the host link and underlying mount are healthy."""
        pass


class WindowsPlatformDriver(BasePlatformDriver):
    """Windows implementation utilizing WSL 2, SSHFS FUSE, and NTFS Directory Junctions."""

    @property
    def platform_name(self) -> str:
        return "windows"

    def detect_runtime(self) -> Dict[str, Any]:
        distros = self.get_wsl_distros()
        has_docker = shutil.which("docker") is not None
        has_wsl = shutil.which("wsl") is not None
        return {
            "platform": "windows",
            "has_wsl": has_wsl,
            "has_docker": has_docker,
            "wsl_distros": distros,
            "default_distro": distros[0] if distros else None,
            "mount_strategy": "wsl_sshfs_junction",
        }

    def get_wsl_distros(self) -> List[str]:
        if shutil.which("wsl") is None:
            return []
        try:
            r = subprocess.run(["wsl", "--list", "--quiet"], capture_output=True, text=True, encoding="utf-16le", timeout=5)
            if r.returncode != 0:
                r = subprocess.run(["wsl", "--list", "--quiet"], capture_output=True, text=True, encoding="utf-8", timeout=5)
            if r.returncode == 0:
                return [line.strip().replace("\x00", "") for line in r.stdout.splitlines() if line.strip() and not line.strip().startswith("Docker Desktop")]
        except Exception:
            pass
        return ["Ubuntu-24.04"]

    def create_host_link(
        self,
        alias: str,
        host_target: Path,
        container_name: str,
        bridge_port: int,
        **kwargs
    ) -> Dict[str, Any]:
        distro = kwargs.get("distro") or (self.get_wsl_distros()[0] if self.get_wsl_distros() else "Ubuntu")
        wsl_home = kwargs.get("wsl_home", f"/home/{os.environ.get('USERNAME', 'user').lower()}")
        wsl_mount_path = f"{wsl_home}/.devlinker-mounts/{alias}"

        normalized_mnt = "/" + f"{wsl_mount_path}/workspace".replace("\\", "/").lstrip("/")
        wsl_unc = f"\\\\wsl.localhost\\{distro}" + normalized_mnt.replace("/", "\\")

        # Create NTFS Directory Symlink / Junction on Windows host
        link_created = False
        target_path = str(host_target)
        try:
            if not host_target.exists():
                os.symlink(wsl_unc, target_path, target_is_directory=True)
                link_created = True
        except Exception:
            # Fallback to direct UNC path if developer mode symlink fails
            target_path = wsl_unc

        return {
            "platform": "windows",
            "mount_strategy": "wsl_sshfs_junction",
            "host_path": target_path,
            "unc_path": wsl_unc,
            "wsl_distro": distro,
            "wsl_mount_path": wsl_mount_path,
            "symlink_created": link_created,
            "bridge_port": bridge_port,
        }

    def teardown_host_link(self, mapping: Dict[str, Any]) -> bool:
        host_path = mapping.get("host_path") or mapping.get("windows_path")
        if host_path and os.path.islink(host_path):
            _safe_unlink_symlink(host_path)
        return True

    def check_link_health(self, mapping: Dict[str, Any]) -> Dict[str, Any]:
        host_path = mapping.get("host_path") or mapping.get("windows_path", "")
        try:
            exists = os.path.exists(host_path)
        except OSError:
            exists = False
        is_link = os.path.islink(host_path) if exists else False
        return {
            "healthy": exists,
            "is_symlink": is_link,
            "host_path": host_path,
        }


class DarwinPlatformDriver(BasePlatformDriver):
    """
    macOS (Darwin) implementation supporting:
    1. OrbStack native volume symlinking (~/OrbStack/docker/volumes/)
    2. FUSE-T / SSHFS reverse mounting over container sshd
    3. Managed bind-mount fallback (always works on Docker Desktop / Colima)
    4. Opt-in kernel NFS mounting (/sbin/mount_nfs -o resvport)
    """

    @property
    def platform_name(self) -> str:
        return "darwin"

    def detect_runtime(self) -> Dict[str, Any]:
        has_docker = shutil.which("docker") is not None
        has_colima = shutil.which("colima") is not None
        has_orbstack = (Path.home() / "OrbStack").exists() or (Path.home() / ".orbstack").exists()
        has_nfs = Path("/sbin/mount_nfs").exists() or shutil.which("mount_nfs") is not None
        has_sshfs = shutil.which("sshfs") is not None

        if has_orbstack:
            strategy = "orbstack"
        elif has_sshfs:
            strategy = "sshfs"
        else:
            strategy = "darwin_managed_bind"

        return {
            "platform": "darwin",
            "has_docker": has_docker,
            "has_colima": has_colima,
            "has_orbstack": has_orbstack,
            "has_nfs": has_nfs,
            "has_sshfs": has_sshfs,
            "mount_strategy": strategy,
        }

    def create_host_link(
        self,
        alias: str,
        host_target: Path,
        container_name: str,
        bridge_port: int,
        **kwargs
    ) -> Dict[str, Any]:
        strategy = kwargs.get("mount_strategy") or self.detect_runtime()["mount_strategy"]
        host_target.parent.mkdir(parents=True, exist_ok=True)
        target_path = str(host_target)

        if strategy == "orbstack":
            # OrbStack Fast-Path: Volumes are directly accessible on macOS
            volume_name = kwargs.get("volume_name", f"{alias}_data")
            orb_root = Path(kwargs.get("orbstack_root") or (Path.home() / "OrbStack"))
            orb_vol_path = orb_root / "docker" / "volumes" / volume_name
            link_ok = _create_or_replace_symlink(str(orb_vol_path), host_target)
            return {
                "platform": "darwin",
                "mount_strategy": "orbstack",
                "host_path": target_path,
                "target_source": str(orb_vol_path),
                "volume_name": volume_name,
                "bridge_port": bridge_port,
                "is_symlink": True if link_ok or os.path.islink(target_path) else False,
            }

        elif strategy == "nfs":
            # Explicit opt-in native macOS in-kernel NFS mount
            host_target.mkdir(parents=True, exist_ok=True)
            nfs_port = kwargs.get("nfs_port", bridge_port)
            mount_cmd = [
                "/sbin/mount_nfs",
                "-o", f"port={nfs_port},mountport={nfs_port},resvport,rw,noatime,nolocks,locallocks",
                "127.0.0.1:/workspace",
                target_path,
            ]
            mounted = False
            if sys.platform == "darwin":
                try:
                    r = subprocess.run(mount_cmd, capture_output=True, text=True, timeout=10)
                    mounted = (r.returncode == 0)
                except Exception:
                    pass

            return {
                "platform": "darwin",
                "mount_strategy": "nfs",
                "host_path": target_path,
                "mount_path": target_path,
                "target_source": f"127.0.0.1:{nfs_port}/workspace",
                "mount_cmd": mount_cmd,
                "mounted": mounted,
                "bridge_port": bridge_port,
            }

        elif strategy == "darwin_managed_bind":
            managed_dir = Path(kwargs.get("managed_workspace") or (get_managed_workspaces_dir() / alias))
            managed_dir.mkdir(parents=True, exist_ok=True)
            link_ok = _create_or_replace_symlink(str(managed_dir), host_target)
            return {
                "platform": "darwin",
                "mount_strategy": "darwin_managed_bind",
                "host_path": target_path,
                "managed_workspace": str(managed_dir),
                "target_source": str(managed_dir),
                "bridge_port": bridge_port,
                "is_symlink": link_ok,
            }

        else:
            # SSHFS via FUSE-T or macFUSE over container sshd
            mount_point = Path(kwargs.get("mount_point") or (get_mounts_dir() / alias))
            mount_point.mkdir(parents=True, exist_ok=True)
            ssh_key = kwargs.get("ssh_key_path", str(Path.home() / ".ssh" / "devlinker_ed25519"))
            sshfs_cmd = [
                "sshfs",
                "-p", str(bridge_port),
                "root@127.0.0.1:/workspace",
                str(mount_point),
                "-o",
                (
                    f"IdentityFile={ssh_key},StrictHostKeyChecking=no,"
                    "UserKnownHostsFile=/dev/null,reconnect,"
                    "ServerAliveInterval=10,ServerAliveCountMax=3,defer_permissions"
                ),
            ]
            mounted = False
            if sys.platform == "darwin" and shutil.which("sshfs"):
                for _ in range(5):
                    try:
                        r = subprocess.run(sshfs_cmd, capture_output=True, text=True, timeout=15)
                        if r.returncode == 0:
                            mounted = True
                            break
                    except Exception:
                        pass
                    time.sleep(1)

            link_ok = False
            if mount_point.resolve() != host_target.resolve():
                link_ok = _create_or_replace_symlink(str(mount_point), host_target)

            return {
                "platform": "darwin",
                "mount_strategy": "sshfs",
                "host_path": target_path,
                "mount_path": str(mount_point),
                "target_source": f"127.0.0.1:{bridge_port}:/workspace",
                "mount_cmd": sshfs_cmd,
                "mounted": mounted,
                "is_symlink": link_ok,
                "bridge_port": bridge_port,
            }

    def teardown_host_link(self, mapping: Dict[str, Any]) -> bool:
        host_path = mapping.get("host_path") or mapping.get("windows_path")
        strategy = mapping.get("mount_strategy", "nfs")

        # Always unlink host_path ONLY if it is a symlink
        if host_path and os.path.islink(host_path):
            _safe_unlink_symlink(host_path)

        if strategy in ("orbstack", "darwin_managed_bind"):
            return True

        # Determine dedicated mount point for NFS / SSHFS unmount
        mnt = mapping.get("mount_path") or (
            host_path if (host_path and not os.path.islink(host_path)) else ""
        )
        if mnt and os.path.exists(mnt):
            if sys.platform == "darwin":
                subprocess.run(["/sbin/umount", mnt], capture_output=True, timeout=5)
                if os.path.exists(mnt):
                    subprocess.run(["diskutil", "unmount", "force", mnt], capture_output=True, timeout=5)
            try:
                os.rmdir(mnt)
            except OSError:
                pass
        return True

    def check_link_health(self, mapping: Dict[str, Any]) -> Dict[str, Any]:
        host_path = mapping.get("host_path") or mapping.get("windows_path", "")
        strategy = mapping.get("mount_strategy")
        try:
            exists = os.path.exists(host_path)
        except OSError:
            exists = False

        is_link = os.path.islink(host_path)
        healthy = exists
        if strategy == "sshfs" and mapping.get("mount_path"):
            try:
                os.listdir(mapping["mount_path"])
            except OSError:
                healthy = False
        elif strategy == "darwin_managed_bind" and mapping.get("managed_workspace"):
            try:
                healthy = exists and os.path.isdir(mapping["managed_workspace"])
            except OSError:
                healthy = False

        return {
            "healthy": healthy,
            "is_symlink": is_link,
            "platform": "darwin",
            "mount_strategy": strategy,
            "host_path": host_path,
        }


class LinuxPlatformDriver(BasePlatformDriver):
    """Native Linux implementation supporting SSHFS, managed workspace mounts, and direct symlinks."""

    @property
    def platform_name(self) -> str:
        return "linux"

    def detect_runtime(self) -> Dict[str, Any]:
        has_docker = shutil.which("docker") is not None
        has_podman = shutil.which("podman") is not None
        has_sshfs = shutil.which("sshfs") is not None
        has_fuse = os.path.exists("/dev/fuse") and os.access("/dev/fuse", os.R_OK | os.W_OK)
        strategy = "linux_sshfs" if (has_sshfs and has_fuse) else "linux_managed_volume"
        return {
            "platform": "linux",
            "has_docker": has_docker,
            "has_podman": has_podman,
            "has_sshfs": has_sshfs,
            "has_fuse": has_fuse,
            "mount_strategy": strategy,
        }

    def create_host_link(
        self,
        alias: str,
        host_target: Path,
        container_name: str,
        bridge_port: int,
        **kwargs
    ) -> Dict[str, Any]:
        host_target.parent.mkdir(parents=True, exist_ok=True)
        target_path = str(host_target)
        requested = kwargs.get("mount_strategy")

        # Preserve direct symlink mode when explicitly requested or given volume_path
        if requested == "linux_direct" or (requested is None and "volume_path" in kwargs):
            vol_path = kwargs.get("volume_path", f"/var/lib/docker/volumes/{alias}_data/_data")
            link_ok = _create_or_replace_symlink(vol_path, host_target)
            return {
                "platform": "linux",
                "mount_strategy": "linux_direct",
                "host_path": target_path,
                "target_source": vol_path,
                "is_symlink": link_ok,
                "bridge_port": bridge_port,
            }

        strategy = requested or self.detect_runtime()["mount_strategy"]

        if strategy == "linux_sshfs":
            mount_point = Path(kwargs.get("mount_point") or (get_mounts_dir() / alias))
            mount_point.mkdir(parents=True, exist_ok=True)
            ssh_key = kwargs.get("ssh_key_path", str(Path.home() / ".ssh" / "devlinker_ed25519"))
            sshfs_cmd = [
                "sshfs",
                "-p", str(bridge_port),
                "root@127.0.0.1:/workspace",
                str(mount_point),
                "-o",
                (
                    f"IdentityFile={ssh_key},StrictHostKeyChecking=no,"
                    "UserKnownHostsFile=/dev/null,reconnect,"
                    "ServerAliveInterval=10,ServerAliveCountMax=3,"
                    "idmap=user,BatchMode=yes,kernel_cache,auto_cache"
                ),
            ]
            mounted = False
            if sys.platform.startswith("linux") and shutil.which("sshfs"):
                for _ in range(5):
                    try:
                        r = subprocess.run(sshfs_cmd, capture_output=True, text=True, timeout=15)
                        if r.returncode == 0:
                            mounted = True
                            break
                    except Exception:
                        pass
                    time.sleep(1)

            link_ok = False
            if mount_point.resolve() != host_target.resolve():
                link_ok = _create_or_replace_symlink(str(mount_point), host_target)

            return {
                "platform": "linux",
                "mount_strategy": "linux_sshfs",
                "host_path": target_path,
                "mount_path": str(mount_point),
                "target_source": f"127.0.0.1:{bridge_port}:/workspace",
                "mount_cmd": sshfs_cmd,
                "mounted": mounted,
                "is_symlink": link_ok,
                "bridge_port": bridge_port,
            }

        # Default: linux_managed_volume (native ext4 workspace dir symlinked into host path)
        managed_dir = Path(kwargs.get("managed_workspace") or (get_managed_workspaces_dir() / alias))
        managed_dir.mkdir(parents=True, exist_ok=True)
        link_ok = _create_or_replace_symlink(str(managed_dir), host_target)
        return {
            "platform": "linux",
            "mount_strategy": "linux_managed_volume",
            "host_path": target_path,
            "managed_workspace": str(managed_dir),
            "target_source": str(managed_dir),
            "is_symlink": link_ok,
            "bridge_port": bridge_port,
        }

    def teardown_host_link(self, mapping: Dict[str, Any]) -> bool:
        host_path = mapping.get("host_path") or mapping.get("windows_path")
        if host_path and os.path.islink(host_path):
            _safe_unlink_symlink(host_path)

        if mapping.get("mount_strategy") == "linux_sshfs" and mapping.get("mount_path"):
            mnt = mapping["mount_path"]
            if sys.platform.startswith("linux"):
                r = subprocess.run(["fusermount3", "-uz", mnt], capture_output=True, timeout=10)
                if r.returncode != 0:
                    subprocess.run(["fusermount", "-uz", mnt], capture_output=True, timeout=10)
            try:
                os.rmdir(mnt)
            except OSError:
                pass
        return True

    def check_link_health(self, mapping: Dict[str, Any]) -> Dict[str, Any]:
        host_path = mapping.get("host_path") or mapping.get("windows_path", "")
        strategy = mapping.get("mount_strategy")
        try:
            exists = os.path.exists(host_path)
        except OSError:
            exists = False

        is_link = os.path.islink(host_path)
        healthy = exists
        if strategy == "linux_sshfs" and mapping.get("mount_path"):
            try:
                os.listdir(mapping["mount_path"])
            except OSError:
                healthy = False
        elif strategy == "linux_managed_volume" and mapping.get("managed_workspace"):
            try:
                healthy = exists and os.path.isdir(mapping["managed_workspace"])
            except OSError:
                healthy = False

        return {
            "healthy": healthy,
            "is_symlink": is_link,
            "platform": "linux",
            "mount_strategy": strategy,
            "host_path": host_path,
        }


def get_platform_driver(forced_platform: Optional[str] = None) -> BasePlatformDriver:
    """
    Factory function returning the driver corresponding to the current host OS
    or an explicitly forced platform string ('windows', 'darwin', 'linux').
    """
    plat = (forced_platform or sys.platform).lower()
    if plat.startswith("win"):
        return WindowsPlatformDriver()
    elif plat.startswith("darwin"):
        return DarwinPlatformDriver()
    elif plat.startswith("linux"):
        return LinuxPlatformDriver()
    else:
        # Default fallback to Linux
        return LinuxPlatformDriver()
