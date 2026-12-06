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
    registry_error: null,
    gateway_error: null,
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

  function forwardPill(state: ServiceRunView["forward_state"]) {
    if (state === "forwarded") {
      return { label: "Forwarded", tone: "success" as const };
    }
    if (state === "unknown") {
      return { label: "Forward unknown", tone: "warning" as const };
    }
    return { label: "Not forwarded", tone: "neutral" as const };
  }

  /**
   * Anchors the daemon's monotonic `lease_remaining_ms` to receipt time
   * (`observedAt`) so the displayed expiry ticks down on this Mac's clock and
   * transitions to "Lease expired" even when the view does not poll.
   */
  function leaseExpiryLabel(
    service: ServiceRunView,
    receivedAtMs: number,
    currentMs: number,
  ): string {
    if (service.lease_expired) {return "Lease expired";}
    const deadlineMs =
      service.lease_remaining_ms !== null
        ? receivedAtMs + service.lease_remaining_ms
        : service.lease_until_unix_ms;
    const remaining = deadlineMs - currentMs;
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
      {#if snapshot.registry_error}
        <div class="holds-list">
          <Callout
            tone="danger"
            title="Could not read machine registry"
            message={snapshot.registry_error}
          />
        </div>
      {/if}
      {#if snapshot.gateway_error}
        <div class="holds-list">
          <Callout
            tone="warning"
            title="Gateway status unavailable"
            message={`Service forward URLs may be incomplete: ${snapshot.gateway_error}`}
          />
        </div>
      {/if}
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
        {#if snapshot.registry_error || snapshot.service_errors.length > 0}
          <p class="muted">Service status is unavailable for one or more machines.</p>
        {:else}
          <EmptyState
            title="No service runs"
            message="Long-running services started on remote machines appear here with ports, lease expiry, and forward state."
          />
        {/if}
      {:else}
        <ul class="data-list">
          {#each snapshot.services as service (`${service.machine}:${service.id}`)}
            {@const key = `service:${service.machine}:${service.id}`}
            {@const isBusy = busyKeys.has(key)}
            {@const copied = copiedKey === `${service.machine}:${service.id}`}
            {@const forward = forwardPill(service.forward_state)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{service.name}</strong>
                  <Pill size="sm" tone="neutral">{service.machine}</Pill>
                  <StatusIndicator
                    status={serviceTone(service.phase)}
                    label={servicePhaseLabel(service.phase)}
                  />
                  <Pill size="sm" tone={forward.tone}>{forward.label}</Pill>
                </div>
                <div class="threshold-line">
                  <span class="muted tabular">{leaseExpiryLabel(service, observedAt, now)}</span>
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
          message="Active container reservations appear here so you can inspect them and release ended leases."
        />
      {:else}
        <ul class="data-list">
          {#each snapshot.containers as lease (lease.id)}
            {@const key = `container:${lease.id}`}
            {@const isBusy = busyKeys.has(key)}
            {@const active = lease.ended === null}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{lease.profile} / {lease.project}</strong>
                  <Pill size="sm" tone="neutral">{lease.class}</Pill>
                  <StatusIndicator
                    status={active ? "success" : "warning"}
                    label={endedLabel(lease.ended)}
                  />
                </div>
                <p class="muted mono">{lease.id} · {lease.owner}</p>
                {#if active}
                  <p class="muted">Stop the owning stack before releasing this reservation.</p>
                {/if}
              </div>
              <div class="row-actions">
                <Button
                  variant="ghost"
                  tone="danger"
                  size="sm"
                  disabled={isBusy || active}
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
      ? confirm.lease.remove_volumes
        ? `This tears down the ended stack for ${confirm.lease.profile} / ${confirm.lease.project}, including its volumes, and releases reservation ${confirm.lease.id}. If teardown fails or the profile is stopped, the reservation is kept.`
        : `This tears down the ended stack for ${confirm.lease.profile} / ${confirm.lease.project} while keeping its volumes, and releases reservation ${confirm.lease.id}. If teardown fails or the profile is stopped, the reservation is kept.`
      : ""}
  confirmLabel={confirm?.kind === "stop-service" ? "Stop" : "Release"}
  tone="danger"
  onConfirm={runConfirmed}
  onCancel={() => (confirm = null)}
/>
