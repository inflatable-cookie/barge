import { render, screen, fireEvent, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import App from "./App.svelte";
import { awakeUntilLabel, observedAge } from "./machineModel";
import type {
  AppApi,
  DiskVolumeView,
  MachineStatus,
  MachineView,
  NetworkSnapshot,
  Preferences,
  StorageOverview,
  WorkSnapshot,
} from "./types";

const preferences: Preferences = {
  launch_at_login: false,
  refresh_interval: 10,
  theme: "system",
  show_window_at_launch: true,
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
    control: "/tmp/gateway.sock",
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

type SimpleVolume = Pick<DiskVolumeView, "name" | "presence" | "free_bytes">;

function toStorageOverview(volumes: Array<SimpleVolume>): StorageOverview {
  return {
    volumes: volumes.map((volume) => ({
      ...volume,
      mount: `/Volumes/${volume.name}`,
      reserve_bytes: 0,
      floor_bytes: 0,
      availability: "permanent",
      durability: "expendable",
    })),
    ram_volumes: [],
    housekeeping: { last_run: null, error: null },
    usage: { volumes: [], error: null },
  };
}

function fixture(volumes: Array<SimpleVolume> = []) {
  let onMachinesChanged: (() => void) | undefined;
  const api: AppApi & { publishMachines: () => void } = {
    storageOverview: vi.fn().mockResolvedValue(toStorageOverview(volumes)),
    storageAreas: vi.fn().mockResolvedValue([]),
    storageCleanupPreview: vi.fn(),
    storageHousekeepingPreview: vi.fn(),
    storageCancelHousekeepingPreview: vi.fn().mockResolvedValue(undefined),
    doctorStatus: vi.fn().mockResolvedValue({ observation: null, error: null }),
    appVersion: vi.fn().mockResolvedValue({ version: "0.1.0", commit: "c3fc37275c6b" }),
    workStatus: vi.fn().mockResolvedValue(emptyWork),
    stopService: vi.fn().mockResolvedValue(undefined),
    renewService: vi.fn().mockResolvedValue(undefined),
    releaseContainer: vi.fn().mockResolvedValue(undefined),
    containerReleasePreview: vi.fn().mockResolvedValue({
      id: "",
      project: "",
      profile: "",
      owner: "",
      reason: "",
      containers: [],
      containers_unavailable: null,
    }),
    networkStatus: vi.fn().mockResolvedValue(emptyNetwork),
    openUrl: vi.fn().mockResolvedValue(undefined),
    preferences: vi.fn().mockResolvedValue({ ...preferences }),
    savePreferences: vi.fn(async (next: Preferences) => next),
    openWindow: vi.fn().mockResolvedValue(undefined),
    quit: vi.fn().mockResolvedValue(undefined),
    machines: vi.fn().mockResolvedValue([]),
    watchMachines: vi.fn(async (listener: () => void) => {
      onMachinesChanged = listener;
      return () => {
        onMachinesChanged = undefined;
      };
    }),
    publishMachines: () => onMachinesChanged?.(),
    refreshMachines: vi.fn(),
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
    beginMachineAction: vi.fn(),
    machineAction: vi.fn(),
    presenceAllow: vi.fn(),
    presenceAuto: vi.fn(),
    moonlight: vi.fn(),
  };
  // A recorded click answers with the machines as they stand; a test that wants
  // a different answer stubs it. Polls delegate to the snapshot unless a test
  // stubs the refresh itself.
  vi.mocked(api.beginMachineAction).mockImplementation(async () => api.machines());
  vi.mocked(api.refreshMachines).mockImplementation(async () => api.machines());
  return api;
}

async function settingsView() {
  await fireEvent.click(await screen.findByRole("button", { name: "Settings" }));
}

describe("window navigation", () => {
  it("runs the storage read when opening Storage, not when opening Machines", async () => {
    const api = fixture();
    render(App, { props: { api } });
    await screen.findByRole("heading", { name: "Machines" });
    expect(api.storageOverview).not.toHaveBeenCalled();
    await fireEvent.click(screen.getByRole("button", { name: "Storage" }));
    await waitFor(() => expect(api.storageOverview).toHaveBeenCalledOnce());
  });
  it("shows the storage, machines, work, network and settings views", async () => {
    const api = fixture();
    render(App, { props: { api } });
    expect(await screen.findByRole("heading", { name: "Machines" })).toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: "Storage" }));
    expect(await screen.findByText("No volumes registered")).toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: "Work" }));
    expect(await screen.findByRole("heading", { name: "Work" })).toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: "Network" }));
    expect(await screen.findByRole("heading", { name: "Network" })).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Activity" })).not.toBeInTheDocument();
    await settingsView();
    expect(screen.getByRole("switch", { name: "Launch at login" })).not.toBeChecked();
    expect(screen.getByRole("switch", { name: "Show window at launch" })).toBeChecked();
    expect(screen.queryByText(/Barge lives in the menu bar/)).not.toBeInTheDocument();
  });

  it("shows a registered but absent volume without calling it empty", async () => {
    render(App, {
      props: { api: fixture([{ name: "Builds", presence: "absent", free_bytes: null }]) },
    });
    await fireEvent.click(screen.getByRole("button", { name: "Storage" }));
    expect(await screen.findByText("Builds")).toBeInTheDocument();
    expect(screen.getByText("Absent")).toBeInTheDocument();
    expect(screen.queryByText("No volumes registered")).not.toBeInTheDocument();
  });

  it("shows populated storage", async () => {
    render(App, {
      props: { api: fixture([{ name: "Builds", presence: "present", free_bytes: 1024 ** 3 }]) },
    });
    await fireEvent.click(screen.getByRole("button", { name: "Storage" }));
    expect(await screen.findByText("1.0 GiB free")).toBeInTheDocument();
  });

  it("reads storage on open and on Refresh only, never on a timer", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture([{ name: "Builds", presence: "present", free_bytes: 1024 ** 3 }]);
    render(App, { props: { api, initialView: "storage" } });
    await vi.waitFor(() => expect(screen.getByText("1.0 GiB free")).toBeInTheDocument());
    expect(api.storageOverview).toHaveBeenCalledTimes(1);

    await vi.advanceTimersByTimeAsync(120_000);
    await fireEvent(window, new Event("focus"));
    expect(api.storageOverview).toHaveBeenCalledTimes(1);

    await fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    await vi.waitFor(() => expect(api.storageOverview).toHaveBeenCalledTimes(2));
  });

  it("marks the volumes stale with their observation time when a refresh fails", async () => {
    const api = fixture([{ name: "Builds", presence: "present", free_bytes: 1024 ** 3 }]);
    render(App, { props: { api } });
    await fireEvent.click(screen.getByRole("button", { name: "Storage" }));
    expect(await screen.findByText("1.0 GiB free")).toBeInTheDocument();

    vi.mocked(api.storageOverview).mockRejectedValue(new Error("the volume is not mounted"));
    await fireEvent.click(screen.getByRole("button", { name: "Refresh" }));

    expect(await screen.findByRole("alert")).toHaveTextContent("Storage could not be read");
    expect(screen.getByText("Stale")).toBeInTheDocument();
    // The last observation stays on screen, marked, rather than looking current.
    expect(screen.getByText("1.0 GiB free")).toBeInTheDocument();
    expect(document.querySelector("time[datetime]")).not.toBeNull();
  });
});

