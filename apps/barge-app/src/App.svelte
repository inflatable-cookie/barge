<script lang="ts">
  import { onMount, untrack } from "svelte";
  import Storage from "./Storage.svelte";
  import Machines from "./Machines.svelte";
  import Work from "./Work.svelte";
  import Network from "./Network.svelte";
  import Settings from "./Settings.svelte";
  import { listen } from "@tauri-apps/api/event";
  import { SidebarNav } from "@inflatable-cookie/poodle-svelte";
  import { themes } from "@inflatable-cookie/poodle-core/tokens/themes";
  import { applyThemeAttributes } from "@inflatable-cookie/poodle-core/tokens/runtime";
  import { describeError } from "./format";
  import type { AppApi, AppVersion, Preferences } from "./types";

  let { api, initialView = "machines" }: { api: AppApi; initialView?: string } =
    $props();

  const savedDefaults: Preferences = {
    launch_at_login: false,
    refresh_interval: 10,
    theme: "system",
    show_window_at_launch: true,
  };
  const views = new Set(["storage", "machines", "work", "network", "settings"]);
  const groups = [
    {
      id: "main",
      items: ["Storage", "Machines", "Work", "Network"].map((label) => ({
        label,
        value: label.toLowerCase(),
      })),
    },
    { id: "settings", items: [{ label: "Settings", value: "settings" }] },
  ];

  // Only the initial view matters: navigation takes over afterwards.
  let view = $state(untrack(() => initialView));
  // Bumped on each request from the menu, so read-on-open views refresh when opened.
  let visit = $state(0);
  let preferences = $state<Preferences>({ ...savedDefaults });
  let settingsRead = $state<
    { kind: "loading" } | { kind: "ready" } | { kind: "error"; message: string }
  >({ kind: "loading" });
  let appVersion = $state<AppVersion | null>(null);
  let appVersionError = $state<string | null>(null);
  type SettingKey = keyof Preferences;
  type SaveRequest = { field: SettingKey; next: Preferences };
  let saveState = $state<
    | { kind: "saving"; request: SaveRequest }
    | { kind: "error"; request: SaveRequest; message: string }
    | null
  >(null);

  function applyTheme() {
    const dark =
      preferences.theme === "dark" ||
      (preferences.theme === "system" &&
        window.matchMedia("(prefers-color-scheme: dark)").matches);
    const theme = dark ? "midnight" : "iceberg";
    const root = document.documentElement;
    applyThemeAttributes(root, { theme });
    // Barge uses fixed theme contrast. Use Poodle's source palette for the
    // surfaces because relative OKLCH can drop hue when a webview resolves it.
    for (const surface of ["canvas", "surface", "panel", "elevated"] as const) {
      root.style.setProperty(
        `--poodle-color-background-${surface}`,
        themes[theme].overrides[`color.background.${surface}`],
      );
    }
  }

  async function loadSettings() {
    settingsRead = { kind: "loading" };
    try {
      preferences = await api.preferences();
      settingsRead = { kind: "ready" };
    } catch (error) {
      settingsRead = { kind: "error", message: describeError(error) };
    } finally {
      applyTheme();
    }
  }

  async function loadAppVersion() {
    try {
      appVersion = await api.appVersion();
      appVersionError = null;
    } catch (error) {
      appVersionError = describeError(error);
    }
  }

  async function save(request: SaveRequest) {
    if (settingsRead.kind !== "ready" || saveState?.kind === "saving") {
      return;
    }
    saveState = { kind: "saving", request };
    try {
      preferences = await api.savePreferences(request.next);
      saveState = null;
      applyTheme();
    } catch (error) {
      saveState = { kind: "error", request, message: describeError(error) };
    }
  }

  onMount(() => {
    const media = window.matchMedia("(prefers-color-scheme: dark)");
    media.addEventListener("change", applyTheme);
    let disposed = false;
    let unlisten: (() => void) | undefined;
    if ("__TAURI_INTERNALS__" in window) {
      void listen<string>("show-view", (event) => {
        if (views.has(event.payload)) {
          view = event.payload;
          visit += 1;
        }
      }).then((dispose) => {
        if (disposed) {
          dispose();
        } else {
          unlisten = dispose;
        }
      });
    }
    applyTheme();
    void loadSettings();
    void loadAppVersion();
    return () => {
      disposed = true;
      media.removeEventListener("change", applyTheme);
      unlisten?.();
    };
  });
</script>

<div class="titlebar" data-tauri-drag-region>
  <span class="titlebar-brand" data-tauri-drag-region>Barge</span>
</div>
<div class="shell">
  <aside>
    <SidebarNav {groups} bind:value={view} ariaLabel="Barge navigation" />
  </aside>
  <main class="content">
    {#if view === "storage"}
      <Storage {api} {visit} />
    {:else if view === "machines"}
      <Machines {api} refreshInterval={preferences.refresh_interval} />
    {:else if view === "work"}
      <Work {api} {visit} />
    {:else if view === "network"}
      <Network {api} {visit} />
    {:else}
      <Settings
        preferences={saveState?.kind === "saving"
          ? saveState.request.next
          : preferences}
        loading={settingsRead.kind === "loading"}
        readError={settingsRead.kind === "error" ? settingsRead.message : null}
        {appVersion}
        {appVersionError}
        saving={saveState?.kind === "saving" ? saveState.request.field : null}
        saveError={saveState?.kind === "error"
          ? { field: saveState.request.field, message: saveState.message }
          : null}
        onReload={() => void loadSettings()}
        onSave={(field, next) => void save({ field, next })}
        onRetry={() => {
          if (saveState?.kind === "error") {
            void save(saveState.request);
          }
        }}
      />
    {/if}
  </main>
</div>
