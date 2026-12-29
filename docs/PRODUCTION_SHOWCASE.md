# Production Showcase: 6-Service Event-Driven E-Commerce Mesh (`shop-platform`)

This showcase demonstrates AnyLink v2.0.0 running a real, unmocked **6-service event-driven e-commerce platform** (`shop-platform`) — PostgreSQL 16, Redis 7, API Gateway, Order Worker, Analytics Service, and an interactive Web Dashboard — transpiled from standard Docker Compose and Kubernetes YAML onto fast ext4 named volumes with zero host bind-mount thrash.

## Exact Artifact Paths

| Artifact | Path |
| --- | --- |
| **Repo blueprint** (re-runnable) | [`examples/production-ecommerce-mesh/`](../examples/production-ecommerce-mesh/) |
| **Summary JSON** (checked into repo) | [`examples/production-ecommerce-mesh/PROOF_SUMMARY.json`](../examples/production-ecommerce-mesh/PROOF_SUMMARY.json) |
| **Live external-drive workspace** | `G:\anylink-showcase\shop-platform\` |
| **Full empirical proof report** | `G:\anylink-showcase\shop-platform\PROOF_REPORT.json` |
| **Native mesh benchmark report** | `G:\anylink-showcase\shop-platform\BENCHMARK_REPORT.json` |
| **WSL 2 reverse-sandbox test dir** | `G:\anylink-showcase\wsl-sandbox-test\` |
| **Release binary used** | `G:\anylink-target\showcase\release\anylink.exe` (`11,528,192` bytes / `10.99 MB`) |

## Architecture

```mermaid
flowchart LR
    Host["Windows Host / Browser\n127.0.0.1:18080..18082"] --> FE["frontend-web\npython:3.12-alpine\n:18082 -> :8082\n0.25 CPU / 128m"]
    Host --> GW["api-gateway\npython:3.12-alpine\n:18080 -> :8080\n0.5 CPU / 256m"]
    Host --> AN["analytics-service\npython:3.12-alpine\n:18081 -> :8081\n0.5 CPU / 256m"]

    GW -->|SQL INSERT orders| PG["postgres\npostgres:16-alpine\n192.168.32.2\n1.0 CPU / 512m"]
    GW -->|RESP LPUSH / PUBLISH| RD["redis\nredis:7-alpine\n192.168.32.3\n0.5 CPU / 256m"]

    RD -->|RESP BRPOP orders:queue| WK["order-worker\npython:3.12-alpine\n192.168.32.5\n0.5 CPU / 256m"]
    WK -->|SQL UPDATE FULFILLED| PG
    WK -->|atomic fsync+replace| BUS[("ext4 Named Volume\nshop_contracts\n/shared/contracts/receipts")]

    GW -->|reads receipts| BUS
    AN -->|reads receipts| BUS
    AN -->|SQL aggregates| PG
    AN -->|LLEN / GET| RD
    FE -->|GET /api/snapshot| GW
    FE -->|GET /stats| AN

    PG --- PGV[("shop_pgdata\next4 volume")]
    RD --- RDV[("shop_redis\next4 volume")]
