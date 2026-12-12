/**
 * Fixture harness for renderer screenshots:
 *   `/fixtures.html?view=storage&scenario=populated&theme=dark`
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
  DiscoveredMachineView,
  DoctorStatus,
  MachineStatus,
  MachineView,
  NetworkSnapshot,
  PairedClientView,
  PendingPairPrompt,
  Preferences,
  StorageOverview,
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

const storagePopulated: StorageOverview = {
  volumes: [
    {
      name: "Stash",
      mount: "/Volumes/Stash",
      presence: "present",
      free_bytes: 72 * GIB,
      reserve_bytes: 120 * GIB,
      floor_bytes: 10 * GIB,
      availability: "permanent",
      durability: "expendable",
    },
    {
      name: "Archive",
      mount: "/Volumes/Archive",
      presence: "absent",
      free_bytes: null,
      reserve_bytes: 50 * GIB,
      floor_bytes: 10 * GIB,
      availability: "ephemeral",
      durability: "kept",
    },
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
  scratch: [
    {
      project: "effigy",
      namespace: "scratch",
      volume: "Stash",
      roots: 3,
      bytes: 420 * MIB,
      unmeasured_roots: 0,
      fallback: false,
      unavailable: null,
    },
    {
      project: "oxide",
      namespace: "scratch",
      volume: "Stash",
      roots: 1,
      bytes: 128 * MIB,
      unmeasured_roots: 0,
      fallback: false,
      unavailable: null,
    },
  ],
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
      scenario === "housekeeping-failed"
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
    },
    {
      id: "ctr-4d8e91",
      profile: "colima-default",
      project: "barge",
      owner: "worktree ns-old",
      class: "worker",
      ended: "hold_released",
      remove_volumes: false,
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
  expires_at_unix_ms: now + 108_000,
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
const api: AppApi = {
  storageOverview: async () => {
    reads += 1;
    if (scenario === "stale" && reads > 1) {
      throw new Error("the volume is not mounted");
    }
    if (scenario === "failed") {
      throw new Error("the account state is unreadable");
    }
    if (scenario === "empty") {
      return {
        volumes: [],
        ram_volumes: [],
        scratch: [],
        housekeeping: { last_run: null, error: null },
        usage: { volumes: [], error: null },
      };
    }
    return storagePopulated;
  },
  storageScratchSizes: async () => storagePopulated.scratch,
  doctorStatus: async () => doctorPopulated,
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
    expires_at_unix_ms: Date.now() + 120_000,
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

if (scenario === "stale") {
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
if (params.has("details") && view === "storage") {
  setTimeout(
    () => document.querySelector<HTMLButtonElement>('[data-item-key="volume:Stash"]')?.click(),
    150,
  );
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
