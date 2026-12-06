<script lang="ts">
  import { onMount } from "svelte";
  import { SvelteSet } from "svelte/reactivity";
  import {
    AlertDialog,
    Button,
    Callout,
    EmptyState,
    Pill,
    StatusIndicator,
    TimeAgo,
  } from "@inflatable-cookie/poodle-svelte";
  import { formatRemainingMs } from "./format";
  import type {
    AppApi,
    ContainerLeaseView,
    ServiceRunView,
    WorkSnapshot,
  } from "./types";

  let { api }: { api: AppApi } = $props();

  let snapshot = $state<WorkSnapshot>({
    runs: [],
    holds: [],
    services: [],
    service_errors: [],
    containers: [],
  });
  let loading = $state(true);
  let reading = $state(false);
  let observedAt = $state<number | null>(null);
  let loadError = $state("");
  let actionError = $state("");
  let copiedKey = $state<string | null>(null);
  let now = $state(Date.now());
  const busyKeys = new SvelteSet<string>();

  type PendingConfirm =
    | { kind: "stop-service"; service: ServiceRunView }
    | { kind: "release-container"; lease: ContainerLeaseView };
  let confirm = $state<PendingConfirm | null>(null);

  let readEpoch = 0;
  let copyTimer: ReturnType<typeof setTimeout> | undefined;

  function describe(reason: unknown) {
    return reason instanceof Error ? reason.message : String(reason);
  }

  function serviceTone(phase: ServiceRunView["phase"]): "success" | "pending" | "neutral" {
    if (phase === "running") {return "success";}
    if (phase === "starting" || phase === "stopping") {return "pending";}
    return "neutral";
  }

  function servicePhaseLabel(phase: ServiceRunView["phase"]): string {
    switch (phase) {
      case "starting":
        return "Starting";
      case "running":
        return "Running";
      case "stopping":
        return "Stopping";
      case "finished":
        return "Finished";
      default:
        return "Unknown";
    }
  }

  function leaseExpiryLabel(service: ServiceRunView, currentMs: number): string {
    if (service.lease_expired) {return "Lease expired";}
    const remaining =
      service.lease_remaining_ms ??
      Math.max(0, service.lease_until_unix_ms - currentMs);
    if (remaining <= 0) {return "Lease expired";}
    return `Lease ${formatRemainingMs(remaining)} left`;
  }

  function endedLabel(ended: "owner_ended" | "hold_released" | null): string {
    if (ended === "owner_ended") {return "Owner ended";}
    if (ended === "hold_released") {return "Hold released";}
    return "Active";
  }

  async function readWork() {
    const epoch = (readEpoch += 1);
    reading = true;
    try {
      const next = await api.workStatus();
      if (epoch !== readEpoch) {return;}
      snapshot = next;
      observedAt = Date.now();
      now = observedAt;
      loadError = "";
    } catch (error) {
      if (epoch !== readEpoch) {return;}
      loadError = `Could not read work: ${describe(error)}`;
    } finally {
      if (epoch === readEpoch) {
        loading = false;
        reading = false;
      }
    }
  }

  async function copyUrl(service: ServiceRunView) {
    const url = service.urls[0];
    if (!url) {return;}
    try {
      await navigator.clipboard.writeText(url);
      copiedKey = `${service.machine}:${service.id}`;
      clearTimeout(copyTimer);
      copyTimer = setTimeout(() => {
        copiedKey = null;
      }, 2000);
      actionError = "";
    } catch (error) {
      actionError = `Could not copy URL: ${describe(error)}`;
    }
  }

  async function renewService(service: ServiceRunView) {
    const key = `service:${service.machine}:${service.id}`;
    busyKeys.add(key);
    actionError = "";
    try {
      await api.renewService(service.machine, service.id);
      await readWork();
    } catch (error) {
      actionError = `Could not renew ${service.name} on ${service.machine}: ${describe(error)}`;
    } finally {
      busyKeys.delete(key);
    }
  }

  async function runConfirmed() {
    const pending = confirm;
    confirm = null;
    if (!pending) {return;}
    if (pending.kind === "stop-service") {
      const { service } = pending;
      const key = `service:${service.machine}:${service.id}`;
      busyKeys.add(key);
      actionError = "";
      try {
        await api.stopService(service.machine, service.id);
        await readWork();
      } catch (error) {
        actionError = `Could not stop ${service.name} on ${service.machine}: ${describe(error)}`;
      } finally {
        busyKeys.delete(key);
      }
    } else {
      const { lease } = pending;
      const key = `container:${lease.id}`;
      busyKeys.add(key);
      actionError = "";
      try {
        await api.releaseContainer(lease.id);
        await readWork();
      } catch (error) {
        actionError = `Could not release container lease ${lease.id}: ${describe(error)}`;
      } finally {
        busyKeys.delete(key);
      }
    }
  }

  onMount(() => {
    void readWork();
    const clock = setInterval(() => (now = Date.now()), 1000);
    return () => {
      clearInterval(clock);
      clearTimeout(copyTimer);
    };
  });
</script>

<div class="heading">
  <h1>Work</h1>
  <Button variant="ghost" size="sm" disabled={reading} onClick={() => void readWork()}>
    {reading ? "Refreshing…" : "Refresh"}
  </Button>
</div>

