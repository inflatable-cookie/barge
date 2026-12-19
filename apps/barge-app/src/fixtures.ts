/**
 * Fixture harness for renderer screenshots:
 *   `/fixtures.html?view=storage&scenario=normal&theme=dark`
 * Storage frames: normal, volume-missing, low-space, cleanup-preview,
 * nothing-reclaimable and storage-errors. Use &area or &scratch for root detail.
 *   `/fixtures.html?view=work&scenario=populated&theme=dark`
 *   `/fixtures.html?view=network&scenario=populated&theme=dark`
 *   `/fixtures.html?view=machines&scenario=awake&theme=dark`
 * `&details` opens the first volume or machine, `&menu` opens machine actions,
 * and `&chrome=native` drops the macOS top strip.
 *
 * It mounts the real App against a fake api, so a screenshot shows the same
 * markup and Poodle styles the app renders. Not part of the app build.
 */
import { mount } from "svelte";
import App from "./App.svelte";
import type {
  AppApi,
  CleanupPreview,
  DiscoveredMachineView,
  DoctorStatus,
  HousekeepingPreview,
  MachineStatus,
  MachineView,
  NetworkSnapshot,
  PairedClientView,
  PendingPairPrompt,
  Preferences,
  StorageArea,
  StorageOverview,
  StorageRoot,
  Theme,
  WorkSnapshot,
} from "./types";
import "@inflatable-cookie/poodle-core/tokens/styles.css";
import "@inflatable-cookie/poodle-core/tokens/themes.css";
import "./style.css";

const params = new URLSearchParams(location.search);
const view = params.get("view") ?? "machines";
const scenario = params.get("scenario") ?? "populated";
const rawTheme = params.get("theme");
const theme: Theme = rawTheme === "light" || rawTheme === "dark" ? rawTheme : "system";
if (params.get("chrome") !== "native") {
  document.documentElement.dataset.chrome = "overlay";
}

const now = Date.now();
const GIB = 1024 ** 3;
const MIB = 1024 ** 2;
const storageErrors = scenario === "storage-errors";
const archiveMissing = scenario === "volume-missing";
const showArchive =
  archiveMissing || storageErrors || ["populated", "findings", "stale"].includes(scenario);
const previewFrame =
  scenario === "cleanup-preview" ||
  scenario === "nothing-reclaimable" ||
  scenario === "housekeeping-loading";
const lowSpace = scenario === "low-space" || previewFrame;
const freeGiB = scenario === "nothing-reclaimable" ? 118 : lowSpace ? 96 : 214;

const storagePopulated: StorageOverview = {
  volumes: [
    {
      name: "Stash",
      mount: "/Volumes/Stash",
      presence: "present",
      free_bytes: freeGiB * GIB,
      reserve_bytes: 120 * GIB,
      floor_bytes: 10 * GIB,
      availability: "permanent",
      durability: "expendable",
    },
    ...(showArchive
      ? [
          {
            name: "Archive",
            mount: "/Volumes/Archive",
            presence: "absent" as const,
            free_bytes: null,
            reserve_bytes: 50 * GIB,
            floor_bytes: 10 * GIB,
            availability: "ephemeral" as const,
            durability: "kept" as const,
          },
        ]
      : []),
  ],
  ram_volumes:
    scenario === "with-ram"
      ? [
          {
            name: "RAM",
            mount: "/Volumes/barge-ram",
            presence: "present",
            size_bytes: 8 * GIB,
            free_bytes: 5.4 * GIB,
            used_bytes: 2.6 * GIB,
            reserve_bytes: 2 * GIB,
            source: "managed",
          },
        ]
      : [],
  usage: {
    volumes: [
      {
        name: "Stash",

        scanning: true,
        entries: [
          {
            path: "vms",
            kind: "unmanaged",
            bytes: 412 * GIB,
            measured_at: now - 2 * 3_600_000,
            complete: true,
            stale: false,
            candidate: true,
          },
          {
            path: "builds/compiler",
            kind: "barge_area",
            bytes: 380 * GIB,
            measured_at: now - 2 * 3_600_000,
            complete: true,
            stale: false,
            candidate: false,
          },
          {
            path: "scratch/jobs",
            kind: "barge_area",
            bytes: 290 * GIB,
            measured_at: now - 2 * 3_600_000,
            complete: false,
            stale: false,
            candidate: false,
          },
        ],
      },
    ],
    error: null,
  },
  housekeeping: {
    last_run:
      storageErrors || scenario === "housekeeping-failed"
        ? {
            finished_unix_ms: now - 8 * 60_000,
            reclaimed_bytes: 12 * MIB,
            reclaimed_entries: 1,
            complete: false,
            error: "permission denied removing /Volumes/Stash/scratch/effigy/.trash/run-9a",
          }
        : {
            finished_unix_ms: now - 12 * 60_000,
            reclaimed_bytes: 148 * MIB,
            reclaimed_entries: 3,
            complete: true,
            error: null,
          },
    error: null,
  },
};

