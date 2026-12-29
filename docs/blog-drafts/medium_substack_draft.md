# AnyLink v2.0: Rebuilding Cross-OS Container Sandboxes in Native Rust with Event-Driven Supervision

## Subtitle: A 6-crate Rust CLI, Docker Engine API supervisor daemon, bi-directional Compose/K8s transpiler, Tauri 2 companion GUI, and verified 97x–254x I/O speedups.

Every developer working across OS boundaries—Windows with WSL 2, macOS with Docker Desktop or OrbStack, or Linux running multi-agent sandboxes—eventually hits the same wall: **bind-mount I/O overhead**.

When your source code sits on a host filesystem and is bind-mounted into a Linux container (`-v D:\app:/workspace`, `/mnt/c/`, or VirtioFS), every `npm install`, `cargo build`, `pytest`, or `git status` crosses a virtualization boundary thousands of times. Conversely, moving the project strictly inside WSL 2 or a container volume unlocks bare-metal Linux ext4 performance, but breaks host-side IDEs, file watchers, and local AI tools that choke on network UNC paths (`\\wsl.localhost\...`).

What started as a Python utility (`wsl-linker`) to bridge WSL 2 folders has evolved into **AnyLink v2.0.0**—a **native Rust 6-crate workspace**, an **event-driven local supervisor daemon**, a **bi-directional Docker Compose / Kubernetes transpiler**, and a **Tauri 2 desktop companion GUI**.

