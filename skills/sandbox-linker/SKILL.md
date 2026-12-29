---
name: sandbox-linker
description: Provisions and manages isolated Docker reverse sandboxes, multi-agent meshes, and cross-platform workspace bridges on Windows (WSL 2), macOS, and Linux via the unified `anylink` Rust CLI (with Python compatibility scripts). Use when an agent needs a fast, isolated Linux development environment with zero host pollution that is directly editable from host IDEs.
---

# Sandbox Linker (AnyLink): Agent Skill

## Overview

`sandbox-linker` enables any AI agent (Antigravity, Claude Code, Cursor, OpenHands, Codex) to programmatically spin up, execute inside, edit, orchestrate, and tear down isolated Linux Docker sandboxes, multi-agent meshes, and workspace links across **Windows (WSL 2)**, **macOS**, and **Linux**.

### The Problem It Solves
Traditional Docker bind mounts (`-v C:\project:/workspace` or macOS VirtioFS) force disk I/O through virtualization layers, causing:
- **10x to 254x slower I/O** on file-intensive operations (`npm install`, `cargo build`, `pytest`, `git status`).
- **Host pollution**: `node_modules/`, `.venv/`, temporary caches, and platform-specific `.so`/`.bin` artifacts clutter the host filesystem.
- **File locking**: Host indexers, antivirus engines, and open handles lock files and break hot reloads.

### The Reverse Sandbox Architecture
Instead of bind-mounting the slow host filesystem into Docker, AnyLink reverses the relationship:
1. The project lives on a **pure Linux ext4 filesystem** inside an isolated Docker container.
2. Platform drivers bridge the container workspace back to the host OS:
   - **Windows (WSL 2):** `wsl_sshfs_junction` (NTFS directory junction backed by WSL 2 reverse SSHFS).
   - **macOS:** `orbstack` → `sshfs` → `darwin_managed_bind` (plus opt-in `nfs` via `/sbin/mount_nfs -o resvport`).
   - **Linux:** `linux_sshfs` (when `sshfs` + `/dev/fuse` available) → `linux_managed_volume` (plus opt-in `linux_direct`).
3. Agents and host IDEs edit files directly at the local host path while compilation, dependencies, and tests execute at native ext4 speed inside the sandbox.

---

## When to Use This Skill

Activate this skill whenever:
- The user requests to **"run in a sandbox"**, **"create an isolated dev environment"**, **"spin up a multi-agent mesh"**, **"transpile docker-compose / k8s to a mesh"**, or **"link a WSL/container workspace"**.
- The task requires installing dependencies (`npm install`, `pip install`, `cargo`, `gem`) or running compilers without cluttering host drives.
- The project needs high-performance Linux ext4 disk I/O for heavy testing, benchmarking, or multi-turn agent iterations.
- Running untrusted scripts or foreign code that should not have access to host files.

---

## CLI Interface (`anylink`)

