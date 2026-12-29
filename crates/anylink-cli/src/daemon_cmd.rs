//! `anylink daemon` and `anylink doctor` subcommand handlers.

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anylink_core::guard;
use anylink_core::platform::get_platform_driver;
use anylink_core::registry;
use anylink_core::spawn;
use anylink_daemon::{DaemonCommand, DaemonConfig, DaemonRequest, IpcEndpoint, ipc, run_daemon};
use anylink_docker::{BollardClient, DockerBackend};
use serde_json::json;

use crate::DaemonAction;

fn resolve_endpoint(explicit: Option<String>) -> IpcEndpoint {
    match explicit {
        Some(raw) => IpcEndpoint::from_override(&raw),
        None => ipc::default_endpoint(),
    }
}

/// Best-effort IPC notification registering a Docker container with a running
/// local daemon. Never fails or blocks the caller if the daemon is stopped.
pub async fn notify_register_service(
    name: &str,
    container_name: &str,
    auto_heal: bool,
    idle_timeout_secs: Option<u64>,
) {
    let ep = ipc::default_endpoint();
    let req = DaemonRequest::new(DaemonCommand::RegisterService {
        name: name.to_string(),
        container_name: container_name.to_string(),
        auto_heal,
        idle_timeout_secs,
    });
    if let Err(e) =
        tokio::time::timeout(Duration::from_millis(500), ipc::send_request(&ep, &req)).await
    {
        tracing::debug!(service = %name, error = %e, "daemon not reachable for RegisterService");
    }
}

/// Best-effort IPC notification unregistering a Docker service from a running
/// local daemon. Never fails or blocks the caller if the daemon is stopped.
pub async fn notify_unregister_service(name: &str) {
    let ep = ipc::default_endpoint();
    let req = DaemonRequest::new(DaemonCommand::UnregisterService {
        name: name.to_string(),
    });
    if let Err(e) =
        tokio::time::timeout(Duration::from_millis(500), ipc::send_request(&ep, &req)).await
    {
        tracing::debug!(service = %name, error = %e, "daemon not reachable for UnregisterService");
    }
}

async fn send_daemon_op(
    endpoint: Option<String>,
    cmd: DaemonCommand,
    json: bool,
    label: &str,
) -> i32 {
    let ep = resolve_endpoint(endpoint);
    let req = DaemonRequest::new(cmd);
    match ipc::send_request(&ep, &req).await {
        Ok(resp) if resp.ok => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&resp.payload).unwrap_or_default()
                );
            } else {
                println!("[SUCCESS] {label}");
            }
            0
        }
        Ok(resp) => {
            let msg = resp.error.unwrap_or_else(|| "daemon error".into());
            if json {
                println!("{}", json!({ "status": "error", "message": msg }));
            } else {
                eprintln!("[ERROR] {msg}");
            }
            1
        }
        Err(e) => {
            if json {
                println!(
                    "{}",
                    json!({
                        "status": "error",
                        "endpoint": ep.display_string(),
                        "message": e.to_string(),
                    })
                );
            } else {
                eprintln!(
                    "[ERROR] Could not reach daemon ({}): {e}",
                    ep.display_string()
                );
            }
            1
        }
    }
}