describe("settings", () => {
  it("groups controls and waits for saved preferences before enabling them", async () => {
    const pending = deferred<Preferences>();
    const api = fixture();
    vi.mocked(api.preferences).mockReturnValue(pending.promise);
    render(App, { props: { api, initialView: "settings" } });
    expect(screen.getByRole("status")).toHaveTextContent("Loading settings…");
    expect(screen.queryByRole("switch")).not.toBeInTheDocument();
    pending.finish({ ...preferences, launch_at_login: true });
    expect(await screen.findByRole("switch", { name: "Launch at login" })).toBeChecked();
    expect(screen.getByRole("region", { name: "Refresh" })).toHaveTextContent(
      "Applies to Machines and the menu bar.",
    );
    expect(await screen.findByText("Barge 0.1.0 (c3fc37275c6b)")).toBeVisible();
    expect(api.appVersion).toHaveBeenCalled();
  });

  it("says when settings could not be loaded", async () => {
    const api = fixture();
    vi.mocked(api.preferences).mockRejectedValue(new Error("the config store is unreadable"));
    render(App, { props: { api } });
    await settingsView();
    expect(await screen.findByRole("alert")).toHaveTextContent("Settings could not be loaded");
  });

  it("saves a changed setting and adopts what the store reports", async () => {
    const api = fixture();
    vi.mocked(api.savePreferences).mockImplementation(async (next: Preferences) => ({
      ...next,
      launch_at_login: false,
    }));
    render(App, { props: { api } });
    await settingsView();
    const login = await screen.findByRole("switch", { name: "Launch at login" });
    await fireEvent.click(login);
    await waitFor(() => expect(api.savePreferences).toHaveBeenCalled());
    // The OS refused the registration, so the switch shows what it really holds.
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: "Launch at login" })).not.toBeChecked(),
    );
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("puts a failed save back and says so", async () => {
    const api = fixture();
    vi.mocked(api.savePreferences).mockRejectedValue(new Error("the config store is read-only"));
    render(App, { props: { api } });
    await settingsView();
    const login = await screen.findByRole("switch", { name: "Launch at login" });
    await fireEvent.click(login);

    expect(await screen.findByRole("alert")).toHaveTextContent("Could not save launch at login");
    await waitFor(() =>
      expect(screen.getByRole("switch", { name: "Launch at login" })).not.toBeChecked(),
    );
    expect(api.savePreferences).toHaveBeenCalledOnce();
  });

  it("places save progress and retry beside the affected control", async () => {
    const api = fixture();
    const firstSave = deferred<Preferences>();
    vi.mocked(api.savePreferences).mockReturnValueOnce(firstSave.promise);
    render(App, { props: { api, initialView: "settings" } });
    const login = await screen.findByRole("switch", { name: "Launch at login" });
    await fireEvent.click(login);
    const general = screen.getByRole("region", { name: "General" });
    expect(within(general).getByRole("status")).toHaveTextContent("Saving…");
    expect(login).toBeDisabled();
    firstSave.fail("write failed");
    expect(await within(general).findByRole("alert")).toHaveTextContent("write failed");
    expect(login).not.toBeChecked();
    await fireEvent.click(within(general).getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(login).toBeChecked());
    expect(within(general).queryByRole("alert")).not.toBeInTheDocument();
  });

  it("changes the theme through Poodle's Select and saves it", async () => {
    const api = fixture();
    render(App, { props: { api } });
    await settingsView();
    const theme = await screen.findByRole("combobox", { name: "Theme" });
    await fireEvent.change(theme, { target: { value: "dark" } });
    await waitFor(() => expect(api.savePreferences).toHaveBeenCalledOnce());
    expect(vi.mocked(api.savePreferences).mock.calls[0]?.[0].theme).toBe("dark");
  });
});

describe("doctor in Storage", () => {
  it("keeps volumes and shows doctor failure and age in Storage, then shows recovery", async () => {
    const api = fixture([{ name: "Builds", presence: "present", free_bytes: 1024 ** 3 }]);
    vi.mocked(api.doctorStatus)
      .mockResolvedValueOnce({
        observation: { findings: 0, observed_at_unix_ms: Date.now() - 12_000, items: [] },
        error: "layout unreadable",
      })
      .mockResolvedValue({
        observation: {
          findings: 2,
          observed_at_unix_ms: Date.now(),
          items: [{ kind: "volume", target: "Builds", summary: "Volume is absent", detail: null }],
        },
        error: null,
      });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByRole("alert")).toHaveTextContent("Doctor unavailable");
    expect(screen.getByText("1.0 GiB free")).toBeInTheDocument();
    expect(screen.queryByText("Doctor OK")).not.toBeInTheDocument();
    expect(document.querySelector("time[datetime]")).not.toBeNull();
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("2 doctor findings")).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });
});

const now = () => Date.now();

