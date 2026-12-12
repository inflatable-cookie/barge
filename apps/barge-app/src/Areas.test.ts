import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "./App.svelte";
import type {
  AppApi,
  DoctorStatus,
  MachineView,
  NetworkSnapshot,
  Preferences,
  StorageOverview,
  WorkSnapshot,
} from "./types";

const GIB = 1024 ** 3;
const MIB = 1024 ** 2;

const preferences: Preferences = {
  launch_at_login: false,
  refresh_interval: 10,
  theme: "system",
  show_window_at_launch: true,
};

const emptyStorage: StorageOverview = {
  volumes: [],
  ram_volumes: [],
  scratch: [],
  housekeeping: { last_run: null, error: null },
  usage: { volumes: [], error: null },
};

const emptyWork: WorkSnapshot = {
  runs: [],
  holds: [],
  services: [],
  service_errors: [],
  registry_error: null,
  gateway_error: null,
  containers: [],
};

const emptyNetwork: NetworkSnapshot = {
  gateway: {
    running: false,
    identity: null,
    hosted_by_barge: false,
    pid: null,
    uptime_secs: null,
    dns: null,
    http: null,
    https: null,
    control: "/tmp/barge-gateway.sock",
    local_tlds: [],
    route_count: 0,
    tls_route_count: 0,
    tcp_listener_count: 0,
    error: null,
  },
  install: { state: "not_installed", suffixes: [], high_ports: false, detail: null },
  routes: [],
  forwards: [],
};

beforeEach(() => {
  Object.defineProperty(window, "matchMedia", {
    configurable: true,
    value: () => ({ matches: false, addEventListener: vi.fn(), removeEventListener: vi.fn() }),
  });
});

afterEach(() => {
  vi.useRealTimers();
});

function createApi(overrides: Partial<AppApi> = {}): AppApi {
  const api: AppApi = {
    storageOverview: vi.fn().mockResolvedValue(emptyStorage),
    storageScratchSizes: vi.fn().mockResolvedValue([]),
    doctorStatus: vi.fn().mockResolvedValue({ observation: null, error: null }),
    workStatus: vi.fn().mockResolvedValue(emptyWork),
    stopService: vi.fn().mockResolvedValue(undefined),
    renewService: vi.fn().mockResolvedValue(undefined),
    releaseContainer: vi.fn().mockResolvedValue(undefined),
    networkStatus: vi.fn().mockResolvedValue(emptyNetwork),
    openUrl: vi.fn().mockResolvedValue(undefined),
    preferences: vi.fn().mockResolvedValue({ ...preferences }),
    savePreferences: vi.fn(async (next: Preferences) => next),
    openWindow: vi.fn().mockResolvedValue(undefined),
    quit: vi.fn().mockResolvedValue(undefined),
    machines: vi.fn().mockResolvedValue([]),
    watchMachines: vi.fn().mockResolvedValue(() => {}),
    refreshMachines: vi.fn().mockResolvedValue([]),
    discoverMachines: vi.fn().mockResolvedValue([]),
    startPair: vi.fn(),
    pollPair: vi.fn(),
    cancelPair: vi.fn().mockResolvedValue(undefined),
    pendingPairs: vi.fn().mockResolvedValue([]),
    approvePair: vi.fn().mockResolvedValue(undefined),
    denyPair: vi.fn().mockResolvedValue(undefined),
    machineClients: vi.fn().mockResolvedValue([]),
    revokeClient: vi.fn().mockResolvedValue(undefined),
    removeMachine: vi.fn(),
    beginMachineAction: vi.fn().mockResolvedValue([]),
    machineAction: vi.fn().mockResolvedValue(undefined),
    presenceAllow: vi.fn().mockResolvedValue(undefined),
    presenceAuto: vi.fn().mockResolvedValue(undefined),
    moonlight: vi.fn().mockResolvedValue(undefined),
    ...overrides,
  };
  return api;
}

