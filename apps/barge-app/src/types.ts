type Presence = "present" | "absent" | "mismatch";

export interface DiskVolumeView {
  name: string;
  mount: string;
  presence: Presence;
  free_bytes: number | null;
  reserve_bytes: number;
  floor_bytes: number;
  availability: "permanent" | "ephemeral";
  durability: "expendable" | "kept";
}

export interface RamVolumeView {
  name: string;
  mount: string;
  presence: Presence;
  size_bytes: number;
  free_bytes: number | null;
  used_bytes: number | null;
  reserve_bytes: number;
  source: "managed" | "tmpfs";
}

export interface StorageRoot {
  id: string;
  label: string;
  path: string;
  last_used_unix_ms: number;
  expires_unix_ms?: number;
  held: boolean;
  pinned: boolean;
  bytes: number;
  bytes_approximate: boolean;
  on_volume: boolean;
}

export interface AreaStatus {
  namespace: string;
  name: string;
  volume: string;
  folder: string;
  absent: { kind: "fail" } | { kind: "fallback"; path: string };
  soft_cap_bytes?: number;
  counts_toward_reserve: boolean;
  location?: string;
  fallback: boolean;
  roots: number;
  bytes: number;
  unmeasured_roots: number;
  stragglers: number;
  unavailable?: string;
}

export interface StorageArea {
  status: AreaStatus;
  roots: Array<StorageRoot>;
  scratch: boolean;
}

type PreviewPass<T> =
  | { state: "ready"; report: T }
  | { state: "skipped"; reason: string }
  | { state: "failed"; error: string };

interface PruneRoot {
  area: string;
  id: string;
  label: string;
  bytes: number;
  bytes_approximate: boolean;
}

interface PrunePreview {
  free_before_bytes: number;
  free_after_bytes: number;
  freed_bytes: number;
  target_bytes: number;
  floor_bytes: number;
  evicted: Array<PruneRoot & { reason: "reserve" | "soft_cap"; path: string }>;
  kept: Array<PruneRoot & { reason: "held" | "pinned" | "refused"; detail?: string }>;
}

interface HousekeepingPreviewReport {
  reclaimed_bytes: number;
  reclaimed_entries: number;
  complete: boolean;
  entry_error?: string;
  deleted: Array<{ path: string; bytes: number }>;
  preview_trash_paths?: Array<string>;
  kept: Array<{ path: string; reason: string }>;
  straggler_mode: "report" | "delete";
  straggler_scan_incomplete: boolean;
  stragglers: Array<{
    path: string;
    bytes: number;
    bytes_approximate: boolean;
    action: "reported" | "would_delete" | "deleted" | "kept" | "pending";
  }>;
  excluded: Array<{ path: string; rule: string }>;
}

export type HousekeepingPreview = PreviewPass<HousekeepingPreviewReport>;

export interface CleanupPreview {
  prune: Array<{ volume: string } & PreviewPass<PrunePreview>>;
}

interface MaintainRunView {
  finished_unix_ms: number;
  reclaimed_bytes: number;
  reclaimed_entries: number;
  complete: boolean;
  error: string | null;
  straggler_mode?: "report" | "delete" | null;
  straggler_count?: number | null;
  straggler_bytes?: number | null;
  straggler_bytes_approximate?: boolean;
  straggler_pending_count?: number;
}

interface HousekeepingView {
  last_run: MaintainRunView | null;
  error: string | null;
}

export interface VolumeUsageView {
  name: string;
  scanning: boolean;
  entries: Array<{
    path: string;
    kind: "barge_class" | "barge_area" | "unmanaged";
    bytes: number;
    measured_at: number;
    complete: boolean;
    stale: boolean;
    candidate: boolean;
  }>;
}

export interface StorageOverview {
  volumes: Array<DiskVolumeView>;
  ram_volumes: Array<RamVolumeView>;
  housekeeping: HousekeepingView;
  usage: { volumes: Array<VolumeUsageView>; error: string | null };
}

interface DoctorFinding {
  kind: "volume" | "binding" | "misplaced_area" | "unscanned_area";
  target: string;
  summary: string;
  detail: string | null;
}

