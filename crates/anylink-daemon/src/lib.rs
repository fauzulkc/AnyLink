//! AnyLink local daemon: event-driven supervisor, owner-only local IPC, and
//! SQLite WAL idempotency deduplication store.

pub mod idem;
pub mod ipc;
pub mod supervisor;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;

pub use idem::{IdemDecision, IdemState, IdemStore};
pub use ipc::{DaemonCommand, DaemonRequest, DaemonResponse, IpcEndpoint};
pub use supervisor::{
    Backoff, HeartbeatHealth, HeartbeatTracker, IdleRule, Lifetime, ServiceSpec, ServiceStatus,
    State, Supervisor, should_sleep,
};

/// Default location for the daemon SQLite idempotency database.
pub fn default_idem_db_path() -> PathBuf {
    anylink_core::registry::canonical_config_dir()
        .unwrap_or_else(|_| std::env::temp_dir().join("anylink"))
        .join("daemon_idem.sqlite3")
}

/// Configuration for starting the local AnyLink daemon.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub endpoint: IpcEndpoint,
    pub idem_db_path: PathBuf,
    pub services: Vec<ServiceSpec>,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            endpoint: ipc::default_endpoint(),
            idem_db_path: default_idem_db_path(),
            services: Vec::new(),
        }
    }
}

/// Serialized status snapshot returned over IPC for `DaemonCommand::Status`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatusSnapshot {
    pub running: bool,
    pub pid: u32,
    pub endpoint: String,
    pub services: Vec<ServiceStatus>,
    pub idem_db: String,
}

/// Shared runtime state held by the daemon IPC server.
pub struct DaemonState {
    pub endpoint: IpcEndpoint,
    pub supervisor: Supervisor,
    pub idem: IdemStore,
    pub idem_db_path: PathBuf,
    stop_tx: watch::Sender<bool>,
}

impl DaemonState {
    /// Initializes daemon state and starts any configured supervised services.
    pub fn start(config: DaemonConfig) -> Result<(Arc<Self>, watch::Receiver<bool>)> {
        let idem = IdemStore::open(&config.idem_db_path)?;
        let supervisor = Supervisor::start(config.services);
        let (stop_tx, stop_rx) = watch::channel(false);
        let state = Arc::new(Self {
            endpoint: config.endpoint,
            supervisor,
            idem,
            idem_db_path: config.idem_db_path,
            stop_tx,
        });
        Ok((state, stop_rx))
    }

    /// Triggers graceful daemon shutdown.
    pub fn request_stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    /// Dispatches a single IPC request against daemon state.
    pub fn handle_request(&self, req: DaemonRequest) -> DaemonResponse {
        match req.command {
            DaemonCommand::Ping => {
                DaemonResponse::ok(req.id, json!({ "pong": true, "pid": std::process::id() }))
            }
            DaemonCommand::Status => {
                let snap = DaemonStatusSnapshot {
                    running: true,
                    pid: std::process::id(),
                    endpoint: self.endpoint.display_string(),
                    services: self.supervisor.snapshot(),
                    idem_db: self.idem_db_path.to_string_lossy().into_owned(),
                };
                match serde_json::to_value(snap) {
                    Ok(v) => DaemonResponse::ok(req.id, v),
                    Err(e) => DaemonResponse::err(req.id, e.to_string()),
                }
            }
            DaemonCommand::ListServices => match serde_json::to_value(self.supervisor.snapshot()) {
                Ok(v) => DaemonResponse::ok(req.id, v),
                Err(e) => DaemonResponse::err(req.id, e.to_string()),
            },
            DaemonCommand::Wake { name } => {
                self.supervisor.wake(&name);
                DaemonResponse::ok(req.id, json!({ "woke": name }))
            }
            DaemonCommand::Drain { name } => {
                self.supervisor.drain(&name);
                DaemonResponse::ok(req.id, json!({ "draining": name }))
            }
            DaemonCommand::Stop => {
                self.request_stop();
                DaemonResponse::ok(req.id, json!({ "stopping": true }))
            }
            DaemonCommand::IdemBegin {
                key,
                operation,
                request_hash,
            } => match self.idem.begin(&key, &operation, &request_hash) {
                Ok(IdemDecision::Begin) => {
                    DaemonResponse::ok(req.id, json!({ "decision": "begin" }))
                }
                Ok(IdemDecision::Replay {
                    state,
                    response_json,
                }) => {
                    let mut resp = DaemonResponse::ok(
                        req.id,
                        json!({
                            "decision": "replay",
                            "state": state,
                            "response_json": response_json,
                        }),
                    );
                    resp.replayed = true;
                    resp
                }
                Ok(IdemDecision::InProgress) => {
                    DaemonResponse::ok(req.id, json!({ "decision": "in_progress" }))
                }
                Ok(IdemDecision::Conflict) => {
                    DaemonResponse::err(req.id, "idempotency key reused with conflicting payload")
                }
                Err(e) => DaemonResponse::err(req.id, e.to_string()),
            },
            DaemonCommand::IdemComplete {
                key,
                operation,
                response_json,
            } => match self.idem.complete(&key, &operation, &response_json) {
                Ok(()) => DaemonResponse::ok(req.id, json!({ "recorded": "completed" })),
                Err(e) => DaemonResponse::err(req.id, e.to_string()),
            },
            DaemonCommand::IdemFail {
                key,
                operation,
                error_json,
            } => match self.idem.fail(&key, &operation, &error_json) {
                Ok(()) => DaemonResponse::ok(req.id, json!({ "recorded": "failed" })),
                Err(e) => DaemonResponse::err(req.id, e.to_string()),
            },
        }
    }
}

/// Runs the local daemon until either an IPC `Stop` request arrives or `shutdown` completes.
pub async fn run_daemon(
    config: DaemonConfig,
    external_stop: Option<watch::Receiver<bool>>,
) -> Result<()> {
    let endpoint = config.endpoint.clone();
    let (state, mut internal_stop) = DaemonState::start(config)?;
    let (server_stop_tx, server_stop_rx) = watch::channel(false);

    let handler_state = Arc::clone(&state);
    let server_handle = ipc::spawn_server(
        endpoint,
        Arc::new(move |req| handler_state.handle_request(req)),
        server_stop_rx,
    )
    .await?;

    if let Some(mut ext) = external_stop {
        tokio::select! {
            _ = internal_stop.wait_for(|v| *v) => {}
            _ = ext.wait_for(|v| *v) => {}
        }
    } else {
        let _ = internal_stop.wait_for(|v| *v).await;
    }

    let _ = server_stop_tx.send(true);
    let _ = server_handle.await;

    // Extract supervisor to shut down all supervised children cleanly.
    if let Ok(owned) = Arc::try_unwrap(state) {
        owned.supervisor.shutdown().await;
    }
    Ok(())
}