function deferred<T>() {
  let resolve!: (value: T) => void;
  const promise = new Promise<T>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

async function openDetail(name: RegExp) {
  const row = await screen.findByRole("button", { name });
  row.focus();
  await fireEvent.click(row);
  return { row, dialog: await screen.findByRole("dialog") };
}

async function closeDetail(dialog: HTMLElement) {
  await fireEvent.click(within(dialog).getByRole("button", { name: /Close details for/ }));
  await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
}

function refresh() {
  return fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
}

const stash = {
  name: "Stash",
  mount: "/Volumes/Stash",
  presence: "present",
  free_bytes: 85 * GIB,
  reserve_bytes: 100 * GIB,
  floor_bytes: 10 * GIB,
  availability: "permanent",
  durability: "expendable",
} satisfies StorageOverview["volumes"][number];

const scratch = {
  namespace: "scratch",
  volume: "Stash",
  project: "effigy",
  roots: 2,
  bytes: 256 * MIB,
  unmeasured_roots: 1,
  fallback: true,
  unavailable: null,
};

describe("Storage", () => {
  it("shows group placeholders, then an empty overview before doctor completes", async () => {
    const loading = deferred<StorageOverview>();
    const doctor = deferred<DoctorStatus>();
    const api = createApi({
      storageOverview: () => loading.promise,
      doctorStatus: () => doctor.promise,
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(screen.getByRole("region", { name: "Volumes" })).toHaveAttribute("aria-busy", "true");
    expect(screen.getByText("Checking storage…")).toBeInTheDocument();
    loading.resolve(emptyStorage);
    expect(await screen.findByText("No volumes registered")).toBeInTheDocument();
    expect(screen.queryByText(/RAM volume|Doctor/)).not.toBeInTheDocument();
    doctor.resolve({
      observation: { findings: 0, observed_at_unix_ms: Date.now(), items: [] },
      error: null,
    });
    await waitFor(() => expect(screen.queryByText("Doctor OK")).not.toBeInTheDocument());
  });

  it("leads with disk space and the worst exception and puts thresholds and doctor facts in detail", async () => {
    const api = createApi({
      storageOverview: async () => ({
        volumes: [stash, { ...stash, name: "Archive", presence: "absent", free_bytes: null }],
        ram_volumes: [
          {
            name: "RAM",
            mount: "/Volumes/ram",
            presence: "present",
            size_bytes: 8 * GIB,
            free_bytes: 5 * GIB,
            used_bytes: 3 * GIB,
            reserve_bytes: 2 * GIB,
            source: "managed",
          },
        ],
        scratch: [],
        housekeeping: { last_run: null, error: null },
        usage: { volumes: [], error: null },
      }),
      doctorStatus: async () => ({
        observation: {
          findings: 1,
          observed_at_unix_ms: Date.now(),
          items: [
            {
              kind: "binding",
              target: "cargo-registry",
              summary: "Binding drifted",
              detail: "expected /Volumes/Stash/caches/cargo",
            },
          ],
        },
        error: null,
      }),
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("85.0 GiB free")).toBeInTheDocument();
    expect(screen.getByText("Archive · Absent")).toBeInTheDocument();
    expect(screen.queryByText("/Volumes/Stash")).not.toBeInTheDocument();
    const { row, dialog } = await openDetail(/^Details for Stash/);
    expect(dialog).toHaveTextContent("Reserve 100 GiB");
    expect(dialog).toHaveTextContent("Floor 10.0 GiB");
    expect(dialog).toHaveTextContent("/Volumes/Stash");
    expect(dialog).toHaveTextContent("Expendable");
    await closeDetail(dialog);
    expect(row).toHaveFocus();
    const ram = await openDetail(/^Details for RAM/);
    expect(ram.dialog).toHaveTextContent("8.0 GiB");
    expect(ram.dialog).toHaveTextContent("3.0 GiB");
    await closeDetail(ram.dialog);
    await fireEvent.click(screen.getByRole("button", { name: "1 doctor finding" }));
    expect(await screen.findByRole("dialog", { name: "Doctor" })).toHaveTextContent(
      "Binding drifted",
    );
  });

  it("shows a waiting state when the volume has no cached breakdown", async () => {
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
    });
    render(App, { props: { api, initialView: "storage" } });
    const { dialog } = await openDetail(/^Details for Stash/);
    expect(within(dialog).getByRole("region", { name: "Folder usage" })).toHaveTextContent(
      "Waiting for scheduled maintenance to measure usage.",
    );
  });

  it("shows cached sizes, scan progress and cleanup candidates in volume detail", async () => {
    const now = Date.now();
    const api = createApi({
      storageOverview: async () => ({
        ...emptyStorage,
        volumes: [stash],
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
                  measured_at: now - 3 * 86_400_000,
                  complete: true,
                  stale: true,
                  candidate: true,
                },
                {
                  path: "builds/oxide",
                  kind: "barge_area",
                  bytes: 80 * GIB,
                  measured_at: now,
                  complete: false,
                  stale: false,
                  candidate: false,
                },
              ],
            },
          ],
          error: null,
        },
      }),
    });
    render(App, { props: { api, initialView: "storage" } });
    const { dialog } = await openDetail(/^Details for Stash/);
    await waitFor(() =>
      expect(within(dialog).getByRole("button", { name: "Close details for Stash" })).toHaveFocus(),
    );
    const breakdown = within(dialog).getByRole("region", { name: "Folder usage" });
    expect(breakdown).toHaveTextContent("Measured 3 d ago");
    expect(breakdown).toHaveTextContent("Measurement in progress");
    const [first, second] = within(breakdown).getAllByRole("listitem");
    expect(first).toHaveTextContent("vms");
    expect(first).toHaveTextContent("412 GiB");
    expect(first).toHaveTextContent("Stale");
    expect(first).toHaveTextContent("Cleanup candidate");
    expect(second).toHaveTextContent("builds/oxide");
    expect(second).toHaveTextContent("Partial");
    expect(second).not.toHaveTextContent("Cleanup candidate");
  });

  it("uses recorded scratch bytes immediately and updates the open detail after measurement", async () => {
    const sizes = deferred<StorageOverview["scratch"]>();
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash], scratch: [scratch] }),
      storageScratchSizes: () => sizes.promise,
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("≥ 256 MiB")).toBeInTheDocument();
    const { dialog } = await openDetail(/^Details for effigy/);
    expect(dialog).toHaveTextContent("Internal fallback");
    expect(dialog).toHaveTextContent("Unmeasured roots");
    sizes.resolve([{ ...scratch, bytes: 420 * MIB, unmeasured_roots: 0 }]);
    expect(await within(dialog).findByText("420 MiB")).toBeInTheDocument();
    expect(dialog).not.toHaveTextContent("Unmeasured roots");
  });

  it("gives a failed first read one retry with diagnostics", async () => {
    const api = createApi();
    vi.mocked(api.storageOverview).mockRejectedValueOnce(new Error("account unreadable"));
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Storage could not be read");
    expect(screen.queryByText("No volumes registered")).not.toBeInTheDocument();
    await fireEvent.click(screen.getByText("Diagnostics"));
    expect(screen.getByText("account unreadable")).toBeVisible();
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No volumes registered")).toBeInTheDocument();
  });

  it("advances the observation time across reads", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    render(App, { props: { api: createApi(), initialView: "storage" } });
    expect(await screen.findByText("now")).toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(6000);
    expect(await screen.findByText("6 s ago")).toBeInTheDocument();
    await refresh();
    expect(await screen.findByText("now")).toBeInTheDocument();
  });

  it("shows housekeeping quietly when healthy and prominently on failure", async () => {
    const healthy = createApi({
      storageOverview: async () => ({
        ...emptyStorage,
        volumes: [stash],
        housekeeping: {
          last_run: {
            finished_unix_ms: Date.now() - 120_000,
            reclaimed_bytes: 64 * MIB,
            reclaimed_entries: 2,
            complete: true,
            error: null,
            straggler_mode: "report",
            straggler_count: 3,
            straggler_bytes: 128 * MIB,
            straggler_bytes_approximate: true,
            straggler_pending_count: 1,
          },
          error: null,
        },
      }),
    });
    const first = render(App, { props: { api: healthy, initialView: "storage" } });
    const line = await screen.findByText(/Housekeeping/);
    expect(line).toHaveTextContent(/Reclaimed 64\.0 MiB \(2 entries\)/);
    expect(line).toHaveTextContent(
      /3 stragglers \(at least 128 MiB · 1 unfinished walk · report-only\)/,
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    first.unmount();

    const failed = createApi({
      storageOverview: async () => ({
        ...emptyStorage,
        volumes: [stash],
        housekeeping: {
          last_run: {
            finished_unix_ms: Date.now() - 60_000,
            reclaimed_bytes: 0,
            reclaimed_entries: 0,
            complete: false,
            error: "permission denied in .trash",
          },
          error: null,
        },
      }),
    });
    render(App, { props: { api: failed, initialView: "storage" } });
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("Housekeeping failed");
    expect(alert).toHaveTextContent("permission denied in .trash");
  });
});