export interface DoctorStatus {
  observation: {
    findings: number;
    observed_at_unix_ms: number;
    items: Array<DoctorFinding>;
  } | null;
  error: string | null;
}

interface RemoteRunView {
  id: string;
  machine: string;
  slot: number;
  repo: string;
  owner: string;
  cwd: string | null;
  ended: "owner_ended" | "hold_released" | null;
}

interface MachineHoldView {
  machine: string;
  reason: string | null;
}

interface ServicePortView {
  name: string;
  port: number;
  address: string | null;
}

export interface ServiceRunView {
  id: string;
  name: string;
  machine: string;
  phase: "starting" | "running" | "stopping" | "finished" | "unknown";
  lease_until_unix_ms: number;
  lease_remaining_ms: number | null;
  lease_expired: boolean;
  ports: Array<ServicePortView>;
  active_tunnels: number | null;
  forward_state: "forwarded" | "not_forwarded" | "unknown";
  urls: Array<string>;
}

interface ServiceSourceError {
  machine: string;
  error: string;
}

export interface ContainerLeaseView {
  id: string;
  profile: string;
  project: string;
  owner: string;
  class: "worker" | "interactive";
  ended: "owner_ended" | "hold_released" | null;
  remove_volumes: boolean;
  liveness: "live" | "ended" | "undetermined";
  undetermined_reason: string | null;
  held: boolean;
}

/** What an undetermined lease's release would tear down, shown before confirming. */
export interface ContainerReleasePreview {
  id: string;
  project: string;
  profile: string;
  owner: string;
  reason: string;
  containers: Array<string>;
  containers_unavailable: string | null;
}

export interface WorkSnapshot {
  runs: Array<RemoteRunView>;
  holds: Array<MachineHoldView>;
  services: Array<ServiceRunView>;
  service_errors: Array<ServiceSourceError>;
  registry_error: string | null;
  gateway_error: string | null;
  containers: Array<ContainerLeaseView>;
}

interface GatewayStateView {
  running: boolean;
  identity: string | null;
  hosted_by_barge: boolean;
  pid: number | null;
  uptime_secs: number | null;
  dns: string | null;
  http: string | null;
  https: string | null;
  control: string;
  local_tlds: Array<string>;
  route_count: number;
  tls_route_count: number;
  tcp_listener_count: number;
  error: string | null;
}

export interface GatewayInstallView {
  state: "installed" | "not_installed" | "partial" | "error";
  suffixes: Array<string>;
  high_ports: boolean;
  detail: string | null;
}

interface GatewayRouteView {
  name: string;
  upstream: string | null;
  tls: boolean;
  url: string | null;
  tcp_bind: string | null;
  tcp_target: string | null;
  owner_tool: string;
  owner_token: string;
  checkout: string | null;
  expires_at_ms: number | null;
}

interface ServiceForwardView {
  route_name: string;
  service_id: string;
  upstream: string;
  url: string | null;
  expires_at_ms: number | null;
}

export interface NetworkSnapshot {
  gateway: GatewayStateView;
  install: GatewayInstallView;
  routes: Array<GatewayRouteView>;
  forwards: Array<ServiceForwardView>;
}

export type Theme = "system" | "light" | "dark";
export interface Preferences {
  launch_at_login: boolean;
  refresh_interval: number;
  theme: Theme;
  show_window_at_launch: boolean;
}

export interface AppVersion {
  version: string;
  commit: string;
}