function powerName(label: string) {
  return label === "Cancel" ? "Cancel the sleep on linux-pc" : `${label} linux-pc`;
}
function status(fields: Partial<MachineStatus> & Pick<MachineStatus, "phase">): MachineStatus {
  return {
    action: null,
    deadline_unix_ms: null,
    last_seen_unix_ms: null,
    offers: [],
    waiting: false,
    ...fields,
  };
}
async function card(name = "linux-pc") {
  return screen.findByLabelText(`${name} machine`);
}
/** A command that stays in flight until the test finishes it. */
function deferred<T = void>() {
  let finish!: (value: T) => void;
  let fail!: (reason: unknown) => void;
  const promise = new Promise<T>((resolve, reject) => {
    finish = resolve;
    fail = reject;
  });
  return { promise, finish, fail };
}

function machine(fields: Partial<MachineView> & { status: MachineStatus }): MachineView {
  return {
    kind: "machine",
    vm_provider: null,
    platform: null,
    display_only: false,
    presence_supported: true,
    name: "linux-pc",
    hostname: "linux-pc.local",
    mac: "00:11:22:33:44:55",
    mode: "lan",
    paired: true,
    address: "linux-pc.local",
    daemon_port: 9777,
    reachable: true,
    error: null,
    seen_at_unix_ms: now(),
    keep_awake_until_unix_ms: null,
    presence_override: false,
    presence_override_expires_at_unix_ms: null,
    presence_hold_until_unix_ms: null,
    ...fields,
  };
}

const offline = () =>
  machine({
    reachable: false,
    error: "Connection timed out",
    status: status({ phase: "offline", offers: ["wake"], last_seen_unix_ms: now() - 720_000 }),
  });
const checking = () =>
  machine({
    reachable: false,
    error: null,
    seen_at_unix_ms: null,
    status: status({ phase: "checking" }),
  });
const waking = () =>
  machine({
    reachable: false,
    error: "Connection timed out",
    status: status({ phase: "waking", waiting: true, last_seen_unix_ms: now() - 720_000 }),
  });
const awake = () =>
  machine({
    status: status({ phase: "awake", offers: ["sleep", "restart", "shutdown", "moonlight"] }),
  });
const awakeUntilMachine = (deadline: number) => ({
  ...awake(),
  keep_awake_until_unix_ms: deadline,
});
const overrideMachine = (deadline: number) => ({
  ...awake(),
  presence_override: true,
  presence_override_expires_at_unix_ms: deadline,
});
const stillOn = () =>
  machine({
    status: status({ phase: "still_on", offers: ["sleep", "restart", "shutdown", "moonlight"] }),
  });
const pendingSleep = (reachable = true) =>
  machine({
    reachable,
    error: reachable ? null : "Connection timed out",
    status: status({
      phase: "pending",
      action: "sleep",
      deadline_unix_ms: now() + 12_000,
      offers: ["cancel"],
      waiting: true,
    }),
  });
const goingDown = (action: "sleep" | "shutdown") =>
  machine({ status: status({ phase: "going_down", action, waiting: true }) });
const restarting = () =>
  machine({ status: status({ phase: "restarting", action: "restart", waiting: true }) });
const didNotWake = () =>
  machine({ reachable: false, status: status({ phase: "did_not_wake", offers: ["wake"] }) });