const HOUR = 3_600_000;
const pool = "/Volumes/Stash/builds/oxide/pool";
const effigy = "/Volumes/Stash/scratch/effigy";
const outputs = "/Volumes/Stash/builds/oxide/outputs";
const registry = "/Volumes/Stash/caches/cargo/registry";
const makeRoot = (
  folder: string,
  label: string,
  id: string,
  bytes: number,
  fields: Partial<StorageRoot> = {},
): StorageRoot => ({
  id,
  label,
  path: `${folder}/${label}-${id}`,
  last_used_unix_ms: now - 2 * HOUR,
  held: false,
  pinned: false,
  bytes: Math.round(bytes),
  bytes_approximate: false,
  on_volume: true,
  ...fields,
});

function makeArea(
  namespace: string,
  name: string,
  folder: string,
  roots: Array<StorageRoot>,
  fields: Partial<StorageArea["status"]> = {},
): StorageArea {
  const known = roots.filter((root) => !root.bytes_approximate);
  return {
    scratch: namespace === "scratch",
    roots,
    status: {
      namespace,
      name,
      volume: "Stash",
      folder,
      location: `/Volumes/Stash/${folder}`,
      absent: { kind: "fail" },
      counts_toward_reserve: true,
      fallback: false,
      roots: roots.length,
      bytes: known.reduce((bytes, root) => bytes + root.bytes, 0),
      unmeasured_roots: roots.length - known.length,
      stragglers: 0,
      ...fields,
    },
  };
}

const oldSlot = makeRoot(pool, "slot-14", "a91f7d", 38.1 * GIB, {
  last_used_unix_ms: now - 48 * HOUR,
});
const otherSlot = makeRoot(pool, "slot-09", "af01d2", 3.1 * GIB, {
  last_used_unix_ms: now - 144 * HOUR,
});
const pinned = makeRoot(outputs, "selected-3", "12b3c4", 12 * GIB, { pinned: true });
const held = makeRoot("/Volumes/Stash/scratch/nucleus", "run", "7c21b4", 640 * MIB, {
  held: true,
  expires_unix_ms: now - HOUR,
});
const expired = makeRoot(effigy, "test", "5def23", 224 * MIB, { expires_unix_ms: now - 2 * HOUR });
const fallbackFolder = "/Users/kit/Library/Caches/barge/oxide";
const storageAreas = [
  makeArea(
    "oxide",
    "pool",
    "builds/oxide/pool",
    [
      oldSlot,
      otherSlot,
      makeRoot(pool, "slot-21", "81a9f3", 0, {
        held: true,
        bytes_approximate: true,
        last_used_unix_ms: now,
      }),
      makeRoot(pool, "slot-22", "e9c431", 370.8 * GIB, { pinned: true }),
    ],
    {
      soft_cap_bytes: 500 * GIB,
      absent: { kind: "fallback", path: "/Users/kit/Library/Caches/barge/pool" },
      stragglers: 1,
    },
  ),
  makeArea("oxide", "outputs", "builds/oxide/outputs", [
    pinned,
    makeRoot(outputs, "build", "da0c49", 26.4 * GIB),
  ]),
  makeArea("cargo", "registry", "caches/cargo/registry", [
    makeRoot(registry, "cache", "d876fd", 21.9 * GIB, { held: true }),
    makeRoot(registry, "index", "a4414e", 0, { held: true, bytes_approximate: true }),
  ]),
  makeArea("scratch", "effigy", "scratch/effigy", [
    expired,
    makeRoot(effigy, "build", "d8010d", 196 * MIB, { expires_unix_ms: now + 3 * HOUR }),
  ]),
  makeArea("scratch", "nucleus", "scratch/nucleus", [held]),
  makeArea(
    "scratch",
    "oxide",
    "scratch/oxide",
    [
      makeRoot(fallbackFolder, "local", "8ab4ff", 128 * MIB, {
        on_volume: false,
        expires_unix_ms: now + HOUR,
      }),
    ],
    { location: fallbackFolder, fallback: true },
  ),
  ...(archiveMissing
    ? [
        makeArea("archive", "photos", "archives/photos", [], {
          volume: "Archive",
          location: undefined,
          unavailable: "volume Archive is absent; attach it at /Volumes/Archive",
        }),
      ]
    : []),
];

