//! AnyLink local daemon: event-driven supervisor, owner-only local IPC,
//! Docker lifecycle event watcher, and SQLite WAL idempotency deduplication store.

pub mod docker_watch;
pub mod idem;
pub mod ipc;
pub mod supervisor;

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use anylink_docker::BollardClient;
use anylink_docker::backend::DockerBackend;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::watch;

pub use docker_watch::{
    DockerEventSupervisor, DockerServiceSpec, DockerServiceStatus, DockerWatchConfig,
    DockerWatchSnapshot,
};
pub use idem::{IdemDecision, IdemState, IdemStore};
pub use ipc::{
    AsyncRequestHandler, DaemonCommand, DaemonRequest, DaemonResponse, IpcEndpoint, RequestHandler,
};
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
    #[serde(default)]
    pub docker_connected: bool,
    #[serde(default)]
    pub total_heals: u64,
    #[serde(default)]
    pub docker_services: Vec<DockerServiceStatus>,
}

/// Shared runtime state held by the daemon IPC server.
pub struct DaemonState {
    pub endpoint: IpcEndpoint,
    pub supervisor: Supervisor,
    pub docker_watch: DockerEventSupervisor,
    pub idem: IdemStore,
    pub idem_db_path: PathBuf,
    stop_tx: watch::Sender<bool>,
}

impl DaemonState {
    /// Initializes daemon state and starts any configured supervised services
    /// without attaching a Docker backend.
    pub fn start(config: DaemonConfig) -> Result<(Arc<Self>, watch::Receiver<bool>)> {
        Self::start_with_docker(config, None, DockerWatchConfig::default())
    }

    /// Initializes daemon state with an optional Docker backend driving
    /// [`DockerEventSupervisor`].
    pub fn start_with_docker(
        config: DaemonConfig,
        docker_backend: Option<Arc<dyn DockerBackend>>,
        watch_config: DockerWatchConfig,
    ) -> Result<(Arc<Self>, watch::Receiver<bool>)> {
        let idem = IdemStore::open(&config.idem_db_path)?;
        let supervisor = Supervisor::start(config.services);
        let docker_watch = DockerEventSupervisor::start(docker_backend, watch_config);
        let (stop_tx, stop_rx) = watch::channel(false);
        let state = Arc::new(Self {
            endpoint: config.endpoint,
            supervisor,
            docker_watch,
            idem,
            idem_db_path: config.idem_db_path,
            stop_tx,
        });
        Ok((state, stop_rx))
    }

    /// Triggers graceful daemon shutdown.
    pub fn request_stop(&self) {
        self.docker_watch.request_stop();
        let _ = self.stop_tx.send(true);
    }

    fn combined_services(&self, docker_snap: &DockerWatchSnapshot) -> Vec<ServiceStatus> {
        let mut combined = self.supervisor.snapshot();
        for ds in &docker_snap.services {
            if !combined.iter().any(|s| s.name == ds.name) {
                combined.push(ds.to_service_status());
            }
        }
        combined
    }

    fn build_status_snapshot(&self) -> DaemonStatusSnapshot {
        let docker_snap = self.docker_watch.snapshot();
        let services = self.combined_services(&docker_snap);
        DaemonStatusSnapshot {
            running: true,
            pid: std::process::id(),
            endpoint: self.endpoint.display_string(),
            services,
            idem_db: self.idem_db_path.to_string_lossy().into_owned(),
            docker_connected: docker_snap.connected,
            total_heals: docker_snap.total_heals,
            docker_services: docker_snap.services,
        }
    }

