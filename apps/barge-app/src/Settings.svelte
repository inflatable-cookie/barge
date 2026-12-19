<script lang="ts">
  import { Button, Select, Switch } from "@inflatable-cookie/poodle-svelte";
  import type { Snippet } from "svelte";
  import OverviewGroup from "./OverviewGroup.svelte";
  import ReadIssue from "./ReadIssue.svelte";
  import type { AppVersion, Preferences, Theme } from "./types";

  type Field = keyof Preferences;
  let {
    preferences,
    appVersion,
    appVersionError,
    loading,
    readError,
    saving,
    saveError,
    onReload,
    onSave,
    onRetry,
  }: {
    preferences: Preferences;
    appVersion: AppVersion | null;
    appVersionError: string | null;
    loading: boolean;
    readError: string | null;
    saving: Field | null;
    saveError: { field: Field; message: string } | null;
    onReload: () => void;
    onSave: (field: Field, next: Preferences) => void;
    onRetry: () => void;
  } = $props();

  const intervals = [10, 30, 60].map((seconds) => ({
    value: String(seconds),
    label: seconds === 60 ? "1 minute" : `${seconds} seconds`,
  }));
  const themes: Array<{ value: Theme; label: string }> = [
    { value: "system", label: "System" },
    { value: "light", label: "Light" },
    { value: "dark", label: "Dark" },
  ];
</script>

<header class="heading"><h1>Settings</h1></header>
{#if readError}
  <ReadIssue
    title="Settings could not be loaded"
    diagnostics={[readError]}
    reading={loading}
    onRetry={onReload}
  />
{:else}
  {#if loading}<p class="muted settings-loading" role="status">
      Loading settings…
    </p>{/if}
  <OverviewGroup title="General" {loading}>
    <div class="overview-list">
      {#snippet showWindow()}
        <Switch
          ariaLabel="Show window at launch"
          checked={preferences.show_window_at_launch}
          disabled={saving !== null}
          onCheckedChange={(checked) =>
            onSave("show_window_at_launch", {
              ...preferences,
              show_window_at_launch: checked,
            })}
        />
      {/snippet}
      {@render setting(
        "show_window_at_launch",
        "Show window at launch",
        showWindow,
      )}
      {#snippet launchAtLogin()}
        <Switch
          ariaLabel="Launch at login"
          checked={preferences.launch_at_login}
          disabled={saving !== null}
          onCheckedChange={(checked) =>
            onSave("launch_at_login", {
              ...preferences,
              launch_at_login: checked,
            })}
        />
      {/snippet}
      {@render setting(
        "launch_at_login",
        "Launch at login",
        launchAtLogin,
        "Install Barge in Applications before turning this on.",
      )}
    </div>
  </OverviewGroup>

  <OverviewGroup title="Appearance" {loading}>
    <div class="overview-list">
      {#snippet themeControl()}
        <Select
          ariaLabel="Theme"
          options={themes}
          value={preferences.theme}
          disabled={saving !== null}
          onValueChange={(value) => {
            const theme = themes.find(
              (option) => option.value === value,
            )?.value;
            if (theme) {
              onSave("theme", { ...preferences, theme });
            }
          }}
        />
      {/snippet}
      {@render setting("theme", "Theme", themeControl)}
    </div>
  </OverviewGroup>

  <OverviewGroup title="Refresh" {loading}>
    <div class="overview-list">
      {#snippet interval()}
        <Select
          ariaLabel="Refresh interval"
          options={intervals}
          value={String(preferences.refresh_interval)}
          disabled={saving !== null}
          onValueChange={(value) =>
            onSave("refresh_interval", {
              ...preferences,
              refresh_interval: Number(value),
            })}
        />
      {/snippet}
      {@render setting(
        "refresh_interval",
        "Refresh interval",
        interval,
        "Applies to Machines and the menu bar.",
      )}
    </div>
  </OverviewGroup>
  <p class="muted build-version">
    {#if appVersion}
      Barge {appVersion.version} ({appVersion.commit})
    {:else if appVersionError}
      Build version unavailable. {appVersionError}
    {:else}
      Loading build version…
    {/if}
  </p>
{/if}

{#snippet setting(field: Field, label: string, control: Snippet, help?: string)}
  <div class="setting">
    <div>
      <strong>{label}</strong>
      {#if help}<p class="muted">{help}</p>{/if}
    </div>
    <div class="setting-control">{@render control()}</div>
    {#if saving === field}<p class="setting-feedback muted" role="status">
        Saving…
      </p>{/if}
    {#if saveError?.field === field}
      <div class="setting-feedback">
        <p class="note" role="alert">
          Could not save {label.toLowerCase()}. {saveError.message}
        </p>
        <Button size="sm" variant="ghost" onClick={onRetry}>Retry</Button>
      </div>
    {/if}
  </div>
{/snippet}

<style>
  .setting strong {
    font-weight: 600;
  }
  .settings-loading {
    margin-bottom: 12px;
  }
  .build-version {
    margin-block-start: 14px;
    font-size: 12px;
  }
</style>