function sampleWork(remaining = 30 * 60_000): WorkSnapshot {
  return {
    ...emptyWork,
    runs: [
      {
        id: "run-1",
        machine: "linux-pc",
        slot: 1,
        repo: "https://github.com/inflatable-cookie/barge.git",
        owner: "worktree ns-1",
        cwd: "crates/barge",
        ended: null,
      },
      {
        id: "run-old",
        machine: "linux-pc",
        slot: 2,
        repo: "old-run",
        owner: "owner",
        cwd: null,
        ended: "owner_ended",
      },
    ],
    holds: [{ machine: "linux-pc", reason: "maintenance" }],
    services: [
      {
        id: "svc-1",
        name: "web",
        machine: "linux-pc",
        phase: "running",
        lease_until_unix_ms: Date.now() + 999_999,
        lease_remaining_ms: remaining,
        lease_expired: false,
        ports: [{ name: "http", port: 3000, address: "127.0.0.1:41000" }],
        active_tunnels: 1,
        forward_state: "forwarded",
        urls: ["https://web.linux-pc.test", "https://api.linux-pc.test"],
      },
    ],
    containers: [
      {
        id: "ctr-active",
        profile: "colima",
        project: "active-app",
        owner: "/home/kit/dev/active",
        class: "interactive",
        ended: null,
        remove_volumes: false,
      },
      {
        id: "ctr-1",
        profile: "colima",
        project: "effigy",
        owner: "/home/kit/dev/effigy",
        class: "worker",
        ended: "hold_released",
        remove_volumes: true,
      },
    ],
  };
}

