//! Event-driven Docker container supervision backed by [`DockerBackend::events`].
//!
//! Tracks registered Docker containers, listens for `start`, `die`, `oom`, and
//! `stop` lifecycle events, automatically restarts crashed/OOM-killed containers
//! using [`Backoff`] exponential backoff and circuit breaking, respects laptop
//! sleep/resume clock-jump grace periods via [`HeartbeatTracker`], and supports
//! on-demand `Wake`, `Drain`, `Heal`, and idle auto-drain via [`should_sleep`].

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anylink_docker::backend::DockerBackend;
use anylink_docker::events::{
    ContainerEventFilter, ContainerLifecycleEvent, EventStream, LifecycleEventKind,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, watch};

use crate::supervisor::{
    Backoff, HeartbeatHealth, HeartbeatTracker, IdleRule, ServiceStatus, State, should_sleep,
    wall_ms,
};

/// Declarative registration spec for a supervised Docker container.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerServiceSpec {
    pub name: String,
    pub container_name: String,
    pub auto_heal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
}

/// Observable status snapshot for a single Docker-supervised service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerServiceStatus {
    pub name: String,
    pub container_name: String,
    pub state: State,
    pub auto_heal: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_timeout_secs: Option<u64>,
    pub heals: u64,
    pub restarts: u32,
    pub wakes: u32,
    pub oom_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_exit_code: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backoff_ms: Option<u64>,
    pub circuit_open: bool,
    pub recent_crashes: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl DockerServiceStatus {
    /// Projects this Docker service status into the shared [`ServiceStatus`] view
    /// consumed by existing IPC clients and the companion GUI.
    pub fn to_service_status(&self) -> ServiceStatus {
        ServiceStatus {
            name: self.name.clone(),
            state: self.state.clone(),
            pid: None,
            restarts: self.restarts,
            wakes: self.wakes,
            last_start_ms: self.last_event_ms.and_then(|v| u64::try_from(v).ok()),
            inflight: 0,
        }
    }
}

/// Aggregate snapshot of the Docker event supervisor.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerWatchSnapshot {
    pub connected: bool,
    pub total_heals: u64,
    pub services: Vec<DockerServiceStatus>,
}

/// Timing and resilience policy for [`DockerEventSupervisor`].
#[derive(Clone, Debug)]
pub struct DockerWatchConfig {
    /// Graceful stop timeout (seconds) passed to `stop_container` during drain.
    pub stop_timeout_secs: i64,
    /// Interval for periodic clock-jump and idle-drain evaluation.
    pub tick_interval: Duration,
    /// Delay before attempting to reconnect a dropped Docker event stream.
    pub stream_reconnect_delay: Duration,
    /// Grace window after a detected laptop sleep/resume clock jump before auto-healing.
    pub resume_grace: Duration,
    /// Minimum uptime before an idle service is eligible for auto-drain.
    pub idle_min_up: Duration,
    /// Optional cap applied only to the actual sleep duration between heals (not the
    /// reported `backoff_ms` from [`Backoff`]). Production leaves this `None`.
    pub heal_delay_cap: Option<Duration>,
}

impl Default for DockerWatchConfig {
    fn default() -> Self {
        Self {
            stop_timeout_secs: 10,
            tick_interval: Duration::from_secs(1),
            stream_reconnect_delay: Duration::from_secs(2),
            resume_grace: Duration::from_secs(5),
            idle_min_up: Duration::from_secs(60),
            heal_delay_cap: None,
        }
    }
}

struct TrackedService {
    spec: DockerServiceSpec,
    container_id: Option<String>,
    state: State,
    heals: u64,
    restarts: u32,
    wakes: u32,
    oom_count: u64,
    last_event: Option<String>,
    last_event_ms: Option<i64>,
    last_exit_code: Option<i64>,
    backoff: Backoff,
    backoff_ms: Option<u64>,
    circuit_open: bool,
    last_error: Option<String>,
    intentional_stop: bool,
    up_since: Option<Instant>,
    last_used: Option<Instant>,
    recent_wakes: VecDeque<Instant>,
    pending_heal_at: Option<Instant>,
}

impl TrackedService {
    fn new(spec: DockerServiceSpec) -> Self {
        Self {
            spec,
            container_id: None,
            state: State::Stopped,
            heals: 0,
            restarts: 0,
            wakes: 0,
            oom_count: 0,
            last_event: None,
            last_event_ms: None,
            last_exit_code: None,
            backoff: Backoff::default(),
            backoff_ms: None,
            circuit_open: false,
            last_error: None,
            intentional_stop: false,
            up_since: None,
            last_used: None,
            recent_wakes: VecDeque::new(),
            pending_heal_at: None,
        }
    }

