#!/usr/bin/env python3
"""
Cross-Platform Sandbox Lifecycle Tests (Darwin/macOS, Linux, and Live Linux Docker E2E)

Covers:
1. Simulated Darwin lifecycles (orbstack, sshfs, darwin_managed_bind) verifying
   wsl_run is never invoked, SSH binds strictly to 127.0.0.1, and teardown is safe.
2. Simulated Linux lifecycles (linux_managed_volume, linux_sshfs) verifying
   heal/status/teardown behavior and managed_workspace path-traversal guard.
3. Cross-platform link/unlink alias validation.
4. Live Linux Docker E2E CLI lifecycle (runs on ubuntu-latest CI and native Linux hosts).
"""

import argparse
import io
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout, redirect_stderr
from pathlib import Path
from unittest.mock import MagicMock, patch

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

import scripts.sandbox_manager as sm
from scripts.platform_driver import DarwinPlatformDriver, LinuxPlatformDriver


def has_linux_docker() -> bool:
    try:
        r = subprocess.run(
            ["docker", "info", "--format", "{{.OSType}}"],
            capture_output=True,
            text=True,
            timeout=10,
        )
        return r.returncode == 0 and r.stdout.strip().lower() == "linux"
    except Exception:
        return False


class BaseIsolatedLifecycleTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="anylink_xp_"))
        self.env_patch = patch.dict(
            os.environ,
            {
                "WSL_LINKER_EXPERIMENTAL_DIR": str(self.tmp / "exp"),
                "WSL_LINKER_CONFIG_DIR": str(self.tmp / "cfg"),
                "ANYLINK_WORKSPACES_DIR": str(self.tmp / "workspaces"),
                "ANYLINK_MOUNTS_DIR": str(self.tmp / "mounts"),
            },
        )
        self.env_patch.start()
        self.parent_dir = self.tmp / "host_projects"
        self.parent_dir.mkdir(parents=True, exist_ok=True)

    def tearDown(self):
        self.env_patch.stop()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _make_create_args(self, name: str, mount_strategy: str = "auto", **extra) -> argparse.Namespace:
        defaults = dict(
            name=name,
            image="python:3.12-alpine",
            parent=str(self.parent_dir),
            distro=None,
            mount_strategy=mount_strategy,
            env=None,
            cpus="0.5",
            memory="256m",
            pids_limit=64,
            volume=None,
            storage_opt=None,
            json=True,
        )
        defaults.update(extra)
        return argparse.Namespace(**defaults)