describe("Work", () => {
  it("shows loading, then idle groups, and a failed refresh keeps the earlier observation", async () => {
    const loading = deferred<WorkSnapshot>();
    const api = createApi({ workStatus: vi.fn(() => loading.promise) });
    render(App, { props: { api, initialView: "work" } });
    expect(screen.getByText("Checking work…")).toBeInTheDocument();
    expect(screen.getByRole("region", { name: "Service runs" })).toHaveAttribute(
      "aria-busy",
      "true",
    );
    loading.resolve(emptyWork);
    expect(await screen.findByText("No active remote runs")).toBeInTheDocument();
    expect(screen.getByText("No service runs")).toBeInTheDocument();
    expect(screen.getByText("No active container leases")).toBeInTheDocument();
    vi.mocked(api.workStatus).mockRejectedValueOnce("state lock failed");
    await refresh();
    expect(await screen.findByRole("alert")).toHaveTextContent("Work could not be read");
    expect(screen.getByText("Stale")).toBeInTheDocument();
    expect(screen.getByText("No active remote runs")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Retry" })).toBeInTheDocument();
  });

  it("keeps an unavailable first read distinct from Idle", async () => {
    const api = createApi({
      workStatus: vi.fn().mockRejectedValueOnce("account locked").mockResolvedValue(emptyWork),
    });
    render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Work could not be read");
    expect(screen.queryByText("Idle")).not.toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("Idle")).toBeInTheDocument();
  });

  it("retains affected service rows across partial reads and withholds stale actions", async () => {
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(sampleWork()) });
    render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByText("web")).toBeInTheDocument();
    vi.mocked(api.workStatus).mockResolvedValueOnce({
      ...emptyWork,
      service_errors: [{ machine: "linux-pc", error: "timed out" }],
    });
    await refresh();
    expect(await screen.findByRole("alert")).toHaveTextContent(
      "Some services could not be checked",
    );
    const { dialog } = await openDetail(/^Details for web/);
    expect(dialog).toHaveTextContent("Stale");
    expect(within(dialog).queryByRole("button", { name: "Renew" })).not.toBeInTheDocument();
    expect(screen.queryByText("No service runs")).not.toBeInTheDocument();
  });

  it("keeps each URL's action local and shows renew and stop progress and results", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    const renew = deferred<void>();
    const stop = deferred<void>();
    const api = createApi({
      workStatus: vi.fn().mockResolvedValue(sampleWork()),
      renewService: vi.fn(() => renew.promise),
      stopService: vi.fn(() => stop.promise),
    });
    render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByText("inflatable-cookie/barge")).toBeInTheDocument();
    expect(screen.getByText("linux-pc is held")).toBeInTheDocument();
    expect(screen.queryByText("127.0.0.1:41000")).not.toBeInTheDocument();
    const { dialog } = await openDetail(/^Details for web/);
    await fireEvent.click(
      within(dialog).getByRole("button", { name: "Copy URL https://api.linux-pc.test" }),
    );
    expect(writeText).toHaveBeenCalledWith("https://api.linux-pc.test");
    expect(await within(dialog).findByText("URL copied")).toBeInTheDocument();
    await fireEvent.click(within(dialog).getByRole("button", { name: "Renew" }));
    expect(await within(dialog).findByText("Renew in progress…")).toBeInTheDocument();
    expect(api.renewService).toHaveBeenCalledWith("linux-pc", "svc-1");
    renew.resolve(undefined);
    expect(await within(dialog).findByText("Lease renewed")).toBeInTheDocument();
    await fireEvent.click(within(dialog).getByRole("button", { name: "Stop…" }));
    const confirmation = await screen.findByRole("alertdialog");
    expect(confirmation).toHaveTextContent("Stop web on linux-pc?");
    expect(confirmation).toHaveTextContent("closes any active tunnels");
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Stop" }));
    expect(await within(dialog).findByText("Stop in progress…")).toBeInTheDocument();
    expect(api.stopService).toHaveBeenCalledWith("linux-pc", "svc-1");
    vi.mocked(api.workStatus).mockResolvedValueOnce(emptyWork);
    stop.resolve(undefined);
    expect(await within(dialog).findByText("Service stopped")).toBeInTheDocument();
    await closeDetail(dialog);
  });

  it("keeps release in ended history and names the effect on volumes before and after the action", async () => {
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(sampleWork()) });
    render(App, { props: { api, initialView: "work" } });
    const active = await openDetail(/^Details for active-app/);
    expect(
      within(active.dialog).queryByRole("button", { name: "Release…" }),
    ).not.toBeInTheDocument();
    await closeDetail(active.dialog);
    const history = screen.getByText("History · 2");
    const disclosure = history.closest("details");
    if (disclosure) {
      disclosure.open = true;
    }
    const { dialog } = await openDetail(/^Details for effigy/);
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    let confirmation = await screen.findByRole("alertdialog");
    expect(confirmation).toHaveTextContent("Release colima / effigy?");
    expect(confirmation).toHaveTextContent("including its volumes");
    expect(confirmation).toHaveTextContent(
      "If teardown fails or the profile is stopped, the reservation is kept.",
    );
    vi.mocked(api.releaseContainer).mockRejectedValueOnce("profile stopped");
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent("profile stopped");
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    confirmation = await screen.findByRole("alertdialog");
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
    expect(await within(dialog).findByText("Lease released")).toBeInTheDocument();
    expect(api.releaseContainer).toHaveBeenCalledWith("ctr-1");
  });

  it("counts down a monotonic lease and shows expiry on the row", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = createApi({ workStatus: async () => sampleWork(5000) });
    render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByText("5s left")).toBeInTheDocument();
    expect(screen.getByText("Lease expiring")).toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(6000);
    expect(await screen.findByText("Lease expired")).toBeInTheDocument();
  });
});