    fn status(&self) -> DockerServiceStatus {
        DockerServiceStatus {
            name: self.spec.name.clone(),
            container_name: self.spec.container_name.clone(),
            state: self.state.clone(),
            auto_heal: self.spec.auto_heal,
            idle_timeout_secs: self.spec.idle_timeout_secs,
            heals: self.heals,
            restarts: self.restarts,
            wakes: self.wakes,
            oom_count: self.oom_count,
            last_event: self.last_event.clone(),
            last_event_ms: self.last_event_ms,
            last_exit_code: self.last_exit_code,
            backoff_ms: self.backoff_ms,
            circuit_open: self.circuit_open,
            recent_crashes: self.backoff.recent_crashes(),
            last_error: self.last_error.clone(),
        }
    }

    fn matches_event(&self, event: &ContainerLifecycleEvent) -> bool {
        let target = self.spec.container_name.trim_start_matches('/');
        if let Some(ev_name) = event.container_name.as_deref()
            && ev_name.trim_start_matches('/') == target
        {
            return true;
        }
        if !event.container_id.is_empty() {
            if event.container_id == target || event.container_id.starts_with(target) {
                return true;
            }
            if let Some(known_id) = self.container_id.as_deref()
                && !known_id.is_empty()
                && (event.container_id == known_id
                    || known_id.starts_with(&event.container_id)
                    || event.container_id.starts_with(known_id))
            {
                return true;
            }
        }
        false
    }
}

enum DockerCmd {
    Register {
        spec: DockerServiceSpec,
        reply: oneshot::Sender<Result<DockerServiceStatus, String>>,
    },
    Unregister {
        name: String,
        reply: oneshot::Sender<bool>,
    },
    Wake {
        name: String,
        reply: oneshot::Sender<Result<DockerServiceStatus, String>>,
    },
    Drain {
        name: String,
        reply: oneshot::Sender<Result<DockerServiceStatus, String>>,
    },
    Heal {
        name: String,
        reply: oneshot::Sender<Result<(String, DockerServiceStatus), String>>,
    },
}

struct WatchState {
    connected: bool,
    total_heals: u64,
    services: HashMap<String, TrackedService>,
    grace_until: Option<Instant>,
}

impl WatchState {
    fn snapshot(&self) -> DockerWatchSnapshot {
        let mut services: Vec<DockerServiceStatus> =
            self.services.values().map(TrackedService::status).collect();
        services.sort_by(|a, b| a.name.cmp(&b.name));
        DockerWatchSnapshot {
            connected: self.connected,
            total_heals: self.total_heals,
            services,
        }
    }
}

/// Async supervisor loop watching Docker lifecycle events for registered services.
pub struct DockerEventSupervisor {
    has_backend: bool,
    cmd_tx: mpsc::UnboundedSender<DockerCmd>,
    snapshot_rx: watch::Receiver<DockerWatchSnapshot>,
    connected_rx: watch::Receiver<bool>,
    stop_tx: watch::Sender<bool>,
    task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl DockerEventSupervisor {
    /// Starts the Docker event supervisor. Passing `None` keeps registration
    /// active in degraded mode without crashing when Docker is unavailable.
    pub fn start(backend: Option<Arc<dyn DockerBackend>>, config: DockerWatchConfig) -> Self {
        let has_backend = backend.is_some();
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (snapshot_tx, snapshot_rx) = watch::channel(DockerWatchSnapshot::default());
        let (connected_tx, connected_rx) = watch::channel(false);
        let (stop_tx, stop_rx) = watch::channel(false);

        let task = tokio::spawn(run_loop(
            backend,
            config,
            cmd_rx,
            snapshot_tx,
            connected_tx,
            stop_rx,
        ));

        Self {
            has_backend,
            cmd_tx,
            snapshot_rx,
            connected_rx,
            stop_tx,
            task: std::sync::Mutex::new(Some(task)),
        }
    }

    pub fn has_backend(&self) -> bool {
        self.has_backend
    }

    pub fn snapshot(&self) -> DockerWatchSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn subscribe_snapshot(&self) -> watch::Receiver<DockerWatchSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.snapshot_rx
            .borrow()
            .services
            .iter()
            .any(|s| s.name == name)
    }

