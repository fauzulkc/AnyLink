# Twitter/X Thread Draft

**1/8** Stop letting Docker bind mounts & `/mnt/c/` drag your builds and AI coding agents down by 10x–250x.

We just shipped **AnyLink v2.0.0** — rebuilt as a native **6-crate Rust CLI & event-driven Docker supervisor daemon** with zero-dependency installers and a Tauri 2 desktop GUI. 🦀🚀

https://github.com/fauzulkc/AnyLink

---

**2/8** The Problem:
❌ Host bind-mounts (`-v D:\app:/workspace`, VirtioFS, `/mnt/c/`): every `npm install`, `cargo build`, and `git status` stalls in cross-OS virtualization.
❌ Pure WSL 2 / container storage: fast builds, but host IDEs & local MCP/agent tools trip over UNC paths.

---

**3/8** The AnyLink Reverse Sandbox:
Keep project files on native Linux **ext4** inside an isolated container or WSL 2 volume, and project them outward to your host OS:
• Windows: `wsl_sshfs_junction` (NTFS junction)
• macOS: `orbstack` → `sshfs` → `darwin_managed_bind` (opt-in `nfs`)
• Linux: `linux_sshfs` → `linux_managed_volume` (opt-in `linux_direct`)

---

**4/8** Verified empirical benchmarks (all JSON reports in repo):
• 1,500 file ops: **`26.014s` → `0.266s` (97.8x)** container ext4 / **`0.115s` (225.7x)** native WSL 2
• Live mesh seq write: **`673.49 MB/s`** vs **`7.55 MB/s` (89.2x)**
• Random 4KB: **`40,000 IOPS`** vs **`1,333 IOPS` (30.0x)**
• 6-turn AI agent build (`agy`): **`659.57s` → `71.60s` (9.2x)** faster

---

**5/8** New in v2.0.0 / v2.1.0:
🦀 **6-crate Rust workspace** (`anylink-core`, `docker`, `mesh`, `transpile`, `daemon`, `cli`) talking directly to Docker Engine API via `bollard`
🛡️ **Event-driven daemon**: listens to `die`/`oom`/`stop`/`start` events with backoff, circuit breaker & laptop-sleep grace
🔒 **Owner-only IPC**: Windows Named Pipe DACL / Unix `0600` socket + SQLite WAL idempotency

---

**6/8** Bi-directional **Compose & Kubernetes transpiler**:
Convert `docker-compose.yml` or multi-doc K8s YAML ↔ `mesh.json` while preserving `.env`/`env_file`, `depends_on`, `build:`, `ConfigMap`/`Secret`, and `working_dir` — and automatically replacing slow bind mounts with ext4 named volumes:

`anylink transpile compose-to-mesh -i docker-compose.yml -o mesh.json --link-host`

---

**7/8** Plus a lightweight **Tauri 2 desktop companion GUI** (`app/`):
• Daemon control bar (Start / Stop / Refresh + IPC endpoint)
• Supervised service state badges, heal counts, Wake & Drain buttons
• Sandboxes & Links viewer with safe non-recursive unlink
• Native `doctor` health diagnostics

---

**8/8** Zero-dependency SHA-256 verified installers:

Linux / macOS:
`curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh`

Windows (PowerShell):
`irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex`

Homebrew & Scoop manifests included. MIT open-source:
👉 https://github.com/fauzulkc/AnyLink