const emptyPreview = scenario === "nothing-reclaimable";
const cleanupPreview: CleanupPreview = {
  prune: [
    {
      state: "ready",
      volume: "Stash",
      report: {
        free_before_bytes: freeGiB * GIB,
        free_after_bytes: (emptyPreview ? freeGiB : freeGiB + 41.2) * GIB,
        target_bytes: 120 * GIB,
        floor_bytes: 10 * GIB,
        freed_bytes: emptyPreview ? 0 : oldSlot.bytes + otherSlot.bytes,
        evicted: emptyPreview
          ? []
          : [
              { ...otherSlot, area: "oxide/pool", reason: "reserve" },
              { ...oldSlot, area: "oxide/pool", reason: "reserve" },
            ],
        kept: emptyPreview
          ? [
              { ...pinned, area: "oxide/outputs", reason: "pinned" },
              { ...held, area: "scratch/nucleus", reason: "held" },
            ]
          : [],
      },
    },
    ...(showArchive
      ? [{ state: "skipped" as const, volume: "Archive", reason: "Volume absent" }]
      : []),
  ],
};

const housekeepingPreview: HousekeepingPreview = {
  state: "ready",
  report: {
    reclaimed_entries: emptyPreview ? 0 : 2,
    reclaimed_bytes: emptyPreview ? 0 : expired.bytes + Math.round(2.88 * GIB),
    complete: true,
    straggler_scan_incomplete: false,
    deleted: emptyPreview
      ? []
      : [
          { path: expired.path, bytes: expired.bytes },
          { path: `${pool}/.trash/slot-03-f1d82f`, bytes: Math.round(2.88 * GIB) },
        ],
    preview_trash_paths: emptyPreview ? [] : [`${pool}/.trash/slot-03-f1d82f`],
    kept: [{ path: held.path, reason: "held or pinned" }],
    straggler_mode: "report",
    stragglers: emptyPreview
      ? []
      : [
          {
            path: "/Volumes/Stash/scratch/old-download",
            bytes: 96 * MIB,
            bytes_approximate: true,
            action: "reported",
          },
        ],
    excluded: [],
  },
};

const doctorPopulated: DoctorStatus = {
  observation: {
    findings: scenario === "findings" ? 1 : 0,
    observed_at_unix_ms: now - 12_000,
    items:
      scenario === "findings"
        ? [
            {
              kind: "volume",
              target: "Archive",
              summary: "Volume is absent",
              detail: "/Volumes/Archive",
            },
          ]
        : [],
  },
  error: null,
};

const workPopulated: WorkSnapshot = {
  runs: [
    {
      id: "run-84f2a1",
      machine: "linux-pc",
      slot: 1,
      repo: "inflatable-cookie/barge",
      owner: "worktree ns-t-2caa5134",
      cwd: "crates/barge-gateway",
      ended: null,
    },
  ],
  holds: [],
  services: [
    {
      id: "svc-web-01",
      name: "web",
      machine: "linux-pc",
      phase: "running",
      lease_until_unix_ms: now + 42 * 60_000,
      lease_remaining_ms: 42 * 60_000,
      lease_expired: false,
      ports: [{ name: "http", port: 3000, address: "127.0.0.1:41022" }],
      active_tunnels: 1,
      forward_state: "forwarded",
      urls: ["https://web.linux-pc.test"],
    },
    {
      id: "svc-db-02",
      name: "postgres",
      machine: "linux-pc",
      phase: "running",
      lease_until_unix_ms: now + 4 * 60_000,
      lease_remaining_ms: 4 * 60_000,
      lease_expired: false,
      ports: [{ name: "pg", port: 5432, address: "127.0.0.1:41023" }],
      active_tunnels: 0,
      forward_state: "not_forwarded",
      urls: [],
    },
  ],
  service_errors: [],
  registry_error: null,
  gateway_error: null,
  containers: [
    {
      id: "ctr-9a01b2",
      profile: "colima-default",
      project: "effigy",
      owner: "/Users/kit/dev/effigy",
      class: "interactive",
      ended: null,
      remove_volumes: false,
      liveness: "live",
      undetermined_reason: null,
      held: false,
    },
    {
      id: "ctr-4d8e91",
      profile: "colima-default",
      project: "barge",
      owner: "worktree ns-old",
      class: "worker",
      ended: "hold_released",
      remove_volumes: false,
      liveness: "ended",
      undetermined_reason: null,
      held: false,
    },
    {
      id: "ctr-7f3c20",
      profile: "colima-default",
      project: "scratch",
      owner: "/Volumes/Old/dev/scratch",
      class: "worker",
      ended: null,
      remove_volumes: false,
      liveness: "undetermined",
      undetermined_reason: "the checkout's parent folder is missing",
      held: false,
    },
  ],
};

