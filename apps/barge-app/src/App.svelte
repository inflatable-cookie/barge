<script lang="ts">
  import { onMount, untrack } from "svelte";
  import Storage from "./Storage.svelte";
  import Machines from "./Machines.svelte";
  import Work from "./Work.svelte";
  import Network from "./Network.svelte";
  import Settings from "./Settings.svelte";
  import { listen } from "@tauri-apps/api/event";
  import { SidebarNav } from "@inflatable-cookie/poodle-svelte";
  import { applyThemeAttributes } from "@inflatable-cookie/poodle-core/tokens/runtime";
  import type { AppApi, Preferences } from "./types";

  let { api, initialView = "machines" }: { api: AppApi; initialView?: string } = $props();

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
      items: ["Storage", "Machines", "Work", "Network", "Settings"].map((label) => ({
        label,
        value: label.toLowerCase(),
      })),
    },
  ];

  // Only the initial view matters: navigation takes over afterwards.
  let view = $state(untrack(() => initialView));
  // Bumped on each request from the menu, so read-on-open views refresh when opened.
  let visit = $state(0);
  // The value the store holds. A failed save falls back to this.
  let saved = $state<Preferences>({ ...savedDefaults });
  let preferences = $state<Preferences>({ ...savedDefaults });
  let settingsError = $state("");
  let saving = $state(false);

  /** Tauri rejects with a string; a browser or test rejects with an Error. */
  function describe(reason: unknown) {
    return reason instanceof Error ? reason.message : String(reason);
  }

  function applyTheme() {
    const dark =
      preferences.theme === "dark" ||
      (preferences.theme === "system" && window.matchMedia("(prefers-color-scheme: dark)").matches);
    applyThemeAttributes(document.documentElement, {
      theme: dark ? "midnight" : "iceberg",
    });
  }

  async function save(next: Preferences) {
    saving = true;
    preferences = next;
    try {
      const stored = await api.savePreferences(next);
      preferences = stored;
      saved = stored;
      settingsError = "";
    } catch (error) {
      // The store kept the old value, so the UI does too.
      preferences = { ...saved };
      settingsError = `Could not save settings: ${describe(error)}`;
    } finally {
      saving = false;
      applyTheme();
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
    void api
      .preferences()
      .then((value) => {
        preferences = value;
        saved = value;
        applyTheme();
      })
      .catch((error) => {
        applyTheme();
        settingsError = `Could not load settings: ${describe(error)}`;
      });
    return () => {
      disposed = true;
      media.removeEventListener("change", applyTheme);
      unlisten?.();
    };
  });
</script>

<div class="titlebar" data-tauri-drag-region><span class="titlebar-brand" data-tauri-drag-region>Barge</span></div>
<div class="shell">
  <aside>
    <SidebarNav {groups} bind:value={view} ariaLabel="Barge navigation" />
  </aside>
  <main class="content">
    {#if view === "storage"}
      {#key visit}<Storage {api} />{/key}
    {:else if view === "machines"}
      <Machines {api} refreshInterval={preferences.refresh_interval} />
    {:else if view === "work"}
      {#key visit}<Work {api} />{/key}
    {:else if view === "network"}
      {#key visit}<Network {api} />{/key}
    {:else}
      <Settings {preferences} {saving} {settingsError} onSave={(next) => void save(next)} />
    {/if}
  </main>
</div>