```

Every Python service (`api-gateway`, `order-worker`, `analytics-service`, `frontend-web`) uses pure stdlib HTTP + raw TCP RESP for Redis + real `psql` (`postgresql-client`) for PostgreSQL queries, so every order traverses a real relational database, a real message queue, and an atomic ext4 contract bus — with zero pip install overhead.

## Live Measured Results (2026-12-29, Docker Desktop `29.9.2`, Windows x86_64 / WSL 2)

All metrics below were captured directly from `G:\anylink-showcase\shop-platform\PROOF_REPORT.json` and `G:\anylink-showcase\shop-platform\BENCHMARK_REPORT.json`:

### 1. Bi-Directional Manifest Transpilation (Steps A & B)

| Command | Input -> Output | Duration | Result |
| --- | --- | ---: | --- |
| `anylink transpile compose-to-mesh --link-host` | `docker-compose.yml` -> `mesh.transpiled.json` | **44 ms** | 6 services, 7 shared volumes, 4 `host_links` |
| `anylink transpile mesh-to-k8s` | `mesh.json` -> `exported-k8s.yaml` | **22 ms** | 9 K8s docs (`Deployment` + `Service`, 9,762 B) |
| `anylink transpile mesh-to-compose` | `mesh.json` -> `exported-compose.yml` | **20 ms** | 6 services (7,304 B) |
| `anylink transpile k8s-to-mesh` | `k8s-production.yaml` -> `k8s-mesh.json` | **30 ms** | 6 services, 3 shared volumes (9,099 B) |

### 2. Live 6-Service Cold Boot & E2E Transactions (Steps C & D)

- **Cold boot (`anylink mesh up --json`)**: **5.283 s** (`5.331 s` wall), **6/6** containers running on `shop_net` (Docker IPAM allocated `192.168.32.2`–`192.168.32.7`, zero `172.28.0.0/16` collision) with cgroup CPU/memory/PID quotas verified via `anylink mesh status --json`.
- **HTTP readiness wait**: **0.263 s** (`api-gateway`, `analytics-service`, `frontend-web` all `200 OK`).
- **3 real orders end-to-end** (`HTTP POST -> Postgres INSERT -> Redis LPUSH/PUBLISH -> Worker BRPOP -> Postgres FULFILLED -> Atomic ext4 JSON receipt -> Analytics SQL aggregate`):
  - Order #1 (`Ada Lovelace`, 2x `NVMe Dev Kit` = `$299.00`): ingest **37.93 ms**, HTTP **47.88 ms**, worker fulfillment **3.09 ms**
  - Order #2 (`Grace Hopper`, 1x `Edge Cluster Node` = `$499.00`): ingest **67.24 ms**, HTTP **70.99 ms**, worker fulfillment **31.22 ms**
  - Order #3 (`Alan Turing`, 3x `Fiber Bridge Adapter` = `$225.00`): ingest **68.63 ms**, HTTP **72.20 ms**, worker fulfillment **44.33 ms**
  - **All 3 orders fulfilled end-to-end**: **556.83 ms** total wall time.
- **Analytics `GET /stats`**: `total_orders: 3`, `fulfilled_orders: 3`, `pending_orders: 0`, `total_revenue: 1023.0`, `avg_processing_ms: 26.21`, `redis_queue_depth: 0`, `redis_fulfilled_count: 3`, `receipt_count: 3`, `receipt_revenue: 1023.0`, `postgres_receipt_match: true`.
- **Atomic ext4 receipts verified in `/shared/contracts/receipts`**: `receipt-000001.json` (365 B), `receipt-000002.json` (369 B), `receipt-000003.json` (370 B).
- **Frontend dashboard `GET /`**: HTTP `200`, `text/html; charset=utf-8` (`9,698 B`); `/api/snapshot` returned `orders=3`, `receipts=3`, `revenue=1023`.

### 3. Native Benchmark (`anylink mesh benchmark --quick`, Step E)

Execution duration: **44.37 s** (`250 files x 64KB` sequential, `200` random 4KB ops):

| Metric | Host Bind Mount | ext4 Named Volume | Speedup |
| --- | ---: | ---: | ---: |
| Sequential write | 13.64 MB/s | **785.18 MB/s** | **57.56x** |
| Sequential read | 20.09 MB/s | **952.74 MB/s** | **47.42x** |
| Random 4K write | 3,407.2 IOPS | **200,000.0 IOPS** | **58.70x** |
| Random 4K read | 3,809.5 IOPS | **166,666.7 IOPS** | **43.75x** |

| Latency / Isolation Criterion | Target | Measured | Status |
| --- | --- | ---: | --- |
| Container spinup (3-run mean) | `< 3.0s` | **0.4729 s** | PASS |
| Cross-volume I/O (5-run mean) | `< 50ms` | **0.1936 ms** | PASS |
| Inter-service handoff | `< 500ms` | **5.2 ms** | PASS |
| Memory OOM isolation (`128m` cap vs `200MB` alloc) | hog exit `137`, peer alive | `137` / `ALIVE` | PASS |
| CPU stress jitter (`0.5` vs `1.0` CPU) | non-starving | **9.07%** (`starved: false`) | PASS |

### 4. Teardown & Hygiene (Step F)

- `anylink mesh down --file G:\anylink-showcase\shop-platform\mesh.json --json`: exit `0` (`0.111 s`; benchmark `test_clean_lifecycle_teardown` had already destroyed the live mesh in `13.34 s`).
- Verified **0 orphaned containers**, **0 orphaned networks**, **0 orphaned `shop_*` / `*_data_vol` / `bench_*` volumes**.

### 5. Windows WSL 2 Reverse-Sandbox Check on `G:\` (Step G)

- `anylink doctor --json` from `G:\anylink-showcase\wsl-sandbox-test\`: `fixed_local: true` (`Fixed`), `symlink_capable: true`, Docker `29.9.2` reachable.
- Direct NTFS junction probe on `G:\anylink-showcase\wsl-sandbox-test\`: `JUNCTION_READ=ntfs-g-ok`, `PROBE_CLEAN=True`.
- After the `allow_other` fallback patch (`crates/anylink-core/src/platform/windows.rs`, `ssh.rs`), `anylink sandbox create --name showcase-box --image alpine:latest --parent G:\anylink-showcase\wsl-sandbox-test --json` **succeeded (`exit 0`, `mount_strategy: "wsl_sshfs_junction"`, `symlink_created: true`, `mount_healthy: true`)**, and `teardown` cleaned up cleanly with **0 leftovers**.
- **Host OS note:** `Ubuntu-26.04` ships with `#user_allow_other` commented out in `/etc/fuse.conf`. While SSHFS now mounts cleanly inside WSL without it, Windows host writes through `\\wsl.localhost\Ubuntu-26.04\...` require `user_allow_other` enabled in `/etc/fuse.conf` because WSL's Plan9 server accesses the mount as `root` (one-time WSL command: `sudo sed -i 's/#user_allow_other/user_allow_other/' /etc/fuse.conf`).

