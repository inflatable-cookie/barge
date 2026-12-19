import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { tick } from "svelte";
import App from "./App.svelte";
import type {
  AppApi,
  CleanupPreview,
  ContainerReleasePreview,
  DoctorStatus,
  HousekeepingPreview,
  MachineView,
  NetworkSnapshot,
  Preferences,
  StorageArea,
  StorageOverview,
  StorageRoot,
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

function root(label: string, bytes: number, fields: Partial<StorageRoot> = {}): StorageRoot {
  return {
    id: label,
    label,
    path: `/Volumes/Stash/builds/pool/${label}`,
    last_used_unix_ms: Date.now() - 7_200_000,
    bytes,
    bytes_approximate: false,
    held: false,
    pinned: false,
    on_volume: true,
    ...fields,
  };
}

const pinnedRoot = root("selected", 12 * GIB, { pinned: true });
const heldRoot = root("in-use", 5 * GIB, { held: true, pinned: true });

const pool: StorageArea = {
  scratch: false,
  roots: [pinnedRoot, heldRoot],
  status: {
    namespace: "builder",
    name: "pool",
    volume: "Stash",
    folder: "builds/pool",
    location: "/Volumes/Stash/builds/pool",
    absent: { kind: "fallback", path: "/Users/kit/pool" },
    soft_cap_bytes: 16 * GIB,
    counts_toward_reserve: true,
    roots: 2,
    bytes: 17 * GIB,
    unmeasured_roots: 0,
    stragglers: 1,
    fallback: false,
  },
};

function scratch(): StorageArea {
  return {
    scratch: true,
    roots: [
      root("expired", 256 * MIB, {
        path: "/Users/kit/scratch/expired",
        expires_unix_ms: Date.now() - 7_200_000,
        on_volume: false,
      }),
      root("upcoming", 0, {
        path: "/Users/kit/scratch/upcoming",
        expires_unix_ms: Date.now() + 3 * 3_600_000,
        bytes_approximate: true,
        on_volume: false,
      }),
    ],
    status: {
      namespace: "scratch",
      volume: "Stash",
      name: "effigy",
      folder: "scratch/effigy",
      location: "/Users/kit/scratch",
      absent: { kind: "fallback", path: "/Users/kit/scratch" },
      counts_toward_reserve: false,
      roots: 2,
      bytes: 256 * MIB,
      unmeasured_roots: 1,
      stragglers: 0,
      fallback: true,
    },
  };
}

function cleanupPrune({ empty = false, approximate = false } = {}): CleanupPreview {
  const candidate = root("idle", 41.2 * GIB, { bytes_approximate: approximate });
  return {
    prune: [
      {
        volume: "Stash",
        state: "ready",
        report: {
          free_before_bytes: 85 * GIB,
          free_after_bytes: (empty ? 85 : 126.2) * GIB,
          target_bytes: 100 * GIB,
          floor_bytes: 10 * GIB,
          freed_bytes: empty ? 0 : candidate.bytes,
          evicted: empty ? [] : [{ ...candidate, area: "builder/pool", reason: "reserve" }],
          kept: [
            { ...pinnedRoot, area: "builder/pool", reason: "pinned" },
            { ...heldRoot, area: "builder/pool", reason: "held" },
          ],
        },
      },
      { volume: "Archive", state: "skipped", reason: "Mount mismatch" },
    ],
  };
}

function cleanupHousekeeping({ empty = false } = {}): HousekeepingPreview {
  return {
    state: "ready",
    report: {
      reclaimed_bytes: empty ? 0 : 3.1 * GIB,
      reclaimed_entries: empty ? 0 : 1,
      complete: true,
      deleted: empty ? [] : [{ path: "/Volumes/Stash/scratch/expired", bytes: 3.1 * GIB }],
      kept: [],
      straggler_mode: "report",
      straggler_scan_incomplete: false,
      stragglers: [
        {
          path: "/Volumes/Stash/scratch/old",
          bytes: 96 * MIB,
          bytes_approximate: true,
          action: "reported",
        },
      ],
      excluded: [{ path: "/Volumes/Stash/scratch/shared", rule: "shared" }],
    },
  };
}

function cleanupResult({ empty = false, approximate = false } = {}) {
  return {
    prune: cleanupPrune({ empty, approximate }),
    housekeeping: cleanupHousekeeping({ empty }),
  };
}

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

  it("shows declared areas with their policies and copies mount, folder and root paths", async () => {
    const writeText = vi.fn().mockResolvedValue(undefined);
    Object.defineProperty(navigator, "clipboard", { configurable: true, value: { writeText } });
    const api = createApi({
      storageOverview: async () => ({
        ...emptyStorage,
        volumes: [{ ...stash, free_bytes: 214 * GIB }],
      }),
      storageAreas: async () => [pool],
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("214 GiB free", { selector: "strong" })).toBeInTheDocument();
    expect(screen.queryByText(/reclaimable by prune/)).not.toBeInTheDocument();
    expect(api.storageCleanupPreview).not.toHaveBeenCalled();

    const volume = await openDetail(/^Details for Stash/);
    await fireEvent.click(within(volume.dialog).getByRole("button", { name: "Copy mount path" }));
    expect(writeText).toHaveBeenLastCalledWith("/Volumes/Stash");
    await closeDetail(volume.dialog);

    const { dialog, row } = await openDetail(/^Details for builder\/pool/);
    expect(row).toHaveAccessibleDescription("Over soft cap 17.0 GiB");
    expect(dialog).toHaveTextContent("Internal fallback");
    expect(dialog).toHaveTextContent("Soft cap 16.0 GiB");
    expect(dialog).toHaveTextContent("Counts toward reserve Yes");
    expect(dialog).toHaveTextContent("Stragglers 1 kept entry");
    expect(within(dialog).getByText("Pinned")).toBeVisible();
    expect(within(dialog).getByText("Held")).toBeVisible();
    await fireEvent.click(within(dialog).getByRole("button", { name: "Copy folder path" }));
    expect(writeText).toHaveBeenLastCalledWith("/Volumes/Stash/builds/pool");
    await fireEvent.click(
      within(dialog).getByRole("button", { name: "Copy path for selected (selected)" }),
    );
    expect(writeText).toHaveBeenLastCalledWith("/Volumes/Stash/builds/pool/selected");
    expect(await within(dialog).findByText("Path copied")).toBeVisible();
    writeText.mockRejectedValueOnce(new Error("Clipboard unavailable"));
    await fireEvent.click(within(dialog).getByRole("button", { name: "Copy folder path" }));
    expect(await within(dialog).findByText("Could not copy path")).toBeVisible();
    await closeDetail(dialog);
    expect(row).toHaveFocus();
  });

  it("keeps unavailable areas visible with the attach diagnosis and no empty-root claim", async () => {
    const archive = {
      ...stash,
      name: "Archive",
      mount: "/Volumes/Archive",
      free_bytes: null,
      presence: "absent" as const,
    };
    const photos: StorageArea = {
      scratch: false,
      status: {
        ...pool.status,
        namespace: "archive",
        name: "photos",
        volume: archive.name,
        folder: "photos",
        location: undefined,
        roots: 0,
        bytes: 0,
        unavailable: "volume Archive is absent; attach it at /Volumes/Archive",
      },
      roots: [],
    };
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [archive] }),
      storageAreas: async () => [photos],
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("Archive · Absent")).toBeVisible();
    const { dialog, row } = await openDetail(/^Details for archive\/photos/);
    expect(row).toHaveAccessibleDescription("Unavailable —");
    expect(dialog).toHaveTextContent("attach it at /Volumes/Archive");
    expect(within(dialog).queryByText("No roots recorded")).not.toBeInTheDocument();
    expect(
      within(dialog).queryByRole("button", { name: "Copy folder path" }),
    ).not.toBeInTheDocument();
  });

  it("uses recorded scratch bytes and expiry immediately, then fills missing root sizes", async () => {
    const project = scratch();
    const sizes = deferred<Array<StorageArea>>();
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageAreas: (measure) => (measure ? sizes.promise : Promise.resolve([project])),
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("≥ 256 MiB")).toBeInTheDocument();
    const { dialog } = await openDetail(/^Details for effigy/);
    expect(dialog).toHaveTextContent("Fallback");
    expect(dialog).toHaveTextContent("Unmeasured roots");
    expect(within(dialog).getByText("Expired 2 h ago")).toBeVisible();
    expect(within(dialog).getByText("Expires in 3 h")).toBeVisible();
    expect(within(dialog).getByText("Measuring…")).toBeVisible();
    expect(dialog).toHaveTextContent("barge scratch done <path|id>");
    sizes.resolve([
      {
        ...project,
        status: { ...project.status, bytes: 420 * MIB, unmeasured_roots: 0 },
        roots: project.roots.map((root) =>
          root.bytes_approximate ? { ...root, bytes: 164 * MIB, bytes_approximate: false } : root,
        ),
      },
    ]);
    expect(await within(dialog).findByText("420 MiB")).toBeInTheDocument();
    expect(within(dialog).getByText("164 MiB")).toBeVisible();
    expect(dialog).not.toHaveTextContent("Unmeasured roots");
  });

  it("shows prune results before housekeeping finishes, then renders housekeeping separately and expires the prune summary", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    const prune = deferred<CleanupPreview>();
    const housekeeping = deferred<HousekeepingPreview>();
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageCleanupPreview: vi.fn(() => prune.promise),
      storageHousekeepingPreview: vi.fn(() => housekeeping.promise),
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("Stash · Below reserve")).toBeVisible();
    const volume = await openDetail(/^Details for Stash/);
    expect(volume.dialog).toHaveTextContent("Reserve 100 GiB");
    expect(volume.dialog).toHaveTextContent("Floor 10.0 GiB");
    await closeDetail(volume.dialog);

    const button = await screen.findByRole("button", { name: "Preview cleanup" });
    await fireEvent.click(button);
    const dialog = await screen.findByRole("dialog", { name: "Cleanup preview" });
    expect(dialog).toHaveTextContent("Checking what cleanup would remove");
    expect(dialog).toHaveTextContent("Checking housekeeping…");
    expect(within(dialog).getByRole("button", { name: "Cancel housekeeping" })).toBeVisible();
    const result = cleanupResult({ approximate: true });
    prune.resolve(result.prune);
    expect(await within(dialog).findByText("Would free at least 41.2 GiB")).toBeVisible();
    expect(dialog).toHaveTextContent("Prune Stash to its reserve");
    expect(dialog).toHaveTextContent("Idle roots, oldest first");
    expect(dialog).toHaveTextContent("Skipped · Mount mismatch");
    expect(dialog).toHaveTextContent("Checking housekeeping…");
    expect(dialog).not.toHaveTextContent("Area trash");
    housekeeping.resolve(result.housekeeping);
    expect(await within(dialog).findByText(/Housekeeping dry run/)).toBeVisible();
    expect(dialog).toHaveTextContent("Would remove 1 entry · ≈ 3.1 GiB");
    expect(dialog).toHaveTextContent("Expired scratch");
    expect(dialog).toHaveTextContent("Loose scratch · Report only");
    expect(within(dialog).getByText("1 excluded path")).toBeVisible();
    expect(dialog).not.toHaveTextContent("44.3 GiB");
    expect(
      within(dialog).queryByRole("button", { name: "Run housekeeping" }),
    ).not.toBeInTheDocument();
    await closeDetail(dialog);
    expect(button).toHaveFocus();
    expect(screen.getByText("≥ 41.2 GiB reclaimable by prune")).toBeVisible();
    await vi.advanceTimersByTimeAsync(61_000);
    expect(screen.queryByText(/reclaimable by prune/)).not.toBeInTheDocument();

    await fireEvent.click(button);
    await closeDetail(await screen.findByRole("dialog", { name: "Cleanup preview" }));
    expect(screen.getByText("≥ 41.2 GiB reclaimable by prune")).toBeVisible();
    await refresh();
    expect(screen.queryByText(/reclaimable by prune/)).not.toBeInTheDocument();
  });

  it("cancels the housekeeping preview and ignores its late result", async () => {
    const prune = deferred<CleanupPreview>();
    const housekeeping = deferred<HousekeepingPreview>();
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageCleanupPreview: vi.fn(() => prune.promise),
      storageHousekeepingPreview: vi.fn(() => housekeeping.promise),
    });
    render(App, { props: { api, initialView: "storage" } });
    await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
    const dialog = within(await screen.findByRole("dialog", { name: "Cleanup preview" }));
    prune.resolve(cleanupPrune());
    expect(await dialog.findByText("Would free 41.2 GiB")).toBeVisible();
    expect(dialog.getByText("Checking housekeeping…")).toBeVisible();
    await fireEvent.click(dialog.getByRole("button", { name: "Cancel housekeeping" }));
    expect(api.storageCancelHousekeepingPreview).toHaveBeenCalledTimes(1);
    expect(await dialog.findByText("Housekeeping cancelled.")).toBeVisible();
    expect(dialog.queryByText("Checking housekeeping…")).not.toBeInTheDocument();
    housekeeping.resolve(cleanupHousekeeping());
    await waitFor(() =>
      expect(dialog.queryByText("Would remove 1 entry · ≈ 3.1 GiB")).not.toBeInTheDocument(),
    );
    await fireEvent.click(dialog.getByRole("button", { name: "Check housekeeping" }));
    expect(api.storageHousekeepingPreview).toHaveBeenCalledTimes(2);
  });

  it("stops housekeeping work when leaving the Storage view or closing the dialog", async () => {
    const housekeeping = deferred<HousekeepingPreview>();
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageCleanupPreview: async () => cleanupPrune(),
      storageHousekeepingPreview: vi.fn(() => housekeeping.promise),
    });
    const view = render(App, { props: { api, initialView: "storage" } });
    await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
    await screen.findByRole("dialog", { name: "Cleanup preview" });
    view.unmount();
    await waitFor(() => expect(api.storageCancelHousekeepingPreview).toHaveBeenCalledTimes(1));

    const second = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageCleanupPreview: async () => cleanupPrune(),
      storageHousekeepingPreview: vi.fn(() => deferred<HousekeepingPreview>().promise),
    });
    render(App, { props: { api: second, initialView: "storage" } });
    await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
    const dialog = await screen.findByRole("dialog", { name: "Cleanup preview" });
    await closeDetail(dialog);
    await waitFor(() => expect(second.storageCancelHousekeepingPreview).toHaveBeenCalledTimes(1));
  });

  it("reports nothing to reclaim with blockers when both passes find no removal", async () => {
    const result = cleanupResult({ empty: true });
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageCleanupPreview: async () => result.prune,
      storageHousekeepingPreview: async () => result.housekeeping,
    });
    render(App, { props: { api, initialView: "storage" } });
    await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
    const dialog = await screen.findByRole("dialog", { name: "Nothing to reclaim" });
    expect(dialog).toHaveTextContent("Held · 1 kept");
    expect(dialog).toHaveTextContent("Pinned · 1 kept");
    expect(dialog).toHaveTextContent("Would remove 0 entries");
    expect(within(dialog).getAllByRole("button")).toHaveLength(1);
    await closeDetail(dialog);
    expect(screen.queryByText(/reclaimable by prune/)).not.toBeInTheDocument();
  });

  it.each(["would_delete", "pending"] as const)(
    "keeps the full preview when a loose scratch entry is %s",
    async (action) => {
      const result = cleanupResult({ empty: true });
      if (result.housekeeping.state !== "ready") {
        throw new Error("Expected a housekeeping report in the fixture");
      }
      result.housekeeping.report.straggler_mode = "delete";
      result.housekeeping.report.stragglers = result.housekeeping.report.stragglers.map(
        (entry) => ({
          ...entry,
          action,
        }),
      );
      const api = createApi({
        storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
        storageCleanupPreview: async () => result.prune,
        storageHousekeepingPreview: async () => result.housekeeping,
      });
      render(App, { props: { api, initialView: "storage" } });
      await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
      const dialog = await screen.findByRole("dialog", { name: "Cleanup preview" });
      const label = action === "pending" ? "Inspection unfinished" : "Would delete";
      expect(await within(dialog).findByText(label, { exact: true })).toBeVisible();
      expect(screen.queryByRole("dialog", { name: "Nothing to reclaim" })).not.toBeInTheDocument();
    },
  );

  it.each(["prune", "housekeeping"] as const)(
    "keeps the successful pass visible when %s fails and retries it separately",
    async (failedPass) => {
      const result = cleanupResult();
      const error = failedPass === "prune" ? "mount changed" : "invalid maintenance config";
      const api = createApi({
        storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
        storageCleanupPreview: vi.fn(async () =>
          failedPass === "prune"
            ? { prune: [{ volume: "Stash", state: "failed" as const, error }] }
            : result.prune,
        ),
        storageHousekeepingPreview: vi.fn(async () =>
          failedPass === "housekeeping" ? { state: "failed" as const, error } : result.housekeeping,
        ),
      });
      render(App, { props: { api, initialView: "storage" } });
      await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
      const dialog = within(await screen.findByRole("dialog", { name: "Cleanup preview" }));
      expect(await dialog.findByText("Preview unavailable")).toBeVisible();
      expect(
        dialog.getByText(
          failedPass === "prune" ? "Would remove 1 entry · ≈ 3.1 GiB" : "Would free 41.2 GiB",
        ),
      ).toBeVisible();
      if (failedPass === "prune") {
        expect(screen.queryByText(/reclaimable by prune/)).not.toBeInTheDocument();
      }
      await fireEvent.click(dialog.getByText("Diagnostics"));
      expect(dialog.getByText(error)).toBeVisible();
      const retry =
        failedPass === "prune"
          ? dialog.getByRole("button", { name: "Retry preview" })
          : dialog.getByRole("button", { name: "Retry housekeeping" });
      vi.mocked(api.storageCleanupPreview).mockResolvedValue(result.prune);
      vi.mocked(api.storageHousekeepingPreview).mockResolvedValue(result.housekeeping);
      await fireEvent.click(retry);
      await waitFor(() =>
        expect(dialog.queryByText("Preview unavailable")).not.toBeInTheDocument(),
      );
      expect(dialog.getByText("Would free 41.2 GiB")).toBeVisible();
      expect(dialog.getByText("Would remove 1 entry · ≈ 3.1 GiB")).toBeVisible();
    },
  );

  it("shows prune diagnostics while housekeeping still loads and retries the prune preview", async () => {
    const result = cleanupResult();
    const api = createApi({
      storageOverview: async () => ({ ...emptyStorage, volumes: [stash] }),
      storageCleanupPreview: vi
        .fn()
        .mockRejectedValueOnce(new Error("storage account unavailable"))
        .mockResolvedValue(result.prune),
      storageHousekeepingPreview: async () => result.housekeeping,
    });
    render(App, { props: { api, initialView: "storage" } });
    await fireEvent.click(await screen.findByRole("button", { name: "Preview cleanup" }));
    const dialog = within(await screen.findByRole("dialog", { name: "Cleanup preview" }));
    expect(await dialog.findByText("Preview unavailable")).toBeVisible();
    expect(await dialog.findByText("Would remove 1 entry · ≈ 3.1 GiB")).toBeVisible();
    expect(screen.queryByText(/reclaimable by prune/)).not.toBeInTheDocument();
    await fireEvent.click(dialog.getByText("Diagnostics"));
    expect(dialog.getByText("storage account unavailable")).toBeVisible();
    await fireEvent.click(dialog.getByRole("button", { name: "Retry preview" }));
    expect(await dialog.findByText("Would free 41.2 GiB")).toBeVisible();
    expect(dialog.queryByText("Preview unavailable")).not.toBeInTheDocument();
  });

  it("keeps stale rows and housekeeping failure with one retry when storage and doctor fail", async () => {
    const overview = {
      ...emptyStorage,
      volumes: [stash],
      housekeeping: { last_run: null, error: "permission denied in area trash" },
    };
    const api = createApi({
      storageOverview: vi
        .fn()
        .mockResolvedValueOnce(overview)
        .mockRejectedValueOnce(new Error("mount busy")),
      storageAreas: vi
        .fn()
        .mockResolvedValueOnce([pool])
        .mockRejectedValueOnce(new Error("areas busy")),
      doctorStatus: vi
        .fn()
        .mockResolvedValueOnce({ observation: null, error: null })
        .mockRejectedValueOnce(new Error("doctor busy")),
    });
    render(App, { props: { api, initialView: "storage" } });
    expect(await screen.findByText("builder/pool")).toBeVisible();
    await refresh();
    expect(await screen.findByText("Stale")).toBeVisible();
    expect(screen.getByText("builder/pool")).toBeVisible();
    expect(screen.getByText("Storage could not be read")).toBeVisible();
    expect(screen.getByText("Housekeeping failed")).toBeVisible();
    expect(screen.getAllByRole("button", { name: "Retry" })).toHaveLength(1);
    await fireEvent.click(screen.getByText("Diagnostics"));
    expect(screen.getByText("Doctor: doctor busy")).toBeVisible();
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
        liveness: "live",
        undetermined_reason: null,
        held: false,
      },
      {
        id: "ctr-1",
        profile: "colima",
        project: "effigy",
        owner: "/home/kit/dev/effigy",
        class: "worker",
        ended: "hold_released",
        remove_volumes: true,
        liveness: "ended",
        undetermined_reason: null,
        held: false,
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

  it("offers an undetermined lease's release only behind a confirmation that keeps its volumes", async () => {
    const work = sampleWork();
    work.containers.push({
      id: "ctr-stranded",
      profile: "colima",
      project: "stranded-app",
      owner: "/home/kit/dev/stranded",
      class: "worker",
      ended: null,
      remove_volumes: false,
      liveness: "undetermined",
      undetermined_reason: "the checkout's parent folder is missing",
      held: false,
    });
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(work) });
    vi.mocked(api.containerReleasePreview).mockResolvedValueOnce({
      id: "ctr-stranded",
      project: "stranded-app",
      profile: "colima",
      owner: "/home/kit/dev/stranded",
      reason: "the checkout's parent folder is missing",
      containers: ["stranded-app-web-1", "stranded-app-db-1"],
      containers_unavailable: null,
    });
    render(App, { props: { api, initialView: "work" } });
    const { dialog } = await openDetail(/^Details for stranded-app/);
    expect(within(dialog).getByText(/Owner undetermined/)).toBeInTheDocument();
    expect(within(dialog).getByText(/the checkout's parent folder is missing/)).toBeInTheDocument();
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    const confirmation = await screen.findByRole("alertdialog");
    expect(confirmation).toHaveTextContent("Release undetermined colima / stranded-app?");
    expect(confirmation).toHaveTextContent("/home/kit/dev/stranded");
    expect(confirmation).toHaveTextContent(
      "Its stack has 2 containers: stranded-app-web-1, stranded-app-db-1.",
    );
    expect(confirmation).toHaveTextContent(
      "A consumer on a Barge older than this release can renew without Barge seeing it",
    );
    expect(confirmation).toHaveTextContent("while keeping its volumes");
    expect(api.containerReleasePreview).toHaveBeenCalledWith("ctr-stranded");
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
    expect(await within(dialog).findByText("Lease released")).toBeInTheDocument();
    expect(api.releaseContainer).toHaveBeenCalledWith("ctr-stranded", true);
  });

  it("does not offer the undetermined release until its stack is listed, then names the containers", async () => {
    const work = sampleWork();
    work.containers.push({
      id: "ctr-stranded",
      profile: "colima",
      project: "stranded-app",
      owner: "/home/kit/dev/stranded",
      class: "worker",
      ended: null,
      remove_volumes: false,
      liveness: "undetermined",
      undetermined_reason: "the checkout's parent folder is missing",
      held: false,
    });
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(work) });
    let listed!: (value: ContainerReleasePreview) => void;
    vi.mocked(api.containerReleasePreview).mockReturnValueOnce(
      new Promise((resolve) => {
        listed = resolve;
      }),
    );
    render(App, { props: { api, initialView: "work" } });
    const { dialog } = await openDetail(/^Details for stranded-app/);
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));

    expect(within(dialog).getByRole("button", { name: "Checking stack…" })).toBeDisabled();
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    expect(api.releaseContainer).not.toHaveBeenCalled();

    listed({
      id: "ctr-stranded",
      project: "stranded-app",
      profile: "colima",
      owner: "/home/kit/dev/stranded",
      reason: "the checkout's parent folder is missing",
      containers: ["stranded-app-web-1", "stranded-app-db-1"],
      containers_unavailable: null,
    });
    const confirmation = await screen.findByRole("alertdialog");
    expect(confirmation).toHaveTextContent(
      "Its stack has 2 containers: stranded-app-web-1, stranded-app-db-1.",
    );
    expect(api.releaseContainer).not.toHaveBeenCalled();
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
    expect(await within(dialog).findByText("Lease released")).toBeInTheDocument();
    expect(api.releaseContainer).toHaveBeenCalledWith("ctr-stranded", true);
  });

  it("does not open a release confirmation after its detail closes", async () => {
    const work = sampleWork();
    work.containers.push({
      id: "ctr-stranded",
      profile: "colima",
      project: "stranded-app",
      owner: "/home/kit/dev/stranded",
      class: "worker",
      ended: null,
      remove_volumes: false,
      liveness: "undetermined",
      undetermined_reason: "unknown",
      held: false,
    });
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(work) });
    let listed!: (value: ContainerReleasePreview) => void;
    vi.mocked(api.containerReleasePreview).mockReturnValueOnce(
      new Promise((resolve) => {
        listed = resolve;
      }),
    );
    render(App, { props: { api, initialView: "work" } });
    const { dialog } = await openDetail(/^Details for stranded-app/);
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    await closeDetail(dialog);
    const reopened = await openDetail(/^Details for stranded-app/);
    listed({
      id: "ctr-stranded",
      project: "stranded-app",
      profile: "colima",
      owner: "/home/kit/dev/stranded",
      reason: "unknown",
      containers: [],
      containers_unavailable: null,
    });
    await within(reopened.dialog).findByRole("button", { name: "Release…" });
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    expect(api.releaseContainer).not.toHaveBeenCalled();
  });

  it("keeps a newer stack listing busy when an older listing finishes", async () => {
    const work = sampleWork();
    work.containers.push({
      id: "ctr-race",
      profile: "colima",
      project: "race-app",
      owner: "/tmp/race",
      class: "worker",
      ended: null,
      remove_volumes: false,
      liveness: "undetermined",
      undetermined_reason: "unknown",
      held: false,
    });
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(work) });
    let first!: (value: ContainerReleasePreview) => void;
    let second!: (value: ContainerReleasePreview) => void;
    vi.mocked(api.containerReleasePreview)
      .mockReturnValueOnce(
        new Promise((resolve) => {
          first = resolve;
        }),
      )
      .mockReturnValueOnce(
        new Promise((resolve) => {
          second = resolve;
        }),
      );
    render(App, { props: { api, initialView: "work" } });
    const original = await openDetail(/^Details for race-app/);
    await fireEvent.click(within(original.dialog).getByRole("button", { name: "Release…" }));
    await closeDetail(original.dialog);
    const reopened = await openDetail(/^Details for race-app/);
    await fireEvent.click(within(reopened.dialog).getByRole("button", { name: "Release…" }));
    const preview = {
      id: "ctr-race",
      project: "race-app",
      profile: "colima",
      owner: "/tmp/race",
      reason: "unknown",
      containers: [],
      containers_unavailable: null,
    };
    first(preview);
    await tick();
    expect(within(reopened.dialog).getByRole("button", { name: "Checking stack…" })).toBeDisabled();
    expect(screen.queryByRole("alertdialog")).not.toBeInTheDocument();
    second(preview);
    expect(await screen.findByRole("alertdialog")).toBeInTheDocument();
  });

  it("shows a failed stack listing before the operator confirms the undetermined release", async () => {
    const work = sampleWork();
    work.containers.push({
      id: "ctr-stranded",
      profile: "colima",
      project: "stranded-app",
      owner: "/home/kit/dev/stranded",
      class: "worker",
      ended: null,
      remove_volumes: false,
      liveness: "undetermined",
      undetermined_reason: "the checkout's parent folder is missing",
      held: false,
    });
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(work) });
    vi.mocked(api.containerReleasePreview).mockRejectedValueOnce("engine busy");
    render(App, { props: { api, initialView: "work" } });
    const { dialog } = await openDetail(/^Details for stranded-app/);
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    const confirmation = await screen.findByRole("alertdialog");
    expect(confirmation).toHaveTextContent("Barge could not check the stack: engine busy.");
    expect(within(confirmation).getByRole("button", { name: "Release" })).toBeEnabled();
  });

  it("returns a live released-hold lease or shows the runtime refusal", async () => {
    const work = sampleWork();
    work.containers.push({
      id: "ctr-running",
      profile: "colima",
      project: "running-app",
      owner: "/home/kit/dev/running",
      class: "worker",
      ended: "hold_released",
      remove_volumes: false,
      liveness: "live",
      undetermined_reason: null,
      held: false,
    });
    const api = createApi({ workStatus: vi.fn().mockResolvedValue(work) });
    render(App, { props: { api, initialView: "work" } });
    const history = await screen.findByText(/^History · \d+$/);
    const disclosure = history.closest("details");
    if (disclosure) {
      disclosure.open = true;
    }
    const { dialog } = await openDetail(/^Details for running-app/);
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    let confirmation = await screen.findByRole("alertdialog");
    expect(confirmation).toHaveTextContent("no containers");
    expect(confirmation).not.toHaveTextContent("tears down");
    vi.mocked(api.releaseContainer).mockRejectedValueOnce(
      "stack has containers: app-1; stop the stack",
    );
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
    expect(await within(dialog).findByRole("alert")).toHaveTextContent(
      "stack has containers: app-1",
    );
    for (const refusal of [
      "profile is not running",
      "could not list its containers: engine busy",
    ]) {
      await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
      confirmation = await screen.findByRole("alertdialog");
      vi.mocked(api.releaseContainer).mockRejectedValueOnce(refusal);
      await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
      expect(await within(dialog).findByRole("alert")).toHaveTextContent(refusal);
    }
    await fireEvent.click(within(dialog).getByRole("button", { name: "Release…" }));
    confirmation = await screen.findByRole("alertdialog");
    await fireEvent.click(within(confirmation).getByRole("button", { name: "Release" }));
    expect(await within(dialog).findByText("Lease released")).toBeInTheDocument();
    expect(api.releaseContainer).toHaveBeenCalledWith("ctr-running");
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
