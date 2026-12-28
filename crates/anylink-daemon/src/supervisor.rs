//! Event-driven child/service supervisor with exponential backoff, circuit
//! breaker, laptop-sleep / clock-jump grace period, and on-demand idle
//! pause/wake with anti-thrashing.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anylink_core::job::Job;
use anylink_core::spawn;
use serde::{Deserialize, Serialize};
use tokio::process::Child;
use tokio::sync::{mpsc, watch};

/// Returns the current wall clock time in Unix milliseconds.
pub fn wall_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Lifecycle state of a supervised service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum State {
    /// Not running: asleep (on-demand) or supervisor is stopping.
    Stopped,
    /// Process launched and waiting to become ready.
    Starting,
    /// Healthy and serving.
    Ready,
    /// Finishing in-flight work before going to sleep.
    Draining,
    /// Ended unexpectedly and waiting `ms` milliseconds before retry.
    Backoff { ms: u64 },
    /// Crashed more than 5 times inside 60 seconds; still retried at max backoff.
    Down,
}

impl State {
    pub fn label(&self) -> &'static str {
        match self {
            State::Stopped => "Stopped",
            State::Starting => "Starting",
            State::Ready => "Ready",
            State::Draining => "Draining",
            State::Backoff { .. } => "Backoff",
            State::Down => "Down",
        }
    }
}

/// Idle sleep and anti-thrashing policy for an on-demand service.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdleRule {
    /// Must remain idle for at least this long before sleeping.
    pub idle_after: Duration,
    /// Must stay up for at least this long before sleeping.
    pub min_up: Duration,
    /// If woken at least this many times inside `warm_window`, stay awake.
    pub warm_wakes: usize,
    /// Window for counting rapid wakes (default: 10 minutes).
    pub warm_window: Duration,
}

impl Default for IdleRule {
    fn default() -> Self {
        Self {
            idle_after: Duration::from_secs(300),
            min_up: Duration::from_secs(60),
            warm_wakes: 3,
            warm_window: Duration::from_secs(600),
        }
    }
}

/// Whether a service runs continuously or sleeps when idle.
#[derive(Clone, Debug, Default)]
pub enum Lifetime {
    #[default]
    Always,
    OnDemand(IdleRule),
}

/// Declarative specification for one supervised process.
#[derive(Clone, Debug)]
pub struct ServiceSpec {
    pub name: String,
    pub program: PathBuf,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub lifetime: Lifetime,
    /// Optional time the process must remain alive before transitioning `Starting -> Ready`.
    pub ready_grace: Duration,
    /// Whether heartbeat loss should restart the service.
    pub monitor_heartbeat: bool,
    /// Optional time allowed for graceful drain before termination.
    pub drain_timeout: Duration,
}

impl ServiceSpec {
    pub fn always(name: impl Into<String>, program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            name: name.into(),
            program: program.into(),
            args,
            cwd: None,
            env: Vec::new(),
            lifetime: Lifetime::Always,
            ready_grace: Duration::from_millis(50),
            monitor_heartbeat: false,
            drain_timeout: Duration::from_secs(10),
        }
    }
}

/// Observable status snapshot for a single supervised service.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceStatus {
    pub name: String,
    pub state: State,
    pub pid: Option<u32>,
    pub restarts: u32,
    pub wakes: u32,
    pub last_start_ms: Option<u64>,
    pub inflight: u32,
}

/// Pure backoff & circuit-breaker state machine (100ms..10s, reset after 60s healthy,
/// >5 crashes in 60s -> `Down`).
#[derive(Debug, Default, Clone)]
pub struct Backoff {
    delay_ms: u64,
    ends: VecDeque<Instant>,
}

impl Backoff {
    pub const FIRST_MS: u64 = 100;
    pub const MAX_MS: u64 = 10_000;
    pub const STABLE: Duration = Duration::from_secs(60);
    pub const CIRCUIT_ENDS: usize = 5;

    /// Records a crash after the service ran for `ran`.
    /// Returns `(delay_ms, is_down)`.
    pub fn on_end(&mut self, now: Instant, ran: Duration) -> (u64, bool) {
        if ran >= Self::STABLE {
            self.delay_ms = 0;
        }
        self.delay_ms = if self.delay_ms == 0 {
            Self::FIRST_MS
        } else {
            (self.delay_ms * 2).min(Self::MAX_MS)
        };
        self.ends.push_back(now);
        while self
            .ends
            .front()
            .is_some_and(|t| now.saturating_duration_since(*t) > Self::STABLE)
        {
            self.ends.pop_front();
        }
        (self.delay_ms, self.ends.len() > Self::CIRCUIT_ENDS)
    }

