export interface ServiceView {
  name: string;
  state: string;
  backoff_ms: number | null;
  pid: number | null;
  restarts: number;
  heal_count: number;
  wakes: number;
  last_start_ms: number | null;
  inflight: number;
  container_name: string | null;
  auto_heal: boolean | null;
  last_event_ms: number | null;
}

export interface DaemonOverview {
  connected: boolean;
  endpoint: string;
  pid: number | null;
  idem_db: string | null;
  embedded: boolean;
  services: ServiceView[];
  error: string | null;
}

export interface SandboxEntry {
  name: string;
  container_name: string;
  image: string;
  platform: string;
  mount_strategy: string;
  host_path: string;
  mount_path: string | null;
  ssh_port: number | null;
  wsl_distro: string | null;
  container_state: string;
  container_detail: string | null;
  link_healthy: boolean;
  is_symlink: boolean;
  created_at: string | null;
  source_file: string;
}

export interface WslLinkEntry {
  name: string;
  platform: string;
  host_path: string;
  target_path: string;
  wsl_distro: string | null;
  is_symlink: boolean;
  exists: boolean;
  created_at: string | null;
  source_file: string;
}

export interface RegistrySnapshot {
  canonical_path: string;
  experimental_path: string;
  sandboxes: SandboxEntry[];
  wsl_links: WslLinkEntry[];
  warnings: string[];
}

export interface UnlinkOutcome {
  name: string;
  kind: string;
  path_removed: boolean;
  path: string;
  message: string;
}

export interface DoctorCheck {
  id: string;
  title: string;
  status: "healthy" | "warn" | "error" | string;
  summary: string;
  details: string[];
}

export interface DoctorReport {
  status: "healthy" | "degraded" | string;
  version: string;
  platform: string;
  mount_strategy: string;
  checked_at_ms: number;
  checks: DoctorCheck[];
}

export type ActiveTab = "overview" | "services" | "sandboxes" | "doctor";
