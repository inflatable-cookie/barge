<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { SvelteMap } from "svelte/reactivity";
  import {
    AlertDialog,
    Button,
    StatusIndicator,
  } from "@inflatable-cookie/poodle-svelte";
  import { serverIcon } from "./icons";
  import { countLabel, describeError, formatRemainingMs } from "./format";
  import { observation } from "./observation.svelte";
  import { itemSelection } from "./selection.svelte";
  import DetailFact from "./DetailFact.svelte";
  import ItemDetail from "./ItemDetail.svelte";
  import OverviewGroup from "./OverviewGroup.svelte";
  import OverviewHeader from "./OverviewHeader.svelte";
  import OverviewRow from "./OverviewRow.svelte";
  import ReadIssue from "./ReadIssue.svelte";
  import type {
    AppApi,
    ContainerLeaseView,
    ContainerReleasePreview,
    ServiceRunView,
    WorkSnapshot,
  } from "./types";

  let { api, visit }: { api: AppApi; visit: number } = $props();
  let now = $state(Date.now());

  type Run = WorkSnapshot["runs"][number];
  type Service = ServiceRunView & { deadline: number };
  type Observation = Omit<WorkSnapshot, "services"> & {
    services: Array<Service>;
  };
  type RecordItem =
    | { kind: "service"; value: Service }
    | { kind: "run"; value: Run }
    | { kind: "container"; value: ContainerLeaseView };
  type Confirmation =
    | { kind: "stop"; service: Service }
    | { kind: "release"; lease: ContainerLeaseView }
    | { kind: "release_undetermined"; lease: ContainerLeaseView };
  type Action = "Renew" | "Stop" | "Release" | "Copy URL" | "Open in browser";
  type Feedback =
    | { kind: "working"; action: Action }
    | { kind: "success" | "error"; message: string };
  let confirm = $state.raw<Confirmation | null>(null);
  // The stack an undetermined release would tear down. The confirmation opens
  // only once this has settled, so the operator sees the listing before they confirm.
  type ReleaseStack = {
    id: string;
    preview: ContainerReleasePreview | null;
    error: string | null;
  };
  let releasePreview = $state.raw<ReleaseStack | null>(null);
  let listingStack = $state.raw<string | null>(null);
  const feedback = new SvelteMap<string, Feedback>();
  const selection = itemSelection<RecordItem>();
  let detailGeneration = 0;

  const work = observation<Observation>(async (previous) => {
    const next = await api.workStatus();
    const received = Date.now();
    const services = next.services.map((service) => ({
      ...service,
      deadline:
        service.lease_remaining_ms === null
          ? service.lease_until_unix_ms
          : received + service.lease_remaining_ms,
    }));
    // A partial read says nothing about the missing machines' previous service rows.
    for (const service of previous?.services ?? []) {
      if (
        next.registry_error ||
        next.service_errors.some((error) => error.machine === service.machine)
      ) {
        services.push(service);
      }
    }
    now = received;
    return { ...next, services };
  });
  let snapshot = $derived(work.data);
  let services = $derived(
    snapshot?.services.filter((item) => item.phase !== "finished") ?? [],
  );
  let runs = $derived(snapshot?.runs.filter((item) => !item.ended) ?? []);
  let containers = $derived(
    snapshot?.containers.filter((item) => !item.ended) ?? [],
  );
  let history = $derived([
    ...(snapshot?.services
      .filter((item) => item.phase === "finished")
      .map((value): RecordItem => ({ kind: "service", value })) ?? []),
    ...(snapshot?.runs
      .filter((item) => item.ended)
      .map((value): RecordItem => ({ kind: "run", value })) ?? []),
    ...(snapshot?.containers
      .filter((item) => item.ended)
      .map((value): RecordItem => ({ kind: "container", value })) ?? []),
  ]);
  let expiring = $derived(
    services.filter(
      (service) =>
        !serviceIsStale(service) &&
        service.phase === "running" &&
        !service.lease_expired &&
        service.deadline > now &&
        service.deadline - now <= 5 * 60_000,
    ).length,
  );
  let expired = $derived(
    services.filter(
      (service) =>
        !serviceIsStale(service) &&
        (service.lease_expired || service.deadline <= now),
    ).length,
  );
  let diagnostics = $derived([
    ...(work.error ? [work.error] : []),
    ...(snapshot?.registry_error
      ? [`Machine registry: ${snapshot.registry_error}`]
      : []),
    ...(snapshot?.gateway_error ? [`Gateway: ${snapshot.gateway_error}`] : []),
    ...(snapshot?.service_errors.map(
      ({ machine, error }) => `${machine}: ${error}`,
    ) ?? []),
  ]);
  let selected = $derived.by(() => {
    const record = selection.item;
    if (record?.kind === "service") {
      return {
        ...record,
        value:
          snapshot?.services.find(
            (item) => serviceKey(item) === serviceKey(record.value),
          ) ?? record.value,
      };
    }
    if (record?.kind === "container") {
      return {
        ...record,
        value:
          snapshot?.containers.find((item) => item.id === record.value.id) ??
          record.value,
      };
    }
    if (record?.kind === "run") {
      return {
        ...record,
        value:
          snapshot?.runs.find((item) => item.id === record.value.id) ??
          record.value,
      };
    }
    return null;
  });
  let loading = $derived(work.reading && !snapshot);

  function serviceKey(service: ServiceRunView) {
    return JSON.stringify(["service", service.machine, service.id]);
  }

  function itemKey(record: RecordItem) {
    return record.kind === "service"
      ? serviceKey(record.value)
      : `${record.kind}:${record.value.id}`;
  }

  function serviceIsStale(service: ServiceRunView) {
    return !!(
      work.error ||
      snapshot?.registry_error ||
      snapshot?.service_errors.some(
        (error) => error.machine === service.machine,
      )
    );
  }

  function serviceState(service: Service) {
    if (serviceIsStale(service)) {
      return { label: "Stale", tone: "warning" as const };
    }
    if (service.phase === "finished") {
      return { label: "Finished", tone: "neutral" as const };
    }
    if (service.phase === "starting") {
      return { label: "Starting", tone: "pending" as const };
    }
    if (service.phase === "stopping") {
      return { label: "Stopping", tone: "pending" as const };
    }
    if (service.lease_expired || service.deadline <= now) {
      return { label: "Lease expired", tone: "danger" as const };
    }
    if (service.phase === "unknown") {
      return { label: "Unknown", tone: "warning" as const };
    }
    if (service.deadline - now <= 5 * 60_000) {
      return { label: "Lease expiring", tone: "warning" as const };
    }
    return { label: "Running", tone: "success" as const };
  }

  function leaseLeft(service: Service) {
    if (
      service.phase === "finished" ||
      service.lease_expired ||
      service.deadline <= now ||
      serviceIsStale(service)
    ) {
      return undefined;
    }
    return `${formatRemainingMs(service.deadline - now)} left`;
  }

  function forwardLabel(service: ServiceRunView) {
    switch (service.forward_state) {
      case "forwarded":
        return "Forwarded";
      case "unknown":
        return "Forward unknown";
      case "not_forwarded":
        return "Not forwarded";
    }
  }

  function endedState(ended: Run["ended"]) {
    if (ended === "owner_ended") {
      return { label: "Owner ended", tone: "neutral" as const };
    }
    if (ended === "hold_released") {
      return { label: "Hold released", tone: "neutral" as const };
    }
    return { label: "Active", tone: "success" as const };
  }

  function containerState(lease: ContainerLeaseView) {
    if (lease.liveness === "undetermined") {
      return { label: "Owner undetermined", tone: "warning" as const };
    }
    return endedState(lease.ended);
  }

  function serviceActionAvailable(service: Service) {
    return (
      !serviceIsStale(service) &&
      !!snapshot?.services.some(
        (item) =>
          item.machine === service.machine &&
          item.id === service.id &&
          item.phase !== "finished",
      )
    );
  }

  function releaseAvailable(lease: ContainerLeaseView) {
    return (
      !work.error &&
      !!snapshot?.containers.some(
        (item) =>
          item.id === lease.id &&
          (lease.liveness === "undetermined"
            ? item.liveness === "undetermined" && !item.held
            : item.ended !== null &&
              !item.held &&
              (item.liveness !== "live" || item.ended === "hold_released") &&
              item.liveness === lease.liveness &&
              item.ended === lease.ended &&
              item.remove_volumes === lease.remove_volumes),
      )
    );
  }

  async function perform(
    key: string,
    action: Action,
    operation: () => Promise<void>,
    success: string,
    reread = false,
  ) {
    if (feedback.get(key)?.kind === "working") {
      return;
    }
    feedback.set(key, { kind: "working", action });
    try {
      await operation();
      if (reread) {
        await work.read();
      }
      feedback.set(key, { kind: "success", message: success });
    } catch (error) {
      feedback.set(key, {
        kind: "error",
        message: `${action} failed: ${describeError(error)}`,
      });
    }
  }

  async function openUndeterminedRelease(lease: ContainerLeaseView) {
    if (listingStack !== null) {
      return;
    }
    listingStack = lease.id;
    const generation = detailGeneration;
    releasePreview = null;
    let next: ReleaseStack;
    try {
      next = {
        id: lease.id,
        preview: await api.containerReleasePreview(lease.id),
        error: null,
      };
    } catch (error) {
      next = { id: lease.id, preview: null, error: describeError(error) };
    }
    if (generation !== detailGeneration) {
      return;
    }
    listingStack = null;
    if (selection.item?.kind !== "container" || selection.item.value.id !== lease.id) {
      return;
    }
    releasePreview = next;
    confirm = { kind: "release_undetermined", lease };
  }

  function undeterminedStackNote(lease: ContainerLeaseView): string {
    const current = releasePreview?.id === lease.id ? releasePreview : null;
    if (current?.error) {
      return `Barge could not check the stack: ${current.error}.`;
    }
    const preview = current?.preview;
    if (!preview) {
      return "Barge did not return the stack's containers.";
    }
    if (preview.containers_unavailable !== null) {
      return `Barge could not list its containers: ${preview.containers_unavailable}.`;
    }
    if (preview.containers.length === 0) {
      return "Its stack has no containers.";
    }
    const noun = preview.containers.length === 1 ? "container" : "containers";
    return `Its stack has ${preview.containers.length} ${noun}: ${preview.containers.join(", ")}.`;
  }

  async function runConfirmed() {
    const pending = confirm;
    confirm = null;
    if (pending?.kind === "stop" && serviceActionAvailable(pending.service)) {
      const { service } = pending;
      await perform(
        serviceKey(service),
        "Stop",
        () => api.stopService(service.machine, service.id),
        "Service stopped",
        true,
      );
    } else if (pending?.kind === "release" && releaseAvailable(pending.lease)) {
      const { lease } = pending;
      await perform(
        `container:${lease.id}`,
        "Release",
        () => api.releaseContainer(lease.id),
        "Lease released",
        true,
      );
    } else if (
      pending?.kind === "release_undetermined" &&
      releaseAvailable(pending.lease)
    ) {
      const { lease } = pending;
      await perform(
        `container:${lease.id}`,
        "Release",
        () => api.releaseContainer(lease.id, true),
        "Lease released",
        true,
      );
    }
  }

  function repoName(repo: string) {
    return repo
      .replace(/^(?:https?:\/\/|git@)[^/:]+[:/]/, "")
      .replace(/\.git$/, "");
  }

  $effect(() => {
    void visit;
    untrack(() => void work.read());
  });
  onMount(() => {
    const clock = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(clock);
  });