    /// Waits until the underlying Docker event stream has connected.
    pub async fn wait_connected(&self) -> Result<(), &'static str> {
        let mut rx = self.connected_rx.clone();
        if *rx.borrow() {
            return Ok(());
        }
        rx.wait_for(|v| *v)
            .await
            .map(|_| ())
            .map_err(|_| "docker event supervisor stopped before connecting")
    }

    pub async fn register(&self, spec: DockerServiceSpec) -> Result<DockerServiceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DockerCmd::Register { spec, reply: tx })
            .map_err(|_| "docker event supervisor is stopped".to_string())?;
        rx.await
            .map_err(|_| "docker event supervisor dropped register reply".to_string())?
    }

    pub async fn unregister(&self, name: impl Into<String>) -> bool {
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(DockerCmd::Unregister {
                name: name.into(),
                reply: tx,
            })
            .is_err()
        {
            return false;
        }
        rx.await.unwrap_or(false)
    }

    pub async fn wake(&self, name: impl Into<String>) -> Result<DockerServiceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DockerCmd::Wake {
                name: name.into(),
                reply: tx,
            })
            .map_err(|_| "docker event supervisor is stopped".to_string())?;
        rx.await
            .map_err(|_| "docker event supervisor dropped wake reply".to_string())?
    }

    pub async fn drain(&self, name: impl Into<String>) -> Result<DockerServiceStatus, String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DockerCmd::Drain {
                name: name.into(),
                reply: tx,
            })
            .map_err(|_| "docker event supervisor is stopped".to_string())?;
        rx.await
            .map_err(|_| "docker event supervisor dropped drain reply".to_string())?
    }

    pub async fn heal(
        &self,
        name: impl Into<String>,
    ) -> Result<(String, DockerServiceStatus), String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(DockerCmd::Heal {
                name: name.into(),
                reply: tx,
            })
            .map_err(|_| "docker event supervisor is stopped".to_string())?;
        rx.await
            .map_err(|_| "docker event supervisor dropped heal reply".to_string())?
    }

    pub fn request_stop(&self) {
        let _ = self.stop_tx.send(true);
    }

    pub async fn shutdown(&self) {
        let _ = self.stop_tx.send(true);
        let handle = self.task.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(h) = handle {
            let _ = h.await;
        }
    }
}

fn publish(
    state: &WatchState,
    snapshot_tx: &watch::Sender<DockerWatchSnapshot>,
    connected_tx: &watch::Sender<bool>,
) {
    let snap = state.snapshot();
    connected_tx.send_if_modified(|c| {
        if *c != state.connected {
            *c = state.connected;
            true
        } else {
            false
        }
    });
    snapshot_tx.send_if_modified(|cur| {
        if *cur != snap {
            *cur = snap;
            true
        } else {
            false
        }
    });
}

fn schedule_heal(
    svc: &mut TrackedService,
    now: Instant,
    grace_until: Option<Instant>,
    cap: Option<Duration>,
) {
    let ran = svc
        .up_since
        .map(|u| now.saturating_duration_since(u))
        .unwrap_or(Duration::ZERO);
    let (delay_ms, is_down) = svc.backoff.on_end(now, ran);
    svc.backoff_ms = Some(delay_ms);
    svc.circuit_open = is_down;
    svc.up_since = None;
    svc.state = if is_down {
        State::Down
    } else {
        State::Backoff { ms: delay_ms }
    };

    let sleep_dur = match cap {
        Some(c) => Duration::from_millis(delay_ms).min(c),
        None => Duration::from_millis(delay_ms),
    };
    let mut deadline = now + sleep_dur;
    if let Some(grace) = grace_until
        && grace > deadline
    {
        deadline = grace;
    }
    svc.pending_heal_at = Some(deadline);
}