export interface AppApi {
  storageOverview(): Promise<StorageOverview>;
  storageAreas(measureMissing: boolean): Promise<Array<StorageArea>>;
  storageCleanupPreview(): Promise<CleanupPreview>;
  storageHousekeepingPreview(): Promise<HousekeepingPreview>;
  storageCancelHousekeepingPreview(): Promise<void>;
  doctorStatus(): Promise<DoctorStatus>;
  appVersion(): Promise<AppVersion>;
  workStatus(): Promise<WorkSnapshot>;
  stopService(machine: string, id: string): Promise<void>;
  renewService(machine: string, id: string): Promise<void>;
  releaseContainer(id: string, undetermined?: boolean): Promise<void>;
  containerReleasePreview(id: string): Promise<ContainerReleasePreview>;
  networkStatus(): Promise<NetworkSnapshot>;
  openUrl(url: string): Promise<void>;
  preferences(): Promise<Preferences>;
  /** Resolves with what was stored: launch at login comes back from the OS. */
  savePreferences(preferences: Preferences): Promise<Preferences>;
  openWindow(): Promise<void>;
  quit(): Promise<void>;
  machines(): Promise<Array<MachineView>>;
  watchMachines(onChange: () => void): Promise<() => void>;
  /** Waits for the shared poller to refresh after a retry or change. */
  refreshMachines(): Promise<Array<MachineView>>;
  discoverMachines(): Promise<Array<DiscoveredMachineView>>;
  startPair(input: PairStartInput): Promise<PairStartView>;
  pollPair(requestId: string): Promise<PairPollView>;
  cancelPair(requestId: string): Promise<void>;
  pendingPairs(): Promise<Array<PendingPairPrompt>>;
  approvePair(machineName: string, requestId: string): Promise<void>;
  denyPair(machineName: string, requestId: string): Promise<void>;
  machineClients(name: string): Promise<Array<PairedClientView>>;
  revokeClient(name: string, clientId: string): Promise<void>;
  removeMachine(name: string): Promise<void>;
  /** Records the click in the shared state at once and returns the machines as they now stand. */
  beginMachineAction(name: string, operation: string): Promise<Array<MachineView>>;
  machineAction(name: string, operation: string): Promise<void>;
  presenceAllow(name: string): Promise<void>;
  presenceAuto(name: string): Promise<void>;
  moonlight(): Promise<void>;
}

type PowerAction = "sleep" | "restart" | "shutdown" | "unknown";
/** The states `machine_state.rs` returns; the window words them, the menu words them the same way. */
type Phase =
  | "offline"
  | "checking"
  | "waking"
  | "awake"
  | "pending"
  | "going_down"
  | "restarting"
  | "did_not_wake"
  | "still_on"
  | "unknown";
/** The actions a state offers. Anything not listed is not offered at all. */
export type Offer = "wake" | "sleep" | "restart" | "shutdown" | "cancel" | "moonlight";
export interface MachineStatus {
  phase: Phase;
  action: PowerAction | null;
  /** A countdown's end, on this Mac's clock. */
  deadline_unix_ms: number | null;
  /** When Barge last saw the machine; set only while it is unreachable. */
  last_seen_unix_ms: number | null;
  offers: Array<Offer>;
  /** Whether Barge polls this machine fast until the state settles. */
  waiting: boolean;
}
export type MachineKind = "machine" | "vm";
export interface MachineView {
  kind: MachineKind;
  vm_provider: string | null;
  platform: string | null;
  display_only: boolean;
  presence_supported: boolean;
  stop_command?: Array<string> | null;
  idle_stop_s?: number | null;
  name: string;
  hostname: string;
  mac: string;
  mode: "lan" | "tailscale";
  paired: boolean;
  address: string;
  daemon_port: number;
  reachable: boolean;
  error: string | null;
  seen_at_unix_ms: number | null;
  /** The post-run awake deadline, converted to this Mac's clock. */
  keep_awake_until_unix_ms: number | null;
  presence_override: boolean;
  presence_override_expires_at_unix_ms: number | null;
  presence_hold_until_unix_ms: number | null;
  status: MachineStatus;
}
export interface DiscoveredMachineView {
  id: string;
  name: string;
  mode: string;
  protocol_version: string;
  address: string;
  port: number;
}
export interface PairStartInput {
  address: string;
  port: number;
  name: string | null;
  machine_id: string | null;
  existing_name: string | null;
}
export interface PairStartView {
  request_id: string;
  code: string;
  expires_at_unix_ms: number;
  machine_name: string;
}
export type PairOutcome = "pending" | "approved" | "denied" | "expired";
export interface PairPollView {
  status: PairOutcome;
  machine_name: string;
}
export interface PendingPairPrompt {
  machine_name: string;
  request_id: string;
  client_name: string;
  code: string;
  created_at_unix_ms: number;
  expires_at_unix_ms: number;
}
export interface PairedClientView {
  id: string;
  name: string;
  paired_at_unix_ms: number;
  this_client: boolean;
}