const forward = {
  route_name: "web.linux-pc.test",
  service_id: "svc-1",
  upstream: "127.0.0.1:51842",
  url: "https://web.linux-pc.test",
  expires_at_ms: Date.now() + 60_000,
};

const network: NetworkSnapshot = {
  gateway: {
    ...emptyNetwork.gateway,
    running: true,
    identity: "barge",
    hosted_by_barge: true,
    pid: 4242,
    dns: "127.0.0.1:15353",
    route_count: 2,
    tls_route_count: 1,
    tcp_listener_count: 1,
    local_tlds: ["test"],
  },
  install: {
    state: "installed",
    suffixes: ["test", "very.long.fixture.suffix.test"],
    high_ports: false,
    detail: null,
  },
  forwards: [forward],
  routes: [
    {
      name: forward.route_name,
      upstream: forward.upstream,
      url: forward.url,
      expires_at_ms: forward.expires_at_ms,
      tls: true,
      tcp_bind: null,
      tcp_target: null,
      owner_tool: "barge",
      owner_token: "service-token",
      checkout: null,
    },
    {
      name: "pg.effigy.test",
      upstream: null,
      url: null,
      expires_at_ms: null,
      tls: false,
      tcp_bind: "127.0.0.1:5432",
      tcp_target: "127.0.0.1:15432",
      owner_tool: "effigy",
      owner_token: "effigy-pg",
      checkout: "/home/kit/dev/effigy",
    },
  ],
};