fn apply_lifecycle_event(
    state: &mut WatchState,
    event: &ContainerLifecycleEvent,
    now: Instant,
    config: &DockerWatchConfig,
) {
    let matched_names: Vec<String> = state
        .services
        .iter()
        .filter(|(_, s)| s.matches_event(event))
        .map(|(k, _)| k.clone())
        .collect();

    if matched_names.is_empty() {
        return;
    }

    let event_ms = wall_ms();
    let in_grace = state.grace_until.is_some_and(|g| g > now);

    for name in matched_names {
        let Some(svc) = state.services.get_mut(&name) else {
            continue;
        };
        if !event.container_id.is_empty() {
            svc.container_id = Some(event.container_id.clone());
        }
        svc.last_event = Some(event.kind.as_str().to_string());
        svc.last_event_ms = Some(event_ms);
        if event.exit_code.is_some() {
            svc.last_exit_code = event.exit_code;
        }

        match event.kind {
            LifecycleEventKind::Start => {
                svc.state = State::Ready;
                svc.up_since = Some(now);
                svc.last_used = Some(now);
                svc.intentional_stop = false;
                svc.pending_heal_at = None;
                svc.last_error = None;
            }
            LifecycleEventKind::Stop => {
                svc.state = State::Stopped;
                svc.up_since = None;
                svc.pending_heal_at = None;
                svc.intentional_stop = true;
                svc.backoff.reset();
                svc.backoff_ms = None;
                svc.circuit_open = false;
            }
            LifecycleEventKind::Oom => {
                svc.oom_count += 1;
                svc.intentional_stop = false;
                if svc.spec.auto_heal && svc.pending_heal_at.is_none() {
                    if in_grace {
                        tracing::info!(
                            service = %svc.spec.name,
                            container = %svc.spec.container_name,
                            "OOM event during clock-jump grace; deferring heal"
                        );
                    }
                    schedule_heal(svc, now, state.grace_until, config.heal_delay_cap);
                } else if !svc.spec.auto_heal {
                    svc.state = State::Stopped;
                    svc.up_since = None;
                }
            }
            LifecycleEventKind::Die => {
                if svc.intentional_stop {
                    svc.state = State::Stopped;
                    svc.up_since = None;
                    svc.pending_heal_at = None;
                    continue;
                }
                if svc.spec.auto_heal {
                    // Deduplicate a `die` emitted right after `oom` for the same crash.
                    if svc.pending_heal_at.is_some()
                        && matches!(svc.state, State::Backoff { .. } | State::Down)
                    {
                        continue;
                    }
                    if in_grace {
                        tracing::info!(
                            service = %svc.spec.name,
                            container = %svc.spec.container_name,
                            "die event during clock-jump grace; deferring heal"
                        );
                    }
                    schedule_heal(svc, now, state.grace_until, config.heal_delay_cap);
                } else {
                    svc.state = State::Stopped;
                    svc.up_since = None;
                }
            }
            LifecycleEventKind::Other(_) => {}
        }
    }
}

fn next_heal_deadline(state: &WatchState) -> Option<Instant> {
    state
        .services
        .values()
        .filter_map(|s| s.pending_heal_at)
        .min()
}

async fn run_loop(
    backend: Option<Arc<dyn DockerBackend>>,
    config: DockerWatchConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<DockerCmd>,
    snapshot_tx: watch::Sender<DockerWatchSnapshot>,
    connected_tx: watch::Sender<bool>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut state = WatchState {
        connected: false,
        total_heals: 0,
        services: HashMap::new(),
        grace_until: None,
    };
    let mut event_stream: Option<EventStream> = None;
    let mut reconnect_at: Option<Instant> = None;
    let mut heartbeats = HeartbeatTracker::new(Instant::now(), wall_ms());
    let mut tick = tokio::time::interval(config.tick_interval);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    // Connect eagerly before entering select so callers awaiting `wait_connected` succeed promptly.
    if let Some(ref b) = backend {
        match b.events(ContainerEventFilter::default()).await {
            Ok(stream) => {
                event_stream = Some(stream);
                state.connected = true;
                reconnect_at = None;
                tracing::info!("connected to Docker lifecycle event stream");
            }
            Err(e) => {
                state.connected = false;
                reconnect_at = Some(Instant::now() + config.stream_reconnect_delay);
                tracing::debug!(error = %e, "Docker event stream unavailable; will retry");
            }
        }
        publish(&state, &snapshot_tx, &connected_tx);
    }

    loop {
        if *stop_rx.borrow() {
            break;
        }

        let heal_deadline = next_heal_deadline(&state);

        tokio::select! {
            _ = async { let _ = stop_rx.wait_for(|v| *v).await; } => break,
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else { break };
                handle_cmd(cmd, backend.as_ref(), &config, &mut state).await;
                publish(&state, &snapshot_tx, &connected_tx);
            }
            ev_item = async {
                match &mut event_stream {
                    Some(stream) => stream.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match ev_item {
                    Some(Ok(event)) => {
                        let now = Instant::now();
                        check_clock_jump(&mut heartbeats, &mut state, now, &config);
                        apply_lifecycle_event(&mut state, &event, now, &config);
                        publish(&state, &snapshot_tx, &connected_tx);
                    }
                    Some(Err(e)) => {
                        tracing::debug!(error = %e, "Docker event stream error; reconnecting");
                        event_stream = None;
                        state.connected = false;
                        reconnect_at = Some(Instant::now() + config.stream_reconnect_delay);
                        publish(&state, &snapshot_tx, &connected_tx);
                    }
                    None => {
                        tracing::debug!("Docker event stream ended; reconnecting");
                        event_stream = None;
                        state.connected = false;
                        reconnect_at = Some(Instant::now() + config.stream_reconnect_delay);
                        publish(&state, &snapshot_tx, &connected_tx);
                    }
                }
            }
            _ = async {
                match heal_deadline {
                    Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
                    None => std::future::pending().await,
                }
            } => {
                let now = Instant::now();
                check_clock_jump(&mut heartbeats, &mut state, now, &config);
                if let Some(ref b) = backend {
                    execute_due_heals(b, &config, &mut state, now).await;
                    publish(&state, &snapshot_tx, &connected_tx);
                }
            }
            _ = tick.tick() => {
                let now = Instant::now();
                check_clock_jump(&mut heartbeats, &mut state, now, &config);

                if let Some(ref b) = backend {
                    if event_stream.is_none()
                        && reconnect_at.is_none_or(|t| now >= t)
                    {
                        match b.events(ContainerEventFilter::default()).await {
                            Ok(stream) => {
                                event_stream = Some(stream);
                                state.connected = true;
                                reconnect_at = None;
                                tracing::info!("reconnected to Docker lifecycle event stream");
                            }
                            Err(e) => {
                                state.connected = false;
                                reconnect_at = Some(now + config.stream_reconnect_delay);
                                tracing::debug!(error = %e, "Docker event stream reconnect failed");
                            }
                        }
                    }

                    execute_due_heals(b, &config, &mut state, now).await;
                    execute_idle_drains(b, &config, &mut state, now).await;
                }
                publish(&state, &snapshot_tx, &connected_tx);
            }
        }
    }
}