{#if loading}
  <p class="muted">Checking work…</p>
{:else}
  {#if loadError}
    <Callout
      tone="danger"
      announceMode="assertive"
      title="Work could not be read"
      message={loadError}
    />
  {/if}
  {#if actionError}
    <Callout
      tone="danger"
      announceMode="assertive"
      title="Work action failed"
      message={actionError}
    />
  {/if}

  {#if observedAt !== null}
    <p class="observed">
      Last read <TimeAgo datetime={observedAt} live={false} />{#if loadError} · showing an earlier observation{/if}
    </p>

    <section class="area-section" aria-label="Active remote runs">
      <h2 class="section-label">Remote runs</h2>
      {#if snapshot.holds.length > 0}
        <div class="holds-list">
          {#each snapshot.holds as hold (hold.machine)}
            <Callout
              tone="info"
              title={`${hold.machine} is held`}
              message={hold.reason ?? "New remote runs are paused on this machine."}
            />
          {/each}
        </div>
      {/if}
      {#if snapshot.runs.length === 0}
        <EmptyState
          title="No active remote runs"
          message="Remote runs placed through Barge appear here with their target machine."
        />
      {:else}
        <ul class="data-list">
          {#each snapshot.runs as run (run.id)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{run.repo}</strong>
                  <Pill size="sm" tone="neutral">{run.machine}</Pill>
                  <StatusIndicator
                    status={run.ended === null ? "success" : "warning"}
                    label={endedLabel(run.ended)}
                  />
                </div>
                <p class="muted mono">
                  {run.id} · slot {run.slot} · {run.owner}{#if run.cwd} · {run.cwd}{/if}
                </p>
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </section>

    <section class="area-section" aria-label="Service runs">
      <h2 class="section-label">Service runs</h2>
      {#if snapshot.service_errors.length > 0}
        <div class="holds-list">
          {#each snapshot.service_errors as sourceError (sourceError.machine)}
            <Callout
              tone="warning"
              title={`Could not list services on ${sourceError.machine}`}
              message={sourceError.error}
            />
          {/each}
        </div>
      {/if}
      {#if snapshot.services.length === 0}
        <EmptyState
          title="No service runs"
          message="Long-running services started on remote machines appear here with ports, lease expiry, and forward state."
        />
      {:else}
        <ul class="data-list">
          {#each snapshot.services as service (`${service.machine}:${service.id}`)}
            {@const key = `service:${service.machine}:${service.id}`}
            {@const isBusy = busyKeys.has(key)}
            {@const copied = copiedKey === `${service.machine}:${service.id}`}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{service.name}</strong>
                  <Pill size="sm" tone="neutral">{service.machine}</Pill>
                  <StatusIndicator
                    status={serviceTone(service.phase)}
                    label={servicePhaseLabel(service.phase)}
                  />
                  <Pill size="sm" tone={service.forwarded ? "success" : "neutral"}>
                    {service.forwarded ? "Forwarded" : "Not forwarded"}
                  </Pill>
                </div>
                <div class="threshold-line">
                  <span class="muted tabular">{leaseExpiryLabel(service, now)}</span>
                  {#if service.ports.length > 0}
                    <span class="muted mono">
                      {service.ports
                        .map((p) => (p.address ? `${p.name}:${p.port} (${p.address})` : `${p.name}:${p.port}`))
                        .join(" · ")}
                    </span>
                  {/if}
                </div>
                {#if service.urls.length > 0}
                  <p class="muted mono">{service.urls.join(" · ")}</p>
                {/if}
              </div>
              <div class="row-actions">
                {#if service.urls.length > 0}
                  <Button
                    variant="secondary"
                    size="sm"
                    disabled={isBusy}
                    onClick={() => void copyUrl(service)}
                  >
                    {copied ? "Copied" : "Copy URL"}
                  </Button>
                {/if}
                <Button
                  variant="secondary"
                  size="sm"
                  disabled={isBusy || service.phase === "finished"}
                  onClick={() => void renewService(service)}
                >
                  Renew
                </Button>
                <Button
                  variant="ghost"
                  tone="danger"
                  size="sm"
                  disabled={isBusy || service.phase === "finished"}
                  onClick={() => (confirm = { kind: "stop-service", service })}
                >
                  Stop
                </Button>
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </section>

    <section class="area-section" aria-label="Container leases">
      <h2 class="section-label">Container leases</h2>
      {#if snapshot.containers.length === 0}
        <EmptyState
          title="No container leases"
          message="Active container reservations appear here so you can inspect or release them."
        />
      {:else}
        <ul class="data-list">
          {#each snapshot.containers as lease (lease.id)}
            {@const key = `container:${lease.id}`}
            {@const isBusy = busyKeys.has(key)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{lease.profile} / {lease.project}</strong>
                  <Pill size="sm" tone="neutral">{lease.class}</Pill>
                  <StatusIndicator
                    status={lease.ended === null ? "success" : "warning"}
                    label={endedLabel(lease.ended)}
                  />
                </div>
                <p class="muted mono">{lease.id} · {lease.owner}</p>
              </div>
              <div class="row-actions">
                <Button
                  variant="ghost"
                  tone="danger"
                  size="sm"
                  disabled={isBusy}
                  onClick={() => (confirm = { kind: "release-container", lease })}
                >
                  Release
                </Button>
              </div>
            </li>
          {/each}
        </ul>
      {/if}
    </section>
  {/if}
{/if}

<AlertDialog
  open={confirm !== null}
  onOpenChange={(value) => {
    if (!value) {confirm = null;}
  }}
  title={confirm?.kind === "stop-service"
    ? `Stop ${confirm.service.name} on ${confirm.service.machine}?`
    : confirm?.kind === "release-container"
      ? `Release ${confirm.lease.profile} / ${confirm.lease.project}?`
      : ""}
  description={confirm?.kind === "stop-service"
    ? "This stops the running service and closes any active tunnels."
    : confirm?.kind === "release-container"
      ? `This releases container lease ${confirm.lease.id} so its slot can be reused.`
      : ""}
  confirmLabel={confirm?.kind === "stop-service" ? "Stop" : "Release"}
  tone="danger"
  onConfirm={runConfirmed}
  onCancel={() => (confirm = null)}
/>