    /// Resets backoff delay and recent crash history (e.g. after intentional sleep).
    pub fn reset(&mut self) {
        self.delay_ms = 0;
        self.ends.clear();
    }

    /// Number of crashes currently inside the 60s circuit-breaker window.
    pub fn recent_crashes(&self) -> usize {
        self.ends.len()
    }
}

/// Returns `true` when an on-demand service should drain and sleep.
///
/// Anti-thrashing rule: if the last `warm_wakes` wakes (default: 3) occurred inside
/// `warm_window` (default: 10 min) and the most recent wake is still within `warm_window`
/// of `now`, the service stays awake.
pub fn should_sleep(
    rule: &IdleRule,
    now: Instant,
    up_since: Instant,
    last_used: Instant,
    inflight: u32,
    recent_wakes: &VecDeque<Instant>,
) -> bool {
    let n = recent_wakes.len();
    let warm = rule.warm_wakes > 0
        && n >= rule.warm_wakes
        && recent_wakes[n - 1].saturating_duration_since(recent_wakes[n - rule.warm_wakes])
            <= rule.warm_window
        && now.saturating_duration_since(recent_wakes[n - 1]) <= rule.warm_window;

    inflight == 0
        && !warm
        && now.saturating_duration_since(last_used) >= rule.idle_after
        && now.saturating_duration_since(up_since) >= rule.min_up
}

/// Heartbeat outcome returned by [`HeartbeatTracker::evaluate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeartbeatHealth {
    Healthy,
    /// A clock jump or supervisor stall (e.g. laptop sleep/resume) occurred; grace granted.
    GracePeriod,
    /// Missed heartbeats with normal clock progression; service should be restarted.
    TimedOut,
}

/// Tracks heartbeats alongside monotonic stall and wall-clock jump detection so
/// laptop sleep/hibernate grants a grace period instead of causing mass restarts.
#[derive(Clone, Debug)]
pub struct HeartbeatTracker {
    pub miss_threshold: Duration,
    pub stall_threshold: Duration,
    pub resume_jump: Duration,
    last_heartbeat: Instant,
    last_tick: Instant,
    last_wall_ms: i64,
}

impl HeartbeatTracker {
    pub const DEFAULT_MISSES: Duration = Duration::from_secs(3);
    pub const DEFAULT_STALL: Duration = Duration::from_secs(2);
    pub const DEFAULT_RESUME_JUMP: Duration = Duration::from_secs(5);

    pub fn new(now: Instant, wall_now_ms: i64) -> Self {
        Self {
            miss_threshold: Self::DEFAULT_MISSES,
            stall_threshold: Self::DEFAULT_STALL,
            resume_jump: Self::DEFAULT_RESUME_JUMP,
            last_heartbeat: now,
            last_tick: now,
            last_wall_ms: wall_now_ms,
        }
    }

    pub fn record_heartbeat(&mut self, now: Instant) {
        self.last_heartbeat = now;
    }

    /// Evaluates heartbeat health at `(now, wall_now_ms)` on a periodic supervisor tick.
    pub fn evaluate(&mut self, now: Instant, wall_now_ms: i64) -> HeartbeatHealth {
        let mono_delta = now.saturating_duration_since(self.last_tick);
        let wall_delta_ms = wall_now_ms - self.last_wall_ms;
        let mono_delta_ms = mono_delta.as_millis() as i64;
        let drift_ms = (wall_delta_ms - mono_delta_ms).abs();

        self.last_tick = now;
        self.last_wall_ms = wall_now_ms;

        if mono_delta > self.stall_threshold || drift_ms > self.resume_jump.as_millis() as i64 {
            self.last_heartbeat = now;
            return HeartbeatHealth::GracePeriod;
        }

        if now.saturating_duration_since(self.last_heartbeat) > self.miss_threshold {
            HeartbeatHealth::TimedOut
        } else {
            HeartbeatHealth::Healthy
        }
    }
}

enum Cmd {
    Wake,
    Touch,
    Drain,
    Heartbeat { inflight: u32 },
}

enum RunEnd {
    Crashed,
    Slept,
    Stopping,
}

struct Shared {
    status: watch::Sender<Vec<ServiceStatus>>,
    cmds: HashMap<String, mpsc::UnboundedSender<Cmd>>,
}

