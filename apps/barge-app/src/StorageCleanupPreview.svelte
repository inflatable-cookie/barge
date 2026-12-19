<script lang="ts">
  import { Button, StatusIndicator } from "@inflatable-cookie/poodle-svelte";
  import { countLabel, formatBytes } from "./format";
  import ObservedAge from "./ObservedAge.svelte";
  import type {
    CleanupPreview,
    HousekeepingPreview,
  } from "./types";

  let {
    preview,
    error,
    reading,
    at,
    now,
    fresh,
    housekeeping,
    housekeepingError,
    housekeepingReading,
    housekeepingAt,
    housekeepingFresh,
    housekeepingCancelled,
    onRetry,
    onRetryHousekeeping,
    onCancelHousekeeping,
  }: {
    preview: CleanupPreview | null;
    error: string | null;
    reading: boolean;
    at: number | null;
    now: number;
    fresh: boolean;
    housekeeping: HousekeepingPreview | null;
    housekeepingError: string | null;
    housekeepingReading: boolean;
    housekeepingAt: number | null;
    housekeepingFresh: boolean;
    housekeepingCancelled: boolean;
    onRetry: () => void;
    onRetryHousekeeping: () => void;
    onCancelHousekeeping: () => void;
  } = $props();

  const pruneCauses = [
    { key: "soft_cap", label: "Areas over soft cap" },
    { key: "reserve", label: "Idle roots, oldest first" },
  ] as const;
  const keptReasons = [
    { key: "held", label: "Held" },
    { key: "pinned", label: "Pinned" },
    { key: "refused", label: "Refused" },
  ] as const;
  const stragglerActions = {
    reported: "Report only",
    would_delete: "Would delete",
    deleted: "Deleted",
    kept: "Kept",
    pending: "Inspection unfinished",
  };
</script>

