<script lang="ts">
  import { StatusIndicator } from "@inflatable-cookie/poodle-svelte";
  import DetailFact from "./DetailFact.svelte";
  import StoragePathFact from "./StoragePathFact.svelte";
  import StorageRoots from "./StorageRoots.svelte";
  import { countLabel, formatBytes } from "./format";
  import { areaState, areaValue } from "./storageArea";
  import type { StorageArea } from "./types";

  let {
    area,
    now,
    measuring,
    onCopy,
  }: {
    area: StorageArea;
    now: number;
    measuring: boolean;
    onCopy: (path: string) => void;
  } = $props();

  let item = $derived(area.status);
  let state = $derived(areaState(item, area.scratch, measuring));
</script>

{#if state}<StatusIndicator status={state.tone} label={state.label} />{/if}
<dl class="detail-facts">
  <DetailFact label="Volume" value={item.volume} />
  <StoragePathFact
    label="Folder"
    value={item.fallback ? item.location : item.folder}
    path={item.location}
    {onCopy}
  />
  {#if area.scratch}
    <DetailFact
      label="Placement"
      value={item.fallback ? "Internal fallback" : item.unavailable ? "Unavailable" : "On volume"}
    />
  {:else}
    <DetailFact label="Absent volume" value={item.absent.kind === "fallback" ? "Internal fallback" : "Require volume"} />
    <DetailFact label="Soft cap" value={item.soft_cap_bytes === undefined ? "None" : formatBytes(item.soft_cap_bytes)} />
    <DetailFact label="Counts toward reserve" value={item.counts_toward_reserve ? "Yes" : "No"} />
    {#if !item.unavailable}
      <DetailFact label="Stragglers" value={countLabel(item.stragglers, "kept entry", "kept entries")} />
    {/if}
  {/if}
  {#if item.unavailable}
    <DetailFact label="Diagnosis" value={item.unavailable} />
  {:else}
    <DetailFact label="Space used" value={areaValue(item)} />
    {#if item.unmeasured_roots}
      <DetailFact label="Unmeasured roots" value={String(item.unmeasured_roots)} />
    {/if}
  {/if}
</dl>
{#if !item.unavailable}
  <StorageRoots roots={area.roots} {now} {measuring} {onCopy} />
  {#if area.scratch && area.roots.length}
    <p class="muted scratch-hint">Finish a root with <code>barge scratch done &lt;path|id&gt;</code>.</p>
  {/if}
{/if}

<style>
  .scratch-hint {
    font-size: 12px;
  }
</style>