const networkPopulated: NetworkSnapshot = {
  gateway: {
    running: true,
    identity: "barge",
    hosted_by_barge: true,
    pid: 48_210,
    uptime_secs: 5 * 3600 + 18 * 60,
    dns: "127.0.0.1:15353",
    http: "127.0.0.1:80",
    https: "127.0.0.1:443",
    control: "/tmp/barge-gateway/control.sock",
    local_tlds: ["test"],
    route_count: 3,
    tls_route_count: 2,
    tcp_listener_count: 1,
    error: null,
  },
  install: {
    state: "installed",
    suffixes: ["test"],
    high_ports: false,
    detail: null,
  },
  forwards: [
    {
      route_name: "web.linux-pc.test",
      service_id: "svc-web-01",
      upstream: "127.0.0.1:51842",
      url: "https://web.linux-pc.test",
      expires_at_ms: now + 45_000,
    },
  ],
  routes: [
    {
      name: "web.linux-pc.test",
      upstream: "127.0.0.1:51842",
      tls: true,
      url: "https://web.linux-pc.test",
      tcp_bind: null,
      tcp_target: null,
      owner_tool: "barge",
      owner_token: "svc-web-01",
      checkout: null,
      expires_at_ms: now + 45_000,
    },
    {
      name: "effigy.test",
      upstream: "127.0.0.1:4173",
      tls: true,
      url: "https://effigy.test",
      tcp_bind: null,
      tcp_target: null,
      owner_tool: "effigy",
      owner_token: "effigy-main",
      checkout: "/Users/kit/dev/effigy",
      expires_at_ms: null,
    },
    {
      name: "pg.effigy.test",
      upstream: null,
      tls: false,
      url: null,
      tcp_bind: "127.0.0.1:5432",
      tcp_target: "127.0.0.1:15432",
      owner_tool: "effigy",
      owner_token: "effigy-pg",
      checkout: "/Users/kit/dev/effigy",
      expires_at_ms: null,
    },
  ],
};

const preferences: Preferences = {
  launch_at_login: true,
  refresh_interval: 10,
  theme,
  show_window_at_launch: true,
};

const awakeOffers: MachineStatus["offers"] = ["sleep", "restart", "shutdown", "moonlight"];
const status = (fields: Partial<MachineStatus> & Pick<MachineStatus, "phase">): MachineStatus => ({
  action: null,
  deadline_unix_ms: null,
  last_seen_unix_ms: null,
  offers: [],
  waiting: false,
  ...fields,
});
const linuxPc = (fields: Partial<MachineView> & Pick<MachineView, "status">): MachineView => ({
  name: "linux-pc",
  kind: "machine",
  vm_provider: null,
  platform: null,
  display_only: false,
  presence_supported: true,
  hostname: "linux-pc.local",
  mac: "00:11:22:33:44:55",
  mode: "lan",
  paired: true,
  address: "linux-pc.local",
  daemon_port: 9777,
  reachable: true,
  error: null,
  seen_at_unix_ms: now,
  keep_awake_until_unix_ms: null,
  presence_override: false,
  presence_override_expires_at_unix_ms: null,
  presence_hold_until_unix_ms: null,
  ...fields,
});

const foundLinuxPc: DiscoveredMachineView = {
  id: "9b2a4f01d83c4e21a6f8c01234567890",
  name: "Linux PC",
  mode: "lan",
  protocol_version: "1",
  address: "192.0.2.42",
  port: 9777,
};