class TestSimulatedDarwinLifecycle(BaseIsolatedLifecycleTest):
    def test_darwin_orbstack_full_lifecycle(self):
        """Simulated macOS OrbStack: create -> status -> heal -> teardown without wsl_run."""
        driver = DarwinPlatformDriver()
        captured_cmds = []

        def fake_run(cmd, *args, **kwargs):
            captured_cmds.append(cmd)
            if isinstance(cmd, list) and len(cmd) >= 2 and cmd[0] == "docker" and cmd[1] == "inspect":
                return subprocess.CompletedProcess(cmd, 0, stdout="true\n", stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout="ok\n", stderr="")

        with patch("scripts.sandbox_manager.get_platform_driver", return_value=driver), \
             patch("scripts.sandbox_manager.wsl_run", side_effect=AssertionError("wsl_run must not be called on Darwin")), \
             patch("scripts.sandbox_manager.find_free_port", return_value=2231), \
             patch("subprocess.run", side_effect=fake_run):
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = sm.cmd_create(self._make_create_args("mac_orb", mount_strategy="orbstack"))
            self.assertEqual(rc, 0, buf.getvalue())
            data = json.loads(buf.getvalue())
            self.assertEqual(data["platform"], "darwin")
            self.assertEqual(data["mount_strategy"], "orbstack")
            self.assertEqual(data["created_volume"], "devlink_vol_mac_orb")

            # Verify localhost-only SSH binding and volume mount
            run_cmd = next(c for c in captured_cmds if c[:2] == ["docker", "run"])
            p_idx = run_cmd.index("-p")
            self.assertEqual(run_cmd[p_idx + 1], "127.0.0.1:2231:22")
            v_idx = run_cmd.index("-v")
            self.assertEqual(run_cmd[v_idx + 1], "devlink_vol_mac_orb:/workspace")
            self.assertTrue(any(c[:3] == ["docker", "volume", "create"] for c in captured_cmds))

            # Status checks link without invoking wsl_run (mock target exists via check_link_health)
            with patch.object(driver, "check_link_health", return_value={"healthy": True}):
                with patch("scripts.sandbox_manager._path_exists_safe", return_value=True):
                    sbuf = io.StringIO()
                    with redirect_stdout(sbuf):
                        src = sm.cmd_status(argparse.Namespace(name="mac_orb", json=True))
                    self.assertEqual(src, 0, sbuf.getvalue())
                    self.assertEqual(json.loads(sbuf.getvalue())["overall_status"], "healthy")

            # Teardown removes container AND created volume
            tbuf = io.StringIO()
            with redirect_stdout(tbuf):
                trc = sm.cmd_teardown(argparse.Namespace(name="mac_orb", keep_container=False, json=True))
            self.assertEqual(trc, 0, tbuf.getvalue())
            self.assertTrue(any(c[:3] == ["docker", "rm", "-f"] for c in captured_cmds))
            self.assertTrue(any(c[:3] == ["docker", "volume", "rm"] and c[3] == "devlink_vol_mac_orb" for c in captured_cmds))

    def test_darwin_sshfs_full_lifecycle(self):
        """Simulated macOS SSHFS: uses local SSH key, setup_container_ssh(pubkey=...), never wsl_run."""
        driver = DarwinPlatformDriver()
        fake_key = self.tmp / "devlinker_ed25519"
        fake_key.write_text("KEY")

        def fake_run(cmd, *args, **kwargs):
            if isinstance(cmd, list) and len(cmd) >= 2 and cmd[0] == "docker" and cmd[1] == "inspect":
                return subprocess.CompletedProcess(cmd, 0, stdout="true\n", stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with patch("scripts.sandbox_manager.get_platform_driver", return_value=driver), \
             patch("scripts.sandbox_manager.wsl_run", side_effect=AssertionError("wsl_run must not be called on Darwin")), \
             patch("scripts.sandbox_manager.find_free_port", return_value=2232), \
             patch("scripts.sandbox_manager.ensure_local_ssh_key", return_value=(fake_key, "ssh-ed25519 AAAATEST")), \
             patch("scripts.sandbox_manager.setup_container_ssh", return_value=True) as mock_ssh, \
             patch.object(driver, "create_host_link", return_value={
                 "platform": "darwin",
                 "mount_strategy": "sshfs",
                 "host_path": str(self.parent_dir / "mac_ssh"),
                 "mount_path": str(self.tmp / "mounts" / "mac_ssh"),
                 "mounted": True,
                 "is_symlink": True,
             }) as mock_link, \
             patch("subprocess.run", side_effect=fake_run):
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = sm.cmd_create(self._make_create_args("mac_ssh", mount_strategy="sshfs"))
            self.assertEqual(rc, 0, buf.getvalue())
            mock_ssh.assert_called_once_with("devlink_container_mac_ssh", pubkey="ssh-ed25519 AAAATEST")
            self.assertEqual(mock_link.call_args.kwargs["mount_strategy"], "sshfs")

            with patch.object(driver, "teardown_host_link", return_value=True) as mock_td:
                tbuf = io.StringIO()
                with redirect_stdout(tbuf):
                    trc = sm.cmd_teardown(argparse.Namespace(name="mac_ssh", keep_container=False, json=True))
                self.assertEqual(trc, 0)
                mock_td.assert_called_once()

    def test_darwin_managed_bind_lifecycle_and_safe_teardown(self):
        """Simulated macOS managed bind cleans managed dir but never deletes regular host dirs."""
        driver = DarwinPlatformDriver()

        with patch("scripts.sandbox_manager.get_platform_driver", return_value=driver), \
             patch("scripts.sandbox_manager.wsl_run", side_effect=AssertionError("wsl_run must not be called on Darwin")), \
             patch("scripts.sandbox_manager.find_free_port", return_value=2233), \
             patch("subprocess.run", return_value=subprocess.CompletedProcess([], 0, stdout="true\n", stderr="")):
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = sm.cmd_create(self._make_create_args("mac_bind", mount_strategy="darwin_managed_bind"))
            self.assertEqual(rc, 0, buf.getvalue())
            data = json.loads(buf.getvalue())
            mw = Path(data["managed_workspace"])
            self.assertTrue(mw.is_dir())
            self.assertEqual(mw.resolve().parent, (self.tmp / "workspaces").resolve())

            tbuf = io.StringIO()
            with redirect_stdout(tbuf):
                trc = sm.cmd_teardown(argparse.Namespace(name="mac_bind", keep_container=False, json=True))
            self.assertEqual(trc, 0)
            self.assertFalse(mw.exists())


class TestSimulatedLinuxLifecycle(BaseIsolatedLifecycleTest):
    def test_linux_managed_volume_lifecycle_and_heal(self):
        """Simulated Linux managed volume: create -> status -> heal broken link -> teardown."""
        driver = LinuxPlatformDriver()

        with patch("scripts.sandbox_manager.get_platform_driver", return_value=driver), \
             patch("scripts.sandbox_manager.wsl_run", side_effect=AssertionError("wsl_run must not be called on Linux")), \
             patch("scripts.sandbox_manager.find_free_port", return_value=2234), \
             patch("subprocess.run", return_value=subprocess.CompletedProcess([], 0, stdout="true\n", stderr="")):
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = sm.cmd_create(self._make_create_args("lin_box", mount_strategy="linux_managed_volume"))
            self.assertEqual(rc, 0, buf.getvalue())
            data = json.loads(buf.getvalue())
            self.assertEqual(data["platform"], "linux")
            self.assertEqual(data["mount_strategy"], "linux_managed_volume")

            mw = Path(data["managed_workspace"])
            link = Path(data["host_path"])
            self.assertTrue(mw.is_dir())

            # Heal when stopped/link missing
            if os.path.islink(link):
                sm._safe_remove_symlink(str(link))
                hbuf = io.StringIO()
                with redirect_stdout(hbuf):
                    hrc = sm.cmd_heal(argparse.Namespace(name="lin_box"))
                self.assertEqual(hrc, 0)
                self.assertTrue(os.path.islink(link))

            # Teardown removes symlink & managed workspace
            tbuf = io.StringIO()
            with redirect_stdout(tbuf):
                trc = sm.cmd_teardown(argparse.Namespace(name="lin_box", keep_container=False, json=True))
            self.assertEqual(trc, 0)
            self.assertFalse(mw.exists())
            self.assertFalse(os.path.islink(link))

    def test_teardown_refuses_managed_workspace_outside_root(self):
        """Path traversal guard: managed_workspace outside ANYLINK_WORKSPACES_DIR is never deleted."""
        driver = LinuxPlatformDriver()
        precious = self.tmp / "precious_outside_dir"
        precious.mkdir(parents=True, exist_ok=True)
        canary = precious / "keep_me.txt"
        canary.write_text("important")

        db = sm.load_registry()
        db["docker_mappings"].append({
            "name": "evil_box",
            "container_name": "devlink_container_evil_box",
            "image": "alpine:latest",
            "platform": "linux",
            "mount_strategy": "linux_managed_volume",
            "host_path": str(precious),
            "windows_path": str(precious),
            "managed_workspace": str(precious),
        })
        sm.save_registry(db)

        with patch("scripts.sandbox_manager.get_platform_driver", return_value=driver), \
             patch("subprocess.run", return_value=subprocess.CompletedProcess([], 0, stdout="", stderr="")):
            tbuf = io.StringIO()
            with redirect_stdout(tbuf):
                rc = sm.cmd_teardown(argparse.Namespace(name="evil_box", keep_container=False, json=True))
            self.assertEqual(rc, 0)

        self.assertTrue(precious.exists())
        self.assertTrue(canary.exists())

    def test_cross_platform_link_rejects_bad_alias(self):
        """cmd_link on non-Windows rejects shell-injection aliases."""
        driver = LinuxPlatformDriver()
        with patch("scripts.sandbox_manager.get_platform_driver", return_value=driver):
            err_buf = io.StringIO()
            with redirect_stderr(err_buf):
                rc = sm.cmd_link(argparse.Namespace(name="bad;alias", target="/tmp", parent=str(self.parent_dir), distro=None))
            self.assertEqual(rc, 1)


@unittest.skipUnless(
    sys.platform.startswith("linux") and has_linux_docker(),
    "Requires native Linux host with Docker daemon (runs live on ubuntu-latest CI)",
)
class TestLiveLinuxSandboxLifecycleE2E(unittest.TestCase):
    """Real end-to-end Linux sandbox lifecycle test via sandbox_manager.py subprocess CLI."""

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="anylink_live_lin_"))
        self.alias = "ci-linux-e2e"
        self.container_name = f"devlink_container_{self.alias}"
        self.parent_dir = self.tmp / "host"
        self.parent_dir.mkdir(parents=True, exist_ok=True)
        self.env = os.environ.copy()
        self.env.update({
            "WSL_LINKER_EXPERIMENTAL_DIR": str(self.tmp / "exp"),
            "WSL_LINKER_CONFIG_DIR": str(self.tmp / "cfg"),
            "ANYLINK_WORKSPACES_DIR": str(self.tmp / "workspaces"),
            "ANYLINK_MOUNTS_DIR": str(self.tmp / "mounts"),
        })
        self.cli = [sys.executable, str(REPO_ROOT / "scripts" / "sandbox_manager.py")]

    def tearDown(self):
        subprocess.run(["docker", "rm", "-f", self.container_name], capture_output=True)
        link = self.parent_dir / self.alias
        if os.path.islink(link):
            os.unlink(link)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _run_cli(self, *args, timeout=60):
        return subprocess.run(self.cli + list(args), capture_output=True, text=True, env=self.env, timeout=timeout)

    def test_live_create_io_status_heal_teardown(self):
        # 1. Create
        r_create = self._run_cli(
            "create",
            "--name", self.alias,
            "--image", "python:3.12-alpine",
            "--cpus", "0.5",
            "-m", "256m",
            "--pids-limit", "64",
            "--parent", str(self.parent_dir),
            "--mount-strategy", "linux_managed_volume",
            "--json",
        )
        self.assertEqual(r_create.returncode, 0, f"create failed: {r_create.stderr}\n{r_create.stdout}")
        created = json.loads(r_create.stdout)
        self.assertEqual(created["status"], "success")
        self.assertEqual(created["platform"], "linux")
        self.assertEqual(created["mount_strategy"], "linux_managed_volume")
        host_link = Path(created["host_path"])
        managed_ws = Path(created["managed_workspace"])
        self.assertTrue(os.path.islink(host_link))

        # 2. Bidirectional I/O: host -> container and container -> host
        (host_link / "from_host.txt").write_text("hello_from_host", encoding="utf-8")
        r_exec_read = self._run_cli("exec", self.alias, "--", "cat", "/workspace/from_host.txt")
        self.assertEqual(r_exec_read.returncode, 0, r_exec_read.stderr)
        self.assertEqual(r_exec_read.stdout.strip(), "hello_from_host")

        r_exec_write = self._run_cli("exec", self.alias, "--", "sh", "-c", "printf 'hello_from_container' > /workspace/from_ctr.txt")
        self.assertEqual(r_exec_write.returncode, 0, r_exec_write.stderr)
        self.assertEqual((host_link / "from_ctr.txt").read_text(encoding="utf-8"), "hello_from_container")

        # 3. Healthy status
        r_status = self._run_cli("status", self.alias, "--json")
        self.assertEqual(r_status.returncode, 0, r_status.stdout)
        self.assertEqual(json.loads(r_status.stdout)["overall_status"], "healthy")

        # 4. Stop container -> degraded -> heal -> healthy
        subprocess.run(["docker", "stop", self.container_name], capture_output=True, check=True)
        r_deg = self._run_cli("status", self.alias, "--json")
        self.assertEqual(r_deg.returncode, 1)
        self.assertEqual(json.loads(r_deg.stdout)["overall_status"], "degraded")

        r_heal = self._run_cli("heal", self.alias)
        self.assertEqual(r_heal.returncode, 0, r_heal.stderr + r_heal.stdout)

        r_status2 = self._run_cli("status", self.alias, "--json")
        self.assertEqual(r_status2.returncode, 0, r_status2.stdout)
        self.assertEqual(json.loads(r_status2.stdout)["overall_status"], "healthy")

        # 5. Teardown -> link gone, container gone, managed workspace gone, list empty
        r_td = self._run_cli("teardown", self.alias, "--json")
        self.assertEqual(r_td.returncode, 0, r_td.stderr + r_td.stdout)
        self.assertFalse(os.path.islink(host_link))
        self.assertFalse(managed_ws.exists())

        insp = subprocess.run(["docker", "inspect", self.container_name], capture_output=True, text=True)
        self.assertNotEqual(insp.returncode, 0)

        r_list = self._run_cli("list", "--json")
        self.assertEqual(r_list.returncode, 0)
        self.assertEqual(json.loads(r_list.stdout), [])


if __name__ == "__main__":
    unittest.main()