pub async fn handle_daemon(action: DaemonAction) -> i32 {
    match action {
        DaemonAction::Start {
            foreground,
            endpoint,
            db,
            json,
        } => {
            let ep = resolve_endpoint(endpoint);
            let db_path = db.unwrap_or_else(anylink_daemon::default_idem_db_path);

            if foreground {
                let (stop_tx, stop_rx) = tokio::sync::watch::channel(false);
                tokio::spawn(async move {
                    let _ = tokio::signal::ctrl_c().await;
                    let _ = stop_tx.send(true);
                });
                let cfg = DaemonConfig {
                    endpoint: ep,
                    idem_db_path: db_path,
                    services: Vec::new(),
                };
                match run_daemon(cfg, Some(stop_rx)).await {
                    Ok(()) => 0,
                    Err(e) => {
                        if json {
                            println!("{}", json!({ "status": "error", "message": e.to_string() }));
                        } else {
                            eprintln!("[ERROR] Daemon failed: {e}");
                        }
                        1
                    }
                }
            } else {
                // Already running?
                let ping = DaemonRequest::new(DaemonCommand::Ping);
                if let Ok(resp) = ipc::send_request(&ep, &ping).await
                    && resp.ok
                {
                    let out = json!({
                        "status": "already_running",
                        "endpoint": ep.display_string(),
                        "payload": resp.payload,
                    });
                    if json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    } else {
                        println!("Daemon already running at {}", ep.display_string());
                    }
                    return 0;
                }

                let exe = match std::env::current_exe() {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("[ERROR] Could not resolve current executable: {e}");
                        return 1;
                    }
                };
                let mut cmd = spawn::command(exe);
                cmd.args([
                    "daemon",
                    "start",
                    "--foreground",
                    "--endpoint",
                    &ep.display_string(),
                    "--db",
                    &db_path.to_string_lossy(),
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());

                if let Err(e) = cmd.spawn() {
                    if json {
                        println!("{}", json!({ "status": "error", "message": e.to_string() }));
                    } else {
                        eprintln!("[ERROR] Failed to spawn daemon: {e}");
                    }
                    return 1;
                }

                // Wait briefly for the IPC endpoint to accept Ping.
                let mut ready = false;
                let mut ping_payload = serde_json::Value::Null;
                for _ in 0..40 {
                    if let Ok(resp) = ipc::send_request(&ep, &ping).await
                        && resp.ok
                    {
                        ready = true;
                        ping_payload = resp.payload;
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }

                if ready {
                    let out = json!({
                        "status": "started",
                        "endpoint": ep.display_string(),
                        "db": db_path.to_string_lossy(),
                        "payload": ping_payload,
                    });
                    if json {
                        println!("{}", serde_json::to_string_pretty(&out).unwrap_or_default());
                    } else {
                        println!("[SUCCESS] Daemon started at {}", ep.display_string());
                    }
                    0
                } else {
                    let msg = format!("Daemon did not become ready at {}", ep.display_string());
                    if json {
                        println!("{}", json!({ "status": "error", "message": msg }));
                    } else {
                        eprintln!("[ERROR] {msg}");
                    }
                    1
                }
            }
        }
        DaemonAction::Stop { endpoint, json } => {
            let ep = resolve_endpoint(endpoint);
            let req = DaemonRequest::new(DaemonCommand::Stop);
            match ipc::send_request(&ep, &req).await {
                Ok(resp) if resp.ok => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "status": "stopping",
                                "endpoint": ep.display_string(),
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!("[SUCCESS] Daemon stopping ({})", ep.display_string());
                    }
                    0
                }
                Ok(resp) => {
                    let msg = resp.error.unwrap_or_else(|| "daemon refused stop".into());
                    if json {
                        println!("{}", json!({ "status": "error", "message": msg }));
                    } else {
                        eprintln!("[ERROR] {msg}");
                    }
                    1
                }
                Err(e) => {
                    if json {
                        println!(
                            "{}",
                            json!({
                                "status": "not_running",
                                "endpoint": ep.display_string(),
                                "message": e.to_string(),
                            })
                        );
                    } else {
                        println!("Daemon is not running ({})", ep.display_string());
                    }
                    0
                }
            }
        }
        DaemonAction::Status { endpoint, json } => {
            let ep = resolve_endpoint(endpoint);
            let req = DaemonRequest::new(DaemonCommand::Status);
            match ipc::send_request(&ep, &req).await {
                Ok(resp) if resp.ok => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&resp.payload).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Daemon RUNNING at {} (pid={}, docker={}, total_heals={})",
                            ep.display_string(),
                            resp.payload
                                .get("pid")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                            resp.payload
                                .get("docker_connected")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false),
                            resp.payload
                                .get("total_heals")
                                .and_then(|v| v.as_u64())
                                .unwrap_or(0),
                        );
                        if let Some(ds) = resp
                            .payload
                            .get("docker_services")
                            .and_then(|v| v.as_array())
                            && !ds.is_empty()
                        {
                            println!("  Docker Services ({}):", ds.len());
                            for s in ds {
                                let name = s.get("name").and_then(|v| v.as_str()).unwrap_or("");
                                let cname = s
                                    .get("container_name")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("");
                                let state = s
                                    .get("state")
                                    .and_then(|v| v.get("kind"))
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown");
                                let heals = s.get("heals").and_then(|v| v.as_u64()).unwrap_or(0);
                                println!("    - {name} ({cname}): {state} heals={heals}");
                            }
                        }
                    }
                    0
                }
                Ok(resp) => {
                    let msg = resp.error.unwrap_or_else(|| "daemon error".into());
                    if json {
                        println!("{}", json!({ "status": "error", "message": msg }));
                    } else {
                        eprintln!("[ERROR] {msg}");
                    }
                    1
                }
                Err(_) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&json!({
                                "running": false,
                                "endpoint": ep.display_string(),
                            }))
                            .unwrap_or_default()
                        );
                    } else {
                        println!("Daemon STOPPED ({})", ep.display_string());
                    }
                    1
                }
            }
        }
        DaemonAction::Register {
            name,
            container,
            auto_heal,
            idle_timeout_secs,
            endpoint,
            json,
        } => {
            let label = format!("Registered '{name}' -> container '{container}'");
            send_daemon_op(
                endpoint,
                DaemonCommand::RegisterService {
                    name,
                    container_name: container,
                    auto_heal,
                    idle_timeout_secs,
                },
                json,
                &label,
            )
            .await
        }
        DaemonAction::Unregister {
            name,
            endpoint,
            json,
        } => {
            let label = format!("Unregistered '{name}'");
            send_daemon_op(
                endpoint,
                DaemonCommand::UnregisterService { name },
                json,
                &label,
            )
            .await
        }
        DaemonAction::Wake {
            name,
            endpoint,
            json,
        } => {
            let label = format!("Woke service '{name}'");
            send_daemon_op(endpoint, DaemonCommand::Wake { name }, json, &label).await
        }
        DaemonAction::Drain {
            name,
            endpoint,
            json,
        } => {
            let label = format!("Drained service '{name}'");
            send_daemon_op(endpoint, DaemonCommand::Drain { name }, json, &label).await
        }
    }
}