fn check_clock_jump(
    heartbeats: &mut HeartbeatTracker,
    state: &mut WatchState,
    now: Instant,
    config: &DockerWatchConfig,
) {
    if heartbeats.evaluate(now, wall_ms()) == HeartbeatHealth::GracePeriod {
        let grace = now + config.resume_grace;
        state.grace_until = Some(grace);
        for svc in state.services.values_mut() {
            if let Some(due) = svc.pending_heal_at
                && due < grace
            {
                svc.pending_heal_at = Some(grace);
            }
        }
        tracing::info!(
            grace_secs = config.resume_grace.as_secs(),
            "clock jump or supervisor stall detected; delaying pending Docker heals"
        );
    }
    heartbeats.record_heartbeat(now);
}

async fn execute_due_heals(
    backend: &Arc<dyn DockerBackend>,
    config: &DockerWatchConfig,
    state: &mut WatchState,
    now: Instant,
) {
    if state.grace_until.is_some_and(|g| g > now) {
        return;
    }

    let due: Vec<(String, String)> = state
        .services
        .iter()
        .filter(|(_, s)| {
            s.spec.auto_heal && !s.intentional_stop && s.pending_heal_at.is_some_and(|t| now >= t)
        })
        .map(|(name, s)| (name.clone(), s.spec.container_name.clone()))
        .collect();

    for (name, container_name) in due {
        if let Some(svc) = state.services.get_mut(&name) {
            svc.pending_heal_at = None;
            svc.state = State::Starting;
        }
        match backend.start_container(&container_name).await {
            Ok(()) => {
                state.total_heals += 1;
                if let Some(svc) = state.services.get_mut(&name) {
                    svc.heals += 1;
                    svc.restarts += 1;
                    svc.state = State::Ready;
                    svc.up_since = Some(Instant::now());
                    svc.last_used = Some(Instant::now());
                    svc.last_error = None;
                    tracing::info!(
                        service = %name,
                        container = %container_name,
                        heals = svc.heals,
                        "auto-healed Docker container"
                    );
                }
            }
            Err(e) => {
                let err_msg = e.to_string();
                tracing::warn!(
                    service = %name,
                    container = %container_name,
                    error = %err_msg,
                    "failed to auto-heal Docker container"
                );
                if let Some(svc) = state.services.get_mut(&name) {
                    svc.last_error = Some(err_msg);
                    schedule_heal(
                        svc,
                        Instant::now(),
                        state.grace_until,
                        config.heal_delay_cap,
                    );
                }
            }
        }
    }
}

