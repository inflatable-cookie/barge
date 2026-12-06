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

describe("four-area sidebar", () => {
  it("lists Storage, Machines, Work, Network and Settings in order", async () => {
    const api = createApi();
    render(App, { props: { api, initialView: "storage" } });
    await screen.findByRole("heading", { name: "Storage" });
    const nav = screen.getByRole("navigation", { name: "Barge navigation" });
    const labels = within(nav)
      .getAllByRole("button")
      .map((button) => button.textContent?.trim());
    expect(labels).toEqual(["Storage", "Machines", "Work", "Network", "Settings"]);
  });
});

describe("Storage view", () => {
  it("shows storage before a slow doctor refresh completes", async () => {
    let finishDoctor: ((value: DoctorStatus) => void) | undefined;
    const api = createApi({
      storageOverview: vi.fn().mockResolvedValue({ volumes: [], ram_volumes: [], scratch: [] }),
      doctorStatus: vi.fn(
        () =>
          new Promise<DoctorStatus>((resolve) => {
            finishDoctor = resolve;
          }),
      ),
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("No volumes registered")).toBeInTheDocument();
    expect(screen.queryByText("Checking storage…")).not.toBeInTheDocument();
    finishDoctor?.({ observation: null, error: null });
  });

  it("shows loading, then reserve/floor, RAM absence as normal, scratch per project, and doctor findings", async () => {
    let resolveStorage: ((value: StorageOverview) => void) | undefined;
    const api = createApi({
      storageOverview: vi.fn(
        () =>
          new Promise<StorageOverview>((resolve) => {
            resolveStorage = resolve;
          }),
      ),
      doctorStatus: vi.fn().mockResolvedValue({
        observation: {
          findings: 1,
          observed_at_unix_ms: Date.now() - 5000,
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
    expect(screen.getByText("Checking storage…")).toBeInTheDocument();

    resolveStorage?.({
      volumes: [
        {
          name: "Stash",
          mount: "/Volumes/Stash",
          presence: "present",
          free_bytes: 85 * GIB,
          reserve_bytes: 100 * GIB,
          floor_bytes: 10 * GIB,
          availability: "permanent",
          durability: "expendable",
        },
      ],
      ram_volumes: [],
      scratch: [
        {
          project: "effigy",
          volume: "Stash",
          roots: 2,
          bytes: 256 * MIB,
          unmeasured_roots: 1,
          fallback: false,
          unavailable: null,
        },
      ],
    });

    expect(await screen.findByText("85.0 GiB free")).toBeInTheDocument();
    expect(screen.getByText("Below reserve")).toBeInTheDocument();
    expect(screen.getByText("Reserve 100 GiB")).toBeInTheDocument();
    expect(screen.getByText("Floor 10.0 GiB")).toBeInTheDocument();
    // No RAM volume is a calm, normal state.
    expect(screen.getByText("No RAM volume configured.")).toBeInTheDocument();
    // Scratch per project.
    expect(screen.getByText("effigy")).toBeInTheDocument();
    expect(screen.getByText("256 MiB recorded · 1 unmeasured · 2 roots")).toBeInTheDocument();
    // Doctor findings.
    expect(await screen.findByText("cargo-registry")).toBeInTheDocument();
    expect(screen.getByText("Binding drifted")).toBeInTheDocument();
  });

  it("renders RAM volume size, usage and attached state when present", async () => {
    const api = createApi({
      storageOverview: vi.fn().mockResolvedValue({
        volumes: [],
        ram_volumes: [
          {
            name: "RAM",
            mount: "/Volumes/barge-ram",
            presence: "present",
            size_bytes: 8 * GIB,
            free_bytes: 5 * GIB,
            used_bytes: 3 * GIB,
            reserve_bytes: 2 * GIB,
            source: "managed",
          },
        ],
        scratch: [],
      }),
    });

    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("RAM")).toBeInTheDocument();
    expect(screen.getByText("Attached")).toBeInTheDocument();
    expect(screen.getByText("Size 8.0 GiB")).toBeInTheDocument();
    expect(screen.getByText("3.0 GiB used")).toBeInTheDocument();
    expect(screen.getByText("5.0 GiB free")).toBeInTheDocument();
  });

  it("shows an error callout when storage fails to load", async () => {
    const api = createApi({
      storageOverview: vi.fn().mockRejectedValue(new Error("account unreadable")),
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("account unreadable");
  });
});

describe("Work view", () => {
  it("shows loading, empty states, and error state", async () => {
    let resolveWork: ((value: WorkSnapshot) => void) | undefined;
    const api = createApi({
      workStatus: vi.fn(
        () =>
          new Promise<WorkSnapshot>((resolve) => {
            resolveWork = resolve;
          }),
      ),
    });

    render(App, { props: { api, initialView: "work" } });
    expect(screen.getByText("Checking work…")).toBeInTheDocument();

    resolveWork?.(emptyWork);
    expect(await screen.findByText("No active remote runs")).toBeInTheDocument();
    expect(screen.getByText("No service runs")).toBeInTheDocument();
    expect(screen.getByText("No container leases")).toBeInTheDocument();

    vi.mocked(api.workStatus).mockRejectedValueOnce(new Error("state lock failed"));
    await fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("state lock failed");
  });

  it("renders runs, services with Copy URL/Renew/Stop, and containers with Release", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", {
      configurable: true,
      value: { writeText },
    });

    const populated: WorkSnapshot = {
      runs: [
        {
          id: "run-1",
          machine: "linux-pc",
          slot: 1,
          repo: "inflatable-cookie/barge",
          owner: "worktree ns-1",
          cwd: "crates/barge",
          ended: null,
        },
      ],
      holds: [{ machine: "linux-pc", reason: "maintenance" }],
      services: [
        {
          id: "svc-1",
          name: "web",
          machine: "linux-pc",
          phase: "running",
          lease_until_unix_ms: Date.now() + 30 * 60_000,
          lease_remaining_ms: 30 * 60_000,
          lease_expired: false,
          ports: [{ name: "http", port: 3000, address: "127.0.0.1:41000" }],
          active_tunnels: 1,
          forward_state: "forwarded",
          urls: ["https://web.linux-pc.test"],
        },
      ],
      service_errors: [],
      registry_error: null,
      gateway_error: null,
      containers: [
        {
          id: "ctr-active",
          profile: "colima",
          project: "active-app",
          owner: "/Users/tom/dev/active",
          class: "interactive",
          ended: null,
          remove_volumes: false,
        },
        {
          id: "ctr-1",
          profile: "colima",
          project: "effigy",
          owner: "/Users/tom/dev/effigy",
          class: "worker",
          ended: "hold_released",
          remove_volumes: false,
        },
      ],
    };

    const api = createApi({
      workStatus: vi.fn().mockResolvedValue(populated),
    });

    render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByText("inflatable-cookie/barge")).toBeInTheDocument();
    expect(screen.getByText("linux-pc is held")).toBeInTheDocument();
    expect(screen.getByText("web")).toBeInTheDocument();
    expect(screen.getByText("Forwarded")).toBeInTheDocument();
    expect(screen.getByText("colima / active-app")).toBeInTheDocument();
    expect(screen.getByText("colima / effigy")).toBeInTheDocument();

    // Active container lease keeps Release disabled until the owning stack stops.
    const releaseButtons = screen.getAllByRole("button", { name: "Release" });
    expect(releaseButtons).toHaveLength(2);
    expect(releaseButtons[0]).toBeDisabled();
    expect(releaseButtons[1]).toBeEnabled();

    // Copy URL
    await fireEvent.click(screen.getByRole("button", { name: "Copy URL" }));
    await waitFor(() => expect(writeText).toHaveBeenCalledWith("https://web.linux-pc.test"));

    // Renew service
    await fireEvent.click(screen.getByRole("button", { name: "Renew" }));
    await waitFor(() => expect(api.renewService).toHaveBeenCalledWith("linux-pc", "svc-1"));
    await waitFor(() => expect(screen.getByRole("button", { name: "Stop" })).toBeEnabled());

    // Stop service with confirmation
    await fireEvent.click(screen.getByRole("button", { name: "Stop" }));
    const stopDialog = await screen.findByRole("alertdialog");
    expect(stopDialog).toHaveTextContent("Stop web on linux-pc?");
    await fireEvent.click(within(stopDialog).getByRole("button", { name: "Stop" }));
    await waitFor(() => expect(api.stopService).toHaveBeenCalledWith("linux-pc", "svc-1"));
    await waitFor(() => expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument());

    // Release ended container lease with confirmation explaining coordinated teardown
    await fireEvent.click(releaseButtons[1]!);
    const releaseDialog = await screen.findByRole("alertdialog");
    expect(releaseDialog).toHaveTextContent("Release colima / effigy?");
    expect(releaseDialog).toHaveTextContent("tears down the ended stack");
    expect(releaseDialog).toHaveTextContent(
      "If teardown fails or the profile is stopped, the reservation is kept.",
    );
    await fireEvent.click(within(releaseDialog).getByRole("button", { name: "Release" }));
    await waitFor(() => expect(api.releaseContainer).toHaveBeenCalledWith("ctr-1"));
  });

  it("decrements lease_remaining_ms on the local clock until it expires", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = createApi({
      workStatus: vi.fn().mockResolvedValue({
        ...emptyWork,
        services: [
          {
            id: "svc-exp",
            name: "api",
            machine: "linux-pc",
            phase: "running",
            lease_until_unix_ms: Date.now() + 999_999,
            lease_remaining_ms: 5000,
            lease_expired: false,
            ports: [],
            active_tunnels: 0,
            forward_state: "not_forwarded",
            urls: [],
          },
        ],
      }),
    });

    render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByText("Lease 5s left")).toBeInTheDocument();

    await vi.advanceTimersByTimeAsync(6000);
    expect(await screen.findByText("Lease expired")).toBeInTheDocument();
  });

  it("shows registry, daemon, and gateway errors without falsely claiming absence or not-forwarded", async () => {
    const api = createApi({
      workStatus: vi.fn().mockResolvedValue({
        ...emptyWork,
        registry_error: "machines.json unreadable",
        gateway_error: "gateway socket timed out",
      }),
    });

    const { unmount } = render(App, { props: { api, initialView: "work" } });
    expect(await screen.findByText("Could not read machine registry")).toBeInTheDocument();
    expect(screen.getByText("machines.json unreadable")).toBeInTheDocument();
    expect(screen.getByText("Gateway status unavailable")).toBeInTheDocument();
    expect(screen.queryByText("No service runs")).not.toBeInTheDocument();
    unmount();

    const partialApi = createApi({
      workStatus: vi.fn().mockResolvedValue({
        ...emptyWork,
        gateway_error: "gateway socket timed out",
        service_errors: [{ machine: "offline-pc", error: "connection refused" }],
        services: [
          {
            id: "svc-unk",
            name: "worker",
            machine: "awake-pc",
            phase: "running",
            lease_until_unix_ms: Date.now() + 60_000,
            lease_remaining_ms: 60_000,
            lease_expired: false,
            ports: [],
            active_tunnels: 0,
            forward_state: "unknown",
            urls: [],
          },
        ],
      }),
    });

    render(App, { props: { api: partialApi, initialView: "work" } });
    expect(await screen.findByText("Could not list services on offline-pc")).toBeInTheDocument();
    expect(screen.getByText("Forward unknown")).toBeInTheDocument();
    expect(screen.queryByText("Not forwarded")).not.toBeInTheDocument();
  });
});

describe("Network view", () => {
  it("shows loading, stopped/not-installed empty state, and error state", async () => {
    let resolveNetwork: ((value: NetworkSnapshot) => void) | undefined;
    const api = createApi({
      networkStatus: vi.fn(
        () =>
          new Promise<NetworkSnapshot>((resolve) => {
            resolveNetwork = resolve;
          }),
      ),
    });

    render(App, { props: { api, initialView: "network" } });
    expect(screen.getByText("Checking network…")).toBeInTheDocument();

    resolveNetwork?.(emptyNetwork);
    expect(await screen.findByText("Stopped")).toBeInTheDocument();
    expect(screen.getByText("Not installed")).toBeInTheDocument();
    expect(screen.getByText("No active service forwards")).toBeInTheDocument();
    expect(screen.getByText("Gateway is not running")).toBeInTheDocument();

    vi.mocked(api.networkStatus).mockRejectedValueOnce(new Error("socket permission denied"));
    await fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("socket permission denied");
  });

  it("renders gateway state, install state, routes with Open in browser, and service forwards", async () => {
    const populated: NetworkSnapshot = {
      gateway: {
        running: true,
        identity: "barge",
        hosted_by_barge: true,
        pid: 4242,
        uptime_secs: 3660,
        dns: "127.0.0.1:15353",
        http: "127.0.0.1:80",
        https: "127.0.0.1:443",
        control: "/tmp/control.sock",
        local_tlds: ["test"],
        route_count: 2,
        tls_route_count: 1,
        tcp_listener_count: 1,
        error: null,
      },
      install: { state: "installed", suffixes: ["test"], high_ports: false, detail: null },
      forwards: [
        {
          route_name: "web.linux-pc.test",
          service_id: "svc-1",
          upstream: "127.0.0.1:51842",
          url: "https://web.linux-pc.test",
          expires_at_ms: Date.now() + 60_000,
        },
      ],
      routes: [
        {
          name: "effigy.test",
          upstream: "127.0.0.1:4173",
          tls: true,
          url: "https://effigy.test",
          tcp_bind: null,
          tcp_target: null,
          owner_tool: "effigy",
          owner_token: "effigy-main",
          checkout: "/Users/tom/dev/effigy",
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
          checkout: null,
          expires_at_ms: null,
        },
      ],
    };

    const api = createApi({
      networkStatus: vi.fn().mockResolvedValue(populated),
    });

    render(App, { props: { api, initialView: "network" } });
    expect(await screen.findByText("Hosted by Barge")).toBeInTheDocument();
    expect(screen.getByText("4242")).toBeInTheDocument();
    expect(screen.getByText("127.0.0.1:15353")).toBeInTheDocument();
    expect(screen.getByText("Installed")).toBeInTheDocument();
    expect(screen.getByText("web.linux-pc.test")).toBeInTheDocument();
    expect(screen.getByText("effigy.test")).toBeInTheDocument();
    expect(screen.getByText("/Users/tom/dev/effigy")).toBeInTheDocument();
    expect(screen.getByText("pg.effigy.test")).toBeInTheDocument();
    expect(screen.getByText("TCP alias")).toBeInTheDocument();

    const openButtons = screen.getAllByRole("button", { name: "Open in browser" });
    expect(openButtons).toHaveLength(2);
    await fireEvent.click(openButtons[1]!);
    await waitFor(() => expect(api.openUrl).toHaveBeenCalledWith("https://effigy.test"));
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