const approvalPrompt: PendingPairPrompt = {
  machine_name: "linux-pc",
  request_id: "req-deck-1",
  client_name: "Steam Deck",
  code: "340092",
  created_at_unix_ms: now - 12_000,
  expires_at_unix_ms: now + 588_000,
};

const clientsFixture: Array<PairedClientView> = [
  {
    id: "cid-mac",
    name: "MacBook Pro",
    paired_at_unix_ms: now - 3 * 86_400_000,
    this_client: true,
  },
  {
    id: "cid-deck",
    name: "Steam Deck",
    paired_at_unix_ms: now - 2 * 3_600_000,
    this_client: false,
  },
];

const machineFor = new Map<string, Array<MachineView>>([
  [
    "offline",
    [
      linuxPc({
        reachable: false,
        error: "Connection timed out",
        seen_at_unix_ms: now - 12 * 60_000,
        status: status({
          phase: "offline",
          offers: ["wake"],
          last_seen_unix_ms: now - 12 * 60_000,
        }),
      }),
    ],
  ],
  [
    "waking",
    [
      linuxPc({
        reachable: false,
        error: "Connection timed out",
        seen_at_unix_ms: now - 12 * 60_000,
        status: status({ phase: "waking", waiting: true, last_seen_unix_ms: now - 12 * 60_000 }),
      }),
    ],
  ],
  ["awake", [linuxPc({ status: status({ phase: "awake", offers: awakeOffers }) })]],
  ["populated", [linuxPc({ status: status({ phase: "awake", offers: awakeOffers }) })]],
  [
    "pending",
    [
      linuxPc({
        status: status({
          phase: "pending",
          action: "sleep",
          deadline_unix_ms: now + 12_000,
          offers: ["cancel"],
          waiting: true,
        }),
      }),
    ],
  ],
  ["approval", [linuxPc({ status: status({ phase: "awake", offers: awakeOffers }) })]],
  ["found", []],
  ["pairing", []],
]);

const discoveredFor = new Map<string, Array<DiscoveredMachineView>>([
  ["found", [foundLinuxPc]],
  ["pairing", [foundLinuxPc]],
]);

const pendingFor = new Map<string, Array<PendingPairPrompt>>([["approval", [approvalPrompt]]]);

