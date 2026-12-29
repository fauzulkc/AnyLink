# Deprecated Legacy Python Scripts

As of **AnyLink v2.0.0**, the unified native Rust CLI (`anylink`) is the primary, supported interface for sandboxes, multi-agent meshes, manifest transpilation, workspace linking, and daemon supervision.

The legacy Python scripts remain in this repository **solely for backward compatibility** and to keep the existing Python unit/E2E test suite passing. They share the same registry paths (`~/.wsl-linker/links.json` and `~/.wsl-linker-experimental/config.json`) as the Rust CLI.

New automation, CI pipelines, and AI agent harnesses should migrate to `anylink`.

---

## Command Migration Table

### `scripts/sandbox_manager.py` → `anylink sandbox` / `anylink link` / `anylink wsl`

| Legacy Python Command | Rust `anylink` Equivalent |
| :--- | :--- |
| `python scripts/sandbox_manager.py create ...` | `anylink sandbox create ...` |
| `python scripts/sandbox_manager.py exec <alias> -- <cmd>` | `anylink sandbox exec <alias> -- <cmd>` |
| `python scripts/sandbox_manager.py list [--json]` | `anylink sandbox list [--json]` |
| `python scripts/sandbox_manager.py status <alias> [--json]` | `anylink sandbox status <alias> [--json]` |
| `python scripts/sandbox_manager.py heal [<alias>] [--json]` | `anylink sandbox heal [<alias>] [--json]` |
| `python scripts/sandbox_manager.py teardown <alias> [--keep-container] [--json]` | `anylink sandbox teardown <alias> [--keep-container] [--json]` |
| `python scripts/sandbox_manager.py link ...` | `anylink link --name <alias> --target <path> [--parent <dir>] [--distro <name>]` |
| `python scripts/sandbox_manager.py unlink <alias>` | `anylink unlink <alias>` |
| `python scripts/sandbox_manager.py wsl-link ...` | `anylink wsl add <windows_path> <wsl_path> [--distro <name>] [--name <alias>]` |
| `python scripts/sandbox_manager.py wsl-unlink <name_or_path>` | `anylink wsl remove <name_or_path>` |

### `scripts/mesh_orchestrator.py` → `anylink mesh`

| Legacy Python Command | Rust `anylink` Equivalent |
| :--- | :--- |
| `python scripts/mesh_orchestrator.py up [-f mesh.json]` | `anylink mesh up [-f mesh.json] [--json]` |
| `python scripts/mesh_orchestrator.py down [-f mesh.json] [--keep-volumes]` | `anylink mesh down [-f mesh.json] [--keep-volumes] [--json]` |
| `python scripts/mesh_orchestrator.py exec <service> [-f mesh.json] -- <cmd>` | `anylink mesh exec <service> [-f mesh.json] -- <cmd>` |
| `python scripts/mesh_orchestrator.py status [-f mesh.json] [--json]` | `anylink mesh status [-f mesh.json] [--json]` |
| `python scripts/mesh_orchestrator.py heal [-f mesh.json] [-s <service>]` | `anylink mesh heal [-f mesh.json] [-s <service>] [--json]` |
| `python scripts/mesh_orchestrator.py benchmark [-f mesh.json] [--quick] [-o <file>]` | `anylink mesh benchmark [-f mesh.json] [--quick] [-o <file>] [--json]` |

### `scripts/manifest_transpiler.py` → `anylink transpile`

| Legacy Python Command | Rust `anylink` Equivalent |
| :--- | :--- |
| `python scripts/manifest_transpiler.py compose-to-mesh -i docker-compose.yml -o mesh.json` | `anylink transpile compose-to-mesh -i docker-compose.yml -o mesh.json [--no-optimize] [--link-host]` |
| `python scripts/manifest_transpiler.py k8s-to-mesh -i deployment.yaml -o mesh.json` | `anylink transpile k8s-to-mesh -i deployment.yaml -o mesh.json [--no-optimize] [--link-host]` |
| `python scripts/manifest_transpiler.py mesh-to-compose -i mesh.json -o docker-compose.yml` | `anylink transpile mesh-to-compose -i mesh.json -o docker-compose.yml` |
| `python scripts/manifest_transpiler.py mesh-to-k8s -i mesh.json -o kubernetes.yaml` | `anylink transpile mesh-to-k8s -i mesh.json -o kubernetes.yaml` |

### `wsl_linker.py` → `anylink wsl`

| Legacy Python Command | Rust `anylink` Equivalent |
| :--- | :--- |
| `python wsl_linker.py add <windows_path> <wsl_path> [--distro <name>] [--name <alias>]` | `anylink wsl add <windows_path> <wsl_path> [--distro <name>] [--name <alias>] [--json]` |
| `python wsl_linker.py remove <name_or_path>` | `anylink wsl remove <name_or_path> [--json]` |
| `python wsl_linker.py list` | `anylink wsl list [--json]` |
| `python wsl_linker.py run <cmd...>` | `anylink wsl run <cmd...>` |

---

## Why Migrate?

- **Zero Python runtime dependency:** single stripped native binary (`~10.5 MB` on Windows).
- **Native Docker Engine API (`bollard`):** no per-call `docker` CLI subprocess overhead.
- **Event-driven daemon supervision:** `anylink daemon {start,stop,status,register,unregister,wake,drain}` with owner-only local IPC (Windows Named Pipe DACL / Unix `0600` socket) and SQLite WAL idempotency.
- **Improved transpiler fidelity:** preserves `working_dir`, `.env`/`env_file`, `depends_on`, `build:`, and Kubernetes `ConfigMap`/`Secret` resources, and avoids colliding hardcoded bridge subnets.
- **Safety guarantees:** single child-process spawn gate, Windows Job Objects / POSIX process groups, and non-recursive symlink removal.

---

## Installing `anylink`

- **Linux / macOS:** `curl -fsSL https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.sh | sh`
- **Windows (PowerShell):** `irm https://raw.githubusercontent.com/fauzulkc/AnyLink/main/install.ps1 | iex`
- **From source (Rust 1.91+):** `cargo build --release -p anylink-cli`
