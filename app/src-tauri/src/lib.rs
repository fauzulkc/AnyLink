use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anylink_core::guard;
use anylink_core::platform::{get_platform_driver, managed_workspaces_dir, mounts_dir};
use anylink_core::registry::{
    atomic_write_json, canonical_config_dir, canonical_registry_path, experimental_config_dir,
    experimental_config_path, load_canonical_registry, load_experimental_registry_at,
    save_canonical_registry,
};
use anylink_core::spawn;
use anylink_daemon::{DaemonCommand, DaemonConfig, DaemonRequest, IpcEndpoint, ipc, run_daemon};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tauri::State;
use tokio::sync::{Mutex, watch};

struct EmbeddedDaemon {
    stop_tx: watch::Sender<bool>,
    finished: std::sync::Arc<AtomicBool>,
    handle: tauri::async_runtime::JoinHandle<()>,
}

struct AppState {
    endpoint: IpcEndpoint,
    embedded: Mutex<Option<EmbeddedDaemon>>,
}

impl AppState {
    fn new() -> Self {
        Self {
            endpoint: ipc::default_endpoint(),
            embedded: Mutex::new(None),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServiceView {
    pub name: String,
    pub state: String,
    pub backoff_ms: Option<u64>,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub heal_count: u32,
    pub wakes: u32,
    pub last_start_ms: Option<u64>,
    pub inflight: u32,
    pub container_name: Option<String>,
    pub auto_heal: Option<bool>,
    pub last_event_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonOverview {
    pub connected: bool,
    pub endpoint: String,
    pub pid: Option<u32>,
    pub idem_db: Option<String>,
    pub embedded: bool,
    pub services: Vec<ServiceView>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SandboxEntry {
    pub name: String,
    pub container_name: String,
    pub image: String,
    pub platform: String,
    pub mount_strategy: String,
    pub host_path: String,
    pub mount_path: Option<String>,
    pub ssh_port: Option<u16>,
    pub wsl_distro: Option<String>,
    pub container_state: String,
    pub container_detail: Option<String>,
    pub link_healthy: bool,
    pub is_symlink: bool,
    pub created_at: Option<String>,
    pub source_file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WslLinkEntry {
    pub name: String,
    pub platform: String,
    pub host_path: String,
    pub target_path: String,
    pub wsl_distro: Option<String>,
    pub is_symlink: bool,
    pub exists: bool,
    pub created_at: Option<String>,
    pub source_file: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrySnapshot {
    pub canonical_path: String,
    pub experimental_path: String,
    pub sandboxes: Vec<SandboxEntry>,
    pub wsl_links: Vec<WslLinkEntry>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UnlinkOutcome {
    pub name: String,
    pub kind: String,
    pub path_removed: bool,
    pub path: String,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorCheck {
    pub id: String,
    pub title: String,
    pub status: String,
    pub summary: String,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DoctorReport {
    pub status: String,
    pub version: String,
    pub platform: String,
    pub mount_strategy: String,
    pub checked_at_ms: u64,
    pub checks: Vec<DoctorCheck>,
}

fn now_epoch_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn parse_service_state(raw: Option<&Value>) -> (String, Option<u64>) {
    let Some(val) = raw else {
        return ("Unknown".to_string(), None);
    };
    if let Some(s) = val.as_str() {
        return (s.to_string(), None);
    }
    if let Some(obj) = val.as_object() {
        let kind = obj
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        let ms = obj.get("ms").and_then(Value::as_u64);
        let label = match kind {
            "stopped" => "Stopped",
            "starting" => "Starting",
            "ready" => "Ready",
            "draining" => "Draining",
            "backoff" => "Backoff",
            "down" => "Down",
            other => other,
        };
        return (label.to_string(), ms);
    }
    ("Unknown".to_string(), None)
}

fn parse_services(payload: &Value) -> Vec<ServiceView> {
    let arr = payload
        .get("services")
        .and_then(Value::as_array)
        .or_else(|| payload.as_array());
    let Some(items) = arr else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|item| {
            let name = item.get("name")?.as_str()?.to_string();
            let (state, backoff_ms) = parse_service_state(item.get("state"));
            let restarts = item.get("restarts").and_then(Value::as_u64).unwrap_or(0) as u32;
            let heal_count = item
                .get("heal_count")
                .or_else(|| item.get("heals"))
                .and_then(Value::as_u64)
                .unwrap_or(restarts as u64) as u32;
            Some(ServiceView {
                name,
                state,
                backoff_ms,
                pid: item.get("pid").and_then(Value::as_u64).map(|v| v as u32),
                restarts,
                heal_count,
                wakes: item.get("wakes").and_then(Value::as_u64).unwrap_or(0) as u32,
                last_start_ms: item.get("last_start_ms").and_then(Value::as_u64),
                inflight: item.get("inflight").and_then(Value::as_u64).unwrap_or(0) as u32,
                container_name: item
                    .get("container_name")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                auto_heal: item.get("auto_heal").and_then(Value::as_bool),
                last_event_ms: item
                    .get("last_event_ms")
                    .or_else(|| item.get("last_event_at_ms"))
                    .and_then(Value::as_u64),
            })
        })
        .collect()
}

async fn query_daemon_overview(state: &AppState) -> DaemonOverview {
    let embedded = {
        let mut guard = state.embedded.lock().await;
        if let Some(ref em) = *guard
            && em.finished.load(Ordering::Acquire)
        {
            *guard = None;
        }
        guard.is_some()
    };

    let req = DaemonRequest::new(DaemonCommand::Status);
    match ipc::send_request(&state.endpoint, &req).await {
        Ok(resp) if resp.ok => DaemonOverview {
            connected: true,
            endpoint: resp
                .payload
                .get("endpoint")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| state.endpoint.display_string()),
            pid: resp
                .payload
                .get("pid")
                .and_then(Value::as_u64)
                .map(|v| v as u32),
            idem_db: resp
                .payload
                .get("idem_db")
                .and_then(Value::as_str)
                .map(str::to_string),
            embedded,
            services: parse_services(&resp.payload),
            error: None,
        },
        Ok(resp) => DaemonOverview {
            connected: false,
            endpoint: state.endpoint.display_string(),
            pid: None,
            idem_db: None,
            embedded,
            services: Vec::new(),
            error: resp.error.or_else(|| Some("Daemon returned an error".to_string())),
        },
        Err(err) => DaemonOverview {
            connected: false,
            endpoint: state.endpoint.display_string(),
            pid: None,
            idem_db: None,
            embedded,
            services: Vec::new(),
            error: Some(err.to_string()),
        },
    }
}

#[tauri::command]
async fn daemon_status(state: State<'_, AppState>) -> Result<DaemonOverview, String> {
    Ok(query_daemon_overview(&state).await)
}

#[tauri::command]
async fn daemon_start(state: State<'_, AppState>) -> Result<DaemonOverview, String> {
    let ping = DaemonRequest::new(DaemonCommand::Ping);
    if let Ok(resp) = ipc::send_request(&state.endpoint, &ping).await
        && resp.ok
    {
        return Ok(query_daemon_overview(&state).await);
    }

    {
        let mut guard = state.embedded.lock().await;
        if let Some(ref existing) = *guard
            && !existing.finished.load(Ordering::Acquire)
        {
            // Already starting up; drop lock and wait for IPC.
        } else {
            let (stop_tx, stop_rx) = watch::channel(false);
            let finished = std::sync::Arc::new(AtomicBool::new(false));
            let finished_flag = std::sync::Arc::clone(&finished);
            let cfg = DaemonConfig {
                endpoint: state.endpoint.clone(),
                idem_db_path: anylink_daemon::default_idem_db_path(),
                services: Vec::new(),
            };
            let handle = tauri::async_runtime::spawn(async move {
                let _ = run_daemon(cfg, Some(stop_rx)).await;
                finished_flag.store(true, Ordering::Release);
            });
            *guard = Some(EmbeddedDaemon {
                stop_tx,
                finished,
                handle,
            });
        }
    }

    for _ in 0..40 {
        if let Ok(resp) = ipc::send_request(&state.endpoint, &ping).await
            && resp.ok
        {
            return Ok(query_daemon_overview(&state).await);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    Err(format!(
        "Timed out waiting for daemon IPC at {}",
        state.endpoint.display_string()
    ))
}

#[tauri::command]
async fn daemon_stop(state: State<'_, AppState>) -> Result<DaemonOverview, String> {
    let stop_req = DaemonRequest::new(DaemonCommand::Stop);
    let _ = ipc::send_request(&state.endpoint, &stop_req).await;

    let embedded = state.embedded.lock().await.take();
    if let Some(em) = embedded {
        let _ = em.stop_tx.send(true);
        let _ = tokio::time::timeout(Duration::from_secs(3), em.handle).await;
    } else {
        for _ in 0..20 {
            let ping = DaemonRequest::new(DaemonCommand::Ping);
            if ipc::send_request(&state.endpoint, &ping).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    Ok(DaemonOverview {
        connected: false,
        endpoint: state.endpoint.display_string(),
        pid: None,
        idem_db: None,
        embedded: false,
        services: Vec::new(),
        error: None,
    })
}

#[tauri::command]
async fn daemon_wake(state: State<'_, AppState>, name: String) -> Result<DaemonOverview, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Service name cannot be empty.".to_string());
    }
    let req = DaemonRequest::new(DaemonCommand::Wake {
        name: trimmed.to_string(),
    });
    let resp = ipc::send_request(&state.endpoint, &req)
        .await
        .map_err(|e| format!("Failed to wake '{trimmed}': {e}"))?;
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| format!("Daemon rejected wake for '{trimmed}'")));
    }
    Ok(query_daemon_overview(&state).await)
}

#[tauri::command]
async fn daemon_drain(state: State<'_, AppState>, name: String) -> Result<DaemonOverview, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Service name cannot be empty.".to_string());
    }
    let req = DaemonRequest::new(DaemonCommand::Drain {
        name: trimmed.to_string(),
    });
    let resp = ipc::send_request(&state.endpoint, &req)
        .await
        .map_err(|e| format!("Failed to drain '{trimmed}': {e}"))?;
    if !resp.ok {
        return Err(resp
            .error
            .unwrap_or_else(|| format!("Daemon rejected drain for '{trimmed}'")));
    }
    Ok(query_daemon_overview(&state).await)
}

async fn query_docker_containers() -> Option<HashMap<String, (String, String)>> {
    let mut cmd = spawn::tokio_command("docker");
    cmd.args(["ps", "-a", "--format", "{{.Names}}\t{{.State}}\t{{.Status}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let output = tokio::time::timeout(Duration::from_secs(3), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8_lossy(&output.stdout);
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.splitn(3, '\t');
        let Some(name) = parts.next().map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let state = parts.next().unwrap_or("unknown").trim().to_string();
        let status = parts.next().unwrap_or("").trim().to_string();
        map.insert(name.to_string(), (state, status));
    }
    Some(map)
}

#[tauri::command]
async fn list_sandboxes_and_links() -> Result<RegistrySnapshot, String> {
    let canon_path = canonical_registry_path().map_err(|e| e.to_string())?;
    let exp_path = experimental_config_path().map_err(|e| e.to_string())?;
    let driver = get_platform_driver(None);
    let container_map = query_docker_containers().await;

    let mut warnings = Vec::new();
    let mut sandboxes = Vec::new();
    let mut wsl_links = Vec::new();
    let mut seen_wsl = std::collections::HashSet::new();

    match load_experimental_registry_at(&exp_path) {
        Ok(exp) => {
            for dm in &exp.docker_mappings {
                let health = driver.check_link_health(dm);
                let host_path = dm.effective_host_path().to_string();
                let is_symlink = if host_path.is_empty() {
                    false
                } else {
                    guard::is_symlink_or_junction(Path::new(&host_path))
                };
                let (container_state, container_detail) = match &container_map {
                    Some(map) => match map.get(&dm.container_name) {
                        Some((st, det)) => (st.clone(), Some(det.clone())),
                        None if dm.container_name.is_empty() => ("unknown".to_string(), None),
                        None => ("missing".to_string(), Some("Container not found".to_string())),
                    },
                    None => (
                        "docker_offline".to_string(),
                        Some("Docker engine unreachable".to_string()),
                    ),
                };
                sandboxes.push(SandboxEntry {
                    name: dm.name.clone(),
                    container_name: dm.container_name.clone(),
                    image: dm.image.clone(),
                    platform: dm
                        .platform
                        .clone()
                        .unwrap_or_else(|| driver.platform_name().to_string()),
                    mount_strategy: dm
                        .mount_strategy
                        .clone()
                        .or(health.mount_strategy)
                        .unwrap_or_else(|| "default".to_string()),
                    host_path,
                    mount_path: dm.mount_path.clone().or_else(|| dm.wsl_mount_path.clone()),
                    ssh_port: dm.ssh_port,
                    wsl_distro: dm.wsl_distro.clone(),
                    container_state,
                    container_detail,
                    link_healthy: health.healthy,
                    is_symlink,
                    created_at: dm.created_at.clone(),
                    source_file: exp_path.to_string_lossy().into_owned(),
                });
            }

            for wm in &exp.wsl_mappings {
                let key = wm.name.to_ascii_lowercase();
                seen_wsl.insert(key);
                let host_path = wm.effective_host_path().to_string();
                let p = Path::new(&host_path);
                let is_symlink = !host_path.is_empty() && guard::is_symlink_or_junction(p);
                let exists = !host_path.is_empty() && std::fs::symlink_metadata(p).is_ok();
                wsl_links.push(WslLinkEntry {
                    name: wm.name.clone(),
                    platform: wm
                        .platform
                        .clone()
                        .unwrap_or_else(|| driver.platform_name().to_string()),
                    host_path,
                    target_path: wm.wsl_path.clone(),
                    wsl_distro: wm.wsl_distro.clone(),
                    is_symlink,
                    exists,
                    created_at: wm.created_at.clone(),
                    source_file: exp_path.to_string_lossy().into_owned(),
                });
            }
        }
        Err(err) => warnings.push(format!("Experimental registry warning: {err}")),
    }

    match load_canonical_registry() {
        Ok(canon) => {
            for wm in &canon.mappings {
                let key = wm.name.to_ascii_lowercase();
                if seen_wsl.contains(&key) {
                    continue;
                }
                seen_wsl.insert(key);
                let host_path = wm.effective_host_path().to_string();
                let p = Path::new(&host_path);
                let is_symlink = !host_path.is_empty() && guard::is_symlink_or_junction(p);
                let exists = !host_path.is_empty() && std::fs::symlink_metadata(p).is_ok();
                wsl_links.push(WslLinkEntry {
                    name: wm.name.clone(),
                    platform: wm
                        .platform
                        .clone()
                        .unwrap_or_else(|| driver.platform_name().to_string()),
                    host_path,
                    target_path: wm.wsl_path.clone(),
                    wsl_distro: wm.wsl_distro.clone(),
                    is_symlink,
                    exists,
                    created_at: wm.created_at.clone(),
                    source_file: canon_path.to_string_lossy().into_owned(),
                });
            }
        }
        Err(err) => warnings.push(format!("Canonical registry warning: {err}")),
    }

    Ok(RegistrySnapshot {
        canonical_path: canon_path.to_string_lossy().into_owned(),
        experimental_path: exp_path.to_string_lossy().into_owned(),
        sandboxes,
        wsl_links,
        warnings,
    })
}

#[tauri::command]
async fn unlink_entry(kind: String, name: String) -> Result<UnlinkOutcome, String> {
    let target_name = name.trim();
    if target_name.is_empty() {
        return Err("Entry name cannot be empty.".to_string());
    }

    let exp_path = experimental_config_path().map_err(|e| e.to_string())?;
    match kind.as_str() {
        "docker" => {
            let mut exp = load_experimental_registry_at(&exp_path).map_err(|e| e.to_string())?;
            let idx = exp
                .docker_mappings
                .iter()
                .position(|m| m.name.eq_ignore_ascii_case(target_name))
                .ok_or_else(|| format!("Sandbox '{target_name}' not found in registry."))?;

            let host_path = exp.docker_mappings[idx].effective_host_path().to_string();
            let path_removed = if host_path.is_empty() {
                false
            } else {
                guard::safe_remove_symlink(Path::new(&host_path)).map_err(|e| e.to_string())?
            };

            exp.docker_mappings.remove(idx);
            atomic_write_json(&exp_path, &exp).map_err(|e| e.to_string())?;

            let message = if path_removed {
                format!("Safely removed symlink/junction at {host_path} and unregistered '{target_name}'.")
            } else {
                format!("Link path was absent; removed registry entry '{target_name}'.")
            };
            Ok(UnlinkOutcome {
                name: target_name.to_string(),
                kind,
                path_removed,
                path: host_path,
                message,
            })
        }
        "wsl" => {
            let mut canon = load_canonical_registry().map_err(|e| e.to_string())?;
            let mut exp = load_experimental_registry_at(&exp_path).map_err(|e| e.to_string())?;

            let canon_idx = canon
                .mappings
                .iter()
                .position(|m| m.name.eq_ignore_ascii_case(target_name));
            let exp_idx = exp
                .wsl_mappings
                .iter()
                .position(|m| m.name.eq_ignore_ascii_case(target_name));

            if canon_idx.is_none() && exp_idx.is_none() {
                return Err(format!("Link '{target_name}' not found in registry."));
            }

            let host_path = exp_idx
                .map(|i| exp.wsl_mappings[i].effective_host_path().to_string())
                .or_else(|| canon_idx.map(|i| canon.mappings[i].effective_host_path().to_string()))
                .unwrap_or_default();

            let path_removed = if host_path.is_empty() {
                false
            } else {
                guard::safe_remove_symlink(Path::new(&host_path)).map_err(|e| e.to_string())?
            };

            if let Some(i) = exp_idx {
                exp.wsl_mappings.remove(i);
                atomic_write_json(&exp_path, &exp).map_err(|e| e.to_string())?;
            }
            if let Some(i) = canon_idx {
                canon.mappings.remove(i);
                save_canonical_registry(&canon).map_err(|e| e.to_string())?;
            }

            let message = if path_removed {
                format!("Safely removed symlink/junction at {host_path} and unregistered '{target_name}'.")
            } else {
                format!("Link path was absent; removed registry entry '{target_name}'.")
            };
            Ok(UnlinkOutcome {
                name: target_name.to_string(),
                kind,
                path_removed,
                path: host_path,
                message,
            })
        }
        other => Err(format!("Unsupported unlink kind '{other}'.")),
    }
}

fn check_symlink_permission() -> (bool, String) {
    let probe_dir = std::env::temp_dir().join(format!(
        "anylink-gui-symlink-probe-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let target = probe_dir.join("target");
    let link = probe_dir.join("link");
    let _ = std::fs::remove_dir_all(&probe_dir);
    if let Err(e) = std::fs::create_dir_all(&target) {
        return (false, format!("Could not create temp probe dir: {e}"));
    }

    #[cfg(windows)]
    let res = std::os::windows::fs::symlink_dir(&target, &link);
    #[cfg(unix)]
    let res = std::os::unix::fs::symlink(&target, &link);

    let outcome = match res {
        Ok(()) => {
            let _ = guard::safe_remove_symlink(&link);
            (true, "Directory symlinks can be created without elevation.".to_string())
        }
        Err(e) => (
            false,
            format!("Symlink probe failed ({e}). On Windows enable Developer Mode."),
        ),
    };
    let _ = std::fs::remove_dir_all(&probe_dir);
    outcome
}

async fn check_docker_server_version() -> Result<String, String> {
    let mut cmd = spawn::tokio_command("docker");
    cmd.args(["info", "--format", "{{.ServerVersion}}"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let output = tokio::time::timeout(Duration::from_secs(3), cmd.output())
        .await
        .map_err(|_| "Docker API timed out after 3s".to_string())?
        .map_err(|e| format!("Failed to invoke docker CLI: {e}"))?;

    if output.status.success() {
        let ver = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if ver.is_empty() {
            Ok("reachable".to_string())
        } else {
            Ok(ver)
        }
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        if stderr.is_empty() {
            Err("Docker daemon is unreachable".to_string())
        } else {
            Err(stderr)
        }
    }
}

fn dir_writable(path_res: anylink_core::Result<PathBuf>) -> (bool, String) {
    match path_res {
        Ok(dir) => match std::fs::create_dir_all(&dir) {
            Ok(()) => (true, dir.to_string_lossy().into_owned()),
            Err(e) => (false, format!("{} ({e})", dir.display())),
        },
        Err(e) => (false, e.to_string()),
    }
}

#[tauri::command]
async fn run_doctor(state: State<'_, AppState>) -> Result<DoctorReport, String> {
    let driver = get_platform_driver(None);
    let runtime = driver.detect_runtime();
    let mut checks = Vec::new();

    // 1. Platform & mount strategy
    let mut plat_details = vec![
        format!("OS: {}", runtime.platform),
        format!("Mount strategy: {}", runtime.mount_strategy),
        format!("Docker CLI on PATH: {}", runtime.has_docker),
    ];
    if let Some(has_wsl) = runtime.has_wsl {
        plat_details.push(format!("WSL 2 present: {has_wsl}"));
    }
    if let Some(has_orb) = runtime.has_orbstack {
        plat_details.push(format!("OrbStack present: {has_orb}"));
    }
    if let Some(has_fuse) = runtime.has_fuse {
        plat_details.push(format!("FUSE available: {has_fuse}"));
    }
    if let Some(has_sshfs) = runtime.has_sshfs {
        plat_details.push(format!("SSHFS available: {has_sshfs}"));
    }
    if !runtime.wsl_distros.is_empty() {
        plat_details.push(format!("WSL distros: {}", runtime.wsl_distros.join(", ")));
    }
    checks.push(DoctorCheck {
        id: "platform".to_string(),
        title: "Platform & Strategy".to_string(),
        status: "healthy".to_string(),
        summary: format!("{} · {}", runtime.platform, runtime.mount_strategy),
        details: plat_details,
    });

    // 2. Docker Engine reachability
    let docker_ok = match check_docker_server_version().await {
        Ok(ver) => {
            checks.push(DoctorCheck {
                id: "docker".to_string(),
                title: "Docker Engine".to_string(),
                status: "healthy".to_string(),
                summary: format!("Connected (v{ver})"),
                details: vec![
                    format!("CLI detected: {}", runtime.has_docker),
                    format!("Server version: {ver}"),
                ],
            });
            true
        }
        Err(err) => {
            checks.push(DoctorCheck {
                id: "docker".to_string(),
                title: "Docker Engine".to_string(),
                status: "error".to_string(),
                summary: "Unreachable".to_string(),
                details: vec![err],
            });
            false
        }
    };

    // 3. Drive validation (fixed local drive vs DRIVE_REMOTE/UNC)
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let drive_ok = match guard::validate_drive_fixed(&cwd) {
        Ok(dt) => {
            checks.push(DoctorCheck {
                id: "drive".to_string(),
                title: "Storage Drive".to_string(),
                status: "healthy".to_string(),
                summary: format!("{dt:?}"),
                details: vec![
                    format!("Working directory: {}", cwd.display()),
                    "Passed non-remote fixed-drive check.".to_string(),
                ],
            });
            true
        }
        Err(err) => {
            checks.push(DoctorCheck {
                id: "drive".to_string(),
                title: "Storage Drive".to_string(),
                status: "warn".to_string(),
                summary: "Remote / Restricted".to_string(),
                details: vec![format!("Path: {}", cwd.display()), err.to_string()],
            });
            false
        }
    };

    // 4. Symlink / junction permissions
    let (sym_ok, sym_detail) = check_symlink_permission();
    checks.push(DoctorCheck {
        id: "symlinks".to_string(),
        title: "Symlink Permissions".to_string(),
        status: if sym_ok { "healthy" } else { "warn" }.to_string(),
        summary: if sym_ok { "Capable" } else { "Restricted" }.to_string(),
        details: vec![sym_detail],
    });

    // 5. Registry directories writable
    let (canon_ok, canon_info) = dir_writable(canonical_config_dir());
    let (exp_ok, exp_info) = dir_writable(experimental_config_dir());
    let dirs_ok = canon_ok && exp_ok;
    checks.push(DoctorCheck {
        id: "registries".to_string(),
        title: "Registry Storage".to_string(),
        status: if dirs_ok { "healthy" } else { "error" }.to_string(),
        summary: if dirs_ok { "Writable" } else { "Check failed" }.to_string(),
        details: vec![
            format!(
                "Canonical: {} ({})",
                canon_info,
                if canon_ok { "ok" } else { "error" }
            ),
            format!(
                "Experimental: {} ({})",
                exp_info,
                if exp_ok { "ok" } else { "error" }
            ),
        ],
    });

    // 6. Managed workspaces & mounts directories
    let (ws_ok, ws_info) = dir_writable(managed_workspaces_dir());
    let (mt_ok, mt_info) = dir_writable(mounts_dir());
    checks.push(DoctorCheck {
        id: "workspaces".to_string(),
        title: "Workspaces & Mounts".to_string(),
        status: if ws_ok && mt_ok { "healthy" } else { "warn" }.to_string(),
        summary: if ws_ok && mt_ok {
            "Ready"
        } else {
            "Partially available"
        }
        .to_string(),
        details: vec![
            format!("Workspaces: {ws_info}"),
            format!("Mounts: {mt_info}"),
        ],
    });

    // 7. Daemon IPC status
    let daemon_ping = ipc::send_request(&state.endpoint, &DaemonRequest::new(DaemonCommand::Ping))
        .await
        .map(|r| r.ok)
        .unwrap_or(false);
    checks.push(DoctorCheck {
        id: "daemon".to_string(),
        title: "AnyLink Daemon IPC".to_string(),
        status: if daemon_ping { "healthy" } else { "warn" }.to_string(),
        summary: if daemon_ping { "Running" } else { "Stopped" }.to_string(),
        details: vec![format!("Endpoint: {}", state.endpoint.display_string())],
    });

    let overall = if docker_ok && drive_ok && dirs_ok {
        "healthy"
    } else {
        "degraded"
    };

    Ok(DoctorReport {
        status: overall.to_string(),
        version: env!("CARGO_PKG_VERSION").to_string(),
        platform: runtime.platform,
        mount_strategy: runtime.mount_strategy,
        checked_at_ms: now_epoch_ms(),
        checks,
    })
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::new())
        .invoke_handler(tauri::generate_handler![
            daemon_status,
            daemon_start,
            daemon_stop,
            daemon_wake,
            daemon_drain,
            list_sandboxes_and_links,
            unlink_entry,
            run_doctor,
        ])
        .run(tauri::generate_context!())
        .expect("error while running AnyLink Desktop");
}