## Traditional Compose / Minikube vs AnyLink

| Dimension | Traditional Compose / Minikube on Windows | AnyLink v2.0.0 Native Rust Mesh |
| --- | --- | --- |
| Local orchestration footprint | Minikube/Kind VM + kubectl + Compose + Python helpers | Single **10.99 MB** native binary (`anylink.exe`) |
| Compose <-> K8s manifest round-trip | Separate manual YAML / Kompose conversion | **20–44 ms** built-in bi-directional transpiler |
| Bind-mount sequential write I/O | **13.64 MB/s** (host bind mount) | **785.18 MB/s** (**57.56x** on ext4 named volume) |
| Bind-mount random 4K write IOPS | **3,407.2 IOPS** | **200,000.0 IOPS** (**58.70x**) |
| Code sync without bind mounts | Slow 9p/drvfs sync or full image rebuilds | Automatic in-memory `tar` upload on `mesh up` |
| IPAM subnet collision safety | Fails on overlapping hardcoded subnets | Automatic Docker IPAM allocation (`192.168.32.x`) |
| OOM / CPU blast-radius isolation | Optional / often omitted locally | Enforced cgroup v2 quotas verified per container |

## Engineering Findings — All 4 Resolved (Re-verified Live on `G:\`)

1. **`anylink-transpile` <-> `anylink-mesh` `depends_on` shape (Resolved):** `ServiceConfig::depends_on` in `crates/anylink-mesh/src/schema.rs` now accepts both list and map forms via a custom serde deserializer. Zero-edit `compose-to-mesh --link-host` output feeds directly into `anylink mesh up` / `benchmark`.
2. **Default `command` override for DB images (Resolved):** Removed the `tail -f /dev/null` default from `anylink-transpile` and `anylink-mesh`, letting images like `postgres:16-alpine` run their native `ENTRYPOINT`/`CMD`. Verified live with `command:` omitted from `examples/production-ecommerce-mesh/docker-compose.yml` (`6/6` services healthy in `5.16 s`).
3. **`mesh benchmark --quick` integration test naming (Resolved):** Made `IT-03..IT-08` in `crates/anylink-mesh/src/benchmark.rs` topology-agnostic for custom meshes (preserving canonical `producer`/`consumer` checks). Also fixed `crates/anylink-cli/src/mesh.rs` to return exit code `0` for `"PASSED"`. Re-verified live on unedited `shop-platform/mesh.json`: **`PASSED (5/5 criteria, 8/8 tests, 36.09 s, exit 0)`**.
4. **`wsl_sshfs_flags` `allow_other` fallback (Resolved):** `wsl_sshfs_mount_script` checks `/etc/fuse.conf` for `user_allow_other` and falls back to user-only SSHFS flags automatically so `anylink sandbox create` succeeds (`exit 0`, `mount_healthy: true`, `symlink_created: true`). Windows-side writes across `\\wsl.localhost\...` still require `user_allow_other` in `/etc/fuse.conf` (WSL Plan9 server runs as `root`).

## Re-Running the Showcase

```powershell
# Re-run full automated proof (auto-tears down at the end)
pwsh -File examples\production-ecommerce-mesh\run-showcase.ps1

# Or keep the 6-service mesh alive and open http://127.0.0.1:18082
.\examples\production-ecommerce-mesh\run-showcase.ps1 -KeepRunning -SkipWslSandbox
```
