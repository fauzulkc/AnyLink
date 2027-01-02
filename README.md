# AnyLink & Sandbox Linker

### Cross-Platform Workspace Bridges, Native Rust CLI/Daemon & Multi-Agent Mesh for macOS, Windows (WSL 2), and Linux.

[![License: MIT](https://img.shields.io/badge/License-MIT-blue.svg)](LICENSE)
[![Platform](https://img.shields.io/badge/Platform-macOS%20%7C%20Windows%2011%20%7C%20Linux-blue.svg)]()
[![Rust](https://img.shields.io/badge/Rust-1.91%2B%20(6--crate%20workspace)-orange.svg)](Cargo.toml)
[![Python](https://img.shields.io/badge/Python-3.8%2B%20(compat)-blue.svg)](pyproject.toml)
[![CI Status](https://img.shields.io/badge/CI-9--job%20Cross--Platform%20Matrix-brightgreen.svg)](.github/workflows/cross_platform_ci.yml)

AnyLink solves the classic cross-OS filesystem bottleneck for developers and AI agent harnesses (Antigravity, Cursor, Claude Code, VS Code, OpenHands). It makes isolated Linux container workspaces and ext4 volumes feel like native local folders on your host operating system, with zero host pollution. In one test on Windows, writing, reading and walking 1,500 small files took 26.0 s on a mounted Windows drive and 0.27 s inside an AnyLink container ([raw data](EMPIRICAL_BENCHMARK_DATA.json)).

As of **v2.0.0**, AnyLink ships a unified, stripped **native Rust CLI & local supervisor daemon** (`anylink`) organized across 6 workspace crates alongside the legacy Python 3.8+ compatibility suite (`scripts/`):

| Crate | Responsibility |
| :--- | :--- |
| `anylink-core` | Security guards, single child-process spawn gate, Windows Job Objects / POSIX process groups, atomic JSON registries, SSH bootstrap, and OS platform drivers. |
| `anylink-docker` | Async `DockerBackend` trait over native Docker Engine API (`bollard`), cgroup limit helpers, event stream parser, and mockable fake backend. |
| `anylink-mesh` | Multi-agent mesh schema, in-memory tar uploader, parallel `JoinSet` orchestrator (auto-pull & IPAM subnet fallback), file watcher (`notify 9`), and benchmark runner. |
| `anylink-transpile` | Lossless bi-directional Docker Compose v2/v3 & multi-doc Kubernetes YAML ↔ `mesh.json` transpiler (`.env`/`env_file`, `depends_on`, `build:`, `ConfigMap`/`Secret`, `--link-host`). |
| `anylink-daemon` | Supervisor state machine with backoff & laptop-sleep grace, owner-only IPC (Windows Named Pipe DACL / Unix `0600` socket), and SQLite WAL idempotency store. |
| `anylink-cli` | Unified `anylink` binary exposing `sandbox`, `mesh`, `transpile`, `link`, `unlink`, `wsl`, `daemon`, and `doctor` with `--json`. |

---

## ⚡ Empirical Performance Benchmark

One recorded run on a single Windows 11 machine with WSL 2 (2026-10-23), using 1,500 small files for writes, reads and recursive `os.walk` traversals. Other machines, other workloads, macOS and Linux will differ:

| Platform & Environment | 1.5k File Writes | 1.5k File Reads | Stat / Walk (`os.walk`) | Total Time | Measured Speedup Factor |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Windows drive mounted in WSL 2** (9P) | `12.820s` | `8.748s` | `4445.4ms` | **`26.014s`** | Baseline (1x) |
| **AnyLink Container ext4 Volume** | `0.191s` | `0.060s` | `15.4ms` | **`0.266s`** | ⚡ **97.8x FASTER** |
| **Native WSL 2 ext4** (no container) | `0.078s` | `0.030s` | `6.7ms` | **`0.115s`** | 🚀 **225.7x FASTER** |

### Live Multi-Agent Mesh Benchmark ([`test_projects/multi_agent_mesh/BENCHMARK_REPORT.json`](test_projects/multi_agent_mesh/BENCHMARK_REPORT.json))
* **Container Cold Spin-Up (mean)**: **0.849s** (Target: < 3.0s)
* **Cross-Volume File Latency (mean)**: **0.418ms** (Target: < 50ms — **119.5x headroom**)
* **Inter-Service Schema Handoff**: **23.24ms** (Target: < 500ms — **21.5x headroom**)
* **Sequential Write Throughput**: **673.49 MB/s** vs Host Bind **7.55 MB/s** (🚀 **89.2x faster**)
* **Random 4KB IOPS**: **40,000 IOPS** vs Host Bind **1,333 IOPS** (🚀 **30.0x faster**)
* **Blast-Radius Isolation**: Kernel OOM containment (Exit Code 137) with **0% starvation** of adjacent services.

See the end-to-end production multi-service walkthrough in [`docs/PRODUCTION_SHOWCASE.md`](docs/PRODUCTION_SHOWCASE.md) and [`examples/production-ecommerce-mesh/`](examples/production-ecommerce-mesh/).

---

## 🌐 Separate Platform Architectures

AnyLink implements native OS bridging strategies in `crates/anylink-core/src/platform/` (mirrored in `scripts/platform_driver.py`):

```
┌────────────────────────────────────────────────────────────────────────┐
│                      Host IDEs & Coding Agents                         │
│             (Antigravity, Cursor, VS Code, Zed, Terminal)              │
│          Windows: D:\code\app   |   macOS: ~/code/app                  │
└───────────────────────────────────▲────────────────────────────────────┘
                                    │
    ┌───────────────────────────────┼───────────────────────────────┐
    │                               │                               │
    ▼                               ▼                               ▼
[Windows 10/11 / WSL 2]      [macOS (Apple Silicon/Intel)]       [Native Linux]
 • wsl_sshfs_junction         • 1. orbstack (direct symlink)      • 1. linux_sshfs (FUSE)
 • In-kernel NTFS Junction    • 2. sshfs (FUSE-T / macFUSE)       • 2. linux_managed_volume
 • Reverse SSHFS in WSL       • 3. darwin_managed_bind            • Opt-in: linux_direct
 • Bypasses 9P / Hyper-V      • Opt-in: nfs (/sbin/mount_nfs)     • 0% host clutter
                              • Bypasses VirtioFS bottleneck      • Disposable agent sandboxes
    │                               │                               │
    └───────────────────────────────┼───────────────────────────────┘
                                    │
                                    ▼
┌────────────────────────────────────────────────────────────────────────┐
│            Isolated Container Workspace (100% ext4 VFS)                │
│             • 673.49 MB/s write / 40,000+ IOPS throughput              │
│             • Sub-millisecond cross-service volume bus                 │
│             • Strict resource caps (--cpus, --memory, --pids-limit)    │
└────────────────────────────────────────────────────────────────────────┘
```

### 1. macOS (Darwin on Apple Silicon & Intel)
* **Strategy priority:** `orbstack` → `sshfs` → `darwin_managed_bind`, plus explicit opt-in `nfs` (`/sbin/mount_nfs -o resvport`).
* **OrbStack Fast-Path (`orbstack`)**: When OrbStack is detected, links volumes directly via `~/OrbStack/docker/volumes/` with native POSIX symlinks (`0ms` overhead).
* **SSHFS (`sshfs`)**: Connects to the container's loopback OpenSSH tunnel when `sshfs` (e.g. via `fuse-t` / `macFUSE`) is available.
* **Managed Bind (`darwin_managed_bind`)**: Zero-extension fallback managed under `~/.devlinker-workspaces/<alias>`.
* **Opt-In Native Kernel NFS (`nfs`)**: Connects via macOS's built-in `/sbin/mount_nfs -o resvport,rw,noatime,nolocks,locallocks`.

### 2. Windows 10 / 11 (WSL 2)
* **Strategy:** `wsl_sshfs_junction`.
* Creates local NTFS directory junctions (`DRIVE_FIXED`, e.g. `D:\code\app`) backed by WSL 2 ext4 or reverse SSHFS FUSE mounts. Windows tools see a normal local folder while builds run at raw ext4 speed.

### 3. Linux (Ubuntu, Debian, Fedora, Arch)
* **Strategy priority:** `linux_sshfs` (when `sshfs` and `/dev/fuse` are accessible) → `linux_managed_volume`, plus explicit opt-in `linux_direct` volume symlink mode.
* Isolates agents into disposable containers with strict cgroup limits (`--cpus`, `--memory`, `--pids-limit`) and clean teardown.

---

## 📦 Releases & Installation

### Option 1: One-Line Installers (Recommended, SHA-256 Verified)
Both installers download the matching release archive and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/fauzulkc/AnyLink/releases), verify the SHA-256 checksum, and install the stripped native binary.

**Linux (`x86_64` / `aarch64`) & macOS (`aarch64`):**
```sh
curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh
# Optional overrides:
# ANYLINK_VERSION=v2.0.1 ANYLINK_INSTALL_DIR=/usr/local/bin sh install.sh
```
Installs to `~/.local/bin/anylink` by default.

**Windows (`x86_64`, PowerShell 5.1+):**
```powershell
irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex
# Optional overrides:
# $env:ANYLINK_VERSION = "v2.0.1"; $env:ANYLINK_INSTALL_DIR = "$env:LOCALAPPDATA\AnyLink\bin"; .\install.ps1
```
Installs to `%LOCALAPPDATA%\AnyLink\bin\anylink.exe` and adds it to your user `PATH` idempotently.

### Option 2: Package Manager Manifests (Homebrew & Scoop)
Repo-local manifests matching the exact release assets (`anylink-v2.0.1-<target>.tar.gz`/`.zip`):
* **Homebrew (macOS Apple Silicon & Linux `x86_64`/`aarch64`):** [`packaging/homebrew/anylink.rb`](packaging/homebrew/anylink.rb)
* **Scoop (Windows `x86_64`):** [`packaging/scoop/anylink.json`](packaging/scoop/anylink.json)

*(Checksums are pinned from the verified v2.0.1 `SHA256SUMS.txt` release artifact.)*

### Option 3: Direct Release Archives
Download from [GitHub Releases](https://github.com/fauzulkc/AnyLink/releases):
* `anylink-v2.0.1-x86_64-unknown-linux-gnu.tar.gz` (Linux x86_64)
* `anylink-v2.0.1-aarch64-unknown-linux-gnu.tar.gz` (Linux ARM64)
* `anylink-v2.0.1-aarch64-apple-darwin.tar.gz` (macOS Apple Silicon)
* `anylink-v2.0.1-x86_64-pc-windows-msvc.zip` (Windows x86_64)

### Option 4: Build Rust CLI from Source
Requires Rust `1.91+`:
```bash
cargo build --release -p anylink-cli
# Output: target/release/anylink (or anylink.exe on Windows)
```

### Option 5: Desktop Companion GUI (`app/`, Tauri 2)
AnyLink includes a lightweight dark-mode Tauri 2 + React + Vite desktop companion in [`app/`](app/) (excluded from the root Cargo workspace). It connects directly to `anylink-daemon` IPC and `anylink-core` registries to provide:
* Daemon control bar (Start / Stop / Refresh, IPC endpoint display)
* Supervised services panel (live state badges, restart/heal counts, Wake / Drain buttons)
* Sandboxes & links panel (`~/.wsl-linker/links.json` & `~/.wsl-linker-experimental/config.json`) with safe non-recursive unlink
* Doctor diagnostics panel (platform strategy, Docker reachability, drive safety, symlink permissions)

### Legacy Python Compatibility Package
```bash
# Editable install from repository (Python 3.8+)
pip install -e .
```
Legacy Python scripts remain solely for compatibility and existing tests — see [`scripts/DEPRECATED.md`](scripts/DEPRECATED.md) for the complete migration table mapping every Python subcommand to `anylink`.

---

## ⌨️ CLI Reference (`anylink`)

### Environment Diagnostics
```bash
anylink doctor --json
```

### Isolated Agent Sandboxes
```bash
# Provision an isolated container sandbox linked to the host OS
anylink sandbox create --name agent-task --image node:20-alpine --cpus 2.0 --memory 2g --json

# Execute commands inside the container workspace at native ext4 speed
anylink sandbox exec agent-task -- npm install
anylink sandbox exec agent-task -- npm test

# List registered sandboxes and inspect health / auto-heal stale links
anylink sandbox list --json
anylink sandbox status agent-task --json
anylink sandbox heal agent-task --json

# Clean teardown (unmounts host link, removes symlink safely, destroys container)
anylink sandbox teardown agent-task --json
```

### Multi-Agent Development Mesh
```bash
# Boot mesh defined in mesh.json
anylink mesh up --file mesh.json

# Run commands inside any service container in the mesh
anylink mesh exec backend --file mesh.json -- python server.py

# Inspect status, repair dead nodes, or run empirical benchmarks
anylink mesh status --file mesh.json --json
anylink mesh heal --file mesh.json
anylink mesh benchmark --file mesh.json --quick --output BENCHMARK_REPORT.json

# Clean teardown with zero orphaned resources
anylink mesh down --file mesh.json
```

### Bi-Directional Compose & Kubernetes Transpiler
Supports Docker Compose v2/v3 and multi-document Kubernetes YAML (`Deployment`, `Pod`, `Service`, `ConfigMap`, `Secret`), including `.env`/`env_file` interpolation, `depends_on`, `build:` contexts, `--no-optimize`, and `--link-host` bridge metadata:

```bash
# 1. Ingest Docker Compose and optimize host bind-mounts for ext4
anylink transpile compose-to-mesh -i docker-compose.yml -o mesh.json --link-host

# 2. Ingest Kubernetes manifests
anylink transpile k8s-to-mesh -i deployment.yaml -o mesh.json

# 3. Export modified development mesh back to Docker Compose
anylink transpile mesh-to-compose -i mesh.json -o docker-compose.yml

# 4. Export modified development mesh back to Kubernetes YAML
anylink transpile mesh-to-k8s -i mesh.json -o kubernetes.yaml
```

### Direct Workspace Linking & Classic WSL 2 Helper
```bash
# Unified cross-platform link/unlink
anylink link --name my-app --target /workspace --parent ~/code
anylink unlink my-app

# Classic WSL 2 helper (wsl_linker.py parity)
anylink wsl add D:\code\my-app /home/user/code/my-app --distro Ubuntu-24.04
anylink wsl list --json
anylink wsl run npm test
anylink wsl remove my-app
```

### Local Supervisor & Event-Driven IPC Daemon
Monitors live Docker events (`die`, `oom`, `stop`, `start`) for registered services, auto-healing crashed or OOM-killed containers with backoff, circuit-breaker limits, and laptop-sleep clock-jump grace:

```bash
# Start, inspect, and stop the local daemon
anylink daemon start
anylink daemon status --json
anylink daemon stop

# Register/unregister services for event-driven auto-heal & idle supervision
anylink daemon register api --container shop-api --auto-heal --idle-timeout-secs 300
anylink daemon unregister api

# On-demand lifecycle control
anylink daemon drain api
anylink daemon wake api
```

> **Legacy Python equivalents:** See [`scripts/DEPRECATED.md`](scripts/DEPRECATED.md) for the full 1:1 migration map from `sandbox_manager.py`, `mesh_orchestrator.py`, `manifest_transpiler.py`, and `wsl_linker.py` to `anylink`. Both share `~/.wsl-linker/links.json` and `~/.wsl-linker-experimental/config.json`.

---

## 🏗️ Production Showcase

Explore the end-to-end multi-service deployment proof, Compose/K8s transpilation walkthrough, and WSL 2 external-drive verification:
* **Showcase report:** [`docs/PRODUCTION_SHOWCASE.md`](docs/PRODUCTION_SHOWCASE.md)
* **Runnable example stack:** [`examples/production-ecommerce-mesh/`](examples/production-ecommerce-mesh/)

---

## 🧪 Testing & Continuous Integration

AnyLink is verified across platforms via [`.github/workflows/cross_platform_ci.yml`](.github/workflows/cross_platform_ci.yml) (9-job matrix):
* **`Rust CI`** (`ubuntu-latest`, `macos-latest`, `windows-latest`): `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`.
* **`Unit & Packaging`** (`ubuntu-latest` & `windows-latest` × Python 3.11 & 3.12, `macos-latest` × Python 3.12): platform drivers, manifest transpiler, cross-platform sandbox lifecycle simulation, CLI smoke checks, and Python wheel build.
* **`Live Linux Docker E2E & Benchmark`** (`ubuntu-latest`): builds release `anylink`, runs live Rust CLI & Docker mesh E2E, live Python sandbox/mesh E2E, and uploads `benchmark-report-ubuntu-latest-py3.12`.

Run locally:
```bash
# Rust workspace (set CARGO_INCREMENTAL=0 on WSL-mounted drives on Windows)
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace

# Python compatibility suite
python -m unittest tests/test_platform_drivers.py tests/test_manifest_transpiler.py tests/test_sandbox_lifecycle_cross_platform.py
```

---

## 🛡️ Security & Zero Host Pollution

* **Localhost-Only Network Binding:** Container SSH and bridge ports bind strictly to `127.0.0.1`, preventing external exposure.
* **Single Spawn Gate & Process Containment:** A structural test enforces that every child process goes through `anylink_core::spawn`. Windows uses nested Job Objects (`KILL_ON_JOB_CLOSE`); Unix uses POSIX process groups (`setpgid`/`killpg`).
* **Owner-Only Daemon IPC & WAL Idempotency:** Daemon IPC binds to a Windows Named Pipe protected with a current-user-SID DACL or a `0600` Unix domain socket inside a `0700` directory, backed by SQLite WAL idempotency keys.
* **Safe Unlink Guarantee:** Symlink/junction removal checks `symlink_metadata` before calling non-recursive unlink/rmdir — it refuses to delete regular files or directories.
* **100% Host Drive Cleanliness:** Dependencies (`node_modules`, `.venv`), compiler caches, and intermediate objects stay inside container ext4 volumes.
* **Telemetry Free:** Runs 100% locally on your machine with zero external network tracking.

---

## 📄 License

This project is open-source software licensed under the [MIT License](LICENSE).