/// Running supervisor managing a set of local services.
pub struct Supervisor {
    shared: Arc<Shared>,
    stop: watch::Sender<bool>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl Supervisor {
    /// Starts all `Lifetime::Always` services immediately; `OnDemand` services wait for `wake`.
    pub fn start(specs: Vec<ServiceSpec>) -> Self {
        let initial: Vec<ServiceStatus> = specs
            .iter()
            .map(|s| ServiceStatus {
                name: s.name.clone(),
                state: if matches!(s.lifetime, Lifetime::Always) {
                    State::Starting
                } else {
                    State::Stopped
                },
                pid: None,
                restarts: 0,
                wakes: 0,
                last_start_ms: None,
                inflight: 0,
            })
            .collect();

        let (status, _) = watch::channel(initial);
        let mut cmds = HashMap::new();
        let mut rxs = Vec::with_capacity(specs.len());
        for s in &specs {
            let (tx, rx) = mpsc::unbounded_channel();
            cmds.insert(s.name.clone(), tx);
            rxs.push(rx);
        }

        let shared = Arc::new(Shared { status, cmds });
        let (stop, _) = watch::channel(false);

        let tasks = specs
            .into_iter()
            .zip(rxs)
            .enumerate()
            .map(|(i, (spec, rx))| {
                tokio::spawn(run_service(
                    i,
                    spec,
                    Arc::clone(&shared),
                    rx,
                    stop.subscribe(),
                ))
            })
            .collect();

        Self {
            shared,
            stop,
            tasks,
        }
    }

    pub fn status(&self) -> watch::Receiver<Vec<ServiceStatus>> {
        self.shared.status.subscribe()
    }

    pub fn snapshot(&self) -> Vec<ServiceStatus> {
        self.shared.status.borrow().clone()
    }

    pub fn wake(&self, name: &str) {
        if let Some(tx) = self.shared.cmds.get(name) {
            let _ = tx.send(Cmd::Wake);
        }
    }

    pub fn touch(&self, name: &str) {
        if let Some(tx) = self.shared.cmds.get(name) {
            let _ = tx.send(Cmd::Touch);
        }
    }

    pub fn drain(&self, name: &str) {
        if let Some(tx) = self.shared.cmds.get(name) {
            let _ = tx.send(Cmd::Drain);
        }
    }

    pub fn heartbeat(&self, name: &str, inflight: u32) {
        if let Some(tx) = self.shared.cmds.get(name) {
            let _ = tx.send(Cmd::Heartbeat { inflight });
        }
    }

    pub async fn shutdown(self) {
        let _ = self.stop.send(true);
        for task in self.tasks {
            let _ = task.await;
        }
    }
}

fn update_status(shared: &Shared, idx: usize, f: impl FnOnce(&mut ServiceStatus)) {
    shared.status.send_if_modified(|list| {
        let before = list[idx].clone();
        f(&mut list[idx]);
        list[idx] != before
    });
}

async fn run_service(
    idx: usize,
    spec: ServiceSpec,
    shared: Arc<Shared>,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    stop: watch::Receiver<bool>,
) {
    let mut backoff = Backoff::default();
    let mut restarts = 0u32;
    let mut wakes = 0u32;
    let mut recent_wakes: VecDeque<Instant> = VecDeque::new();
    let mut wanted = matches!(spec.lifetime, Lifetime::Always);

    let wait_stop = || {
        let mut rx = stop.clone();
        async move {
            let _ = rx.wait_for(|v| *v).await;
        }
    };

    loop {
        if *stop.borrow() {
            break;
        }

        if !wanted {
            update_status(&shared, idx, |s| {
                s.state = State::Stopped;
                s.pid = None;
                s.inflight = 0;
            });
            tokio::select! {
                cmd = cmds.recv() => match cmd {
                    Some(Cmd::Wake) => {
                        wanted = true;
                        wakes += 1;
                        recent_wakes.push_back(Instant::now());
                        while recent_wakes.len() > 32 {
                            recent_wakes.pop_front();
                        }
                        update_status(&shared, idx, |s| s.wakes = wakes);
                        tracing::info!(service = %spec.name, wakes, "waking on-demand service");
                    }
                    Some(Cmd::Touch | Cmd::Drain | Cmd::Heartbeat { .. }) => continue,
                    None => break,
                },
                _ = wait_stop() => break,
            }
        }

        update_status(&shared, idx, |s| {
            s.state = State::Starting;
            s.pid = None;
        });

        let launched = Instant::now();
        let mut ran_from = launched;
        let end = match launch_child(&spec) {
            Err(e) => {
                tracing::warn!(service = %spec.name, error = %e, "failed to launch service");
                RunEnd::Crashed
            }
            Ok((child, job)) => {
                supervise_child(
                    idx,
                    &spec,
                    &shared,
                    child,
                    job,
                    &mut cmds,
                    &stop,
                    launched,
                    &mut ran_from,
                    &recent_wakes,
                )
                .await
            }
        };

        match end {
            RunEnd::Stopping => break,
            RunEnd::Slept => {
                wanted = false;
                backoff.reset();
                tracing::info!(service = %spec.name, "service drained and asleep");
                continue;
            }
            RunEnd::Crashed => {}
        }

        if *stop.borrow() {
            break;
        }

        let (delay_ms, is_down) = backoff.on_end(Instant::now(), ran_from.elapsed());
        restarts += 1;
        update_status(&shared, idx, |s| {
            s.state = if is_down {
                State::Down
            } else {
                State::Backoff { ms: delay_ms }
            };
            s.pid = None;
            s.restarts = restarts;
            s.inflight = 0;
        });

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
            _ = wait_stop() => break,
        }
    }