    /// Dispatches a single IPC request synchronously (for backward compatibility).
    /// Docker lifecycle mutations return an error directing callers to `handle_request_async`.
    pub fn handle_request(&self, req: DaemonRequest) -> DaemonResponse {
        match req.command {
            DaemonCommand::Ping => {
                DaemonResponse::ok(req.id, json!({ "pong": true, "pid": std::process::id() }))
            }
            DaemonCommand::Status => match serde_json::to_value(self.build_status_snapshot()) {
                Ok(v) => DaemonResponse::ok(req.id, v),
                Err(e) => DaemonResponse::err(req.id, e.to_string()),
            },
            DaemonCommand::ListServices => {
                let docker_snap = self.docker_watch.snapshot();
                match serde_json::to_value(self.combined_services(&docker_snap)) {
                    Ok(v) => DaemonResponse::ok(req.id, v),
                    Err(e) => DaemonResponse::err(req.id, e.to_string()),
                }
            }
            DaemonCommand::Wake { name } => {
                self.supervisor.wake(&name);
                DaemonResponse::ok(req.id, json!({ "woke": name }))
            }
            DaemonCommand::Drain { name } => {
                self.supervisor.drain(&name);
                DaemonResponse::ok(req.id, json!({ "draining": name }))
            }
            DaemonCommand::RegisterService { .. }
            | DaemonCommand::UnregisterService { .. }
            | DaemonCommand::HealService { .. } => {
                DaemonResponse::err(req.id, "Docker service commands require async IPC dispatch")
            }
            DaemonCommand::Stop => {
                self.request_stop();
                DaemonResponse::ok(req.id, json!({ "stopping": true }))
            }
            DaemonCommand::IdemBegin {
                key,
                operation,
                request_hash,
            } => self.handle_idem_begin(req.id, &key, &operation, &request_hash),
            DaemonCommand::IdemComplete {
                key,
                operation,
                response_json,
            } => self.handle_idem_complete(req.id, &key, &operation, &response_json),
            DaemonCommand::IdemFail {
                key,
                operation,
                error_json,
            } => self.handle_idem_fail(req.id, &key, &operation, &error_json),
        }
    }

    /// Dispatches a single IPC request asynchronously, awaiting Docker event
    /// supervisor actions (`RegisterService`, `UnregisterService`, `Wake`,
    /// `Drain`, `HealService`).
    pub async fn handle_request_async(&self, req: DaemonRequest) -> DaemonResponse {
        match req.command {
            DaemonCommand::RegisterService {
                name,
                container_name,
                auto_heal,
                idle_timeout_secs,
            } => {
                let spec = DockerServiceSpec {
                    name,
                    container_name,
                    auto_heal,
                    idle_timeout_secs,
                };
                match self.docker_watch.register(spec).await {
                    Ok(status) => match serde_json::to_value(status) {
                        Ok(v) => DaemonResponse::ok(req.id, json!({ "registered": v })),
                        Err(e) => DaemonResponse::err(req.id, e.to_string()),
                    },
                    Err(e) => DaemonResponse::err(req.id, e),
                }
            }
            DaemonCommand::UnregisterService { name } => {
                let removed = self.docker_watch.unregister(&name).await;
                DaemonResponse::ok(req.id, json!({ "unregistered": name, "removed": removed }))
            }
            DaemonCommand::Wake { name } => {
                if self.docker_watch.contains(&name) {
                    match self.docker_watch.wake(&name).await {
                        Ok(status) => {
                            DaemonResponse::ok(req.id, json!({ "woke": name, "service": status }))
                        }
                        Err(e) => DaemonResponse::err(req.id, e),
                    }
                } else {
                    self.supervisor.wake(&name);
                    DaemonResponse::ok(req.id, json!({ "woke": name }))
                }
            }
            DaemonCommand::Drain { name } => {
                if self.docker_watch.contains(&name) {
                    match self.docker_watch.drain(&name).await {
                        Ok(status) => DaemonResponse::ok(
                            req.id,
                            json!({ "draining": name, "service": status }),
                        ),
                        Err(e) => DaemonResponse::err(req.id, e),
                    }
                } else {
                    self.supervisor.drain(&name);
                    DaemonResponse::ok(req.id, json!({ "draining": name }))
                }
            }
            DaemonCommand::HealService { name } => match self.docker_watch.heal(&name).await {
                Ok((action, status)) => DaemonResponse::ok(
                    req.id,
                    json!({ "healed": name, "action": action, "service": status }),
                ),
                Err(e) => DaemonResponse::err(req.id, e),
            },
            _ => self.handle_request(req),
        }
    }

