//! `anylink mesh` subcommand handlers powered by `anylink-mesh` and `anylink-docker`.

use std::path::PathBuf;
use std::sync::Arc;

use anylink_docker::BollardClient;
use anylink_mesh::{
    BenchmarkOptions, MeshOrchestrator, find_mesh_file, load_topology, run_benchmark,
};
use serde_json::json;

use crate::MeshAction;
use crate::daemon_cmd;
use crate::idem::{self, GuardOutcome};

fn print_err(json_mode: bool, msg: &str) {
    if json_mode {
        println!("{}", json!({ "status": "error", "message": msg }));
    } else {
        eprintln!("[ERROR] {msg}");
    }
}

fn connect_orchestrator() -> anyhow::Result<MeshOrchestrator> {
    let client = BollardClient::connect_default()?;
    Ok(MeshOrchestrator::new(Arc::new(client)))
}

fn default_benchmark_output(mesh_file: &std::path::Path, explicit: Option<PathBuf>) -> PathBuf {
    if let Some(out) = explicit {
        return out;
    }
    mesh_file
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("BENCHMARK_REPORT.json")
}

pub async fn handle_mesh(action: MeshAction) -> i32 {
    match action {
        MeshAction::Up {
            file,
            detach: _,
            json,
            idempotency_key,
        } => {
            let mesh_file = match find_mesh_file(file.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let payload = format!("mesh:up:{}", mesh_file.display());
            match idem::begin(idempotency_key.as_deref(), "mesh_up", &payload).await {
                Ok(GuardOutcome::Proceed) => {}
                Ok(GuardOutcome::Replayed(cached)) => {
                    if json {
                        println!("{cached}");
                    } else {
                        println!("[IDEMPOTENT REPLAY] {cached}");
                    }
                    return 0;
                }
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            }

            let orch = match connect_orchestrator() {
                Ok(o) => o,
                Err(e) => {
                    let msg = e.to_string();
                    let err_json = json!({ "status": "error", "message": msg }).to_string();
                    idem::fail(idempotency_key.as_deref(), "mesh_up", &err_json).await;
                    print_err(json, &msg);
                    return 1;
                }
            };

            match orch.up(&mesh_file).await {
                Ok(report) => {
                    for (svc, cname) in &report.containers {
                        let reg_name = format!("{}:{svc}", report.mesh);
                        daemon_cmd::notify_register_service(&reg_name, cname, true, None).await;
                    }
                    let rendered = serde_json::to_string_pretty(&report).unwrap_or_default();
                    idem::complete(idempotency_key.as_deref(), "mesh_up", &rendered).await;
                    if json {
                        println!("{rendered}");
                    } else {
                        println!(
                            "[SUCCESS] Mesh '{}' is UP in {:.2}s",
                            report.mesh, report.duration_seconds
                        );
                        println!("  Network: {}", report.network);
                        println!("  Volumes: {}", report.volumes.join(", "));
                        println!("  Services:");
                        for (svc, cname) in &report.containers {
                            println!("    - {svc}: {cname}");
                        }
                    }
                    0
                }
                Err(e) => {
                    let msg = e.to_string();
                    let err_json = json!({ "status": "error", "message": msg }).to_string();
                    idem::fail(idempotency_key.as_deref(), "mesh_up", &err_json).await;
                    print_err(json, &msg);
                    1
                }
            }
        }
        MeshAction::Down {
            file,
            keep_volumes,
            json,
            idempotency_key,
        } => {
            let mesh_file = match find_mesh_file(file.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let payload = format!("mesh:down:{}:keep={keep_volumes}", mesh_file.display());
            match idem::begin(idempotency_key.as_deref(), "mesh_down", &payload).await {
                Ok(GuardOutcome::Proceed) => {}
                Ok(GuardOutcome::Replayed(cached)) => {
                    if json {
                        println!("{cached}");
                    } else {
                        println!("[IDEMPOTENT REPLAY] {cached}");
                    }
                    return 0;
                }
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            }

            let orch = match connect_orchestrator() {
                Ok(o) => o,
                Err(e) => {
                    let msg = e.to_string();
                    let err_json = json!({ "status": "error", "message": msg }).to_string();
                    idem::fail(idempotency_key.as_deref(), "mesh_down", &err_json).await;
                    print_err(json, &msg);
                    return 1;
                }
            };

            let topology_services: Vec<String> = load_topology(&mesh_file)
                .map(|t| {
                    let mesh_name = t.resolved_mesh_name();
                    t.services
                        .keys()
                        .map(|svc| format!("{mesh_name}:{svc}"))
                        .collect()
                })
                .unwrap_or_default();

            match orch.down(&mesh_file, keep_volumes).await {
                Ok(report) => {
                    for reg_name in &topology_services {
                        daemon_cmd::notify_unregister_service(reg_name).await;
                    }
                    let rendered = serde_json::to_string_pretty(&report).unwrap_or_default();
                    idem::complete(idempotency_key.as_deref(), "mesh_down", &rendered).await;
                    if json {
                        println!("{rendered}");
                    } else {
                        println!("[SUCCESS] Mesh '{}' torn down cleanly.", report.mesh);
                        if !report.removed_containers.is_empty() {
                            println!(
                                "  Removed containers: {}",
                                report.removed_containers.join(", ")
                            );
                        }
                        if !report.removed_volumes.is_empty() {
                            println!("  Removed volumes: {}", report.removed_volumes.join(", "));
                        }
                        if !report.removed_networks.is_empty() {
                            println!("  Removed networks: {}", report.removed_networks.join(", "));
                        }
                    }
                    0
                }
                Err(e) => {
                    let msg = e.to_string();
                    let err_json = json!({ "status": "error", "message": msg }).to_string();
                    idem::fail(idempotency_key.as_deref(), "mesh_down", &err_json).await;
                    print_err(json, &msg);
                    1
                }
            }
        }
        MeshAction::Exec {
            service,
            file,
            user,
            workdir,
            json,
            cmd,
        } => {
            let mesh_file = match find_mesh_file(file.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let orch = match connect_orchestrator() {
                Ok(o) => o,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };

            match orch.exec(&mesh_file, &service, cmd, user, workdir).await {
                Ok(report) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        );
                    } else {
                        if !report.stdout.is_empty() {
                            print!("{}", report.stdout);
                        }
                        if !report.stderr.is_empty() {
                            eprint!("{}", report.stderr);
                        }
                    }
                    report.exit_code as i32
                }
                Err(e) => {
                    print_err(json, &e.to_string());
                    1
                }
            }
        }
        MeshAction::Status { file, json } => {
            let mesh_file = match find_mesh_file(file.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let orch = match connect_orchestrator() {
                Ok(o) => o,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };

            match orch.status(&mesh_file).await {
                Ok(report) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "Mesh: {} (Network: {}, Status: {})",
                            report.mesh,
                            report.network.as_deref().unwrap_or("none"),
                            if report.healthy {
                                "HEALTHY"
                            } else {
                                "DEGRADED"
                            }
                        );
                        for (svc, s) in &report.services {
                            let state = if s.running {
                                "RUNNING".to_string()
                            } else {
                                format!("STOPPED ({})", s.status)
                            };
                            println!(
                                "  - {svc} ({}): {state} IP: {}",
                                s.container,
                                s.ip_address.as_deref().unwrap_or("")
                            );
                        }
                    }
                    if report.healthy { 0 } else { 1 }
                }
                Err(e) => {
                    print_err(json, &e.to_string());
                    1
                }
            }
        }
        MeshAction::Heal {
            file,
            service,
            json,
        } => {
            let mesh_file = match find_mesh_file(file.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let orch = match connect_orchestrator() {
                Ok(o) => o,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };

            match orch.heal(&mesh_file, service.as_deref()).await {
                Ok(report) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        );
                    } else {
                        let actions = if report.healed.is_empty() {
                            "None (all healthy)".to_string()
                        } else {
                            report.healed.join(", ")
                        };
                        println!("[HEAL] Completed. Actions taken: {actions}");
                    }
                    0
                }
                Err(e) => {
                    print_err(json, &e.to_string());
                    1
                }
            }
        }
        MeshAction::Benchmark {
            file,
            output,
            quick,
            json,
        } => {
            let mesh_file = match find_mesh_file(file.as_deref()) {
                Ok(p) => p,
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };
            let out_file = default_benchmark_output(&mesh_file, output);
            let client = match BollardClient::connect_default() {
                Ok(c) => Arc::new(c),
                Err(e) => {
                    print_err(json, &e.to_string());
                    return 1;
                }
            };

            match run_benchmark(client, &mesh_file, &out_file, BenchmarkOptions { quick }).await {
                Ok(report) => {
                    if json {
                        println!(
                            "{}",
                            serde_json::to_string_pretty(&report).unwrap_or_default()
                        );
                    } else {
                        println!(
                            "[BENCHMARK] Status: {} ({}/{} criteria passed, {:.2}s) -> {}",
                            report.status,
                            report.summary.passed_criteria,
                            report.summary.total_criteria,
                            report.execution_duration_seconds,
                            out_file.display()
                        );
                    }
                    if report.status.eq_ignore_ascii_case("PASSED")
                        || report.status.eq_ignore_ascii_case("PASS")
                    {
                        0
                    } else {
                        1
                    }
                }
                Err(e) => {
                    print_err(json, &e.to_string());
                    1
                }
            }
        }
    }
}