    update_status(&shared, idx, |s| {
        s.state = State::Stopped;
        s.pid = None;
        s.inflight = 0;
    });
}

#[allow(clippy::too_many_arguments)]
async fn supervise_child(
    idx: usize,
    spec: &ServiceSpec,
    shared: &Arc<Shared>,
    mut child: Child,
    job: Option<Job>,
    cmds: &mut mpsc::UnboundedReceiver<Cmd>,
    stop: &watch::Receiver<bool>,
    launched: Instant,
    ran_from: &mut Instant,
    recent_wakes: &VecDeque<Instant>,
) -> RunEnd {
    let mut stop_rx = stop.clone();
    update_status(shared, idx, |s| s.pid = child.id());

    // Brief grace period before marking Ready to catch immediate spawn exits.
    if !spec.ready_grace.is_zero() {
        tokio::select! {
            _ = child.wait() => {
                if let Some(j) = job { j.terminate(); }
                return if *stop_rx.borrow() { RunEnd::Stopping } else { RunEnd::Crashed };
            }
            _ = tokio::time::sleep(spec.ready_grace) => {}
            _ = async { let _ = stop_rx.wait_for(|v| *v).await; } => {
                if let Some(j) = job { j.terminate(); }
                let _ = child.start_kill();
                let _ = child.wait().await;
                return RunEnd::Stopping;
            }
        }
    }

    let up_since = Instant::now();
    *ran_from = up_since;
    let start_ms = launched.elapsed().as_millis() as u64;
    update_status(shared, idx, |s| {
        s.state = State::Ready;
        s.last_start_ms = Some(start_ms);
    });

    let mut last_used = up_since;
    let mut inflight = 0u32;
    let mut heartbeats = HeartbeatTracker::new(up_since, wall_ms());
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    let end = loop {
        tokio::select! {
            st = child.wait() => {
                tracing::warn!(service = %spec.name, status = ?st, "service exited");
                break RunEnd::Crashed;
            }
            cmd = cmds.recv() => match cmd {
                Some(Cmd::Wake | Cmd::Touch) => {
                    last_used = Instant::now();
                }
                Some(Cmd::Heartbeat { inflight: n }) => {
                    heartbeats.record_heartbeat(Instant::now());
                    inflight = n;
                    update_status(shared, idx, |s| s.inflight = n);
                }
                Some(Cmd::Drain) => {
                    update_status(shared, idx, |s| s.state = State::Draining);
                    break RunEnd::Slept;
                }
                None => break RunEnd::Stopping,
            },
            _ = tick.tick() => {
                let now = Instant::now();
                let health = heartbeats.evaluate(now, wall_ms());
                if health == HeartbeatHealth::GracePeriod {
                    tracing::info!(service = %spec.name, "clock jump or stall detected; heartbeat grace granted");
                } else if spec.monitor_heartbeat && health == HeartbeatHealth::TimedOut {
                    tracing::warn!(service = %spec.name, "heartbeat timed out; restarting service");
                    break RunEnd::Crashed;
                }

                if let Lifetime::OnDemand(rule) = &spec.lifetime {
                    if should_sleep(rule, now, up_since, last_used, inflight, recent_wakes) {
                        update_status(shared, idx, |s| s.state = State::Draining);
                        break RunEnd::Slept;
                    }
                }
            }
            _ = async { let _ = stop_rx.wait_for(|v| *v).await; } => {
                break RunEnd::Stopping;
            }
        }
    };

    if matches!(end, RunEnd::Slept) {
        let _ = tokio::time::timeout(spec.drain_timeout, child.wait()).await;
    }

    if let Some(j) = job {
        j.terminate();
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
    end
}

fn launch_child(spec: &ServiceSpec) -> std::io::Result<(Child, Option<Job>)> {
    let mut cmd = spawn::tokio_command(&spec.program);
    cmd.args(&spec.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    let child = cmd.spawn()?;
    let job = match (Job::kill_on_close(), child.id()) {
        (Ok(j), Some(pid)) => j.assign_pid(pid).ok().map(|()| j),
        _ => None,
    };
    Ok((child, job))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_caps_and_resets() {
        let mut b = Backoff::default();
        let t = Instant::now();
        let quick = Duration::from_millis(10);
        let waits: Vec<u64> = (0..9)
            .map(|k| b.on_end(t + Duration::from_secs(k * 30), quick).0)
            .collect();
        assert_eq!(
            waits,
            vec![100, 200, 400, 800, 1_600, 3_200, 6_400, 10_000, 10_000]
        );
        let (after_healthy, down) = b.on_end(t + Duration::from_secs(400), Duration::from_secs(60));
        assert_eq!(after_healthy, 100);
        assert!(!down);
    }

    #[test]
    fn circuit_opens_after_five_quick_ends_and_expires() {
        let mut b = Backoff::default();
        let t = Instant::now();
        let quick = Duration::from_millis(50);
        let downs: Vec<bool> = (0..7)
            .map(|k| b.on_end(t + Duration::from_secs(k), quick).1)
            .collect();
        assert_eq!(downs, vec![false, false, false, false, false, true, true]);
        assert!(b.recent_crashes() > Backoff::CIRCUIT_ENDS);

        // Crashes older than 60s drop out of the window.
        let (_, down_later) = b.on_end(t + Duration::from_secs(200), quick);
        assert!(!down_later);
        assert_eq!(b.recent_crashes(), 1);
    }

    #[test]
    fn sleep_rule_and_anti_thrashing_three_wakes_in_ten_minutes() {
        let rule = IdleRule {
            idle_after: Duration::from_secs(300),
            min_up: Duration::from_secs(60),
            warm_wakes: 3,
            warm_window: Duration::from_secs(600),
        };
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let none = VecDeque::new();

        assert!(should_sleep(&rule, at(400), t0, t0, 0, &none));
        assert!(
            !should_sleep(&rule, at(400), t0, t0, 1, &none),
            "inflight blocks sleep"
        );
        assert!(
            !should_sleep(&rule, at(400), t0, at(200), 0, &none),
            "recently used"
        );

        let fast = IdleRule {
            idle_after: Duration::from_secs(1),
            ..rule.clone()
        };
        assert!(
            !should_sleep(&fast, at(30), t0, t0, 0, &none),
            "min_up not met"
        );

        // 3 wakes within 10 minutes -> stay warm/awake.
        let warm: VecDeque<Instant> = [at(0), at(300), at(590)].into();
        assert!(!should_sleep(&rule, at(950), at(590), at(590), 0, &warm));
        // After warm window expires from newest wake -> sleep allowed again.
        assert!(should_sleep(&rule, at(1_300), at(590), at(590), 0, &warm));

        // 3 wakes spread beyond 10 minutes -> not warm.
        let spread: VecDeque<Instant> = [at(0), at(400), at(800)].into();
        assert!(should_sleep(&rule, at(1_150), at(800), at(800), 0, &spread));
    }

    #[test]
    fn heartbeat_clock_jump_and_stall_grant_grace_period() {
        let t0 = Instant::now();
        let mut hb = HeartbeatTracker::new(t0, 1_000_000);

        // Normal 1s tick keeps it healthy.
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(1), 1_001_000),
            HeartbeatHealth::Healthy
        );

        // Wall-clock jumped forward by 60s while monotonic moved 1s (laptop sleep/resume).
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(2), 1_061_000),
            HeartbeatHealth::GracePeriod
        );

        // Immediately after grace period, 1s later is healthy (not timed out).
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(3), 1_062_000),
            HeartbeatHealth::Healthy
        );

        // Monotonic stall > 2s also grants grace.
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(9), 1_068_000),
            HeartbeatHealth::GracePeriod
        );

        // Steady ticks with no heartbeat eventually time out after > 3s.
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(10), 1_069_000),
            HeartbeatHealth::Healthy
        );
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(11), 1_070_000),
            HeartbeatHealth::Healthy
        );
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(12), 1_071_000),
            HeartbeatHealth::Healthy
        );
        assert_eq!(
            hb.evaluate(t0 + Duration::from_secs(13), 1_072_000),
            HeartbeatHealth::TimedOut
        );
    }
}