</script>

{#snippet row(record: RecordItem)}
  {@const item = record.value}
  {@const key = itemKey(record)}
  {@const result = feedback.get(key)}
  {@const status =
    result?.kind === "working"
      ? { label: `${result.action}…`, tone: "pending" as const }
      : result?.kind === "error"
        ? { label: "Action failed", tone: "danger" as const }
        : record.kind === "service"
          ? serviceState(record.value)
          : record.kind === "container"
            ? containerState(record.value)
            : endedState(record.value.ended)}
  <OverviewRow
    itemKey={key}
    name={record.kind === "service"
      ? record.value.name
      : record.kind === "run"
        ? repoName(record.value.repo)
        : record.value.project}
    context={record.kind === "service"
      ? `${record.value.machine}${record.value.forward_state === "not_forwarded" ? "" : ` · ${forwardLabel(record.value)}`}`
      : record.kind === "run"
        ? record.value.machine
        : record.value.profile}
    icon={record.kind === "service"
      ? serverIcon
      : record.kind === "run"
        ? "terminal"
        : "package"}
    {status}
    value={record.kind === "service"
      ? leaseLeft(record.value)
      : "slot" in item
        ? `Slot ${item.slot}`
        : undefined}
    selected={selection.key === key}
    onSelect={(trigger) => selection.open(record, trigger)}
  />
{/snippet}

<OverviewHeader
  title="Work"
  at={work.at}
  {now}
  reading={work.reading}
  stale={!!work.error && !!snapshot}
  retry={diagnostics.length > 0}
  onRefresh={() => void work.read()}
/>
{#if diagnostics.length}
  <ReadIssue
    title={work.error
      ? "Work could not be read"
      : snapshot?.registry_error
        ? "Machine registry unavailable"
        : snapshot?.service_errors.length
          ? "Some services could not be checked"
          : "Gateway status unavailable"}
    {diagnostics}
    reading={work.reading}
    onRetry={() => void work.read()}
  />
{/if}

{#if snapshot}
  <div class="overview-summary">
    {#if services.length || runs.length || containers.length}
      {#if services.length}<span>
          {countLabel(services.length, "service")}
        </span>{/if}
      {#if runs.length}<span>{countLabel(runs.length, "remote run")}</span>{/if}
      {#if containers.length}<span>
          {countLabel(containers.length, "container lease")}
        </span>{/if}
    {:else if !diagnostics.length}<span>Idle</span>{/if}
    {#if expired || expiring || snapshot.holds.length}
      <div class="summary-end">
        <StatusIndicator
          size="sm"
          status={expired ? "danger" : "warning"}
          label={expired
            ? `${countLabel(expired, "lease")} expired`
            : expiring
              ? `${countLabel(expiring, "lease")} expiring`
              : `${countLabel(snapshot.holds.length, "machine")} held`}
        />
      </div>
    {/if}
  </div>
{/if}

{#if loading || snapshot}
  <OverviewGroup
    title="Service runs"
    count={services.length}
    {loading}
    empty={!services.length
      ? snapshot?.registry_error || snapshot?.service_errors.length
        ? "Service status incomplete"
        : "No service runs"
      : undefined}
  >
    <ul class="overview-list">
      {#each services as value (serviceKey(value))}{@render row({
          kind: "service",
          value,
        })}{/each}
    </ul>
  </OverviewGroup>
  <OverviewGroup
    title="Remote runs"
    count={runs.length}
    {loading}
    empty={!runs.length && !snapshot?.holds.length
      ? "No active remote runs"
      : undefined}
  >
    <ul class="overview-list">
      {#each snapshot?.holds ?? [] as hold (hold.machine)}
        <li class="hold-note">
          <StatusIndicator
            size="sm"
            status="warning"
            label={`${hold.machine} is held`}
          />{#if hold.reason}<span class="muted">{hold.reason}</span>{/if}
        </li>
      {/each}
      {#each runs as value (value.id)}{@render row({
          kind: "run",
          value,
        })}{/each}
    </ul>
  </OverviewGroup>
  <OverviewGroup
    title="Container leases"
    count={containers.length}
    {loading}
    empty={!containers.length ? "No active container leases" : undefined}
  >
    <ul class="overview-list">
      {#each containers as value (value.id)}{@render row({
          kind: "container",
          value,
        })}{/each}
    </ul>
  </OverviewGroup>
  {#if history.length}
    <details class="compact-history">
      <summary>History · {history.length}</summary>
      <ul class="overview-list">
        {#each history as record (itemKey(record))}{@render row(record)}{/each}
      </ul>
    </details>
  {/if}
{/if}

<ItemDetail
  title={selected?.kind === "service"
    ? selected.value.name
    : selected?.kind === "run"
      ? repoName(selected.value.repo)
      : selected?.kind === "container"
        ? selected.value.project
        : "Work details"}
  context={selected?.kind === "container"
    ? selected.value.profile
    : selected?.value.machine}
  open={selected !== null}
  onClose={() => {
    detailGeneration += 1;
    listingStack = null;
    void selection.close();
  }}
>
  {#if selected}
    {@const key = itemKey(selected)}
    {@const result = feedback.get(key)}
    {@const busy = result?.kind === "working"}
    {#if selected.kind === "service"}
      {@const service = selected.value}
      {@const state = serviceState(service)}
      {@const canAct = serviceActionAvailable(service)}
      <StatusIndicator status={state.tone} label={state.label} />
      <dl class="detail-facts">
        {#if leaseLeft(service)}<DetailFact
            label="Lease remaining"
            value={leaseLeft(service)}
          />{/if}
        <DetailFact label="Forwarding" value={forwardLabel(service)} />
        {#each service.ports as port (port.name)}
          <DetailFact
            label={`Port · ${port.name}`}
            value={port.address
              ? `${port.port} · ${port.address}`
              : String(port.port)}
          />
        {/each}
        {#if service.active_tunnels !== null}<DetailFact
            label="Active tunnels"
            value={String(service.active_tunnels)}
          />{/if}
        <DetailFact label="Service ID" value={service.id} />
        {#each [...new Set(service.urls)] as url (url)}
          <DetailFact label="URL">
            <div class="url-fact">
              <span>{url}</span>
              <div>
                <Button
                  size="sm"
                  variant="secondary"
                  ariaLabel={`Copy URL ${url}`}
                  disabled={busy}
                  onClick={() =>
                    void perform(
                      key,
                      "Copy URL",
                      () => navigator.clipboard.writeText(url),
                      "URL copied",
                    )}
                >
                  Copy URL
                </Button>
                <Button
                  size="sm"
                  variant="ghost"
                  ariaLabel={`Open in browser ${url}`}
                  disabled={busy}
                  onClick={() =>
                    void perform(
                      key,
                      "Open in browser",
                      () => api.openUrl(url),
                      "Opened in browser",
                    )}
                >
                  Open in browser
                </Button>
              </div>
            </div>
          </DetailFact>
        {/each}
      </dl>
      {#if canAct}
        <div class="detail-controls">
          <Button
            variant="secondary"
            disabled={busy}
            onClick={() =>
              void perform(
                key,
                "Renew",
                () => api.renewService(service.machine, service.id),
                "Lease renewed",
                true,
              )}
          >
            Renew
          </Button>
          <Button
            className="destructive"
            variant="ghost"
            tone="danger"
            disabled={busy}
            onClick={() => (confirm = { kind: "stop", service })}
          >
            Stop…
          </Button>
        </div>
      {/if}
    {:else if selected.kind === "run"}
      {@const run = selected.value}
      {@const state = endedState(run.ended)}
      <StatusIndicator status={state.tone} label={state.label} />
      <dl class="detail-facts">
        <DetailFact label="Repository" value={run.repo} />
        <DetailFact label="Slot" value={String(run.slot)} />
        <DetailFact label="Owner" value={run.owner} />
        {#if run.cwd}<DetailFact label="Checkout" value={run.cwd} />{/if}
        <DetailFact label="Run ID" value={run.id} />
      </dl>
    {:else}
      {@const lease = selected.value}
      {@const state = containerState(lease)}
      <StatusIndicator status={state.tone} label={state.label} />
      <dl class="detail-facts">
        <DetailFact label="Class" value={lease.class} />
        <DetailFact label="Owner" value={lease.owner} />
        <DetailFact label="Lease ID" value={lease.id} />
      </dl>
      {#if lease.liveness === "undetermined"}
        <p class="muted">
          Barge cannot tell whether this owner is still running:
          {lease.undetermined_reason ?? "unknown"}. Releasing tears down the
          stack and keeps its volumes. A consumer on an older Barge can renew
          unseen, so make sure nothing uses this project first.
        </p>
        {#if lease.held}
          <p class="muted">A run holds this reservation. Release the hold first.</p>
        {:else if releaseAvailable(lease)}
          <div class="detail-controls">
            <Button
              className="destructive"
              variant="ghost"
              tone="danger"
              disabled={busy || listingStack !== null}
              onClick={() => openUndeterminedRelease(lease)}
            >
              {listingStack === lease.id ? "Checking stack…" : "Release…"}
            </Button>
          </div>
        {/if}
      {:else if !lease.ended}
        <p class="muted">
          Stop the owning stack before releasing this reservation.
        </p>
      {:else if lease.held}
        <p class="muted">A run holds this reservation. Release the hold first.</p>
      {:else if releaseAvailable(lease)}
        <div class="detail-controls">
          <Button
            className="destructive"
            variant="ghost"
            tone="danger"
            disabled={busy}
            onClick={() => (confirm = { kind: "release", lease })}
          >
            Release…
          </Button>
        </div>
      {/if}
    {/if}
    {#if result}
      <p class="note" role={result.kind === "error" ? "alert" : "status"}>
        {result.kind === "working"
          ? `${result.action} in progress…`
          : result.message}
      </p>
    {/if}
  {/if}
</ItemDetail>

<AlertDialog
  open={confirm !== null}
  onOpenChange={(value) => {
    if (!value) {
      confirm = null;
    }
  }}
  title={confirm?.kind === "stop"
    ? `Stop ${confirm.service.name} on ${confirm.service.machine}?`
    : confirm?.kind === "release"
      ? `Release ${confirm.lease.profile} / ${confirm.lease.project}?`
      : confirm?.kind === "release_undetermined"
        ? `Release undetermined ${confirm.lease.profile} / ${confirm.lease.project}?`
        : ""}
  description={confirm?.kind === "stop"
    ? "This stops the running service and closes any active tunnels."
    : confirm?.kind === "release"
      ? confirm.lease.liveness === "live"
        ? `Barge will return reservation ${confirm.lease.id} only if the stack has no containers or its profile is gone. It will not remove containers or volumes. If the profile is stopped or the stack cannot be checked, the reservation is kept.`
        : `This tears down the ended stack for ${confirm.lease.profile} / ${confirm.lease.project}, ${
          confirm.lease.remove_volumes
            ? "including its volumes"
            : "while keeping its volumes"
        }, and releases reservation ${confirm.lease.id}. If teardown fails or the profile is stopped, the reservation is kept.`
      : confirm?.kind === "release_undetermined"
        ? `Barge cannot tell whether the owner at ${confirm.lease.owner} is still running (${confirm.lease.undetermined_reason ?? "unknown"}). ${undeterminedStackNote(confirm.lease)} This tears down the stack for ${confirm.lease.profile} / ${confirm.lease.project} while keeping its volumes, then releases reservation ${confirm.lease.id}. A consumer on a Barge older than this release can renew without Barge seeing it, and the reservation would still be removed. Make sure nothing uses ${confirm.lease.project} before you confirm. If teardown fails or the profile is stopped, the reservation is kept.`
        : ""}
  confirmLabel={confirm?.kind === "stop" ? "Stop" : "Release"}
  tone="danger"
  onConfirm={runConfirmed}
  onCancel={() => (confirm = null)}
/>

<style>
  .hold-note {
    min-height: 36px;
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px 12px;
    padding: 8px 12px;
  }
  .url-fact {
    display: grid;
    gap: 6px;
  }
  .url-fact > div {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: 4px;
  }
</style>