pub async fn handle_doctor(json_out: bool) -> i32 {
    let driver = get_platform_driver(None);
    let runtime = driver.detect_runtime();

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let drive_check = guard::validate_drive_fixed(&cwd);
    let drive_ok = drive_check.is_ok();
    let drive_detail = match drive_check {
        Ok(dt) => format!("{dt:?}"),
        Err(e) => e.to_string(),
    };

    let (docker_ok, docker_info, docker_error) = match BollardClient::connect_default() {
        Ok(client) => match tokio::time::timeout(Duration::from_secs(3), client.info()).await {
            Ok(Ok(info)) => (true, Some(info), None),
            Ok(Err(e)) => (false, None, Some(e.to_string())),
            Err(_) => (
                false,
                None,
                Some("Docker API timed out after 3s".to_string()),
            ),
        },
        Err(e) => (false, None, Some(e.to_string())),
    };

    let config_dir_ok = registry::canonical_config_dir()
        .map(|d| std::fs::create_dir_all(&d).is_ok())
        .unwrap_or(false);
    let exp_dir_ok = registry::experimental_config_dir()
        .map(|d| std::fs::create_dir_all(&d).is_ok())
        .unwrap_or(false);

    let endpoint = ipc::default_endpoint();
    let daemon_running = ipc::send_request(&endpoint, &DaemonRequest::new(DaemonCommand::Ping))
        .await
        .map(|r| r.ok)
        .unwrap_or(false);

    let symlink_capable = check_symlink_permission();

    let report = json!({
        "status": if docker_ok && drive_ok && config_dir_ok { "healthy" } else { "degraded" },
        "version": env!("CARGO_PKG_VERSION"),
        "platform": runtime.platform,
        "mount_strategy": runtime.mount_strategy,
        "docker": {
            "reachable": docker_ok,
            "cli_on_path": runtime.has_docker,
            "info": docker_info,
            "error": docker_error,
        },
        "runtime": runtime,
        "drive": {
            "cwd": cwd.to_string_lossy(),
            "fixed_local": drive_ok,
            "detail": drive_detail,
        },
        "permissions": {
            "canonical_config_writable": config_dir_ok,
            "experimental_config_writable": exp_dir_ok,
            "symlink_capable": symlink_capable,
        },
        "daemon": {
            "running": daemon_running,
            "endpoint": endpoint.display_string(),
        }
    });

    if json_out {
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
    } else {
        println!("AnyLink Doctor (v{})", env!("CARGO_PKG_VERSION"));
        println!(
            "  Platform / Strategy : {} / {}",
            runtime.platform, runtime.mount_strategy
        );
        println!(
            "  Docker Engine       : {}",
            if docker_ok { "OK" } else { "UNREACHABLE" }
        );
        if let Some(ref e) = docker_error {
            println!("    Detail            : {e}");
        }
        if let Some(has_wsl) = runtime.has_wsl {
            println!(
                "  WSL 2               : {} (distros: {})",
                if has_wsl { "present" } else { "missing" },
                runtime.wsl_distros.join(", ")
            );
        }
        if let Some(has_orb) = runtime.has_orbstack {
            println!(
                "  OrbStack            : {}",
                if has_orb { "present" } else { "no" }
            );
        }
        if let Some(has_fuse) = runtime.has_fuse {
            println!(
                "  FUSE (/dev/fuse)    : {}",
                if has_fuse { "accessible" } else { "no" }
            );
        }
        println!(
            "  Drive Check (cwd)   : {} ({})",
            if drive_ok { "OK" } else { "WARN" },
            cwd.display()
        );
        println!(
            "  Permissions         : config={} symlink={}",
            config_dir_ok, symlink_capable
        );
        println!(
            "  Daemon              : {} ({})",
            if daemon_running { "RUNNING" } else { "STOPPED" },
            endpoint.display_string()
        );
    }

    0
}

fn check_symlink_permission() -> bool {
    let probe_dir =
        std::env::temp_dir().join(format!("anylink-doctor-symlink-{}", std::process::id()));
    let target = probe_dir.join("target");
    let link = probe_dir.join("link");
    let _ = std::fs::remove_dir_all(&probe_dir);
    if std::fs::create_dir_all(&target).is_err() {
        return false;
    }
    #[cfg(windows)]
    let ok = std::os::windows::fs::symlink_dir(&target, &link).is_ok();
    #[cfg(unix)]
    let ok = std::os::unix::fs::symlink(&target, &link).is_ok();
    if ok {
        let _ = guard::safe_remove_symlink(&link);
    }
    let _ = std::fs::remove_dir_all(&probe_dir);
    ok
}
