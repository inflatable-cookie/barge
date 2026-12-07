<script lang="ts">
  import { onMount, untrack } from "svelte";
  import {
    Button,
    Meter,
    StatusIndicator,
  } from "@inflatable-cookie/poodle-svelte";
  import { diskIcon } from "./icons";
  import { countLabel, describeError, formatBytes } from "./format";
  import { observation } from "./observation.svelte";
  import { itemSelection } from "./selection.svelte";
  import DetailFact from "./DetailFact.svelte";
  import ItemDetail from "./ItemDetail.svelte";
  import ObservedAge from "./ObservedAge.svelte";
  import StorageUsage from "./StorageUsage.svelte";
  import OverviewGroup from "./OverviewGroup.svelte";
  import OverviewHeader from "./OverviewHeader.svelte";
  import OverviewRow from "./OverviewRow.svelte";
  import ReadIssue from "./ReadIssue.svelte";
  import type {
    AppApi,
    DiskVolumeView,
    DoctorStatus,
    RamVolumeView,
    ScratchProjectView,
  } from "./types";

  let { api, visit }: { api: AppApi; visit: number } = $props();
  const storage = observation(() => api.storageOverview());

  type Selected =
    | { kind: "volume"; value: DiskVolumeView }
    | { kind: "ram"; value: RamVolumeView }
    | { kind: "scratch"; value: ScratchProjectView }
    | { kind: "doctor" };
  const selection = itemSelection<Selected>();

  let doctor = $state.raw<DoctorStatus | null>(null);
  let measuring = $state(false);
  let measured = $state.raw<Array<ScratchProjectView> | null>(null);
  let sizeError = $state<string | null>(null);
  let now = $state(Date.now());
  let refresh = 0;

  let volumes = $derived(storage.data?.volumes ?? []);
  let ramVolumes = $derived(storage.data?.ram_volumes ?? []);
  let scratch = $derived(measured ?? storage.data?.scratch ?? []);
  let housekeeping = $derived(storage.data?.housekeeping ?? null);
  let housekeepingRun = $derived(housekeeping?.last_run ?? null);
  let housekeepingFailure = $derived(
    housekeeping?.error ?? housekeepingRun?.error ?? null,
  );
  let primary = $derived(volumes.length ? volumes : ramVolumes);
  let totalFree = $derived(
    primary.reduce((sum, volume) => sum + (volume.free_bytes ?? 0), 0),
  );
  let hasFree = $derived(primary.some((volume) => volume.free_bytes !== null));
  let loading = $derived(storage.reading && !storage.data);
  let findings = $derived(doctor?.observation?.findings ?? 0);
  let worst = $derived.by(() => {
    const candidates = [...volumes, ...ramVolumes].map((volume) => ({
      name: volume.name,
      ...capacityState(volume),
    }));
    return candidates.reduce<(typeof candidates)[number] | null>(
      (current, next) =>
        next.priority > (current?.priority ?? 0) ? next : current,
      null,
    );
  });

  let diagnostics = $derived([
    ...(storage.error ? [storage.error] : []),
    ...(doctor?.error ? [`Doctor: ${doctor.error}`] : []),
    ...(sizeError ? [`Scratch sizes: ${sizeError}`] : []),
  ]);
  let issue = $derived(
    storage.error
      ? "Storage could not be read"
      : doctor?.error
        ? "Doctor unavailable"
        : "Scratch sizes unavailable",
  );
  let selected = $derived.by(() => {
    const item = selection.item;
    if (!item || item.kind === "doctor") {
      return item;
    }
    if (item.kind === "volume") {
      return {
        ...item,
        value: volumes.find((v) => v.name === item.value.name) ?? item.value,
      };
    }
    if (item.kind === "ram") {
      return {
        ...item,
        value: ramVolumes.find((v) => v.name === item.value.name) ?? item.value,
      };
    }
    return {
      ...item,
      value:
        scratch.find((row) => scratchKey(row) === scratchKey(item.value)) ??
        item.value,
    };
  });

  function scratchKey(item: ScratchProjectView) {
    return JSON.stringify([item.volume, item.namespace, item.project]);
  }

  function capacityState(volume: DiskVolumeView | RamVolumeView) {
    if (volume.presence === "mismatch") {
      return { label: "Mount mismatch", tone: "danger" as const, priority: 5 };
    }
    if (volume.presence === "absent") {
      if ("source" in volume) {
        return { label: "Detached", tone: "neutral" as const, priority: 0 };
      }
      return { label: "Absent", tone: "warning" as const, priority: 3 };
    }
    const free = volume.free_bytes;
    if (free === null) {
      return {
        label: "Space unavailable",
        tone: "warning" as const,
        priority: 1,
      };
    }
    if (
      "floor_bytes" in volume &&
      volume.floor_bytes > 0 &&
      free <= volume.floor_bytes
    ) {
      return { label: "Below floor", tone: "danger" as const, priority: 4 };
    }
    if (volume.reserve_bytes > 0 && free <= volume.reserve_bytes) {
      return { label: "Below reserve", tone: "warning" as const, priority: 2 };
    }
    return {
      label: "source" in volume ? "Attached" : "Healthy",
      tone: "success" as const,
      priority: 0,
    };
  }

  async function readDoctor(request: number) {
    try {
      const next = await api.doctorStatus();
      if (request === refresh) {
        doctor = next;
      }
    } catch (error) {
      if (request === refresh) {
        doctor = {
          observation: doctor?.observation ?? null,
          error: describeError(error),
        };
      }
    }
  }

  async function readStorage() {
    const request = ++refresh;
    measuring = false;
    void readDoctor(request);
    await storage.read();
    if (request !== refresh || storage.error) {
      return;
    }
    now = Date.now();
    measured = null;
    sizeError = null;
    measuring =
      storage.data?.scratch.some((row) => row.unmeasured_roots > 0) ?? false;
    if (!measuring) {
      return;
    }
    try {
      const sizes = await api.storageScratchSizes();
      if (request === refresh) {
        measured = sizes;
      }
    } catch (error) {
      if (request === refresh) {
        sizeError = describeError(error);
      }
    } finally {
      if (request === refresh) {
        measuring = false;
      }
    }
  }

  $effect(() => {
    void visit;
    untrack(() => void readStorage());
  });

  onMount(() => {
    const clock = setInterval(() => (now = Date.now()), 1000);
    return () => {
      clearInterval(clock);
      refresh += 1;
    };
  });

  function scratchState(item: ScratchProjectView) {
    if (item.unavailable) {
      return { label: "Unavailable", tone: "warning" as const };
    }
    if (item.fallback) {
      return { label: "Fallback", tone: "warning" as const };
    }
    if (item.unmeasured_roots) {
      return {
        label: measuring ? "Measuring" : "Partial size",
        tone: measuring ? ("pending" as const) : ("warning" as const),
      };
    }
    return undefined;
  }

  function volumeFree(bytes: number | null) {
    if (bytes === null) {
      return "—";
    }
    const gib = bytes / 1024 ** 3;
    return `${gib.toFixed(gib >= 10 || Number.isInteger(gib) ? 0 : 1)} GiB free`;
  }

  function scratchValue(item: ScratchProjectView) {
    if (
      item.unavailable ||
      (item.unmeasured_roots === item.roots &&
        item.bytes === 0 &&
        item.roots > 0)
    ) {
      return "—";
    }
    return `${item.unmeasured_roots ? "≥ " : ""}${formatBytes(item.bytes)}`;
  }