async fn execute_idle_drains(
    backend: &Arc<dyn DockerBackend>,
    config: &DockerWatchConfig,
    state: &mut WatchState,
    now: Instant,
) {
    let to_drain: Vec<(String, String)> = state
        .services
        .iter()
        .filter_map(|(name, svc)| {
            let idle_secs = svc.spec.idle_timeout_secs?;
            if svc.state != State::Ready {
                return None;
            }
            let up_since = svc.up_since?;
            let last_used = svc.last_used.unwrap_or(up_since);
            let rule = IdleRule {
                idle_after: Duration::from_secs(idle_secs),
                min_up: config.idle_min_up,
                ..IdleRule::default()
            };
            if should_sleep(&rule, now, up_since, last_used, 0, &svc.recent_wakes) {
                Some((name.clone(), svc.spec.container_name.clone()))
            } else {
                None
            }
        })
        .collect();

    for (name, container_name) in to_drain {
        if let Some(svc) = state.services.get_mut(&name) {
            svc.intentional_stop = true;
            svc.pending_heal_at = None;
            svc.state = State::Draining;
        }
        match backend
            .stop_container(&container_name, config.stop_timeout_secs)
            .await
        {
            Ok(()) => {
                if let Some(svc) = state.services.get_mut(&name) {
                    svc.state = State::Stopped;
                    svc.up_since = None;
                    svc.backoff.reset();
                    svc.backoff_ms = None;
                    svc.circuit_open = false;
                    svc.last_error = None;
                    tracing::info!(service = %name, container = %container_name, "idle-drained Docker container");
                }
            }
            Err(e) => {
                if let Some(svc) = state.services.get_mut(&name) {
                    svc.last_error = Some(e.to_string());
                }
            }
        }
    }
}