let reads = 0;
let doctorReads = 0;
const api: AppApi = {
  storageOverview: async () => {
    reads += 1;
    if ((scenario === "stale" || storageErrors) && reads > 1) {
      throw new Error("the volume is not mounted");
    }
    if (scenario === "failed") {
      throw new Error("the account state is unreadable");
    }
    if (scenario === "empty") {
      return {
        volumes: [],
        ram_volumes: [],
        housekeeping: { last_run: null, error: null },
        usage: { volumes: [], error: null },
      };
    }
    return storagePopulated;
  },
  storageAreas: async () => {
    if (scenario === "failed" || (storageErrors && reads > 1)) {
      throw new Error("the account state is unreadable");
    }
    return scenario === "empty" ? [] : storageAreas;
  },
  storageCleanupPreview: async () => cleanupPreview,
  storageHousekeepingPreview: () =>
    scenario === "housekeeping-loading"
      ? new Promise(() => {})
      : Promise.resolve(housekeepingPreview),
  storageCancelHousekeepingPreview: async () => {},
  doctorStatus: async () => {
    doctorReads += 1;
    return storageErrors && doctorReads > 1
      ? { observation: null, error: "account state locked by another process" }
      : doctorPopulated;
  },
  workStatus: async () => {
    if (scenario === "failed") {
      throw new Error("could not read account state");
    }
    if (scenario === "empty") {
      return {
        runs: [],
        holds: [],
        services: [],
        service_errors: [],
        registry_error: null,
        gateway_error: null,
        containers: [],
      };
    }
    return workPopulated;
  },
  stopService: async () => {},
  renewService: async () => {},
  releaseContainer: async () => {},
  containerReleasePreview: async (id) => ({
    id,
    project: "stranded-app",
    profile: "colima",
    owner: "/home/kit/dev/stranded",
    reason: "the checkout's parent folder is missing",
    containers: ["stranded-app-web-1", "stranded-app-db-1"],
    containers_unavailable: null,
  }),
  networkStatus: async () => {
    if (scenario === "failed") {
      throw new Error("could not inspect gateway socket");
    }
    if (scenario === "empty") {
      return {
        gateway: {
          ...networkPopulated.gateway,
          running: false,
          identity: null,
          hosted_by_barge: false,
          pid: null,
          uptime_secs: null,
          dns: null,
          http: null,
          https: null,
          route_count: 0,
          tls_route_count: 0,
          tcp_listener_count: 0,
        },
        install: { state: "not_installed", suffixes: [], high_ports: false, detail: null },
        routes: [],
        forwards: [],
      };
    }
    return networkPopulated;
  },
  openUrl: async () => {},
  appVersion: async () => ({ version: "0.1.0", commit: "c3fc37275c6b" }),
  preferences: async () => preferences,
  savePreferences: async (next: Preferences) => {
    if (scenario === "save-failed") {
      throw new Error("the config store is read-only");
    }
    return next;
  },
  openWindow: async () => {},
  quit: async () => {},
  machines: async () => machineFor.get(scenario) ?? [],
  watchMachines: async () => () => {},
  refreshMachines: async () => machineFor.get(scenario) ?? [],
  discoverMachines: async () => discoveredFor.get(scenario) ?? [],
  startPair: async (input) => ({
    request_id: "req-fixture-1",
    code: "340092",
    expires_at_unix_ms: Date.now() + 600_000,
    machine_name: input.name ?? input.address,
  }),
  pollPair: async () => ({ status: "pending", machine_name: "Linux PC" }),
  cancelPair: async () => {},
  pendingPairs: async () => pendingFor.get(scenario) ?? [],
  approvePair: async () => {},
  denyPair: async () => {},
  machineClients: async () => clientsFixture,
  revokeClient: async () => {},
  removeMachine: async () => {},
  beginMachineAction: async () => machineFor.get(scenario) ?? [],
  machineAction: async () => {},
  presenceAllow: async () => {},
  presenceAuto: async () => {},
  moonlight: async () => {},
};

const target = document.getElementById("app");
if (target) {
  mount(App, { target, props: { api, initialView: view } });
}

if (scenario === "stale" || (view === "storage" && storageErrors)) {
  setTimeout(
    () =>
      [...document.querySelectorAll("button")]
        .find((node) => node.textContent?.trim() === "Refresh")
        ?.click(),
    150,
  );
}
if (scenario === "save-failed") {
  setTimeout(() => {
    document
      .querySelector<HTMLInputElement>('input[role="switch"][aria-label="Launch at login"]')
      ?.click();
  }, 150);
}
if (scenario === "pairing") {
  setTimeout(() => {
    [...document.querySelectorAll<HTMLButtonElement>("button")]
      .find((node) => node.textContent?.trim() === "Add")
      ?.click();
  }, 150);
}
if ((params.has("details") || scenario === "low-space") && view === "storage") {
  setTimeout(
    () => document.querySelector<HTMLButtonElement>('[data-item-key="volume:Stash"]')?.click(),
    150,
  );
}
if (view === "storage" && (previewFrame || params.has("area") || params.has("scratch"))) {
  setTimeout(() => {
    if (previewFrame) {
      [...document.querySelectorAll("button")]
        .find((node) => node.textContent?.trim() === "Preview cleanup")
        ?.click();
    } else {
      const name = params.has("area") ? "oxide/pool" : "effigy";
      document
        .querySelector<HTMLButtonElement>(`button[aria-label^="Details for ${name},"]`)
        ?.click();
    }
  }, 150);
}
if (params.has("details") && view === "machines") {
  setTimeout(() => {
    document.querySelector<HTMLButtonElement>('button[aria-label^="Actions for"]')?.click();
    setTimeout(() => {
      [...document.querySelectorAll<HTMLElement>('[role="menuitem"]')]
        .find((item) => item.textContent?.trim() === "Details")
        ?.click();
    }, 150);
  }, 150);
}
if (params.has("menu")) {
  setTimeout(
    () => document.querySelector<HTMLButtonElement>('button[aria-label^="Actions for"]')?.click(),
    150,
  );
}
if (params.has("release")) {
  setTimeout(() => {
    [...document.querySelectorAll<HTMLButtonElement>("button")]
      .find((node) => node.textContent?.trim() === "Release" && !node.disabled)
      ?.click();
  }, 150);
}