👉 **GitHub Repository**: [github.com/fauzulkc/AnyLink](https://github.com/fauzulkc/AnyLink)

---

## Architecture: A 6-Crate Native Rust Workspace

Moving from Python subprocess wrappers to Rust (`MSRV 1.91`, Edition 2024) eliminated runtime dependencies, removed per-call `docker` CLI spawn overhead, and compiled down to a single stripped executable (~10.5 MB on Windows):

| Crate | Responsibility |
| :--- | :--- |
| `anylink-core` | Security guards, single child-process spawn gate, Windows Job Objects / POSIX process groups, atomic JSON registries, SSH bootstrap, and OS platform drivers. |
| `anylink-docker` | Async `DockerBackend` trait over the native Docker Engine API (`bollard`), cgroup limit helpers, event stream parser, and mockable fake backend for deterministic testing. |
| `anylink-mesh` | Multi-agent mesh schema, in-memory tar uploader, parallel `JoinSet` orchestrator (auto-pull & dynamic IPAM subnet allocation), file watcher, and benchmark runner. |
| `anylink-transpile` | Lossless bi-directional Docker Compose v2/v3 & multi-document Kubernetes YAML ↔ `mesh.json` transpiler (`.env`/`env_file`, `depends_on`, `build:`, `ConfigMap`/`Secret`, `--link-host`). |
| `anylink-daemon` | Event-driven supervisor listening to Docker `die`/`oom`/`stop`/`start` events with backoff, circuit-breaker limits, laptop-sleep clock-jump grace, owner-only local IPC, and SQLite WAL idempotency. |
| `anylink-cli` | Unified `anylink` binary exposing `sandbox`, `mesh`, `transpile`, `link`, `unlink`, `wsl`, `daemon`, and `doctor` with `--json` output. |

Legacy Python scripts remain under `scripts/` strictly for compatibility and existing tests; [`scripts/DEPRECATED.md`](../../scripts/DEPRECATED.md) provides a 1:1 command migration table.

---

## Separate Native Platform Drivers

Rather than forcing one brittle mount mechanism onto every OS, AnyLink implements dedicated strategies in `crates/anylink-core/src/platform/`:

* **Windows 10 / 11 (WSL 2):** `wsl_sshfs_junction` — projects Linux ext4 / reverse SSHFS workspaces outward as native NTFS directory junctions (`DRIVE_FIXED`), bypassing 9P lag for compilers while keeping local paths for Windows IDEs and agents.
* **macOS (Apple Silicon & Intel):** Priority order `orbstack` (direct POSIX symlink) → `sshfs` (`fuse-t` / `macFUSE`) → `darwin_managed_bind`, plus opt-in kernel `nfs` (`/sbin/mount_nfs -o resvport`).
* **Linux:** Priority order `linux_sshfs` (`/dev/fuse`) → `linux_managed_volume`, plus opt-in `linux_direct`.

---

## Verified Empirical Benchmarks

All numbers below come directly from the checked-in JSON benchmark reports in the repository (Windows 11 + WSL 2 + Docker Engine 29.9.2):

### 1. 1,500 File Operations (`EMPIRICAL_BENCHMARK_DATA.json`)

| Environment | Writes (1.5k) | Reads (1.5k) | Stat / Walk | Total Run Time | Speedup |
| :--- | :---: | :---: | :---: | :---: | :---: |
| **Host 9P Mount (`/mnt/c/`)** | `12.820s` | `8.748s` | `4445.4ms` | **`26.014s`** | Baseline (1x) |
| **AnyLink Container ext4** | `0.191s` | `0.060s` | `15.4ms` | **`0.266s`** | **97.8x faster** |
| **Native WSL 2 / Linux ext4** | `0.078s` | `0.030s` | `6.7ms` | **`0.115s`** | **225.7x faster** |

*(In the separate lifecycle run recorded in `PERFORMANCE_BENCHMARK_REPORT.md`, host 9P totaled `16.506s` vs AnyLink container `0.098s` — **168.2x faster** — and native WSL 2 ext4 `0.065s` — **254.6x faster**.)*

### 2. Multi-Agent Mesh Benchmark (`test_projects/multi_agent_mesh/BENCHMARK_REPORT.json`)

* **Mean container cold spin-up:** `0.8489s` (target `< 3.0s`)
* **Cross-volume I/O latency:** `0.4183ms` (target `< 50ms` — **119.5x headroom**)
* **Inter-service schema handoff:** `23.24ms` (target `< 500ms` — **21.5x headroom**)
* **Sequential write throughput:** **`673.49 MB/s`** (ext4 named volume) vs **`7.55 MB/s`** (host bind mount) — **89.2x faster**
* **Sequential read throughput:** **`505.66 MB/s`** vs **`10.24 MB/s`** — **49.4x faster**
* **Random 4KB IOPS:** **`40,000 IOPS`** vs **`1,333 IOPS`** — **30.0x faster**
* **Blast-radius isolation:** 128 MB OOM kill (exit code `137`) terminated only the offending container; the adjacent service remained `ALIVE`.

### 3. Autonomous AI Agent Workload (`PERFORMANCE_BENCHMARK_REPORT.md`)

Running a 6-turn autonomous build with Google's Antigravity CLI (`agy`) building a multi-module Python app, writing tests, running the suite, and committing to Git:
* **Host `/mnt/c/`:** `659.57s` (~11.0 minutes)
* **Native ext4 / AnyLink target:** **`71.60s` (~1.2 minutes)** — **9.2x faster**

---

## Event-Driven Daemon Supervision & Owner-Only IPC

Early sandbox tools relied on polling loops to detect dead SSH mounts or crashed containers. AnyLink's `anylink-daemon` replaces blind polling with an **event-driven supervisor**:

* **Docker event stream (`bollard`):** Reacts to `die`, `oom`, `stop`, and `start` events for registered services.
* **Resilient recovery:** Tracks heal counts and last event timestamps while enforcing exponential backoff, circuit-breaker caps against crash loops, and laptop-sleep clock-jump grace windows.
* **On-demand lifecycle:** `anylink daemon register`, `unregister`, `wake`, `drain`, `start`, `stop`, and `status`.
* **Security-first IPC:** Uses a Windows Named Pipe protected by a current-user-SID DACL (`reject_remote_clients(true)`) or a `0600` Unix domain socket inside a `0700` directory, paired with a SQLite WAL idempotency store.

```bash
anylink daemon start
anylink daemon register api --container shop-api --auto-heal --idle-timeout-secs 300
anylink daemon status --json
anylink daemon drain api
anylink daemon wake api
anylink daemon unregister api
anylink daemon stop
```

---

## Bi-Directional Compose & Kubernetes Transpiler

Teams rarely rewrite existing stacks just to speed up local development. `anylink transpile` translates production manifests into ext4-backed development meshes and back again:

```bash
# Ingest Docker Compose v2/v3 and optimize slow bind mounts onto ext4 named volumes
anylink transpile compose-to-mesh -i docker-compose.yml -o mesh.json --link-host

# Ingest multi-document Kubernetes YAML (Deployment, Pod, Service, ConfigMap, Secret)
anylink transpile k8s-to-mesh -i deployment.yaml -o mesh.json

# Export changes back to Docker Compose or Kubernetes YAML (preserving working_dir)
anylink transpile mesh-to-compose -i mesh.json -o docker-compose.yml
anylink transpile mesh-to-k8s -i mesh.json -o kubernetes.yaml
```

The Rust implementation preserves `.env`/`env_file` values, `depends_on`, `build:` contexts, and `working_dir`, and lets Docker dynamically assign non-colliding bridge subnets instead of hardcoding `172.28.0.0/16`.

---

## Tauri 2 Desktop Companion GUI (`app/`)

For developers who prefer visual oversight alongside the CLI, `app/` ships a lightweight dark-mode **Tauri 2 + React + Vite** companion app backed directly by `anylink-core` and `anylink-daemon`:
* **Daemon Control Bar:** live IPC status, Start / Stop / Refresh, and endpoint path.
* **Supervised Services Panel:** state badges, restart/heal counters, and Wake / Drain actions.
* **Sandboxes & Links Panel:** reads the shared registries (`~/.wsl-linker/links.json` and `~/.wsl-linker-experimental/config.json`) with safe non-recursive unlink.
* **Doctor Diagnostics Panel:** structured health cards for platform strategy, Docker reachability, drive safety, and symlink permissions.

---

## Zero-Dependency Installers

Both installers verify `SHA256SUMS.txt` before placing the binary:

**Linux (x86_64 / aarch64) & macOS (aarch64):**
```sh
curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh
```

**Windows (x86_64, PowerShell 5.1+):**
```powershell
irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex
```

Set `ANYLINK_VERSION=v2.0.0` or `ANYLINK_INSTALL_DIR=...` to pin a version or custom path. Package manifests are also included at `packaging/homebrew/anylink.rb` and `packaging/scoop/anylink.json`.

---

## Security & Process Containment

* **Localhost-Only Networking:** Bridge and SSH ports bind strictly to `127.0.0.1`.
* **Single Spawn Gate:** A structural unit test guarantees every child process flows through `anylink_core::spawn`, backed by Windows Job Objects (`KILL_ON_JOB_CLOSE`) and POSIX process groups.
* **Safe Unlink Guarantee:** `safe_remove_symlink` verifies `symlink_metadata` before performing a non-recursive unlink/rmdir—refusing to touch real files or directories.
* **Zero Telemetry:** Everything runs 100% locally.

Explore the repository, check out the 9-job cross-platform CI matrix, and try it on your own Compose or Kubernetes stack:
👉 **[github.com/fauzulkc/AnyLink](https://github.com/fauzulkc/AnyLink)**
