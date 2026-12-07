<script lang="ts">
  import { formatBytes } from "./format";
  import ObservedAge from "./ObservedAge.svelte";
  import type { VolumeUsageView } from "./types";

  let {
    measurement,
    error,
    now,
  }: {
    measurement: VolumeUsageView | undefined;
    error: string | null;
    now: number;
  } = $props();

  let oldest = $derived(
    measurement?.entries.reduce<number | undefined>(
      (then, row) => Math.min(then ?? row.measured_at, row.measured_at),
      undefined,
    ),
  );
</script>

<section class="breakdown" aria-label="Folder usage">
  <div class="heading">
    <h3>Folder usage</h3>
    {#if oldest !== undefined}
      <span>{measurement?.entries.some((row) => row.complete) ? "Measured" : "Sampled"} <ObservedAge at={oldest} {now} /></span>
    {/if}
  </div>

  {#if error}
    <p>Usage cache unavailable</p>
    <details>
      <summary>Diagnostics</summary>
      <p>{error}</p>
    </details>
  {:else if !measurement}
    <p>Waiting for scheduled maintenance to measure usage.</p>
  {:else}
    {#if measurement.scanning}
      <p>Measurement in progress</p>
    {:else if measurement.entries.length === 0}
      <p>No folders measured</p>
    {/if}

    {#if measurement.entries.length}
      <ul aria-label="Largest folders">
        {#each measurement.entries as entry (entry.path)}
          <li>
            <div class="folder">
              <span class="path">{entry.path}</span>
              {#if entry.kind === "barge_class" || !entry.complete || entry.stale || entry.candidate}
                <div class="markers">
                  {#if entry.kind === "barge_class"}<span>Class total</span>{/if}
                  {#if !entry.complete}<span>Partial</span>{/if}
                  {#if entry.stale}<span>Stale</span>{/if}
                  {#if entry.candidate}<span>Cleanup candidate</span>{/if}
                </div>
              {/if}
            </div>
            <span class="size">{formatBytes(entry.bytes)}</span>
          </li>
        {/each}
      </ul>
    {/if}
  {/if}
</section>

<style>
  .breakdown {
    display: grid;
    gap: 6px;
    margin-block-start: var(--poodle-space-inline-md);
  }

  .heading,
  li {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: var(--poodle-space-inline-sm);
  }

  h3,
  p,
  ul {
    margin: 0;
  }

  h3 {
    font-size: inherit;
    font-weight: 600;
  }

  .heading span,
  p,
  summary,
  .markers {
    color: var(--poodle-color-text-secondary);
    font-size: 0.875em;
  }

  ul {
    list-style: none;
    padding: 0;
  }

  li {
    padding-block: var(--poodle-space-inline-sm);
    border-top: 1px solid var(--poodle-color-border-subtle);
  }

  .folder,
  details {
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .markers {
    display: flex;
    flex-wrap: wrap;
    gap: 0 var(--poodle-space-inline-sm);
  }

  .size {
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }
</style>
