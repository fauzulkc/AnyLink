import { useCallback, useEffect, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import type {
  ActiveTab,
  DaemonOverview,
  DoctorReport,
  RegistrySnapshot,
  ServiceView,
  UnlinkOutcome,
} from "./types";

interface Toast {
  tone: "ok" | "err" | "info";
  message: string;
}

interface UnlinkConfirm {
  kind: "docker" | "wsl";
  name: string;
  hostPath: string;
  isSymlink: boolean;
}

const isTauriEnv = () =>
  typeof window !== "undefined" &&
  ("__TAURI_INTERNALS__" in window || "__TAURI__" in window);

function serviceBadgeTone(state: string): "ok" | "warn" | "err" | "" {
  const s = state.toLowerCase();
  if (s === "ready" || s === "running") return "ok";
  if (s === "starting" || s === "draining" || s === "backoff") return "warn";
  if (s === "down" || s === "error" || s === "failed") return "err";
  return "";
}

function containerBadgeTone(state: string): "ok" | "warn" | "err" | "" {
  const s = state.toLowerCase();
  if (s === "running") return "ok";
  if (s === "created" || s === "restarting" || s === "paused") return "warn";
  if (s === "exited" || s === "dead" || s === "missing") return "err";
  return "";
}

function formatEpoch(ms: number | null): string {
  if (!ms) return "—";
  try {
    return new Date(ms).toLocaleTimeString();
  } catch {
    return "—";
  }
}

export default function App() {
  const [tab, setTab] = useState<ActiveTab>("overview");
  const [daemon, setDaemon] = useState<DaemonOverview | null>(null);
  const [registry, setRegistry] = useState<RegistrySnapshot | null>(null);
  const [doctor, setDoctor] = useState<DoctorReport | null>(null);
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [autoPoll, setAutoPoll] = useState(true);
  const [lastRefreshed, setLastRefreshed] = useState<string>("—");
  const [toast, setToast] = useState<Toast | null>(null);
  const [confirmUnlink, setConfirmUnlink] = useState<UnlinkConfirm | null>(null);
  const toastTimer = useRef<number | null>(null);

  const showToast = useCallback((tone: Toast["tone"], message: string) => {
    setToast({ tone, message });
    if (toastTimer.current) {
      window.clearTimeout(toastTimer.current);
    }
    toastTimer.current = window.setTimeout(() => setToast(null), 5000);
  }, []);

  const refreshDaemon = useCallback(async () => {
    if (!isTauriEnv()) return;
    try {
      const overview = await invoke<DaemonOverview>("daemon_status");
      setDaemon(overview);
    } catch (err) {
      showToast("err", `Daemon status failed: ${String(err)}`);
    }
  }, [showToast]);

  const refreshRegistry = useCallback(async () => {
    if (!isTauriEnv()) return;
    try {
      const snap = await invoke<RegistrySnapshot>("list_sandboxes_and_links");
      setRegistry(snap);
    } catch (err) {
      showToast("err", `Registry scan failed: ${String(err)}`);
    }
  }, [showToast]);

  const refreshDoctor = useCallback(async () => {
    if (!isTauriEnv()) return;
    try {
      const report = await invoke<DoctorReport>("run_doctor");
      setDoctor(report);
    } catch (err) {
      showToast("err", `Doctor check failed: ${String(err)}`);
    }
  }, [showToast]);

  const refreshAll = useCallback(
    async (includeDoctor = true) => {
      if (!isTauriEnv()) {
        showToast("info", "Running in browser preview mode (Tauri IPC unavailable).");
        return;
      }
      setBusyAction("refresh");
      try {
        const tasks: Promise<unknown>[] = [refreshDaemon(), refreshRegistry()];
        if (includeDoctor) tasks.push(refreshDoctor());
        await Promise.all(tasks);
        setLastRefreshed(new Date().toLocaleTimeString());
      } finally {
        setBusyAction(null);
      }
    },
    [refreshDaemon, refreshRegistry, refreshDoctor, showToast]
  );

  useEffect(() => {
    void refreshAll(true);
    return () => {
      if (toastTimer.current) window.clearTimeout(toastTimer.current);
    };
  }, [refreshAll]);

  useEffect(() => {
    if (!autoPoll || !isTauriEnv()) return;
    const id = window.setInterval(() => {
      void refreshDaemon();
      setLastRefreshed(new Date().toLocaleTimeString());
    }, 4000);
    return () => window.clearInterval(id);
  }, [autoPoll, refreshDaemon]);

  const handleDaemonStart = async () => {
    setBusyAction("start");
    try {
      const overview = await invoke<DaemonOverview>("daemon_start");
      setDaemon(overview);
      showToast("ok", `Daemon connected at ${overview.endpoint}`);
      void refreshDoctor();
    } catch (err) {
      showToast("err", `Could not start daemon: ${String(err)}`);
    } finally {
      setBusyAction(null);
    }
  };

  const handleDaemonStop = async () => {
    setBusyAction("stop");
    try {
      const overview = await invoke<DaemonOverview>("daemon_stop");
      setDaemon(overview);
      showToast("info", "Daemon stopped cleanly.");
      void refreshDoctor();
    } catch (err) {
      showToast("err", `Could not stop daemon: ${String(err)}`);
    } finally {
      setBusyAction(null);
    }
  };

  const handleServiceAction = async (kind: "wake" | "drain", name: string) => {
    const key = `${kind}:${name}`;
    setBusyAction(key);
    try {
      const cmd = kind === "wake" ? "daemon_wake" : "daemon_drain";
      const overview = await invoke<DaemonOverview>(cmd, { name });
      setDaemon(overview);
      showToast("ok", `${kind === "wake" ? "Woke" : "Draining"} service '${name}'.`);
    } catch (err) {
      showToast("err", String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleConfirmUnlink = async () => {
    if (!confirmUnlink) return;
    const { kind, name } = confirmUnlink;
    setBusyAction(`unlink:${kind}:${name}`);
    try {
      const outcome = await invoke<UnlinkOutcome>("unlink_entry", { kind, name });
      showToast("ok", outcome.message);
      setConfirmUnlink(null);
      await refreshRegistry();
    } catch (err) {
      showToast("err", `Unlink refused: ${String(err)}`);
      setConfirmUnlink(null);
    } finally {
      setBusyAction(null);
    }
  };

  const copyText = async (value: string, label: string) => {
    try {
      await navigator.clipboard.writeText(value);
      showToast("info", `Copied ${label}.`);
    } catch {
      showToast("err", `Clipboard unavailable for ${label}.`);
    }
  };

  const services: ServiceView[] = daemon?.services ?? [];
  const readyServices = services.filter((s) => s.state.toLowerCase() === "ready").length;
  const totalSandboxes = registry?.sandboxes.length ?? 0;
  const totalWslLinks = registry?.wsl_links.length ?? 0;
  const healthyChecks = doctor?.checks.filter((c) => c.status === "healthy").length ?? 0;
  const totalChecks = doctor?.checks.length ?? 0;

  return (
    <div className="app-shell">
      {/* Persistent Daemon Control Bar */}
      <header className="control-bar">
        <div className="brand-group">
          <div className="brand-mark" aria-hidden="true">
            <svg width="20" height="20" viewBox="0 0 24 24" fill="none">
              <g transform="rotate(-35 12 12)">
                <rect
                  x="3.2"
                  y="8.4"
                  width="9.4"
                  height="7.2"
                  rx="3.6"
                  stroke="#22d3ee"
                  strokeWidth="2.1"
                />
                <rect
                  x="11.4"
                  y="8.4"
                  width="9.4"
                  height="7.2"
                  rx="3.6"
                  stroke="#edf1f7"
                  strokeWidth="2.1"
                />
              </g>
            </svg>
          </div>
          <div>
            <div className="brand-title">
              <h1>AnyLink Desktop</h1>
              <span className="brand-version">v{doctor?.version ?? "2.0.0"}</span>
            </div>
          </div>

          <span className={`badge ${daemon?.connected ? "ok" : "warn"}`}>
            <span className={`status-dot ${daemon?.connected ? "ok" : "warn"}`} />
            {daemon?.connected ? "Daemon Online" : "Daemon Offline"}
            {daemon?.pid ? <span className="mono">PID {daemon.pid}</span> : null}
          </span>

          <button
            type="button"
            className="ipc-chip"
            title="Click to copy IPC endpoint"
            onClick={() => daemon?.endpoint && void copyText(daemon.endpoint, "IPC endpoint")}
          >
            <svg width="12" height="12" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2">
              <rect x="9" y="9" width="13" height="13" rx="2" />
              <path d="M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1" />
            </svg>
            <span>{daemon?.endpoint ?? "Connecting to local IPC…"}</span>
          </button>
        </div>

        <div className="control-actions">
          <button
            type="button"
            className="btn btn-ok"
            disabled={daemon?.connected || busyAction !== null || !isTauriEnv()}
            onClick={() => void handleDaemonStart()}
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="currentColor">
              <path d="M8 5v14l11-7z" />
            </svg>
            {busyAction === "start" ? "Starting…" : "Start"}
          </button>
          <button
            type="button"
            className="btn btn-danger"
            disabled={!daemon?.connected || busyAction !== null || !isTauriEnv()}
            onClick={() => void handleDaemonStop()}
          >
            <svg width="12" height="12" viewBox="0 0 24 24" fill="currentColor">
              <rect x="6" y="6" width="12" height="12" rx="1.5" />
            </svg>
            {busyAction === "stop" ? "Stopping…" : "Stop"}
          </button>
          <button
            type="button"
            className="btn btn-primary"
            disabled={busyAction !== null}
            onClick={() => void refreshAll(true)}
          >
            <svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="2.1">
              <path d="M21 12a9 9 0 1 1-2.64-6.36" />
              <polyline points="21 3 21 9 15 9" />
            </svg>
            {busyAction === "refresh" ? "Syncing…" : "Refresh"}
          </button>
        </div>
      </header>

      <main className="workspace">
        {toast ? (
          <div className={`toast ${toast.tone}`} role="status">
            <span>{toast.message}</span>
            <button type="button" className="btn btn-ghost btn-sm" onClick={() => setToast(null)}>
              Dismiss
            </button>
          </div>
        ) : null}

        {/* KPI Overview Strip */}
        <section className="kpi-strip" aria-label="System summary">
          <div className="kpi-card" onClick={() => setTab("services")}>
            <div className="kpi-label">
              <span>Daemon IPC</span>
              <span className={`status-dot ${daemon?.connected ? "ok" : "warn"}`} />
            </div>
            <div className="kpi-value">{daemon?.connected ? "Connected" : "Stopped"}</div>
            <div className="kpi-sub">
              {daemon?.connected
                ? daemon.embedded
                  ? "Embedded companion supervisor"
                  : "External local daemon"
                : daemon?.error ?? "Click Start to launch local supervisor"}
            </div>
          </div>

          <div className="kpi-card" onClick={() => setTab("services")}>
            <div className="kpi-label">
              <span>Supervised Services</span>
              <span className="mono">{services.length}</span>
            </div>
            <div className="kpi-value">
              {readyServices} <span style={{ color: "var(--text-muted)", fontSize: 14 }}>/ {services.length} ready</span>
            </div>
            <div className="kpi-sub">
              {services.length > 0
                ? `${services.reduce((acc, s) => acc + s.heal_count, 0)} total heals/restarts`
                : "Register services via anylink daemon"}
            </div>
          </div>

          <div className="kpi-card" onClick={() => setTab("sandboxes")}>
            <div className="kpi-label">
              <span>Sandboxes & Links</span>
              <span className="mono">{totalSandboxes + totalWslLinks}</span>
            </div>
            <div className="kpi-value">
              {totalSandboxes} <span style={{ color: "var(--text-muted)", fontSize: 14 }}>docker · {totalWslLinks} wsl</span>
            </div>
            <div className="kpi-sub">
              Non-recursive symlink safety enabled
            </div>
          </div>

          <div className="kpi-card" onClick={() => setTab("doctor")}>
            <div className="kpi-label">
              <span>Doctor Health</span>
              <span className={`status-dot ${doctor?.status === "healthy" ? "ok" : doctor ? "warn" : ""}`} />
            </div>
            <div className="kpi-value">
              {doctor ? (doctor.status === "healthy" ? "Healthy" : "Degraded") : "—"}
            </div>
            <div className="kpi-sub">
              {doctor ? `${healthyChecks}/${totalChecks} checks passing · ${doctor.platform}` : "Running native checks…"}
            </div>
          </div>
        </section>

        {/* Tabs */}
        <nav className="tab-bar" aria-label="Primary views">
          <div className="tabs">
            {(
              [
                { id: "overview", label: "Overview", count: null },
                { id: "services", label: "Services", count: services.length },
                { id: "sandboxes", label: "Sandboxes & Links", count: totalSandboxes + totalWslLinks },
                { id: "doctor", label: "Doctor", count: totalChecks || null },
              ] as const
            ).map((item) => (
              <button
                key={item.id}
                type="button"
                className={`tab-btn ${tab === item.id ? "active" : ""}`}
                onClick={() => setTab(item.id)}
              >
                {item.label}
                {item.count !== null ? <span className="tab-count">{item.count}</span> : null}
              </button>
            ))}
          </div>

          <div className="poll-meta">
            <label className="poll-toggle">
              <input
                type="checkbox"
                checked={autoPoll}
                onChange={(e) => setAutoPoll(e.target.checked)}
              />
              Live poll (4s)
            </label>
            <span className="mono">Synced {lastRefreshed}</span>
          </div>
        </nav>

        {/* Active Views */}
        {tab === "overview" ? (
          <div className="overview-grid">
            <ServicesPanel
              daemon={daemon}
              services={services}
              busyAction={busyAction}
              onAction={handleServiceAction}
              onStartDaemon={handleDaemonStart}
            />
            <SandboxesPanel
              registry={registry}
              busyAction={busyAction}
              onCopy={copyText}
              onRefresh={refreshRegistry}
              onRequestUnlink={setConfirmUnlink}
            />
            <DoctorPanel
              doctor={doctor}
              busy={busyAction === "refresh"}
              onRun={() => void refreshDoctor()}
              compact
            />
          </div>
        ) : null}

        {tab === "services" ? (
          <ServicesPanel
            daemon={daemon}
            services={services}
            busyAction={busyAction}
            onAction={handleServiceAction}
            onStartDaemon={handleDaemonStart}
          />
        ) : null}

        {tab === "sandboxes" ? (
          <SandboxesPanel
            registry={registry}
            busyAction={busyAction}
            onCopy={copyText}
            onRefresh={refreshRegistry}
            onRequestUnlink={setConfirmUnlink}
          />
        ) : null}

        {tab === "doctor" ? (
          <DoctorPanel
            doctor={doctor}
            busy={busyAction === "refresh"}
            onRun={() => void refreshDoctor()}
          />
        ) : null}
      </main>

      {/* Safe Unlink Confirmation Modal */}
      {confirmUnlink ? (
        <div className="modal-backdrop" role="dialog" aria-modal="true" aria-labelledby="unlink-title">
          <div className="modal-card">
            <h3 id="unlink-title">Unlink “{confirmUnlink.name}”?</h3>
            <p>
              AnyLink verifies the target using non-recursive{" "}
              <code className="mono">symlink_metadata</code> before removal. Regular files and
              directories are never deleted.
            </p>
            <div className="modal-path">{confirmUnlink.hostPath || "(no host path recorded)"}</div>
            <p>
              Detected target type:{" "}
              <strong>
                {confirmUnlink.isSymlink
                  ? "Symbolic link / NTFS junction (safe to remove)"
                  : "Not currently a symlink (registry cleanup only if absent; refuses regular dirs)"}
              </strong>
            </p>
            <div className="modal-actions">
              <button type="button" className="btn" onClick={() => setConfirmUnlink(null)}>
                Cancel
              </button>
              <button
                type="button"
                className="btn btn-danger"
                disabled={busyAction !== null}
                onClick={() => void handleConfirmUnlink()}
              >
                {busyAction?.startsWith("unlink:") ? "Unlinking…" : "Safe Unlink"}
              </button>
            </div>
          </div>
        </div>
      ) : null}
    </div>
  );
}

interface ServicesPanelProps {
  daemon: DaemonOverview | null;
  services: ServiceView[];
  busyAction: string | null;
  onAction: (kind: "wake" | "drain", name: string) => Promise<void>;
  onStartDaemon: () => Promise<void>;
}

function ServicesPanel({
  daemon,
  services,
  busyAction,
  onAction,
  onStartDaemon,
}: ServicesPanelProps) {
  return (
    <section className="panel" aria-label="Supervised services">
      <div className="panel-header">
        <div className="panel-title-group">
          <h2 className="panel-title">
            Supervised Services
            <span className="badge accent mono">{services.length}</span>
          </h2>
          <span className="panel-desc">
            Live state from <code className="mono">DaemonCommand::Status</code> with backoff, heal
            counts, and on-demand Wake / Drain controls.
          </span>
        </div>
        {daemon?.idem_db ? (
          <span className="badge mono" title={daemon.idem_db}>
            SQLite WAL
          </span>
        ) : null}
      </div>

      <div className="panel-body">
        {!daemon?.connected ? (
          <div className="empty-state">
            <strong>AnyLink daemon is not running</strong>
            <p>
              Start the local owner-only IPC daemon to inspect supervised services, receive crash
              events, and trigger Wake / Drain actions.
            </p>
            <button type="button" className="btn btn-ok" onClick={() => void onStartDaemon()}>
              Start Local Daemon
            </button>
          </div>
        ) : services.length === 0 ? (
          <div className="empty-state">
            <strong>No services currently registered</strong>
            <p>
              The daemon is healthy and listening on <code className="mono">{daemon.endpoint}</code>.
              Create a sandbox or run <code className="mono">anylink mesh up</code> to register
              supervised containers.
            </p>
          </div>
        ) : (
          <div className="table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>Service</th>
                  <th>State</th>
                  <th>PID</th>
                  <th>Restarts</th>
                  <th>Heals</th>
                  <th>Wakes</th>
                  <th>In-Flight</th>
                  <th>Last Event</th>
                  <th style={{ textAlign: "right" }}>Controls</th>
                </tr>
              </thead>
              <tbody>
                {services.map((svc) => (
                  <tr key={svc.name}>
                    <td>
                      <div className="cell-primary">{svc.name}</div>
                      {svc.container_name ? (
                        <div className="cell-sub mono">
                          {svc.container_name}
                          {svc.auto_heal ? " · auto-heal" : ""}
                        </div>
                      ) : null}
                    </td>
                    <td>
                      <span className={`badge ${serviceBadgeTone(svc.state)}`}>
                        {svc.state}
                        {svc.backoff_ms ? ` ${svc.backoff_ms}ms` : ""}
                      </span>
                    </td>
                    <td className="mono">{svc.pid ?? "—"}</td>
                    <td className="mono">{svc.restarts}</td>
                    <td className="mono">{svc.heal_count}</td>
                    <td className="mono">{svc.wakes}</td>
                    <td className="mono">{svc.inflight}</td>
                    <td className="mono">{formatEpoch(svc.last_event_ms ?? svc.last_start_ms)}</td>
                    <td>
                      <div className="row-actions">
                        <button
                          type="button"
                          className="btn btn-ok btn-sm"
                          disabled={busyAction !== null}
                          onClick={() => void onAction("wake", svc.name)}
                        >
                          Wake
                        </button>
                        <button
                          type="button"
                          className="btn btn-warn btn-sm"
                          disabled={busyAction !== null}
                          onClick={() => void onAction("drain", svc.name)}
                        >
                          Drain
                        </button>
                      </div>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        )}
      </div>
    </section>
  );
}

interface SandboxesPanelProps {
  registry: RegistrySnapshot | null;
  busyAction: string | null;
  onCopy: (value: string, label: string) => Promise<void>;
  onRefresh: () => Promise<void>;
  onRequestUnlink: (item: UnlinkConfirm) => void;
}

function SandboxesPanel({
  registry,
  busyAction,
  onCopy,
  onRefresh,
  onRequestUnlink,
}: SandboxesPanelProps) {
  const sandboxes = registry?.sandboxes ?? [];
  const wslLinks = registry?.wsl_links ?? [];

  return (
    <section className="panel" aria-label="Sandboxes and links">
      <div className="panel-header">
        <div className="panel-title-group">
          <h2 className="panel-title">
            Sandboxes & Links
            <span className="badge accent mono">{sandboxes.length + wslLinks.length}</span>
          </h2>
          <span className="panel-desc">
            Powered by <code className="mono">anylink-core</code> registry loader and safe
            non-recursive symlink/junction checks.
          </span>
        </div>
        <button
          type="button"
          className="btn btn-sm"
          disabled={busyAction !== null}
          onClick={() => void onRefresh()}
        >
          Reload Registries
        </button>
      </div>

      <div className="panel-body">
        {registry?.warnings.map((w, i) => (
          <div key={i} className="warning-box">
            {w}
          </div>
        ))}

        {/* Docker Reverse Sandboxes */}
        <div className="subsection">
          <div className="subsection-title">
            <span>Docker Reverse Sandboxes</span>
            <span className="mono">{sandboxes.length}</span>
          </div>
          {sandboxes.length === 0 ? (
            <div className="empty-state" style={{ padding: "18px 12px" }}>
              <strong>No Docker sandboxes registered</strong>
              <p>
                Entries from <code className="mono">~/.wsl-linker-experimental/config.json</code>{" "}
                will appear here with live container state and mount strategy.
              </p>
            </div>
          ) : (
            <div className="table-wrap">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Sandbox</th>
                    <th>Strategy</th>
                    <th>Host Path</th>
                    <th>Container</th>
                    <th>Link</th>
                    <th style={{ textAlign: "right" }}>Action</th>
                  </tr>
                </thead>
                <tbody>
                  {sandboxes.map((sb) => (
                    <tr key={`sb-${sb.name}`}>
                      <td>
                        <div className="cell-primary">{sb.name}</div>
                        <div className="cell-sub mono">
                          {sb.image || "unknown image"}
                          {sb.ssh_port ? ` · 127.0.0.1:${sb.ssh_port}` : ""}
                        </div>
                      </td>
                      <td>
                        <span className="badge accent">{sb.platform}</span>{" "}
                        <span className="badge">{sb.mount_strategy}</span>
                      </td>
                      <td>
                        {sb.host_path ? (
                          <button
                            type="button"
                            className="path-pill"
                            title={sb.host_path}
                            onClick={() => void onCopy(sb.host_path, "host path")}
                          >
                            <span>{sb.host_path}</span>
                          </button>
                        ) : (
                          <span className="mono" style={{ color: "var(--text-muted)" }}>—</span>
                        )}
                      </td>
                      <td>
                        <span className={`badge ${containerBadgeTone(sb.container_state)}`}>
                          {sb.container_state}
                        </span>
                        {sb.container_name ? (
                          <div className="cell-sub mono">{sb.container_name}</div>
                        ) : null}
                      </td>
                      <td>
                        <span className={`badge ${sb.link_healthy ? "ok" : sb.is_symlink ? "warn" : ""}`}>
                          {sb.link_healthy ? "Healthy" : sb.is_symlink ? "Linked" : "Detached"}
                        </span>
                      </td>
                      <td>
                        <div className="row-actions">
                          <button
                            type="button"
                            className="btn btn-danger btn-sm"
                            disabled={busyAction !== null}
                            onClick={() =>
                              onRequestUnlink({
                                kind: "docker",
                                name: sb.name,
                                hostPath: sb.host_path,
                                isSymlink: sb.is_symlink,
                              })
                            }
                          >
                            Unlink
                          </button>
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>

        {/* WSL / Host Links */}
        <div className="subsection">
          <div className="subsection-title">
            <span>WSL & Host Links</span>
            <span className="mono">{wslLinks.length}</span>
          </div>
          {wslLinks.length === 0 ? (
            <div className="empty-state" style={{ padding: "18px 12px" }}>
              <strong>No WSL links registered</strong>
              <p>
                Entries from <code className="mono">~/.wsl-linker/links.json</code> will appear here.
              </p>
            </div>
          ) : (
            <div className="table-wrap">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Link Alias</th>
                    <th>Platform / Distro</th>
                    <th>Host Path</th>
                    <th>Target Path</th>
                    <th>Status</th>
                    <th style={{ textAlign: "right" }}>Action</th>
                  </tr>
                </thead>
                <tbody>
                  {wslLinks.map((lnk) => (
                    <tr key={`wsl-${lnk.name}`}>
                      <td className="cell-primary">{lnk.name}</td>
                      <td>
                        <span className="badge accent">{lnk.platform}</span>
                        {lnk.wsl_distro ? (
                          <div className="cell-sub mono">{lnk.wsl_distro}</div>
                        ) : null}
                      </td>
                      <td>
                        <button
                          type="button"
                          className="path-pill"
                          title={lnk.host_path}
                          onClick={() => void onCopy(lnk.host_path, "host path")}
                        >
                          <span>{lnk.host_path || "—"}</span>
                        </button>
                      </td>
                      <td className="mono" style={{ fontSize: 11.5, color: "var(--text-secondary)" }}>
                        {lnk.target_path || "—"}
                      </td>
                      <td>
                        <span className={`badge ${lnk.is_symlink ? "ok" : lnk.exists ? "warn" : "err"}`}>
                          {lnk.is_symlink ? "Symlink" : lnk.exists ? "Non-link" : "Missing"}
                        </span>
                      </td>
                      <td>
                        <div className="row-actions">
                          <button
                            type="button"
                            className="btn btn-danger btn-sm"
                            disabled={busyAction !== null}
                            onClick={() =>
                              onRequestUnlink({
                                kind: "wsl",
                                name: lnk.name,
                                hostPath: lnk.host_path,
                                isSymlink: lnk.is_symlink,
                              })
                            }
                          >
                            Unlink
                          </button>
                        </div>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </div>

        {registry ? (
          <div className="registry-footer mono">
            <span>Canonical: {registry.canonical_path}</span>
            <span>Experimental: {registry.experimental_path}</span>
          </div>
        ) : null}
      </div>
    </section>
  );
}

interface DoctorPanelProps {
  doctor: DoctorReport | null;
  busy: boolean;
  onRun: () => void;
  compact?: boolean;
}

function DoctorPanel({ doctor, busy, onRun, compact }: DoctorPanelProps) {
  return (
    <section className="panel" aria-label="Doctor diagnostics">
      <div className="panel-header">
        <div className="panel-title-group">
          <h2 className="panel-title">
            Doctor Diagnostics
            {doctor ? (
              <span className={`badge ${doctor.status === "healthy" ? "ok" : "warn"}`}>
                {doctor.status === "healthy" ? "All Clear" : "Degraded"}
              </span>
            ) : null}
          </h2>
          <span className="panel-desc">
            Native <code className="mono">anylink-core</code> platform, fixed-drive, symlink
            permission, registry, and IPC checks.
            {doctor ? ` · Checked ${formatEpoch(doctor.checked_at_ms)}` : ""}
          </span>
        </div>
        <button type="button" className="btn btn-sm" disabled={busy} onClick={onRun}>
          {busy ? "Checking…" : "Run Checks"}
        </button>
      </div>

      <div className="panel-body">
        {!doctor ? (
          <div className="empty-state">
            <strong>Diagnostics not yet run</strong>
            <p>Click “Run Checks” to verify Docker, WSL 2, storage drive type, and symlink rights.</p>
          </div>
        ) : (
          <div className="doctor-grid">
            {doctor.checks.map((check) => {
              const tone =
                check.status === "healthy" ? "ok" : check.status === "warn" ? "warn" : "err";
              return (
                <article key={check.id} className={`doctor-card ${check.status}`}>
                  <div className="doctor-card-head">
                    <span className="doctor-card-title">{check.title}</span>
                    <span className={`badge ${tone}`}>{check.status}</span>
                  </div>
                  <div className="doctor-card-summary">{check.summary}</div>
                  {!compact || check.status !== "healthy" ? (
                    <ul className="doctor-details">
                      {check.details.map((line, i) => (
                        <li key={i}>{line}</li>
                      ))}
                    </ul>
                  ) : null}
                </article>
              );
            })}
          </div>
        )}
      </div>
    </section>
  );
}
