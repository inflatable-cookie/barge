<script lang="ts">
  import { onMount } from "svelte";
  import DoctorStatusView from "./DoctorStatus.svelte";
  import {
    Button,
    Callout,
    EmptyState,
    Meter,
    Pill,
    StatusIndicator,
    TimeAgo,
  } from "@inflatable-cookie/poodle-svelte";
  import { formatBytes } from "./format";
  import type {
    AppApi,
    DiskVolumeView,
    DoctorStatus,
    RamVolumeView,
    StorageOverview,
  } from "./types";

  let { api }: { api: AppApi } = $props();

  let overview = $state<StorageOverview>({ volumes: [], ram_volumes: [], scratch: [] });
  let doctor = $state<DoctorStatus | null>(null);
  let storageError = $state("");
  let observedAt = $state<number | null>(null);
  let loading = $state(true);
  let reading = $state(false);
  let readEpoch = 0;

  /** Tauri rejects with a string; a browser or test rejects with an Error. */
  function describe(reason: unknown) {
    return reason instanceof Error ? reason.message : String(reason);
  }

  function volumeTone(volume: DiskVolumeView): "success" | "warning" | "danger" | "neutral" {
    if (volume.presence === "mismatch") {return "danger";}
    if (volume.presence === "absent") {return "warning";}
    const free = volume.free_bytes ?? 0;
    if (volume.floor_bytes > 0 && free <= volume.floor_bytes) {return "danger";}
    if (volume.reserve_bytes > 0 && free <= volume.reserve_bytes) {return "warning";}
    return "success";
  }

  function volumeStatusLabel(volume: DiskVolumeView): string {
    if (volume.presence === "absent") {return "Absent";}
    if (volume.presence === "mismatch") {return "Different volume at mount";}
    const free = volume.free_bytes ?? 0;
    if (volume.floor_bytes > 0 && free <= volume.floor_bytes) {return "Below floor";}
    if (volume.reserve_bytes > 0 && free <= volume.reserve_bytes) {return "Below reserve";}
    return "Present";
  }

  function ramStatus(ram: RamVolumeView) {
    if (ram.presence === "present") {return { label: "Attached", tone: "success" as const };}
    if (ram.presence === "mismatch") {return { label: "Mismatch", tone: "danger" as const };}
    return { label: "Detached", tone: "neutral" as const };
  }

  function ramUsageTone(ram: RamVolumeView): "success" | "warning" | "danger" {
    if (ram.free_bytes !== null && ram.reserve_bytes > 0 && ram.free_bytes <= ram.reserve_bytes) {
      return "warning";
    }
    return "success";
  }

  /**
   * Reads storage on open, and when the operator asks for a refresh. It is
   * never polled (app.md, Architecture): a poll only ever covers machine state.
   */
  async function readStorage() {
    const epoch = (readEpoch += 1);
    reading = true;
    try {
      const nextOverview = await api.storageOverview();
      if (epoch !== readEpoch) {return;}
      overview = nextOverview;
      observedAt = Date.now();
      storageError = "";
      loading = false;
      try {
        const nextDoctor = await api.doctorStatus();
        if (epoch !== readEpoch) {return;}
        doctor = nextDoctor;
      } catch (error) {
        if (epoch !== readEpoch) {return;}
        doctor = { observation: doctor?.observation ?? null, error: describe(error) };
      }
    } catch (error) {
      if (epoch !== readEpoch) {return;}
      // Keep the last observation and say when it was, rather than implying the
      // volumes are current.
      storageError = `Could not read storage: ${describe(error)}`;
    } finally {
      if (epoch === readEpoch) {
        loading = false;
        reading = false;
      }
    }
  }

  onMount(() => {
    void readStorage();
  });
</script>

<div class="heading">
  <h1>Storage</h1>
  <Button variant="ghost" size="sm" disabled={reading} onClick={() => void readStorage()}>
    {reading ? "Refreshing…" : "Refresh"}
  </Button>
</div>

