<script lang="ts">
  import { onMount, untrack } from "svelte";
  import {
    Button,
    Meter,
    StatusIndicator,
    ToastStack,
  } from "@inflatable-cookie/poodle-svelte";
  import type { ToastItem } from "@inflatable-cookie/poodle-svelte";
  import { diskIcon } from "./icons";
  import { countLabel, describeError, formatBytes } from "./format";
  import { observation } from "./observation.svelte";
  import { itemSelection } from "./selection.svelte";
  import DetailFact from "./DetailFact.svelte";
  import ItemDetail from "./ItemDetail.svelte";
  import ObservedAge from "./ObservedAge.svelte";
  import StorageCleanupPreview from "./StorageCleanupPreview.svelte";
  import StorageRoots from "./StorageRoots.svelte";
  import StorageUsage from "./StorageUsage.svelte";
  import OverviewGroup from "./OverviewGroup.svelte";
  import OverviewHeader from "./OverviewHeader.svelte";
  import OverviewRow from "./OverviewRow.svelte";
  import ReadIssue from "./ReadIssue.svelte";
  import type {
    AppApi,
    AreaStatus,
    DiskVolumeView,
    DoctorStatus,
    RamVolumeView,
    StorageArea,
  } from "./types";

  let { api, visit }: { api: AppApi; visit: number } = $props();
  const storage = observation(() => api.storageOverview());
  const areas = observation(() => api.storageAreas(false));
  const preview = observation(() => api.storageCleanupPreview());
  const previewLifetime = 60_000;

  type Selected =
    | { kind: "volume"; value: DiskVolumeView }
    | { kind: "ram"; value: RamVolumeView }
    | { kind: "area"; value: StorageArea }
    | { kind: "doctor" }
    | { kind: "preview" };
  const selection = itemSelection<Selected>();

  let doctor = $state.raw<DoctorStatus | null>(null);
  let measuring = $state(false);
  let measured = $state.raw<Array<StorageArea> | null>(null);
  let sizeError = $state<string | null>(null);
  let now = $state(Date.now());
  let refresh = $state(0);
  let previewRefresh = $state(-1);
  let copyResult = $state.raw<ToastItem | null>(null);
  let copyTimer: ReturnType<typeof setTimeout> | undefined;
  let copyRequest = 0;

  let volumes = $derived(storage.data?.volumes ?? []);
  let ramVolumes = $derived(storage.data?.ram_volumes ?? []);
  let observedAreas = $derived(measured ?? areas.data ?? []);
  let declared = $derived(observedAreas.filter((area) => !area.scratch));
  let scratch = $derived(
    observedAreas.filter((area) => area.scratch).sort((left, right) =>
      right.status.bytes - left.status.bytes ||
      left.status.name.localeCompare(right.status.name) ||
      left.status.volume.localeCompare(right.status.volume)
    ),
  );
  let previewFresh = $derived(
    preview.at !== null && previewRefresh === refresh && !preview.reading &&
    !preview.error && now - preview.at < previewLifetime,
  );
  let pruneSummary = $derived.by(() => {
    if (!previewFresh || !preview.data || preview.data.prune.some((pass) => pass.state === "failed")) {
      return 0;
    }
    return preview.data.prune.reduce(
      (bytes, pass) => bytes + (pass.state === "ready" ? pass.report.freed_bytes : 0),
      0,
    );
  });
  let nothingToReclaim = $derived.by(() => {
    const result = preview.data;
    if (!result || !previewFresh || result.housekeeping.state !== "ready") {
      return false;
    }
    const report = result.housekeeping.report;
    return report.complete && !report.straggler_scan_incomplete &&
      report.reclaimed_entries === 0 &&
      !report.stragglers.some((entry) => entry.action === "would_delete" || entry.action === "pending") &&
      result.prune.every((pass) => pass.state === "skipped" ||
        (pass.state === "ready" && pass.report.evicted.length === 0));
  });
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
  let loadingAreas = $derived(areas.reading && !areas.data);
  let reading = $derived(storage.reading || areas.reading);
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
    ...(areas.error ? [`Areas and scratch: ${areas.error}`] : []),
    ...(doctor?.error ? [`Doctor: ${doctor.error}`] : []),
    ...(sizeError ? [`Root sizes: ${sizeError}`] : []),
  ]);
  let issue = $derived(
    storage.error
      ? "Storage could not be read"
      : areas.error
        ? "Areas and scratch unavailable"
        : doctor?.error
          ? "Doctor unavailable"
          : "Root sizes unavailable",
  );
  let selected = $derived.by(() => {
    const item = selection.item;
    if (!item || item.kind === "doctor" || item.kind === "preview") {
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
      value: observedAreas.find((row) => areaKey(row) === areaKey(item.value)) ?? item.value,
    };
  });

  function areaKey(area: StorageArea) {
    const { volume, namespace, name } = area.status;
    return JSON.stringify([volume, namespace, name]);
  }

  function areaName(area: StorageArea) {
    return area.scratch ? area.status.name : `${area.status.namespace}/${area.status.name}`;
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

  function readStorage() {
    const request = ++refresh;
    measuring = false;
    void readDoctor(request);
    void storage.read();
    void readAreas(request);
  }

  async function readAreas(request: number) {
    await areas.read();
    if (request !== refresh || areas.error) {
      return;
    }
    now = Date.now();
    measured = null;
    sizeError = null;
    measuring = areas.data?.some(({ status }) => status.unmeasured_roots > 0) ?? false;
    if (!measuring) {
      return;
    }
    try {
      const sizes = await api.storageAreas(true);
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

  async function readPreview() {
    if (preview.reading && previewRefresh === refresh) {
      return;
    }
    previewRefresh = refresh;
    await preview.read();
    now = Date.now();
  }

  function clearCopy() {
    copyRequest += 1;
    clearTimeout(copyTimer);
    copyResult = null;
  }

  async function copyPath(path: string) {
    clearCopy();
    const request = copyRequest;
    let result: ToastItem = { id: String(request), title: "Path copied", tone: "success" };
    try {
      await navigator.clipboard.writeText(path);
    } catch (error) {
      result = { ...result, title: "Could not copy path", tone: "danger", message: describeError(error) };
    }
    if (request !== copyRequest) {
      return;
    }
    copyResult = result;
    copyTimer = setTimeout(clearCopy, 3500);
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
      clearCopy();
    };
  });

  function areaState(item: AreaStatus, isScratch: boolean) {
    if (item.unavailable) {
      return { label: "Unavailable", tone: "warning" as const };
    }
    if (item.fallback) {
      return { label: "Fallback", tone: "warning" as const };
    }
    if (item.soft_cap_bytes !== undefined && item.bytes > item.soft_cap_bytes) {
      return { label: "Over soft cap", tone: "warning" as const };
    }
    if (isScratch && item.unmeasured_roots) {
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

  function areaValue(item: AreaStatus) {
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
  {reading}
  stale={!!((storage.error && storage.data) || (areas.error && areas.data))}
  retry={diagnostics.length > 0}
  onRefresh={() => void readStorage()}
/>
{#if diagnostics.length}
  <ReadIssue
    title={issue}
    {diagnostics}
    {reading}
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

{#if hasFree || worst || findings > 0 || volumes.length || ramVolumes.length}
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
    {/if}
    {#if pruneSummary > 0}
      <span class="tabular">≈ {formatBytes(pruneSummary)} reclaimable by prune</span>
    {/if}
    {#if volumes.length || ramVolumes.length}
      <div class="summary-end">
        <Button
          variant={worst?.priority === 2 || worst?.priority === 4 ? "secondary" : "ghost"}
          size="sm"
          disabled={reading}
          aria-haspopup="dialog"
          onClick={(event) => {
            if (event.currentTarget instanceof HTMLButtonElement) {
              selection.open({ kind: "preview" }, event.currentTarget);
              void readPreview();
            }
          }}
        >
          Preview cleanup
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
{/if}
{#if loadingAreas || areas.data || areas.error}
  {@render areaGroup("Areas", declared, "No areas declared")}
  {@render areaGroup("Scratch", scratch, "No project scratch recorded")}
{/if}
{#if storage.data}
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

{#snippet areaGroup(title: string, rows: Array<StorageArea>, empty: string)}
  <OverviewGroup
    {title}
    count={areas.data ? rows.length : undefined}
    loading={loadingAreas}
    empty={rows.length ? undefined : areas.error && !areas.data ? "Could not read" : empty}
  >
    <ul class="overview-list">
      {#each rows as row (areaKey(row))}
        {@const item = row.status}
        <OverviewRow
          itemKey={areaKey(row)}
          name={areaName(row)}
          context={item.fallback
            ? `Internal fallback for ${item.volume}`
            : row.scratch ? item.volume : `${item.volume} · ${item.folder}`}
          icon={row.scratch ? "inbox" : "folder"}
          status={areaState(item, row.scratch)}
          value={areaValue(item)}
          selected={selection.key === areaKey(row)}
          onSelect={(trigger) => selection.open({ kind: "area", value: row }, trigger)}
        />
      {/each}
    </ul>
  </OverviewGroup>
{/snippet}

{#snippet copyButton(path: string, label: string)}
  <Button size="sm" variant="ghost" ariaLabel={`Copy ${label} path`} onClick={() => void copyPath(path)}>
    Copy path
  </Button>
{/snippet}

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
  title={selected?.kind === "area"
    ? areaName(selected.value)
    : selected?.kind === "volume" || selected?.kind === "ram"
      ? selected.value.name
      : selected?.kind === "preview"
        ? nothingToReclaim ? "Nothing to reclaim" : "Cleanup preview"
        : "Doctor"}
  open={selected !== null}
  focusClose={selected !== null && selected.kind !== "doctor"}
  scrollBody={selected?.kind === "area" || selected?.kind === "preview"}
  onClose={() => {
    clearCopy();
    void selection.close();
  }}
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
      <DetailFact label="Mount">
        <div class="path-fact">
          <span>{volume.mount}</span>
          {@render copyButton(volume.mount, "mount")}
        </div>
      </DetailFact>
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
  {:else if selected?.kind === "area"}
    {@const area = selected.value}
    {@const item = area.status}
    {@const state = areaState(item, area.scratch)}
    {#if state}<StatusIndicator status={state.tone} label={state.label} />{/if}
    <dl class="detail-facts">
      <DetailFact label="Volume" value={item.volume} />
      <DetailFact label="Folder">
        <div class="path-fact">
          <span>{item.fallback ? item.location : item.folder}</span>
          {#if item.location}{@render copyButton(item.location, "folder")}{/if}
        </div>
      </DetailFact>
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
      <StorageRoots roots={area.roots} {now} {measuring} onCopy={(path) => void copyPath(path)} />
      {#if area.scratch && area.roots.length}
        <p class="muted scratch-hint">Finish a root with <code>barge scratch done &lt;path|id&gt;</code>.</p>
      {/if}
    {/if}
  {:else if selected?.kind === "preview"}
    <StorageCleanupPreview
      preview={preview.data}
      error={preview.error}
      reading={preview.reading}
      at={preview.at}
      {now}
      fresh={previewFresh}
      onRetry={() => void readPreview()}
    />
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
  {#if copyResult}
    <div class="copy-toast" role="status">
      <ToastStack items={[copyResult]} size="sm" onDismiss={clearCopy} />
    </div>
  {/if}
</ItemDetail>

<style>
  .path-fact {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    justify-content: flex-end;
    gap: 4px 8px;
  }
  .path-fact span {
    min-width: 0;
  }
  .copy-toast {
    position: sticky;
    bottom: 0;
    margin-block-start: 8px;
  }
  .scratch-hint {
    font-size: 12px;
  }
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
  :global(.read-issue) + .housekeeping-failure {
    margin-top: 8px;
  }
  .housekeeping-error {
    margin: 6px 0 0;
    font-size: 13px;
    color: var(--poodle-color-text-primary);
    overflow-wrap: anywhere;
  }
</style>