async fn handle_cmd(
    cmd: DockerCmd,
    backend: Option<&Arc<dyn DockerBackend>>,
    config: &DockerWatchConfig,
    state: &mut WatchState,
) {
    match cmd {
        DockerCmd::Register { spec, reply } => {
            if spec.name.trim().is_empty() || spec.container_name.trim().is_empty() {
                let _ = reply.send(Err("service name and container_name are required".into()));
                return;
            }
            let name = spec.name.clone();
            let container_name = spec.container_name.clone();
            let entry = state
                .services
                .entry(name.clone())
                .or_insert_with(|| TrackedService::new(spec.clone()));
            entry.spec = spec;

            if let Some(b) = backend
                && let Ok(info) = b.inspect_container(&container_name).await
                && let Some(svc) = state.services.get_mut(&name)
            {
                svc.container_id = Some(info.id);
                if info.running {
                    svc.state = State::Ready;
                    let now = Instant::now();
                    svc.up_since.get_or_insert(now);
                    svc.last_used.get_or_insert(now);
                } else {
                    svc.state = State::Stopped;
                }
            }

            let status = state.services[&name].status();
            let _ = reply.send(Ok(status));
        }
        DockerCmd::Unregister { name, reply } => {
            let removed = state.services.remove(&name).is_some();
            let _ = reply.send(removed);
        }
        DockerCmd::Wake { name, reply } => {
            let Some(container_name) = state
                .services
                .get(&name)
                .map(|s| s.spec.container_name.clone())
            else {
                let _ = reply.send(Err(format!("unknown Docker service '{name}'")));
                return;
            };
            let Some(b) = backend else {
                let _ = reply.send(Err("Docker backend is unavailable".into()));
                return;
            };
            let now = Instant::now();
            if let Some(svc) = state.services.get_mut(&name) {
                svc.intentional_stop = false;
                svc.pending_heal_at = None;
                svc.wakes += 1;
                svc.recent_wakes.push_back(now);
                while svc.recent_wakes.len() > 32 {
                    svc.recent_wakes.pop_front();
                }
                svc.state = State::Starting;
            }
            match b.start_container(&container_name).await {
                Ok(()) => {
                    let svc = state.services.get_mut(&name).unwrap();
                    svc.state = State::Ready;
                    svc.up_since = Some(Instant::now());
                    svc.last_used = Some(Instant::now());
                    svc.last_error = None;
                    let _ = reply.send(Ok(svc.status()));
                }
                Err(e) => {
                    let msg = e.to_string();
                    if let Some(svc) = state.services.get_mut(&name) {
                        svc.last_error = Some(msg.clone());
                    }
                    let _ = reply.send(Err(msg));
                }
            }
        }
        DockerCmd::Drain { name, reply } => {
            let Some(container_name) = state
                .services
                .get(&name)
                .map(|s| s.spec.container_name.clone())
            else {
                let _ = reply.send(Err(format!("unknown Docker service '{name}'")));
                return;
            };
            let Some(b) = backend else {
                let _ = reply.send(Err("Docker backend is unavailable".into()));
                return;
            };
            if let Some(svc) = state.services.get_mut(&name) {
                svc.intentional_stop = true;
                svc.pending_heal_at = None;
                svc.state = State::Draining;
            }
            match b
                .stop_container(&container_name, config.stop_timeout_secs)
                .await
            {
                Ok(()) => {
                    let svc = state.services.get_mut(&name).unwrap();
                    svc.state = State::Stopped;
                    svc.up_since = None;
                    svc.backoff.reset();
                    svc.backoff_ms = None;
                    svc.circuit_open = false;
                    svc.last_error = None;
                    let _ = reply.send(Ok(svc.status()));
                }
                Err(e) => {
                    let msg = e.to_string();
                    if let Some(svc) = state.services.get_mut(&name) {
                        svc.last_error = Some(msg.clone());
                    }
                    let _ = reply.send(Err(msg));
                }
            }
        }
        DockerCmd::Heal { name, reply } => {
            let Some(container_name) = state
                .services
                .get(&name)
                .map(|s| s.spec.container_name.clone())
            else {
                let _ = reply.send(Err(format!("unknown Docker service '{name}'")));
                return;
            };
            let Some(b) = backend else {
                let _ = reply.send(Err("Docker backend is unavailable".into()));
                return;
            };

            if let Ok(info) = b.inspect_container(&container_name).await
                && info.running
            {
                let svc = state.services.get_mut(&name).unwrap();
                svc.container_id = Some(info.id);
                svc.state = State::Ready;
                svc.pending_heal_at = None;
                svc.last_error = None;
                let _ = reply.send(Ok(("already_running".to_string(), svc.status())));
                return;
            }

            if let Some(svc) = state.services.get_mut(&name) {
                svc.intentional_stop = false;
                svc.pending_heal_at = None;
                svc.state = State::Starting;
            }
            match b.start_container(&container_name).await {
                Ok(()) => {
                    state.total_heals += 1;
                    let svc = state.services.get_mut(&name).unwrap();
                    svc.heals += 1;
                    svc.restarts += 1;
                    svc.state = State::Ready;
                    svc.up_since = Some(Instant::now());
                    svc.last_used = Some(Instant::now());
                    svc.last_error = None;
                    let _ = reply.send(Ok(("started".to_string(), svc.status())));
                }
                Err(e) => {
                    let msg = e.to_string();
                    if let Some(svc) = state.services.get_mut(&name) {
                        svc.last_error = Some(msg.clone());
                    }
                    let _ = reply.send(Err(msg));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anylink_docker::backend::ContainerCreateSpec;
    use anylink_docker::fake::FakeDockerBackend;

    async fn wait_for<F>(timeout: Duration, mut cond: F) -> bool
    where
        F: FnMut() -> bool,
    {
        let start = Instant::now();
        while start.elapsed() < timeout {
            if cond() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        false
    }

    #[tokio::test]
    async fn die_and_oom_events_trigger_auto_heal_and_update_status() {
        let fake = Arc::new(FakeDockerBackend::new());
        let cid = fake
            .create_container(ContainerCreateSpec {
                name: "svc-web".to_string(),
                image: "python:3.12-alpine".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        fake.start_container("svc-web").await.unwrap();

        let sup = DockerEventSupervisor::start(
            Some(fake.clone() as Arc<dyn DockerBackend>),
            DockerWatchConfig {
                tick_interval: Duration::from_millis(50),
                heal_delay_cap: Some(Duration::from_millis(20)),
                ..Default::default()
            },
        );
        sup.wait_connected().await.unwrap();

        let reg = sup
            .register(DockerServiceSpec {
                name: "web".to_string(),
                container_name: "svc-web".to_string(),
                auto_heal: true,
                idle_timeout_secs: None,
            })
            .await
            .unwrap();
        assert_eq!(reg.state, State::Ready);

        // Simulate unexpected die event.
        fake.emit_lifecycle(LifecycleEventKind::Die, &cid, "svc-web", Some(1));
        assert!(
            wait_for(Duration::from_secs(2), || {
                sup.snapshot()
                    .services
                    .iter()
                    .any(|s| s.name == "web" && s.heals >= 1 && s.state == State::Ready)
            })
            .await,
            "expected die event to auto-heal web: {:?}",
            sup.snapshot()
        );

        // Simulate OOM event followed closely by die (should deduplicate into 1 heal).
        fake.emit_lifecycle(LifecycleEventKind::Oom, &cid, "svc-web", None);
        fake.emit_lifecycle(LifecycleEventKind::Die, &cid, "svc-web", Some(137));
        assert!(
            wait_for(Duration::from_secs(2), || {
                sup.snapshot().services.iter().any(|s| {
                    s.name == "web" && s.oom_count == 1 && s.heals == 2 && s.state == State::Ready
                })
            })
            .await,
            "expected OOM+die to trigger exactly one additional heal: {:?}",
            sup.snapshot()
        );

        let snap = sup.snapshot();
        assert!(snap.connected);
        assert_eq!(snap.total_heals, 2);
        let web = snap.services.iter().find(|s| s.name == "web").unwrap();
        assert_eq!(web.heals, 2);
        assert_eq!(web.restarts, 2);
        assert_eq!(web.oom_count, 1);
        assert_eq!(web.last_exit_code, Some(137));
        assert!(web.last_event_ms.is_some());
        assert_eq!(web.last_event.as_deref(), Some("start"));

        sup.shutdown().await;
    }

    #[tokio::test]
    async fn rapid_crash_loop_applies_backoff_and_trips_circuit_breaker() {
        let fake = Arc::new(FakeDockerBackend::new());
        let cid = fake
            .create_container(ContainerCreateSpec {
                name: "svc-flaky".to_string(),
                image: "python:3.12-alpine".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        fake.start_container("svc-flaky").await.unwrap();

        let sup = DockerEventSupervisor::start(
            Some(fake.clone() as Arc<dyn DockerBackend>),
            DockerWatchConfig {
                tick_interval: Duration::from_millis(50),
                heal_delay_cap: Some(Duration::from_millis(60)),
                ..Default::default()
            },
        );
        sup.wait_connected().await.unwrap();

        sup.register(DockerServiceSpec {
            name: "flaky".to_string(),
            container_name: "svc-flaky".to_string(),
            auto_heal: true,
            idle_timeout_secs: None,
        })
        .await
        .unwrap();

        // Trigger 6 crashes quickly (> Backoff::CIRCUIT_ENDS == 5 -> circuit opens / State::Down).
        let mut observed_backoffs = Vec::new();
        for i in 1..=6u32 {
            fake.emit_lifecycle(LifecycleEventKind::Die, &cid, "svc-flaky", Some(1));
            assert!(
                wait_for(Duration::from_secs(2), || {
                    if let Some(svc) = sup.snapshot().services.iter().find(|s| s.name == "flaky")
                        && let Some(ms) = svc.backoff_ms
                        && svc.recent_crashes == i as usize
                    {
                        observed_backoffs.push(ms);
                        return true;
                    }
                    false
                })
                .await,
                "crash #{i} did not record backoff: {:?}",
                sup.snapshot()
            );
            // For the first 5 crashes, let the heal complete before emitting the next die.
            if i < 6 {
                assert!(
                    wait_for(Duration::from_secs(2), || {
                        sup.snapshot()
                            .services
                            .iter()
                            .any(|s| s.name == "flaky" && s.heals == i as u64)
                    })
                    .await
                );
            } else {
                let svc = sup
                    .snapshot()
                    .services
                    .into_iter()
                    .find(|s| s.name == "flaky")
                    .unwrap();
                assert!(
                    svc.circuit_open,
                    "expected circuit breaker open on crash #6"
                );
                assert_eq!(svc.state, State::Down);
            }
        }

        assert_eq!(observed_backoffs, vec![100, 200, 400, 800, 1_600, 3_200]);

        sup.shutdown().await;
    }

    #[tokio::test]
    async fn clock_jump_defers_pending_heal_via_grace_period() {
        let mut state = WatchState {
            connected: true,
            total_heals: 0,
            services: HashMap::new(),
            grace_until: None,
        };
        let mut svc = TrackedService::new(DockerServiceSpec {
            name: "sleepy".to_string(),
            container_name: "svc-sleepy".to_string(),
            auto_heal: true,
            idle_timeout_secs: None,
        });
        let t0 = Instant::now();
        svc.pending_heal_at = Some(t0 + Duration::from_millis(100));
        state.services.insert("sleepy".to_string(), svc);

        let config = DockerWatchConfig {
            resume_grace: Duration::from_secs(5),
            ..Default::default()
        };
        let mut hb = HeartbeatTracker::new(t0, 1_000_000);
        // Simulate laptop resuming after 60s wall-clock jump while monotonic ticked 1s.
        let t1 = t0 + Duration::from_secs(1);
        check_clock_jump(&mut hb, &mut state, t1, &config);

        assert!(state.grace_until.is_some());
        let grace = state.grace_until.unwrap();
        assert!(state.services["sleepy"].pending_heal_at.unwrap() >= grace);
    }
}
