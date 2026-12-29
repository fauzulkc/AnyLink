# LinkedIn Post Draft

Host bind mounts and cross-OS filesystems are quietly tax-collecting on every build, test run, and autonomous AI agent turn.

If you're running Docker containers or coding agents (Antigravity, Claude Code, Cursor, OpenHands) across Windows/WSL 2 or macOS, you know the trade-off: slow host I/O on `/mnt/c/` and VirtioFS, or fast Linux ext4 storage that host editors and local tools struggle to index.

Today we're sharing **AnyLink v2.0.0** — rebuilt as a **native Rust 6-crate CLI, event-driven Docker supervisor daemon, and Tauri 2 desktop companion GUI**.

🔗 **GitHub**: https://github.com/fauzulkc/AnyLink

### What Changed in v2.0.0 / v2.1.0
* **6-Crate Rust Workspace (MSRV 1.91):** A single stripped binary (~10.5 MB on Windows) communicating directly with the Docker Engine API via `bollard`—eliminating Python runtime dependencies and subprocess overhead.
* **Event-Driven Daemon Supervision:** `anylink daemon` (`start`, `stop`, `status`, `register`, `unregister`, `wake`, `drain`) monitors live Docker `die`, `oom`, `stop`, and `start` events to auto-heal crashed containers with exponential backoff, circuit-breaker limits, and laptop-sleep clock-jump grace.
* **Security-First Local IPC:** Windows Named Pipes protected with a current-user-SID DACL, or `0600` Unix domain sockets inside `0700` directories, backed by SQLite WAL idempotency keys.
* **Bi-Directional Compose & K8s Transpiler:** Convert Docker Compose v2/v3 and multi-document Kubernetes YAML (`Deployment`, `Pod`, `Service`, `ConfigMap`, `Secret`) ↔ `mesh.json` while preserving `working_dir`, `.env`/`env_file`, `depends_on`, and `build:` contexts.
* **Cross-Platform Workspace Bridging:** Native drivers for Windows (WSL 2 NTFS junctions), macOS (`orbstack` → `sshfs` → `darwin_managed_bind`, plus opt-in `nfs`), and Linux (`linux_sshfs` → `linux_managed_volume`, plus opt-in `linux_direct`).
* **Tauri 2 Desktop Companion (`app/`):** Dark-mode desktop dashboard for daemon control, supervised service wake/drain, sandbox inspection, and environment diagnostics.

### Verified Empirical Results
All benchmark artifacts are checked directly into the repository:
* **1,500 File Ops (`EMPIRICAL_BENCHMARK_DATA.json`):** `26.014s` on host 9P mount → **`0.266s` (97.8x faster)** on AnyLink container ext4 / **`0.115s` (225.7x faster)** on native WSL 2 ext4.
* **Autonomous AI Agent Build (`PERFORMANCE_BENCHMARK_REPORT.md`):** 6-turn Python app build dropped from **`659.57s` (~11 min)** on `/mnt/c/` to **`71.60s` (~1.2 min)** on ext4/AnyLink (**9.2x faster**).
* **Multi-Agent Mesh (`BENCHMARK_REPORT.json`):** `0.849s` mean cold container spin-up, `0.418ms` cross-volume latency, `23.24ms` inter-service schema handoff, **`673.49 MB/s`** sequential writes vs `7.55 MB/s` host bind (**89.2x**), **`40,000 IOPS`** random 4KB vs `1,333 IOPS` (**30.0x**), and kernel OOM isolation (exit 137) with zero starvation of adjacent services.

### Install in One Command (SHA-256 Verified)
* **Linux / macOS:** `curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh`
* **Windows (PowerShell):** `irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex`
* **Package managers:** Homebrew (`packaging/homebrew/anylink.rb`) and Scoop (`packaging/scoop/anylink.json`) manifests included.

Open-source under the MIT license, verified across a 9-job cross-platform GitHub Actions CI matrix.

#Rust #Docker #WSL2 #DevTools #AIAgents #OpenSource #PlatformEngineering #AnyLink