</script>

<OverviewHeader
  title="Storage"
  at={storage.at}
  {now}
  reading={storage.reading}
  stale={!!storage.error && !!storage.data}
  retry={diagnostics.length > 0}
  onRefresh={() => void readStorage()}
/>
{#if diagnostics.length}
  <ReadIssue
    title={issue}
    {diagnostics}
    reading={storage.reading}
    onRetry={() => void readStorage()}
  />
{/if}
{#if housekeepingFailure}
  <div class="read-issue housekeeping-failure" role="alert">
    <div class="issue-heading">
      <StatusIndicator status="danger" label="Housekeeping failed" />
      {#if housekeepingRun}
        <span class="muted">
          <ObservedAge at={housekeepingRun.finished_unix_ms} {now} />
          {#if housekeepingRun.reclaimed_entries > 0}
            · Reclaimed <span class="tabular"
              >{formatBytes(housekeepingRun.reclaimed_bytes)}</span
            >
          {/if}
        </span>
      {/if}
    </div>
    <p class="housekeeping-error">{housekeepingFailure}</p>
  </div>
{/if}

{#if hasFree || worst || findings > 0}
  <div class="overview-summary">
    {#if hasFree}<strong class="tabular">
        {formatBytes(totalFree)} free
      </strong>{/if}
    {#if worst}<StatusIndicator
        size="sm"
        status={worst.tone}
        label={`${worst.name} · ${worst.label}`}
      />{/if}
    {#if findings > 0}
      <div class="summary-end">
        <Button
          variant="ghost"
          size="sm"
          onClick={(event) => {
            if (event.currentTarget instanceof HTMLButtonElement) {
              selection.open({ kind: "doctor" }, event.currentTarget);
            }
          }}
        >
          <StatusIndicator
            size="sm"
            status="warning"
            label={countLabel(findings, "doctor finding")}
          />
        </Button>
      </div>
    {/if}
  </div>
{/if}

{#if loading || storage.data}
  <OverviewGroup
    title="Volumes"
    count={volumes.length}
    {loading}
    empty={volumes.length
      ? undefined
      : ramVolumes.length
        ? "No disk volumes registered"
        : "No volumes registered"}
  >
    <ul class="overview-list">
      {#each volumes as volume (volume.name)}
        <OverviewRow
          itemKey={`volume:${volume.name}`}
          name={volume.name}
          context={volume.availability === "permanent"
            ? "Permanent disk"
            : "Ephemeral disk"}
          icon={diskIcon}
          status={capacityState(volume)}
          value={volumeFree(volume.free_bytes)}
          selected={selection.key === `volume:${volume.name}`}
          onSelect={(trigger) =>
            selection.open({ kind: "volume", value: volume }, trigger)}
        />
      {/each}
    </ul>
  </OverviewGroup>
  <OverviewGroup
    title="Scratch"
    count={scratch.length}
    {loading}
    empty={!scratch.length ? "No project scratch recorded" : undefined}
  >
    <ul class="overview-list">
      {#each scratch as item (scratchKey(item))}
        <OverviewRow
          itemKey={scratchKey(item)}
          name={item.project}
          context={item.fallback
            ? `Internal fallback for ${item.volume}`
            : item.volume}
          icon="inbox"
          status={scratchState(item)}
          value={scratchValue(item)}
          selected={selection.key === scratchKey(item)}
          onSelect={(trigger) =>
            selection.open({ kind: "scratch", value: item }, trigger)}
        />
      {/each}
    </ul>
  </OverviewGroup>
  {#if ramVolumes.length}
    <OverviewGroup title="RAM volume" count={ramVolumes.length}>
      <ul class="overview-list">
        {#each ramVolumes as ram (ram.name)}
          <OverviewRow
            itemKey={`ram:${ram.name}`}
            name={ram.name}
            context={ram.source === "managed" ? "Managed RAM disk" : "tmpfs"}
            icon={diskIcon}
            status={capacityState(ram)}
            value={volumeFree(ram.free_bytes)}
            selected={selection.key === `ram:${ram.name}`}
            onSelect={(trigger) =>
              selection.open({ kind: "ram", value: ram }, trigger)}
          />
        {/each}
      </ul>
    </OverviewGroup>
  {/if}
{/if}
{#if storage.data && !housekeepingFailure}
  <p class="muted housekeeping-line">
    {#if housekeepingRun}
      Housekeeping · <ObservedAge at={housekeepingRun.finished_unix_ms} {now} /> ·
      Reclaimed <span class="tabular"
        >{formatBytes(housekeepingRun.reclaimed_bytes)}</span
      >
      {#if housekeepingRun.reclaimed_entries > 0}
        ({countLabel(housekeepingRun.reclaimed_entries, "entry", "entries")})
      {/if}
      {#if housekeepingRun.straggler_count || housekeepingRun.straggler_pending_count}
        · {countLabel(housekeepingRun.straggler_count ?? 0, "straggler")} (<span
          class="tabular"
          >{#if housekeepingRun.straggler_bytes_approximate}at least{" "}{/if}{formatBytes(housekeepingRun.straggler_bytes ?? 0)}</span
        >{#if housekeepingRun.straggler_pending_count}
          {" · "}{countLabel(housekeepingRun.straggler_pending_count, "unfinished walk", "unfinished walks")}{/if}{#if housekeepingRun.straggler_mode === "report"}
          {" · report-only"}{/if})
      {/if}
      {#if !housekeepingRun.complete}
        · Paused at time limit
      {/if}
    {:else}
      Housekeeping · Not yet run
    {/if}
  </p>
{/if}

{#snippet capacity(
  free: number,
  reserve: number,
  floor: number,
  tone: "success" | "warning" | "danger" | "neutral",
)}
  {@const maximum = Math.max(1, free, reserve, floor)}
  <div class="capacity">
    <strong class="tabular">{formatBytes(free)} free</strong>
    <div class="capacity-scale">
      <Meter
        value={free}
        min={0}
        max={maximum}
        {tone}
        size="sm"
        ariaLabel={`Free space, ${formatBytes(free)} on a scale to ${formatBytes(maximum)}`}
      />
      {#if floor > 0}<span
          class="floor-marker"
          style:left={`${(floor / maximum) * 100}%`}
        ></span>{/if}
      {#if reserve > 0}<span
          class="reserve-marker"
          style:left={`${(reserve / maximum) * 100}%`}
        ></span>{/if}
    </div>
    <div class="capacity-labels">
      {#if floor > 0}<span class="floor-label">
          Floor {formatBytes(floor)}
        </span>{/if}
      {#if reserve > 0}<span class="reserve-label">
          Reserve {formatBytes(reserve)}
        </span>{/if}
    </div>
  </div>
{/snippet}

<ItemDetail
  title={selected?.kind === "scratch"
    ? selected.value.project
    : selected?.kind === "volume" || selected?.kind === "ram"
      ? selected.value.name
      : "Doctor"}
  open={selected !== null}
  focusClose={selected?.kind === "volume" || selected?.kind === "ram"}
  onClose={() => void selection.close()}
>
  {#if selected?.kind === "volume" || selected?.kind === "ram"}
    {@const volume = selected.value}
    {@const state = capacityState(volume)}
    <StatusIndicator status={state.tone} label={state.label} />
    {#if volume.free_bytes !== null}
      {@render capacity(
        volume.free_bytes,
        volume.reserve_bytes,
        "floor_bytes" in volume ? volume.floor_bytes : 0,
        state.tone,
      )}
    {/if}
    <StorageUsage
      measurement={storage.data?.usage.volumes.find((entry) => entry.name === volume.name)}
      error={storage.data?.usage.error ?? null}
      {now}
    />
    <dl class="detail-facts">
      <DetailFact label="Mount" value={volume.mount} />
      {#if "durability" in volume}
        <DetailFact
          label="Availability"
          value={volume.availability === "permanent"
            ? "Permanent"
            : "Ephemeral"}
        />
        <DetailFact
          label="Durability"
          value={volume.durability === "kept" ? "Kept" : "Expendable"}
        />
        {#if volume.free_bytes === null}<DetailFact
            label="Floor"
            value={formatBytes(volume.floor_bytes)}
          />{/if}
      {:else}
        <DetailFact
          label="Source"
          value={volume.source === "managed" ? "Managed RAM disk" : "tmpfs"}
        />
        <DetailFact label="Size" value={formatBytes(volume.size_bytes)} />
        {#if volume.used_bytes !== null}<DetailFact
            label="Used"
            value={formatBytes(volume.used_bytes)}
          />{/if}
      {/if}
      {#if volume.free_bytes === null}<DetailFact
          label="Reserve"
          value={formatBytes(volume.reserve_bytes)}
        />{/if}
    </dl>
  {:else if selected?.kind === "scratch"}
    {@const item = selected.value}
    <dl class="detail-facts">
      <DetailFact label="Volume" value={item.volume} />
      <DetailFact
        label="Placement"
        value={item.fallback
          ? "Internal fallback"
          : item.unavailable
            ? "Unavailable"
            : "On volume"}
      />
      <DetailFact label="Space used" value={scratchValue(item)} />
      <DetailFact label="Roots" value={String(item.roots)} />
      {#if item.unmeasured_roots}<DetailFact
          label="Unmeasured roots"
          value={String(item.unmeasured_roots)}
        />{/if}
      {#if item.unavailable}<DetailFact
          label="Diagnosis"
          value={item.unavailable}
        />{/if}
    </dl>
  {:else if selected?.kind === "doctor" && doctor?.observation}
    <p class="muted">
      Checked {new Date(
        doctor.observation.observed_at_unix_ms,
      ).toLocaleString()}{doctor.error ? " · Stale" : ""}
    </p>
    <dl class="detail-facts">
      {#each doctor.observation.items as item (`${item.kind}:${item.target}:${item.summary}`)}
        <DetailFact
          label={item.target}
          value={item.detail ? `${item.summary}\n${item.detail}` : item.summary}
        />
      {/each}
    </dl>
  {/if}
</ItemDetail>

<style>
  .capacity {
    margin-top: 12px;
    padding: 12px;
    border-radius: var(--poodle-radius-surface);
    background: var(--poodle-color-background-canvas);
  }
  .capacity-scale {
    position: relative;
    margin: 10px 0 8px;
  }
  .floor-marker,
  .reserve-marker {
    position: absolute;
    inset-block: -2px;
    border-inline-start: 2px solid;
  }
  .floor-marker {
    color: var(--poodle-color-status-danger);
  }
  .reserve-marker {
    color: var(--poodle-color-status-warning);
  }
  .capacity-labels {
    color: var(--poodle-color-text-secondary);
    display: flex;
    flex-wrap: wrap;
    justify-content: space-between;
    gap: 6px;
    font-size: 12px;
  }
  .housekeeping-line {
    font-size: 12px;
  }
  .housekeeping-failure {
    margin-bottom: 14px;
  }
  .housekeeping-error {
    margin: 6px 0 0;
    font-size: 13px;
    color: var(--poodle-color-text-primary);
    overflow-wrap: anywhere;
  }
</style>