describe("Machines", () => {
  /** What the awake card's menu offers, in order. */
  const AWAKE = ["Restart", "Shut down", "Open Moonlight", "Details"];

  it("separates virtual machines and shows their identity and applicable controls", async () => {
    const api = fixture();
    const vm = machine({
      name: "display",
      kind: "vm",
      vm_provider: "Tart",
      platform: "darwin-arm64",
      display_only: true,
      presence_supported: false,
      status: status({ phase: "awake" }),
    });
    vi.mocked(api.machines).mockResolvedValue([vm, awake()]);
    render(App, { props: { api } });
    const vmCard = await screen.findByLabelText("display machine");
    expect(screen.getByRole("heading", { name: "Virtual Machines" })).toBeInTheDocument();
    expect(screen.getByRole("heading", { name: "Machines", level: 2 })).toBeInTheDocument();
    expect(within(vmCard).getByText("Tart VM")).toBeInTheDocument();
    expect(within(vmCard).getByText("Display only")).toBeInTheDocument();
    expect(
      within(vmCard).queryByRole("switch", { name: "Allow runs while active" }),
    ).not.toBeInTheDocument();
    expect(
      within(await card()).getByRole("switch", { name: "Allow runs while active" }),
    ).toBeInTheDocument();
    const [trigger] = within(vmCard).getAllByRole("button", { name: "Actions for display" });
    expect(trigger).toBeDefined();
    await fireEvent.click(trigger!);
    await fireEvent.click(await screen.findByRole("menuitem", { name: "Details" }));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText("Tart VM")).toBeInTheDocument();
    expect(within(dialog).getByText("darwin-arm64")).toBeInTheDocument();
    expect(within(dialog).getByText("Command")).toBeInTheDocument();
  });

  const MENU_BUTTON = "Actions for linux-pc";

  /**
   * The card's actions menu, opened from the `...` button at its top right.
   * Poodle's Menu wraps its trigger, so the wrapper and the icon button inside
   * it carry the same accessible name.
   */
  async function openActions(region: HTMLElement) {
    const [trigger] = within(region).getAllByRole("button", { name: MENU_BUTTON });
    expect(trigger).toBeDefined();
    await fireEvent.click(trigger!);
    return screen.findByRole("menu", { name: "linux-pc actions" });
  }

  async function openDetails(region: HTMLElement) {
    const menu = await openActions(region);
    await fireEvent.click(within(menu).getByRole("menuitem", { name: "Details" }));
    return screen.findByRole("dialog");
  }

  it("allows runs and returns to automatic presence from the same switch", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.presenceAllow).mockImplementation(async () => {
      vi.mocked(api.machines).mockResolvedValue([overrideMachine(now() + 30 * 60_000)]);
    });
    vi.mocked(api.presenceAuto).mockImplementation(async () => {
      vi.mocked(api.machines).mockResolvedValue([awake()]);
    });
    render(App, { props: { api } });
    const control = within(await card()).getByRole("switch", { name: "Allow runs while active" });
    expect(control).not.toBeChecked();

    await fireEvent.click(control);
    expect(api.presenceAllow).toHaveBeenCalledExactlyOnceWith("linux-pc");
    await waitFor(() => expect(control).toBeEnabled());
    expect(control).toBeChecked();
    expect(control).toHaveAccessibleDescription("30 min left");

    await fireEvent.click(control);
    expect(api.presenceAuto).toHaveBeenCalledExactlyOnceWith("linux-pc");
    await waitFor(() => expect(control).toBeEnabled());
    expect(control).not.toBeChecked();
    expect(control).not.toHaveAccessibleDescription();
  });

  it("keeps presence busy until the shared poller observes the change", async () => {
    const api = fixture();
    const freshPoll = deferred<Array<MachineView>>();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.refreshMachines).mockReturnValue(freshPoll.promise);
    render(App, { props: { api } });

    const control = within(await card()).getByRole("switch", { name: "Allow runs while active" });
    await fireEvent.click(control);
    expect(api.presenceAllow).toHaveBeenCalledOnce();
    expect(control).toBeDisabled();
    await waitFor(() => expect(api.refreshMachines).toHaveBeenCalledOnce());

    freshPoll.finish([overrideMachine(now() + 30 * 60_000)]);
    await waitFor(() => expect(control).toBeEnabled());
    expect(control).toBeChecked();
  });

  it("keeps automatic presence when the daemon refuses to allow runs", async () => {
    const api = fixture();
    const command = deferred();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.presenceAllow).mockReturnValue(command.promise);
    render(App, { props: { api } });
    const control = within(await card()).getByRole("switch", { name: "Allow runs while active" });
    await fireEvent.click(control);
    expect(control).toBeDisabled();
    expect(control).toHaveAccessibleDescription("Updating presence…");

    command.fail(new Error("a client presence hold is active"));
    await screen.findByText(
      "Could not allow runs while active on linux-pc: a client presence hold is active",
    );
    await waitFor(() => expect(control).toBeEnabled());
    expect(control).not.toBeChecked();
  });

  it("shows the remaining time and turns off at expiry between polls", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([overrideMachine(now() + 5000)]);
    render(App, { props: { api } });
    const control = within(await card()).getByRole("switch", { name: "Allow runs while active" });
    expect(control).toBeChecked();
    expect(control).toHaveAccessibleDescription("5 s left");
    await vi.advanceTimersByTimeAsync(6000);
    expect(control).not.toBeChecked();
    expect(control).not.toHaveAccessibleDescription();
    expect(api.presenceAuto).not.toHaveBeenCalled();
  });

  it("disables the switch for a live client presence hold", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([
      { ...awake(), presence_hold_until_unix_ms: now() + 30_000 },
    ]);
    render(App, { props: { api } });
    const control = within(await card()).getByRole("switch", { name: "Allow runs while active" });
    expect(control).toBeDisabled();
    expect(control).toHaveAccessibleDescription("A client presence hold is active.");
    expect(control).not.toBeChecked();
  });

  it("shows an empty state with Add by address when nothing is registered or discovered", async () => {
    render(App, { props: { api: fixture() } });
    expect(await screen.findByText(/No registered or discovered machines/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add by address" })).toBeInTheDocument();
    expect(screen.queryByText("This Mac")).not.toBeInTheDocument();
  });

  it.each([
    ["checking", checking(), "Checking…", "Checking…", ["Details"]],
    ["offline", offline(), "Offline for 12 min", "Wake", ["Details"]],
    ["waking", waking(), "Waking…", "Waking…", ["Details"]],
    ["awake", awake(), "Awake", "Sleep", AWAKE],
    ["pending", pendingSleep(), /^Sleeping in \d+ s$/, "Cancel", ["Details"]],
    ["going to sleep", goingDown("sleep"), "Going to sleep…", "Going to sleep…", ["Details"]],
    ["shutting down", goingDown("shutdown"), "Shutting down…", "Shutting down…", ["Details"]],
    ["restarting", restarting(), "Restarting…", "Restarting…", ["Details"]],
    ["didn't wake", didNotWake(), "Didn't wake", "Wake", ["Details"]],
    ["still on", stillOn(), "Still on", "Sleep", AWAKE],
  ])(
    "a card in %s shows its state once and offers only that state's actions",
    async (_, value, label, power, items) => {
      const api = fixture();
      vi.mocked(api.machines).mockResolvedValue([value]);
      render(App, { props: { api } });
      const region = await card();
      expect(within(region).getByText(label)).toBeInTheDocument();
      // One what-I-can-do-now control in the avatar position, one menu beside it.
      expect(within(region).getByRole("button", { name: powerName(power) })).toBeInTheDocument();
      const menu = await openActions(region);
      expect(
        within(menu)
          .getAllByRole("menuitem")
          .map((item) => item.textContent?.trim()),
      ).toEqual(items);
    },
  );

  it("shows the post-run awake deadline while the machine is awake", async () => {
    const api = fixture();
    const deadline = Date.now() + 600_000;
    vi.mocked(api.machines).mockResolvedValue([awakeUntilMachine(deadline)]);
    render(App, { props: { api } });
    const region = await card();
    expect(within(region).getByText(/^Awake until /)).toBeInTheDocument();
    expect(awakeUntilLabel(deadline, Date.now())).toMatch(/^Awake until /);
    expect(awakeUntilLabel(deadline, deadline)).toBeNull();
  });

  it("shows the wait at once, before the command resolves", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([offline()]);
    vi.mocked(api.beginMachineAction).mockResolvedValue([waking()]);
    const sent = deferred();
    vi.mocked(api.machineAction).mockReturnValue(sent.promise);
    render(App, { props: { api } });
    const region = await card();
    await fireEvent.click(within(region).getByRole("button", { name: "Wake linux-pc" }));

    // The click is recorded in the shared state, so the card shows the wait
    // while the daemon is still being asked.
    expect(api.beginMachineAction).toHaveBeenCalledWith("linux-pc", "wake");
    expect(await within(region).findByText("Waking…")).toBeInTheDocument();
    expect(region.querySelector('.power[data-waiting="true"]')).not.toBeNull();
    expect(api.machineAction).toHaveBeenCalledWith("linux-pc", "wake");
    expect(within(region).getByRole("button", { name: "Waking… linux-pc" })).toBeDisabled();

    // The poll owns the state afterwards, not the renderer's copy.
    sent.finish();
    await waitFor(() => expect(within(region).getByText("Offline for 12 min")).toBeInTheDocument());
  });

  it("requests one host refresh when a power send completes", async () => {
    const api = fixture();
    const send = deferred();
    vi.mocked(api.machines).mockResolvedValue([offline()]);
    vi.mocked(api.beginMachineAction).mockResolvedValue([waking()]);
    vi.mocked(api.machineAction).mockReturnValue(send.promise);
    vi.mocked(api.refreshMachines).mockResolvedValue([awake()]);
    render(App, { props: { api } });

    const region = await card();
    await fireEvent.click(within(region).getByRole("button", { name: "Wake linux-pc" }));
    expect(await within(region).findByText("Waking…")).toBeInTheDocument();
    expect(api.refreshMachines).not.toHaveBeenCalled();

    send.finish();
    expect(await within(region).findByText("Awake")).toBeInTheDocument();
    expect(api.refreshMachines).toHaveBeenCalledOnce();
  });

  it("says so and puts the card back when the send fails", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([offline()]);
    vi.mocked(api.beginMachineAction).mockResolvedValue([waking()]);
    vi.mocked(api.machineAction).mockRejectedValue(new Error("the wake packet was refused"));
    render(App, { props: { api } });
    const region = await card();
    await fireEvent.click(within(region).getByRole("button", { name: "Wake linux-pc" }));

    expect(await screen.findByText("Wake failed: the wake packet was refused")).toBeInTheDocument();
    expect(await within(region).findByText("Offline for 12 min")).toBeInTheDocument();
    expect(within(region).getByRole("button", { name: "Wake linux-pc" })).toBeEnabled();
  });

  it("shows the countdown once, in the state label", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([pendingSleep()]);
    render(App, { props: { api } });
    const region = await card();
    expect(within(region).getByText(/^Sleeping in \d+ s$/)).toBeInTheDocument();
    expect(within(region).getAllByText(/\b\d+ s\b/)).toHaveLength(1);
    expect(region.querySelector(".countdown")).toBeNull();
    // The ring carries the progress and the button keeps the cancel glyph.
    expect(
      within(region).getByRole("button", { name: "Cancel the sleep on linux-pc" }),
    ).toBeInTheDocument();
    expect(region.querySelector('.power[data-waiting="true"]')).not.toBeNull();
  });

  it("names the machine in a restart confirmation and sends it only after confirming", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    render(App, { props: { api } });
    const menu = await openActions(await card());
    await fireEvent.click(within(menu).getByRole("menuitem", { name: "Restart" }));
    expect(await screen.findByText("Restart linux-pc?")).toBeInTheDocument();
    expect(api.machineAction).not.toHaveBeenCalled();
    await fireEvent.click(screen.getByRole("button", { name: "Restart" }));
    await waitFor(() => expect(api.machineAction).toHaveBeenCalledWith("linux-pc", "restart"));
  });

  it("explains that a cancel cannot be confirmed while the machine is unreachable", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([pendingSleep(false)]);
    render(App, { props: { api } });
    expect(
      await screen.findByText(/A cancel can't be confirmed until it answers again/),
    ).toBeInTheDocument();
  });

  it.each([
    ["seconds", 27_000, "Offline for 27 s"],
    ["minutes", 5 * 60_000, "Offline for 5 min"],
    ["hours", 2 * 3_600_000, "Offline for 2 h"],
  ])(
    "folds the last observation into the offline label (%s), with no last-seen line",
    async (_, age, label) => {
      const api = fixture();
      const value = offline();
      value.status.last_seen_unix_ms = Date.now() - age;
      vi.mocked(api.machines).mockResolvedValue([value]);
      render(App, { props: { api } });
      const region = await card();
      expect(within(region).getByText(label)).toBeInTheDocument();
      expect(within(region).queryByText(/Last seen/)).not.toBeInTheDocument();
    },
  );

  it("reads a fresh or future observation as plain Offline", async () => {
    const api = fixture();
    const fresh = offline();
    fresh.status.last_seen_unix_ms = Date.now();
    const future = offline();
    future.name = "linux-pc-future";
    future.status.last_seen_unix_ms = Date.now() + 60_000;
    const never = offline();
    never.name = "linux-pc-never";
    never.status.last_seen_unix_ms = null;
    vi.mocked(api.machines).mockResolvedValue([fresh, future, never]);
    render(App, { props: { api } });
    const first = await card();
    expect(within(first).getByText("Offline", { exact: true })).toBeInTheDocument();
    expect(screen.queryByText(/Offline for/)).not.toBeInTheDocument();
  });

  it.each([
    ["offline", offline(), "Wake", "wake"],
    ["awake", awake(), "Sleep", "sleep"],
    ["pending", pendingSleep(), "Cancel", "cancel"],
    ["didn't wake", didNotWake(), "Wake", "wake"],
    ["still on", stillOn(), "Sleep", "sleep"],
  ])("the power button in %s sends the action it names", async (_, value, label, offer) => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([value]);
    render(App, { props: { api } });
    const region = await card();
    const power = within(region).getByRole("button", { name: powerName(label) });
    expect(power).toBeEnabled();
    await fireEvent.click(power);
    await waitFor(() => expect(api.machineAction).toHaveBeenCalledWith("linux-pc", offer));
  });

  it.each([
    ["waking", waking(), "Waking…"],
    ["going to sleep", goingDown("sleep"), "Going to sleep…"],
    ["shutting down", goingDown("shutdown"), "Shutting down…"],
    ["restarting", restarting(), "Restarting…"],
  ])("the power button while %s shows the wait and is disabled", async (_, value, label) => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([value]);
    render(App, { props: { api } });
    const region = await card();
    const power = within(region).getByRole("button", { name: powerName(label) });
    expect(power).toBeDisabled();
    expect(region.querySelector('.power[data-waiting="true"]')).not.toBeNull();
  });

  it("opens the details dialog from the menu with Pair and Remove, and closes it", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    render(App, { props: { api } });
    const region = await card();
    expect(region.querySelector("details")).toBeNull();
    const dialog = await openDetails(region);
    expect(within(dialog).getByText("00:11:22:33:44:55")).toBeInTheDocument();
    expect(within(dialog).getByText("9777")).toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Pair…" })).toBeInTheDocument();
    expect(within(dialog).getByRole("button", { name: "Remove…" })).toBeInTheDocument();
    await fireEvent.keyDown(document.activeElement ?? dialog, { key: "Escape" });
    await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
  });

  it("asks before removing from the details dialog", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    render(App, { props: { api } });
    await fireEvent.click(
      within(await openDetails(await card())).getByRole("button", { name: "Remove…" }),
    );
    expect(await screen.findByText("Remove linux-pc?")).toBeInTheDocument();
    expect(api.removeMachine).not.toHaveBeenCalled();
  });

  it("removes a machine when the shared poller returns the current roster", async () => {
    const api = fixture();
    const freshPoll = deferred<Array<MachineView>>();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.removeMachine).mockResolvedValue(undefined);
    vi.mocked(api.refreshMachines).mockReturnValue(freshPoll.promise);
    render(App, { props: { api } });

    const region = await card();
    await fireEvent.click(
      within(await openDetails(region)).getByRole("button", { name: "Remove…" }),
    );
    const confirmation = await screen.findByRole("alertdialog", { name: "Remove linux-pc?" });
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Remove" }));
    expect(api.removeMachine).toHaveBeenCalledExactlyOnceWith("linux-pc");
    await waitFor(() => expect(api.refreshMachines).toHaveBeenCalledOnce());
    expect(within(region).getByRole("button", { name: "Sleep linux-pc" })).toBeDisabled();
    freshPoll.finish([]);
    await waitFor(() => expect(region).not.toBeInTheDocument());
  });

  it("never shows the last observation in the future, even as polls outrun a slow clock", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture();
    // Each poll stamps its own receipt time, a little ahead of the window's clock.
    vi.mocked(api.machines).mockImplementation(async () => [
      machine({
        seen_at_unix_ms: Date.now() + 3000,
        status: status({ phase: "waking", waiting: true }),
      }),
    ]);
    render(App, { props: { api } });
    const dialog = await openDetails(await card());
    const age = () => within(dialog).getByText((_, node) => node?.tagName === "TIME").textContent;
    expect(age()).toBe("now");
    await vi.advanceTimersByTimeAsync(2000);
    api.publishMachines();
    await vi.waitFor(() => expect(api.machines).toHaveBeenCalledTimes(2));
    expect(age()).toBe("now");
    expect(dialog.textContent).not.toMatch(/\bin \d/);
  });

  it("subscribes to the host poller without adding a poll loop while the window is open", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([waking()]);
    const view = render(App, { props: { api } });
    await vi.waitFor(() => expect(screen.getByText("Waking…")).toBeInTheDocument());
    expect(api.watchMachines).toHaveBeenCalledOnce();
    await vi.advanceTimersByTimeAsync(2000);
    expect(api.machines).toHaveBeenCalledOnce();
    expect(api.refreshMachines).not.toHaveBeenCalled();

    vi.mocked(api.machines).mockResolvedValue([awake()]);
    api.publishMachines();
    await vi.waitFor(() => expect(screen.getByText("Awake")).toBeInTheDocument());
    await vi.advanceTimersByTimeAsync(10_000);
    expect(api.machines).toHaveBeenCalledTimes(2);
    expect(api.refreshMachines).not.toHaveBeenCalled();

    view.unmount();
    api.publishMachines();
    expect(api.machines).toHaveBeenCalledTimes(2);
  });

  it("shows the registered machines from the snapshot before the refresh lands", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([checking()]);
    render(App, { props: { api } });
    // The card shows from the local snapshot while the poll is still in flight.
    const region = await card();
    expect(within(region).getByText("Checking…")).toBeInTheDocument();
    expect(within(region).getByRole("button", { name: "Checking… linux-pc" })).toBeDisabled();
    expect(screen.queryByText(/No registered or discovered machines/)).not.toBeInTheDocument();
    vi.mocked(api.machines).mockResolvedValue([offline()]);
    api.publishMachines();
    expect(await within(region).findByText("Offline for 12 min")).toBeInTheDocument();
  });

  it("keeps a registered card on failed refresh and retries its observation", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    render(App, { props: { api } });
    const power = within(await card()).getByRole("button", { name: "Sleep linux-pc" });
    vi.mocked(api.machines).mockRejectedValueOnce("registry locked");
    api.publishMachines();
    expect(await screen.findByRole("alert")).toHaveTextContent("Machine status is stale");
    expect(power).toBeDisabled();
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(power).toBeEnabled());
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  it("waits for discovery before showing empty and recovers from a failed discovery", async () => {
    const api = fixture();
    const discovery = deferred<Awaited<ReturnType<AppApi["discoverMachines"]>>>();
    vi.mocked(api.discoverMachines).mockReturnValueOnce(discovery.promise);
    render(App, { props: { api } });
    await waitFor(() => expect(api.discoverMachines).toHaveBeenCalled());
    expect(screen.getByText("Checking machines…")).toBeInTheDocument();
    expect(screen.queryByText("No registered or discovered machines.")).not.toBeInTheDocument();
    discovery.fail("network unavailable");
    expect(await screen.findByRole("alert")).toHaveTextContent("Discovery unavailable");
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No registered or discovered machines.")).toBeInTheDocument();
  });

  it("never shows the empty state while the first snapshot is loading", async () => {
    const api = fixture();
    const snapshot = deferred<Array<MachineView>>();
    vi.mocked(api.machines).mockReturnValue(snapshot.promise);
    render(App, { props: { api } });
    await waitFor(() => expect(api.machines).toHaveBeenCalled());
    // Loading: neither cards nor the empty state.
    expect(screen.queryByText(/No registered or discovered machines/)).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add by address" })).not.toBeInTheDocument();
    snapshot.finish([]);
    // An actually empty registry does show it.
    expect(await screen.findByText(/No registered or discovered machines/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Add by address" })).toBeInTheDocument();
  });

  it("shows a failed cancel and keeps the countdown visible", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([pendingSleep()]);
    vi.mocked(api.machineAction).mockRejectedValue(new Error("timeout"));
    render(App, { props: { api } });
    const region = await card();
    await fireEvent.click(
      within(region).getByRole("button", { name: "Cancel the sleep on linux-pc" }),
    );
    expect(await screen.findByText(/Cancel could not be confirmed/)).toBeInTheDocument();
    expect(within(region).getByText(/Sleeping in/)).toBeInTheDocument();
  });

  it("clears a recovered refresh error without clearing a cancel failure", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([pendingSleep()]);
    vi.mocked(api.machines).mockRejectedValueOnce(new Error("registry unreadable"));
    vi.mocked(api.machineAction).mockRejectedValue(new Error("cancel timeout"));
    render(App, { props: { api } });
    await vi.waitFor(() => expect(screen.getByText(/registry unreadable/)).toBeInTheDocument());
    api.publishMachines();
    await vi.waitFor(() =>
      expect(screen.queryByText(/registry unreadable/)).not.toBeInTheDocument(),
    );
    await fireEvent.click(
      within(await card()).getByRole("button", { name: "Cancel the sleep on linux-pc" }),
    );
    await vi.waitFor(() => expect(screen.getByText(/cancel timeout/)).toBeInTheDocument());
    await vi.advanceTimersByTimeAsync(10_000);
    expect(screen.getByText(/cancel timeout/)).toBeInTheDocument();
  });

  it("lists found machines as cards with Add and starts pairing from discovery", async () => {
    const api = fixture();
    vi.mocked(api.discoverMachines).mockResolvedValue([
      {
        id: "mid-linux-pc",
        name: "Linux PC",
        mode: "lan",
        protocol_version: "1",
        address: "192.0.2.42",
        port: 9777,
      },
    ]);
    vi.mocked(api.startPair).mockResolvedValue({
      request_id: "req-1",
      code: "340092",
      expires_at_unix_ms: Date.now() + 120_000,
      machine_name: "Linux PC",
    });
    vi.mocked(api.pollPair).mockResolvedValue({ status: "pending", machine_name: "Linux PC" });

    render(App, { props: { api } });
    const foundCard = await screen.findByLabelText("Linux PC discovered machine");
    expect(within(foundCard).getByText("Found on network")).toBeInTheDocument();
    expect(within(foundCard).getByText("LAN · 192.0.2.42:9777")).toBeInTheDocument();
    expect(screen.queryByText(/No registered or discovered machines/)).not.toBeInTheDocument();

    await fireEvent.click(within(foundCard).getByRole("button", { name: "Add" }));
    expect(api.startPair).toHaveBeenCalledWith({
      address: "192.0.2.42",
      port: 9777,
      name: "Linux PC",
      machine_id: "mid-linux-pc",
      existing_name: null,
    });
    expect(await screen.findByLabelText("Pairing code")).toHaveTextContent("340092");
    expect(screen.getByText("Check that Linux PC shows the same code")).toBeInTheDocument();
    expect(screen.getByText("barged pair").parentElement).toHaveTextContent(
      "Approve it from the notification on Linux PC, or run barged pair there.",
    );

    await fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(api.cancelPair).toHaveBeenCalledWith("req-1");
  });

  it.each([
    ["approved", "Paired", /is paired and ready/],
    ["denied", "Pairing denied", /was denied/],
    ["expired", "Pairing expired", /expired before it was approved/],
  ] as const)("shows pairing %s outcome", async (outcome, heading, detail) => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture();
    vi.mocked(api.discoverMachines).mockResolvedValue([
      {
        id: "mid-linux-pc",
        name: "Linux PC",
        mode: "lan",
        protocol_version: "1",
        address: "192.0.2.42",
        port: 9777,
      },
    ]);
    vi.mocked(api.startPair).mockResolvedValue({
      request_id: "req-outcome",
      code: "340092",
      expires_at_unix_ms: Date.now() + 120_000,
      machine_name: "Linux PC",
    });
    vi.mocked(api.pollPair)
      .mockResolvedValueOnce({ status: "pending", machine_name: "Linux PC" })
      .mockResolvedValueOnce({ status: outcome, machine_name: "linux-pc" });

    render(App, { props: { api } });
    const foundCard = await screen.findByLabelText("Linux PC discovered machine");
    await fireEvent.click(within(foundCard).getByRole("button", { name: "Add" }));
    expect(await screen.findByLabelText("Pairing code")).toHaveTextContent("340092");

    await vi.advanceTimersByTimeAsync(500);
    await vi.advanceTimersByTimeAsync(500);
    expect(await screen.findByText(heading)).toBeInTheDocument();
    expect(screen.getByText(detail)).toBeInTheDocument();
  });

  it("counts down the pairing request and says how to retry when it expires", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const api = fixture();
    vi.mocked(api.startPair).mockResolvedValue({
      request_id: "req-slow",
      code: "654321",
      expires_at_unix_ms: Date.now() + 600_000,
      machine_name: "gaming-pc",
    });
    vi.mocked(api.pollPair).mockResolvedValue({ status: "pending", machine_name: "gaming-pc" });

    render(App, { props: { api } });
    await fireEvent.click(await screen.findByRole("button", { name: "Add by address" }));
    const addressInput = await screen.findByLabelText(/Address/);
    await fireEvent.input(addressInput, { target: { value: "10.0.0.15" } });
    await fireEvent.click(screen.getByRole("button", { name: "Pair" }));

    expect(await screen.findByText(/^(10m|9m 5\ds) left$/)).toBeInTheDocument();
    await vi.advanceTimersByTimeAsync(60_000);
    expect(screen.getByText(/^(9m|8m 5\ds) left$/)).toBeInTheDocument();

    vi.mocked(api.pollPair).mockResolvedValue({ status: "expired", machine_name: "gaming-pc" });
    await vi.advanceTimersByTimeAsync(500);
    expect(await screen.findByText("Pairing expired")).toBeInTheDocument();
    expect(screen.getByText(/Choose Try again for a new code/)).toBeInTheDocument();
    await fireEvent.click(screen.getByRole("button", { name: "Try again" }));
    expect(api.startPair).toHaveBeenCalledTimes(2);
  });

  it("does not offer a registered machine under Found on network when discovery reconciles it", async () => {
    // Tom, 2026-11-20: linux-pc is registered before discovery existed (hostname
    // linux-pc.local, no ID yet) and the browse finds it at 192.0.2.55. Discovery
    // reconciles the two, so the window gets no found machine to offer.
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.discoverMachines).mockResolvedValue([]);
    render(App, { props: { api } });
    const region = await card();
    expect(within(region).getByText("Awake")).toBeInTheDocument();
    await waitFor(() => expect(api.discoverMachines).toHaveBeenCalled());
    expect(screen.queryByText("Found on network")).not.toBeInTheDocument();
    expect(screen.queryByRole("button", { name: "Add" })).not.toBeInTheDocument();
  });

  it("offers Add by address as a fallback for networks without mDNS", async () => {
    const api = fixture();
    vi.mocked(api.startPair).mockResolvedValue({
      request_id: "req-addr",
      code: "654321",
      expires_at_unix_ms: Date.now() + 120_000,
      machine_name: "gaming-pc",
    });
    vi.mocked(api.pollPair).mockResolvedValue({ status: "pending", machine_name: "gaming-pc" });

    render(App, { props: { api } });
    await fireEvent.click(await screen.findByRole("button", { name: "Add by address" }));
    const addressInput = await screen.findByLabelText(/Address/);
    await fireEvent.input(addressInput, { target: { value: "10.0.0.15" } });
    await fireEvent.input(screen.getByLabelText("Port"), { target: { value: "9888" } });
    await fireEvent.input(screen.getByLabelText("Name"), { target: { value: "gaming-pc" } });
    await fireEvent.click(screen.getByRole("button", { name: "Pair" }));

    await waitFor(() =>
      expect(api.startPair).toHaveBeenCalledWith({
        address: "10.0.0.15",
        port: 9888,
        name: "gaming-pc",
        machine_id: null,
        existing_name: null,
      }),
    );
    expect(await screen.findByLabelText("Pairing code")).toHaveTextContent("654321");
  });

  it("shows pending pairing approval prompts and approves or denies them", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.pendingPairs).mockResolvedValue([
      {
        machine_name: "linux-pc",
        request_id: "req-deck",
        client_name: "Steam Deck",
        code: "340092",
        created_at_unix_ms: Date.now() - 5000,
        expires_at_unix_ms: Date.now() + 115_000,
      },
      {
        machine_name: "linux-pc",
        request_id: "req-ipad",
        client_name: "iPad",
        code: "112233",
        created_at_unix_ms: Date.now() - 2000,
        expires_at_unix_ms: Date.now() + 118_000,
      },
    ]);

    render(App, { props: { api } });
    const prompts = await screen.findByLabelText("Pairing requests");
    expect(within(prompts).getByText("Steam Deck wants to pair with linux-pc")).toBeInTheDocument();
    expect(within(prompts).getByText("340092")).toBeInTheDocument();

    const [firstApprove] = within(prompts).getAllByRole("button", { name: "Approve" });
    expect(firstApprove).toBeDefined();
    await fireEvent.click(firstApprove!);
    await waitFor(() => expect(api.approvePair).toHaveBeenCalledWith("linux-pc", "req-deck"));
    await waitFor(() =>
      expect(screen.queryByText("Steam Deck wants to pair with linux-pc")).not.toBeInTheDocument(),
    );

    const denyBtn = within(prompts).getByRole("button", { name: "Deny" });
    await fireEvent.click(denyBtn);
    await waitFor(() => expect(api.denyPair).toHaveBeenCalledWith("linux-pc", "req-ipad"));
    await waitFor(() =>
      expect(screen.queryByLabelText("Pairing requests")).not.toBeInTheDocument(),
    );
  });

  it("lists paired clients in the machine details dialog and confirms before revoking", async () => {
    const api = fixture();
    vi.mocked(api.machines).mockResolvedValue([awake()]);
    vi.mocked(api.machineClients)
      .mockResolvedValueOnce([
        {
          id: "cid-mac",
          name: "MacBook Pro",
          paired_at_unix_ms: Date.now() - 60_000,
          this_client: true,
        },
        {
          id: "cid-deck",
          name: "Steam Deck",
          paired_at_unix_ms: Date.now() - 120_000,
          this_client: false,
        },
      ])
      .mockResolvedValueOnce([
        {
          id: "cid-mac",
          name: "MacBook Pro",
          paired_at_unix_ms: Date.now() - 60_000,
          this_client: true,
        },
      ]);

    render(App, { props: { api } });
    const dialog = await openDetails(await card());
    const clientsSection = within(dialog).getByLabelText("Paired clients");
    expect(await within(clientsSection).findByText("MacBook Pro")).toBeInTheDocument();
    expect(within(clientsSection).getByText("This Mac")).toBeInTheDocument();
    expect(within(clientsSection).getByText("Steam Deck")).toBeInTheDocument();

    const revokeButtons = within(clientsSection).getAllByRole("button", { name: "Revoke…" });
    expect(revokeButtons[1]).toBeDefined();
    await fireEvent.click(revokeButtons[1]!);

    expect(await screen.findByText("Revoke Steam Deck?")).toBeInTheDocument();
    expect(api.revokeClient).not.toHaveBeenCalled();

    await fireEvent.click(screen.getByRole("button", { name: "Revoke" }));
    await waitFor(() => expect(api.revokeClient).toHaveBeenCalledWith("linux-pc", "cid-deck"));
    await waitFor(() =>
      expect(within(clientsSection).queryByText("Steam Deck")).not.toBeInTheDocument(),
    );
  });
});

describe("observedAge", () => {
  const now = 1_800_000_000_000;
  it.each([
    [now + 5000, "now"],
    [now + 3_600_000, "now"],
    [now, "now"],
    [now - 4999, "now"],
    [now - 12_000, "12 s ago"],
    [now - 720_000, "12 min ago"],
    [now - 3 * 3_600_000, "3 h ago"],
    [now - 2 * 86_400_000, "2 d ago"],
  ])("reads %d as %s", (at, text) => {
    expect(observedAge(at, now)).toBe(text);
  });
});