    fn handle_idem_begin(
        &self,
        id: String,
        key: &str,
        operation: &str,
        request_hash: &str,
    ) -> DaemonResponse {
        match self.idem.begin(key, operation, request_hash) {
            Ok(IdemDecision::Begin) => DaemonResponse::ok(id, json!({ "decision": "begin" })),
            Ok(IdemDecision::Replay {
                state,
                response_json,
            }) => {
                let mut resp = DaemonResponse::ok(
                    id,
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
                DaemonResponse::ok(id, json!({ "decision": "in_progress" }))
            }
            Ok(IdemDecision::Conflict) => {
                DaemonResponse::err(id, "idempotency key reused with conflicting payload")
            }
            Err(e) => DaemonResponse::err(id, e.to_string()),
        }
    }

    fn handle_idem_complete(
        &self,
        id: String,
        key: &str,
        operation: &str,
        response_json: &str,
    ) -> DaemonResponse {
        match self.idem.complete(key, operation, response_json) {
            Ok(()) => DaemonResponse::ok(id, json!({ "recorded": "completed" })),
            Err(e) => DaemonResponse::err(id, e.to_string()),
        }
    }

    fn handle_idem_fail(
        &self,
        id: String,
        key: &str,
        operation: &str,
        error_json: &str,
    ) -> DaemonResponse {
        match self.idem.fail(key, operation, error_json) {
            Ok(()) => DaemonResponse::ok(id, json!({ "recorded": "failed" })),
            Err(e) => DaemonResponse::err(id, e.to_string()),
        }
    }
}

/// Runs the local daemon with a best-effort [`BollardClient::connect_default()`]
/// Docker event watcher until either an IPC `Stop` request arrives or
/// `external_stop` completes.
pub async fn run_daemon(
    config: DaemonConfig,
    external_stop: Option<watch::Receiver<bool>>,
) -> Result<()> {
    let backend = match BollardClient::connect_default() {
        Ok(client) => Some(Arc::new(client) as Arc<dyn DockerBackend>),
        Err(e) => {
            tracing::warn!(error = %e, "Docker unavailable; running daemon without Docker event supervision");
            None
        }
    };
    run_daemon_with_docker(config, backend, DockerWatchConfig::default(), external_stop).await
}

/// Runs the local daemon with an explicit Docker backend and watch config.
/// Used directly in async integration tests with `FakeDockerBackend`.
pub async fn run_daemon_with_docker(
    config: DaemonConfig,
    docker_backend: Option<Arc<dyn DockerBackend>>,
    watch_config: DockerWatchConfig,
    external_stop: Option<watch::Receiver<bool>>,
) -> Result<()> {
    let endpoint = config.endpoint.clone();
    let (state, mut internal_stop) =
        DaemonState::start_with_docker(config, docker_backend, watch_config)?;
    let (server_stop_tx, server_stop_rx) = watch::channel(false);

    let handler_state = Arc::clone(&state);
    let handler: AsyncRequestHandler = Arc::new(move |req| {
        let s = Arc::clone(&handler_state);
        Box::pin(async move { s.handle_request_async(req).await })
    });

    let server_handle = ipc::spawn_server_async(endpoint, handler, server_stop_rx).await?;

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

    state.docker_watch.shutdown().await;
    if let Ok(owned) = Arc::try_unwrap(state) {
        owned.supervisor.shutdown().await;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use anylink_docker::backend::ContainerCreateSpec;
    use anylink_docker::fake::FakeDockerBackend;
    use std::time::Duration;

    fn test_endpoint(tag: &str) -> IpcEndpoint {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        #[cfg(windows)]
        {
            IpcEndpoint::NamedPipe(format!(
                r"\\.\pipe\anylink-daemon-{tag}-{}-{}",
                std::process::id(),
                nanos
            ))
        }
        #[cfg(unix)]
        {
            // Keep path well under macOS SUN_LEN (104 bytes).
            let dir = std::path::PathBuf::from(format!(
                "/tmp/al-{}-{:x}",
                std::process::id(),
                nanos & 0xFFFF_FFFF
            ));
            let _ = tag;
            IpcEndpoint::UnixSocket(dir.join("d.sock"))
        }
    }

    #[tokio::test]
    async fn ipc_register_drain_wake_unregister_round_trip() {
        let fake = Arc::new(FakeDockerBackend::new());
        fake.create_container(ContainerCreateSpec {
            name: "svc-api".to_string(),
            image: "python:3.12-alpine".to_string(),
            ..Default::default()
        })
        .await
        .unwrap();
        fake.start_container("svc-api").await.unwrap();

        let dir = tempfile::tempdir().unwrap();
        let endpoint = test_endpoint("roundtrip");
        let cfg = DaemonConfig {
            endpoint: endpoint.clone(),
            idem_db_path: dir.path().join("idem.sqlite3"),
            services: Vec::new(),
        };
        let (stop_tx, stop_rx) = watch::channel(false);

        let watch_cfg = DockerWatchConfig {
            tick_interval: Duration::from_millis(50),
            ..Default::default()
        };
        let fake_dyn: Arc<dyn DockerBackend> = fake.clone();
        let ep_server = endpoint.clone();
        let daemon_task = tokio::spawn(async move {
            let cfg_inner = DaemonConfig {
                endpoint: ep_server,
                ..cfg
            };
            run_daemon_with_docker(cfg_inner, Some(fake_dyn), watch_cfg, Some(stop_rx))
                .await
                .unwrap();
        });

        // Wait for IPC server to start accepting connections.
        let mut ready = false;
        for _ in 0..40 {
            if ipc::send_request(&endpoint, &DaemonRequest::new(DaemonCommand::Ping))
                .await
                .is_ok()
            {
                ready = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(ready, "daemon IPC server did not become ready");

        // 1. RegisterService
        let reg_resp = ipc::send_request(
            &endpoint,
            &DaemonRequest::new(DaemonCommand::RegisterService {
                name: "api".to_string(),
                container_name: "svc-api".to_string(),
                auto_heal: true,
                idle_timeout_secs: Some(300),
            }),
        )
        .await
        .unwrap();
        assert!(reg_resp.ok, "register failed: {:?}", reg_resp.error);
        assert_eq!(reg_resp.payload["registered"]["name"], "api");

        // 2. Drain -> stops container cleanly
        let drain_resp = ipc::send_request(
            &endpoint,
            &DaemonRequest::new(DaemonCommand::Drain {
                name: "api".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(drain_resp.ok, "drain failed: {:?}", drain_resp.error);
        assert!(!fake.inspect_container("svc-api").await.unwrap().running);

        // Status reflects stopped Docker service
        let status_resp = ipc::send_request(&endpoint, &DaemonRequest::new(DaemonCommand::Status))
            .await
            .unwrap();
        assert!(status_resp.ok);
        let snap: DaemonStatusSnapshot = serde_json::from_value(status_resp.payload).unwrap();
        assert!(snap.docker_connected);
        assert_eq!(snap.docker_services.len(), 1);
        assert_eq!(snap.docker_services[0].state, State::Stopped);

        // 3. Wake -> starts stopped container
        let wake_resp = ipc::send_request(
            &endpoint,
            &DaemonRequest::new(DaemonCommand::Wake {
                name: "api".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(wake_resp.ok, "wake failed: {:?}", wake_resp.error);
        assert!(fake.inspect_container("svc-api").await.unwrap().running);

        // 4. HealService when already running returns already_running
        let heal_resp = ipc::send_request(
            &endpoint,
            &DaemonRequest::new(DaemonCommand::HealService {
                name: "api".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(heal_resp.ok, "heal failed: {:?}", heal_resp.error);
        assert_eq!(heal_resp.payload["action"], "already_running");

        // 5. UnregisterService
        let unreg_resp = ipc::send_request(
            &endpoint,
            &DaemonRequest::new(DaemonCommand::UnregisterService {
                name: "api".to_string(),
            }),
        )
        .await
        .unwrap();
        assert!(unreg_resp.ok, "unregister failed: {:?}", unreg_resp.error);
        assert_eq!(unreg_resp.payload["removed"], true);

        let status_after = ipc::send_request(&endpoint, &DaemonRequest::new(DaemonCommand::Status))
            .await
            .unwrap();
        let snap_after: DaemonStatusSnapshot =
            serde_json::from_value(status_after.payload).unwrap();
        assert!(snap_after.docker_services.is_empty());

        let _ = stop_tx.send(true);
        daemon_task.await.unwrap();

        #[cfg(unix)]
        if let IpcEndpoint::UnixSocket(ref path) = endpoint
            && let Some(parent) = path.parent()
        {
            let _ = std::fs::remove_dir_all(parent);
        }
    }
}