Prefer the unified native Rust CLI binary **`anylink`** (built from `crates/anylink-cli` or installed via `install.sh` / `install.ps1` / Homebrew / Scoop from [GitHub Releases](https://github.com/fauzulkc/AnyLink/releases)).

**Zero-dependency installers (SHA-256 verified):**
- Linux (`x86_64` / `aarch64`) & macOS (`aarch64`): `curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh` (override with `ANYLINK_VERSION`, `ANYLINK_INSTALL_DIR`)
- Windows (`x86_64`, PowerShell): `irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex` (override with `$env:ANYLINK_VERSION`, `$env:ANYLINK_INSTALL_DIR`)
- Package manifests: `packaging/homebrew/anylink.rb` (Homebrew) and `packaging/scoop/anylink.json` (Scoop)

If `anylink` is not installed on `PATH`, fall back to the deprecated Python compatibility scripts under `scripts/` (see `scripts/DEPRECATED.md` for the exact 1:1 migration map).

### Script Fallback Resolution Order
1. Current workspace: `scripts/sandbox_manager.py` or `D:\code\sandbox-linker\scripts\sandbox_manager.py`
2. Skill bundled directory: `<skill_dir>/scripts/sandbox_manager.py`
3. Fallback path: `C:\Users\fauzu\.gemini\config\skills\sandbox-linker\scripts\sandbox_manager.py`

---

## Agent Step-by-Step Workflow

### Step 0: Diagnose Host Capabilities
```bash
anylink doctor --json
```
Reports detected platform, mount strategy, Docker Engine reachability, WSL/OrbStack/FUSE status, drive safety check, permissions, and daemon state.

### Step 1: List Existing Environments
```bash
anylink sandbox list --json
# Python fallback:
python scripts/sandbox_manager.py list --json
```

### Step 2: Provision a New Isolated Sandbox
```bash
anylink sandbox create --name <alias> --image <docker_image> --json
# Python fallback:
python scripts/sandbox_manager.py create --name <alias> --image <docker_image> --json
```

**Common Images:**
- `alpine:latest` (Ultra-lightweight Linux)
- `node:20-alpine` (Node.js & JavaScript/TypeScript)
- `python:3.11-slim` (Python backend)
- `mcr.microsoft.com/devcontainers/base:ubuntu` (Full Debian/Ubuntu environment with build tools)

**Key Flags:**
- `-p`, `--parent`: Host parent folder (e.g. `-p "D:\code"` or `-p ~/code`). Defaults to current working directory.
- `-d`, `--distro`: WSL 2 distribution for SSHFS bridge on Windows.
- `--mount-strategy`: `auto` | `wsl_sshfs_junction` | `linux_sshfs` | `linux_managed_volume` | `orbstack` | `sshfs` | `darwin_managed_bind` | `nfs` | `linux_direct`.
- `-e`, `--env`: Inject environment variables (`KEY=VALUE`, repeatable).
- `--cpus`: Limit CPU cores (e.g. `--cpus 2.0`).
- `-m`, `--memory`: Hard-cap container RAM ceiling (e.g. `-m 512m`, `-m 2g`).
- `--pids-limit`: Limit max container processes (e.g. `--pids-limit 100`).
- `-v`, `--volume`: Mount named Docker volumes (`my_vol:/workspace`, repeatable).
- `--storage-opt`: Storage driver options (`size=10G`, repeatable).
- `--idempotency-key`: Deduplicate concurrent/retried create calls.

> [!IMPORTANT]
> Always parse the returned host path (`host_path` / `windows_path`) from the JSON response. Edit workspace files at that exact path using standard file tools.

### Step 3: Execute Commands Inside the Container
```bash
anylink sandbox exec <alias> -- <command>
# Examples:
anylink sandbox exec agent-node-api -- npm install express
anylink sandbox exec agent-node-api -- npm test
anylink sandbox exec agent-node-api -- sh -c "cat package.json | grep express"

# Python fallback:
python scripts/sandbox_manager.py exec <alias> -- <command>
```

### Step 4: Check Health & Self-Healing
```bash
anylink sandbox status <alias> --json
anylink sandbox heal <alias> --json
# Python fallback:
python scripts/sandbox_manager.py status <alias> --json
python scripts/sandbox_manager.py heal <alias>
```

### Step 5: Safe Teardown and Cleanup
```bash
anylink sandbox teardown <alias> --json

# Preserve container, remove only bridge & host symlink:
anylink sandbox teardown <alias> --keep-container --json

# Python fallback:
python scripts/sandbox_manager.py teardown <alias> --json
```

---

## Direct Cross-Platform & Classic WSL 2 Linking

```bash
# Unified cross-platform link/unlink (Windows WSL, macOS, Linux)
anylink link --name my-project --target /home/user/code/my-project --parent D:\code
anylink unlink my-project

# Classic WSL 2 link/unlink/run (wsl_linker.py parity)
anylink wsl add D:\code\my-project /home/fauzul/code/my-project --distro Ubuntu-24.04
anylink wsl list --json
anylink wsl run npm test
anylink wsl remove my-project
```

---

## Bi-Directional Compose & Kubernetes Transpiler

Transform existing production manifests into high-performance ext4 development meshes (supports `.env`/`env_file`, `depends_on`, `build:`, K8s `ConfigMap`/`Secret`, `--no-optimize`, and `--link-host`):

```bash
# 1. Transpile Docker Compose to AnyLink Mesh
anylink transpile compose-to-mesh -i docker-compose.yml -o mesh.json --link-host

# 2. Transpile Kubernetes manifests to AnyLink Mesh
anylink transpile k8s-to-mesh -i deployment.yaml -o mesh.json

# 3. Export modified mesh back to production Docker Compose
anylink transpile mesh-to-compose -i mesh.json -o docker-compose.yml

# 4. Export modified mesh back to production Kubernetes manifests
anylink transpile mesh-to-k8s -i mesh.json -o kubernetes.yaml
```

*(Python fallback: `python scripts/manifest_transpiler.py <subcommand> ...`)*

---

## Multi-Agent Development Mesh Orchestrator

Orchestrate multi-service agent development topologies with shared ext4 volume buses:

```bash
# Boot mesh defined in mesh.json
anylink mesh up --file mesh.json

# Run commands inside any container node in the mesh
anylink mesh exec backend --file mesh.json -- python server.py

# Inspect status, heal dead containers, or run benchmarks
anylink mesh status --file mesh.json --json
anylink mesh heal --file mesh.json
anylink mesh benchmark --file mesh.json --quick --output BENCHMARK_REPORT.json

# Clean teardown with zero orphaned resources
anylink mesh down --file mesh.json
```

*(Python fallback: `python scripts/mesh_orchestrator.py <subcommand> ...`)*

---

## Local Supervisor & Event-Driven IPC Daemon

Monitors live Docker events (`die`, `oom`, `stop`, `start`) for registered services, auto-healing crashed or OOM-killed containers with backoff, circuit-breaker caps, and laptop-sleep clock-jump grace:

```bash
# Lifecycle management
anylink daemon start
anylink daemon status --json
anylink daemon stop

# Service supervision registration
anylink daemon register <name> --container <cname> --auto-heal --idle-timeout-secs 300
anylink daemon unregister <name>

# On-demand wake / idle drain
anylink daemon drain <name>
anylink daemon wake <name>
```

Uses a Windows Named Pipe with a current-user-SID DACL or a `0600` Unix domain socket inside a `0700` directory, with SQLite WAL idempotency tracking.

## Desktop Companion GUI (`app/`)

A lightweight Tauri 2 + React + Vite desktop dashboard lives in `app/` for visual daemon control, supervised service wake/drain, sandbox/link inspection (with safe non-recursive unlink), and `doctor` diagnostics.

## Production Showcase & References

- End-to-end multi-service proof: `docs/PRODUCTION_SHOWCASE.md`
- Runnable example stack: `examples/production-ecommerce-mesh/`
- Legacy Python migration guide: `scripts/DEPRECATED.md`

---

## Multi-Agent Compatibility Reference

| Agent Harness | Execution Method | File Tool Target |
| :--- | :--- | :--- |
| **Antigravity** | `run_command` (`anylink ...`) | `write_file` / `edit_file` on returned host path |
| **Claude Code** | `Bash` (`anylink ...`) | Read/Write on returned host path |
| **Cursor / Windsurf** | Integrated Terminal execution | Direct editor editing at returned host path |
| **OpenHands / SWE-agent** | Terminal execution tool | Local workspace path |
| **Python Scripts** | `subprocess.run(["anylink", ...])` | Standard `open()` on returned host path |

---

## Best Practices & Safety Rules

1. **Never recursively delete host symlink/junction targets**: Always use `anylink sandbox teardown` / `anylink unlink`. Standard recursive deletions (`rm -rf` / `shutil.rmtree`) across a live mount can delete underlying container files.
2. **Drive Selection**: When specifying `--parent`, prefer local fixed SSD drives (`C:`, `D:`) over network drives or cloud-synced folders (OneDrive, Google Drive).
3. **Port Collisions**: AnyLink automatically scans loopback ports `2222-2321` (`127.0.0.1` only) and selects an unused port.
4. **Environment Secrets**: Use `--env KEY=VALUE` to pass API keys and tokens directly into containers at creation time rather than hardcoding secrets in files.