{#snippet failure(label: string, message: string)}
  <StatusIndicator status="danger" label={label} />
  <details>
    <summary>Diagnostics</summary>
    <p>{message}</p>
  </details>
{/snippet}

{#snippet removals(label: string, entries: Array<{ path: string; bytes: number }>)}
  {#if entries.length}
    <h4>{label}</h4>
    <ul>
      {#each entries as entry (entry.path)}
        <li><span>{entry.path}</span><span class="tabular size">≈ {formatBytes(entry.bytes)}</span></li>
      {/each}
    </ul>
  {/if}
{/snippet}

{#if reading}
  <p role="status">Checking what cleanup would remove…</p>
{:else if error}
  {@render failure("Preview unavailable", error)}
  <Button size="sm" variant="secondary" onClick={onRetry}>Retry preview</Button>
{:else if preview && at !== null}
  <p class="muted">Prune dry run · <ObservedAge {at} {now} />{fresh ? "" : " · Stale"}</p>
  {#if !fresh}
    <Button size="sm" variant="secondary" onClick={onRetry}>Refresh preview</Button>
  {/if}
  {#each preview.prune as pass (pass.volume)}
    <section>
      <h3>Prune {pass.volume} to its reserve</h3>
      {#if pass.state === "ready"}
        {@const report = pass.report}
        <p class="pass-result">
          {report.evicted.length
            ? `Would free ${report.evicted.some((root) => root.bytes_approximate) ? "at least " : ""}${formatBytes(report.freed_bytes)}`
            : "No roots selected"}
        </p>
        {#if report.target_bytes > 0}
          <p class="muted">
            Free {formatBytes(report.free_before_bytes)} → {formatBytes(report.free_after_bytes)}
            · Reserve {formatBytes(report.target_bytes)}
            {#if report.floor_bytes > 0} · Floor {formatBytes(report.floor_bytes)}{/if}
          </p>
        {/if}
        {#each pruneCauses as cause (cause.key)}
          {@const roots = report.evicted.filter((root) => root.reason === cause.key)}
          {#if roots.length}
            <h4>{cause.label}</h4>
            <ul>
              {#each roots as root (root.path)}
                <li>
                  <div><strong>{root.area}</strong><span class="muted">{root.label} · {root.id}</span></div>
                  <span class="tabular size">{root.bytes_approximate ? "≥ " : ""}{formatBytes(root.bytes)}</span>
                </li>
              {/each}
            </ul>
          {/if}
        {/each}
        {#each keptReasons as reason (reason.key)}
          {@const roots = [...new Map(report.kept
            .filter((root) => root.reason === reason.key)
            .map((root) => [JSON.stringify([root.area, root.id]), root])).values()]}
          {#if roots.length}
            <h4>{reason.label} · {roots.length} kept</h4>
            <ul>
              {#each roots as root (root)}
                <li>
                  <div>
                    <strong>{root.area}</strong><span class="muted">{root.label} · {root.id}</span>
                    {#if root.reason === "refused" && root.detail}<span class="muted">{root.detail}</span>{/if}
                  </div>
                  <span class="tabular size">{root.bytes_approximate ? "≥ " : ""}{formatBytes(root.bytes)}</span>
                </li>
              {/each}
            </ul>
          {/if}
        {/each}
      {:else if pass.state === "failed"}
        {@render failure("Preview unavailable", pass.error)}
      {:else}
        <p class="muted">Skipped · {pass.reason}</p>
      {/if}
    </section>
  {/each}
  {#if fresh && preview.prune.some((pass) => pass.state === "failed")}
    <Button size="sm" variant="secondary" onClick={onRetry}>Retry preview</Button>
  {/if}
{/if}
<section>
  <h3>Housekeeping</h3>
  {#if housekeepingReading}
    <div class="housekeeping-controls">
      <p role="status">Checking housekeeping…</p>
      <Button size="sm" variant="secondary" onClick={onCancelHousekeeping}>Cancel housekeeping</Button>
    </div>
  {:else if housekeepingCancelled}
    <div class="housekeeping-controls">
      <p class="muted">Housekeeping cancelled.</p>
      <Button size="sm" variant="secondary" onClick={onRetryHousekeeping}>Check housekeeping</Button>
    </div>
  {:else if housekeepingError}
    {@render failure("Preview unavailable", housekeepingError)}
    <Button size="sm" variant="secondary" onClick={onRetryHousekeeping}>Retry housekeeping</Button>
  {:else if housekeeping && housekeepingAt !== null}
    <p class="muted">Housekeeping dry run · <ObservedAge at={housekeepingAt} {now} />{housekeepingFresh ? "" : " · Stale"}</p>
    {#if !housekeepingFresh}
      <Button size="sm" variant="secondary" onClick={onRetryHousekeeping}>Refresh housekeeping</Button>
    {/if}
    {#if housekeeping.state === "ready"}
      {@const report = housekeeping.report}
      {@const trash = new Set(report.preview_trash_paths ?? [])}
      <p class="pass-result">Would remove {countLabel(report.reclaimed_entries, "entry", "entries")} · ≈ {formatBytes(report.reclaimed_bytes)}</p>
      {#if !report.complete || report.straggler_scan_incomplete || report.entry_error}
        <p><StatusIndicator status="warning" label="Preview incomplete" /></p>
      {/if}
      {#if report.entry_error}
        <p class="muted">{report.entry_error}</p>
      {/if}
      {@render removals("Expired scratch", report.deleted.filter((entry) => !trash.has(entry.path)))}
      {@render removals("Area trash", report.deleted.filter((entry) => trash.has(entry.path)))}
      {#if report.kept.length}
        <h4>Kept · {report.kept.length}</h4>
        <ul>
          {#each report.kept as entry (entry)}
            <li><div>{entry.path}<span class="muted">{entry.reason}</span></div></li>
          {/each}
        </ul>
      {/if}
      <h4>Loose scratch · {report.straggler_mode === "report" ? "Report only" : "Delete expired entries"}</h4>
      {#if report.stragglers.length}
        <ul>
          {#each report.stragglers as entry (entry.path)}
            <li>
              <div>{entry.path}<span class="muted">{stragglerActions[entry.action]}</span></div>
              <span class="tabular size">{entry.bytes_approximate ? "≥ " : ""}{formatBytes(entry.bytes)}</span>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="muted">No candidates found</p>
      {/if}
      {#if report.excluded.length}
        <details>
          <summary>{countLabel(report.excluded.length, "excluded path")}</summary>
          <ul>
            {#each report.excluded as entry (entry.path)}
              <li><div>{entry.path}<span class="muted">Matches {entry.rule}</span></div></li>
            {/each}
          </ul>
        </details>
      {/if}
    {:else if housekeeping.state === "failed"}
      {@render failure("Preview unavailable", housekeeping.error)}
      <Button size="sm" variant="secondary" onClick={onRetryHousekeeping}>Retry housekeeping</Button>
    {:else}
      <p class="muted">Skipped · {housekeeping.reason}</p>
    {/if}
  {/if}
</section>

<style>
  section {
    display: grid;
    gap: 5px;
    margin-block-start: 14px;
  }

  h3, h4, ul, p {
    margin: 0;
  }

  h3 {
    font-size: 14px;
  }

  h4 {
    margin-block-start: 7px;
    font-size: 13px;
  }

  ul {
    list-style: none;
    padding: 0;
  }

  li {
    display: flex;
    justify-content: space-between;
    align-items: baseline;
    gap: 8px;
    padding-block: 6px;
    border-top: 1px solid var(--poodle-color-border-subtle);
    overflow-wrap: anywhere;
  }

  li .muted {
    display: block;
    font-size: 12px;
  }

  .pass-result {
    font-weight: 600;
  }

  .size {
    white-space: nowrap;
  }

  .housekeeping-controls {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
  }

  details {
    margin-block: 4px;
    overflow-wrap: anywhere;
  }
</style>