{#if loading}
  <p class="muted">Checking storage…</p>
{:else}
  {#if storageError}
    <Callout
      tone="danger"
      announceMode="assertive"
      title="Storage could not be read"
      message={storageError}
    />
  {/if}

  {#if observedAt !== null}
    <p class="observed">
      Last read <TimeAgo datetime={observedAt} live={false} />{#if storageError} · showing an earlier observation{/if}
    </p>

    <section class="area-section" aria-label="Volumes">
      <h2 class="section-label">Volumes</h2>
      {#if overview.volumes.length === 0}
        <EmptyState
          title="No volumes registered"
          message="Register a volume with Barge to see free space against its reserve and floor."
        />
      {:else}
        <ul class="data-list">
          {#each overview.volumes as volume (volume.name)}
            {@const tone = volumeTone(volume)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{volume.name}</strong>
                  <StatusIndicator status={tone} label={volumeStatusLabel(volume)} />
                </div>
                <p class="muted mono">{volume.mount}</p>
                <div class="threshold-line">
                  <span class="tabular">
                    {#if volume.presence === "present" && volume.free_bytes !== null}
                      {formatBytes(volume.free_bytes)} free
                    {:else}
                      Space unavailable
                    {/if}
                  </span>
                  <span class="muted tabular">Reserve {formatBytes(volume.reserve_bytes)}</span>
                  <span class="muted tabular">Floor {formatBytes(volume.floor_bytes)}</span>
                </div>
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </section>

    <section class="area-section" aria-label="RAM volume">
      <h2 class="section-label">RAM volume</h2>
      {#if overview.ram_volumes.length === 0}
        <p class="muted">No RAM volume configured.</p>
      {:else}
        <ul class="data-list">
          {#each overview.ram_volumes as ram (ram.name)}
            {@const state = ramStatus(ram)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{ram.name}</strong>
                  <StatusIndicator status={state.tone} label={state.label} />
                  <Pill size="sm" tone="neutral">{ram.source === "managed" ? "Managed" : "tmpfs"}</Pill>
                </div>
                <div class="threshold-line">
                  <span class="tabular">Size {formatBytes(ram.size_bytes)}</span>
                  {#if ram.used_bytes !== null && ram.free_bytes !== null}
                    <span class="tabular">{formatBytes(ram.used_bytes)} used</span>
                    <span class="muted tabular">{formatBytes(ram.free_bytes)} free</span>
                  {:else}
                    <span class="muted">Not attached</span>
                  {/if}
                  <span class="muted tabular">Reserve {formatBytes(ram.reserve_bytes)}</span>
                </div>
                {#if ram.used_bytes !== null && ram.size_bytes > 0}
                  <div class="ram-meter">
                    <Meter
                      value={ram.used_bytes}
                      min={0}
                      max={ram.size_bytes}
                      tone={ramUsageTone(ram)}
                      size="sm"
                      ariaLabel={`${ram.name} usage`}
                    />
                  </div>
                {/if}
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </section>

    <section class="area-section" aria-label="Scratch by project">
      <h2 class="section-label">Scratch</h2>
      {#if overview.scratch.length === 0}
        <p class="muted">No project scratch recorded.</p>
      {:else}
        <ul class="data-list">
          {#each overview.scratch as item (`${item.volume}:${item.project}`)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{item.project}</strong>
                  <Pill size="sm" tone="neutral">{item.volume}</Pill>
                  {#if item.fallback}
                    <Pill size="sm" tone="warning">Fallback</Pill>
                  {/if}
                </div>
                {#if item.unavailable}
                  <p class="muted">{item.unavailable}</p>
                {:else}
                  <p class="muted tabular">
                    {formatBytes(item.bytes)}{#if item.unmeasured_roots > 0}{" "}recorded · {item.unmeasured_roots} unmeasured{/if} · {item.roots} {item.roots === 1 ? "root" : "roots"}
                  </p>
                {/if}
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </section>
  {/if}

  <DoctorStatusView status={doctor} />
{/if}
