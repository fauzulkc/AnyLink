# Reddit Post Draft

## Title: [Open-Source] AnyLink v2.0: Native Rust CLI, event-driven Docker supervisor & 97x–254x faster workspaces for Windows (WSL 2), macOS, and Linux

Hey everyone,

If you run Docker containers or local AI coding agents (Antigravity, Claude Code, Cursor, OpenHands) on Windows/WSL 2 or macOS, you've probably hit the classic cross-OS filesystem wall:
* Bind-mounting host folders (`-v D:\app:/workspace` or `/mnt/c/` / VirtioFS) forces every `npm install`, `cargo build`, and `git status` through OS virtualization layers—dragging I/O down by **10x to 250x**.
* Keeping code exclusively inside WSL 2 or Docker keeps builds fast, but breaks host-side IDEs, file watchers, and local MCP/agent tools that struggle with UNC paths (`\\wsl.localhost\...`).

We just shipped **AnyLink v2.0.0** (formerly `wsl-linker`)—now rewritten from Python into a **stripped native Rust 6-crate CLI & event-driven supervisor daemon** (`anylink`), alongside a **Tauri 2 desktop companion GUI** (`app/`).

👉 **GitHub Repository**: https://github.com/fauzulkc/AnyLink

### What's New in v2.0.0 (and the v2.1.0 supervision/GUI line)
* **6-Crate Native Rust Workspace (`anylink-cli`, MSRV 1.91)**: Zero Python runtime dependency. Talks directly to the Docker Engine API via `bollard` (~10.5 MB stripped Windows binary).
* **Event-Driven Local Daemon (`anylink daemon`)**: Listens to live Docker events (`die`, `oom`, `stop`, `start`) to auto-heal crashed or OOM-killed services with backoff, circuit-breaker limits, and laptop-sleep clock-jump grace. Supports `start`, `stop`, `status`, `register`, `unregister`, `wake`, and `drain` over owner-only local IPC (Windows Named Pipe DACL / Unix `0600` socket) with SQLite WAL idempotency.
* **Bi-Directional Compose & Kubernetes Transpiler (`anylink transpile`)**: Lossless conversion between Docker Compose v2/v3, multi-document Kubernetes YAML (`Deployment`, `Pod`, `Service`, `ConfigMap`, `Secret`), and `mesh.json`—preserving `.env`/`env_file`, `depends_on`, `build:` contexts, `working_dir`, and optional `--link-host` bridges while optimizing host bind mounts onto ext4 named volumes.
* **Cross-Platform Drivers**:
  * **Windows (WSL 2)**: `wsl_sshfs_junction` (NTFS directory junctions backed by WSL 2 ext4 / reverse SSHFS).
  * **macOS**: `orbstack` → `sshfs` → `darwin_managed_bind` (plus opt-in kernel `nfs`).
  * **Linux**: `linux_sshfs` → `linux_managed_volume` (plus opt-in `linux_direct`).
* **Tauri 2 Desktop Companion (`app/`)**: Lightweight dark-mode GUI for daemon control, supervised service wake/drain, sandbox/link inspection, and environment diagnostics.

### Verified Empirical Benchmarks (from the repo JSON reports)
* **1,500 File Ops (`EMPIRICAL_BENCHMARK_DATA.json`)**: Host 9P mount **`26.014s`** vs AnyLink container ext4 **`0.266s` (97.8x faster)** vs native WSL 2 ext4 **`0.115s` (225.7x faster)**.
* **Multi-Run 1,500 Ops (`PERFORMANCE_BENCHMARK_REPORT.md`)**: Host 9P **`16.506s`** vs AnyLink container **`0.098s` (168.2x faster)** vs WSL 2 ext4 **`0.065s` (254.6x faster)**.
* **Autonomous AI Agent Build (`agy` CLI, 6-turn Python app)**: Host `/mnt/c/` **`659.57s` (~11 min)** vs ext4/AnyLink **`71.60s` (~1.2 min)** — **9.2x faster**.
* **Live Multi-Agent Mesh (`test_projects/multi_agent_mesh/BENCHMARK_REPORT.json`)**:
  * Mean container cold spin-up: **`0.849s`** (target `< 3.0s`)
  * Cross-volume I/O latency: **`0.418ms`** (target `< 50ms`)
  * Inter-service schema handoff: **`23.24ms`** (target `< 500ms`)
  * Sequential write: **`673.49 MB/s`** vs host bind **`7.55 MB/s` (89.2x faster)**
  * Random 4KB IOPS: **`40,000 IOPS`** vs host bind **`1,333 IOPS` (30.0x faster)**
  * Blast-radius isolation: 128 MB OOM kill (exit 137) contained with adjacent container surviving (`ALIVE`).

### Zero-Dependency Installers (SHA-256 verified)
**Linux / macOS (x86_64 & ARM64 Linux, Apple Silicon macOS):**
```sh
curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh
```

**Windows (PowerShell):**
```powershell
irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex
```

Homebrew (`packaging/homebrew/anylink.rb`) and Scoop (`packaging/scoop/anylink.json`) manifests are also in the repo. Legacy Python scripts remain under `scripts/` strictly for compatibility—see `scripts/DEPRECATED.md` for the 1:1 command migration map.

### Security & Safety Highlights
* Localhost-only (`127.0.0.1`) bridge ports.
* Single child-process spawn gate enforced by unit test; Windows Job Objects (`KILL_ON_JOB_CLOSE`) and POSIX process groups.
* Safe non-recursive unlink checks `symlink_metadata` before removing links so it won't delete regular directories or files.
* Zero telemetry.

Licensed under MIT. Would love feedback on the Rust daemon supervision model, Compose/K8s transpiler edge cases, and the Tauri 2 companion app!

**GitHub**: https://github.com/fauzulkc/AnyLink