describe("Network", () => {
  it("shows placeholders through the first read, then stopped and empty", async () => {
    const loading = deferred<NetworkSnapshot>();
    render(App, {
      props: { api: createApi({ networkStatus: () => loading.promise }), initialView: "network" },
    });
    expect(screen.getByText("Checking network…")).toBeInTheDocument();
    expect(screen.getByRole("region", { name: "Routes" })).toHaveAttribute("aria-busy", "true");
    loading.resolve(emptyNetwork);
    expect(await screen.findByText("Gateway stopped")).toBeInTheDocument();
    expect(screen.getByText("No routes registered")).toBeInTheDocument();
  });

  it("shows an unavailable probe without asserting stopped or empty", async () => {
    const api = createApi({
      networkStatus: async () => ({
        ...emptyNetwork,
        gateway: { ...emptyNetwork.gateway, error: "permission denied" },
      }),
    });
    render(App, { props: { api, initialView: "network" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Gateway status unavailable");
    expect(screen.queryByText("Gateway stopped")).not.toBeInTheDocument();
    expect(screen.queryByText("No routes registered")).not.toBeInTheDocument();
  });

  it("deduplicates forwards and opens route and gateway facts with full values", async () => {
    const api = createApi({ networkStatus: async () => network });
    render(App, { props: { api, initialView: "network" } });
    expect(await screen.findByText("Gateway up")).toBeInTheDocument();
    expect(screen.getAllByText("web.linux-pc.test")).toHaveLength(1);
    expect(screen.getByText("TCP")).toBeInTheDocument();
    expect(
      screen.queryByText(".very.long.fixture.suffix.test", { exact: false }),
    ).not.toBeInTheDocument();
    const route = await openDetail(/^Details for web.linux-pc.test/);
    expect(route.dialog).toHaveTextContent("service-token");
    expect(route.dialog).toHaveTextContent(forward.upstream);
    await fireEvent.click(within(route.dialog).getByRole("button", { name: "Open in browser" }));
    expect(api.openUrl).toHaveBeenCalledWith(forward.url);
    await closeDetail(route.dialog);
    const gateway = await openDetail(/^Details for Local gateway/);
    expect(gateway.dialog).toHaveTextContent(".test, .very.long.fixture.suffix.test");
    expect(gateway.dialog).toHaveTextContent("4242");
    expect(gateway.dialog).toHaveTextContent("127.0.0.1:15353");
  });

  it("keeps earlier routes across probe failure and replaces them after retry", async () => {
    const api = createApi({ networkStatus: vi.fn().mockResolvedValue(network) });
    render(App, { props: { api, initialView: "network" } });
    await screen.findByText("web.linux-pc.test");
    vi.mocked(api.networkStatus).mockResolvedValueOnce({
      ...emptyNetwork,
      gateway: { ...emptyNetwork.gateway, error: "socket timed out" },
    });
    await refresh();
    expect(await screen.findByRole("alert")).toHaveTextContent("Gateway status unavailable");
    expect(screen.getByText("Stale")).toBeInTheDocument();
    expect(screen.getByText("web.linux-pc.test")).toBeInTheDocument();
    vi.mocked(api.networkStatus).mockResolvedValueOnce(emptyNetwork);
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("Gateway stopped")).toBeInTheDocument();
    expect(screen.queryByText("web.linux-pc.test")).not.toBeInTheDocument();
  });
});
describe("VM surface wording", () => {
  it("labels shutdown as Stop on a VM card and confirmation dialog", async () => {
    const vm: MachineView = {
      name: "macos-vm",
      kind: "vm",
      vm_provider: "tart",
      platform: "macos-arm64",
      display_only: false,
      presence_supported: false,
      hostname: "macos-vm.local",
      mac: "",
      mode: "lan",
      paired: true,
      address: "192.168.64.5",
      daemon_port: 9777,
      reachable: true,
      error: null,
      seen_at_unix_ms: Date.now(),
      keep_awake_until_unix_ms: null,
      presence_override: false,
      presence_override_expires_at_unix_ms: null,
      presence_hold_until_unix_ms: null,
      status: {
        phase: "awake",
        action: null,
        deadline_unix_ms: null,
        last_seen_unix_ms: null,
        offers: ["shutdown"],
        waiting: false,
      },
    };
    const api = createApi({
      machines: vi.fn().mockResolvedValue([vm]),
      refreshMachines: vi.fn().mockResolvedValue([vm]),
    });

    render(App, { props: { api, initialView: "machines" } });
    await screen.findByText("macos-vm");
    const [trigger] = screen.getAllByRole("button", { name: "Actions for macos-vm" });
    await fireEvent.click(trigger!);
    const stopItem = await screen.findByRole("menuitem", { name: "Stop" });
    expect(screen.queryByRole("menuitem", { name: "Shut down" })).not.toBeInTheDocument();
    await fireEvent.click(stopItem);

    const dialog = await screen.findByRole("alertdialog");
    expect(dialog).toHaveTextContent("Stop macos-vm?");
    expect(within(dialog).getByRole("button", { name: "Stop" })).toBeInTheDocument();
  });
});
