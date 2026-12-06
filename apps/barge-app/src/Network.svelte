<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { Button, StatusIndicator } from "@inflatable-cookie/poodle-svelte";
  import {
    countLabel,
    describeError,
    formatRemainingMs,
    formatUptime,
  } from "./format";
  import { observation } from "./observation.svelte";
  import { itemSelection } from "./selection.svelte";
  import DetailFact from "./DetailFact.svelte";
  import ItemDetail from "./ItemDetail.svelte";
  import OverviewGroup from "./OverviewGroup.svelte";
  import OverviewHeader from "./OverviewHeader.svelte";
  import OverviewRow from "./OverviewRow.svelte";
  import ReadIssue from "./ReadIssue.svelte";
  import type { AppApi, GatewayInstallView, NetworkSnapshot } from "./types";

  let { api, visit }: { api: AppApi; visit: number } = $props();
  type Route = NetworkSnapshot["routes"][number];
  type Forward = NetworkSnapshot["forwards"][number];
  type RouteRow = { name: string; route?: Route; forward?: Forward };
  type Selected = { kind: "gateway" } | { kind: "route"; value: RouteRow };
  type Snapshot = NetworkSnapshot & { routesAt: number | null };
  let now = $state(Date.now());
  const selection = itemSelection<Selected>();
  let action = $state<
    { kind: "working" } | { kind: "error"; message: string } | null
  >(null);
  let openRequest = 0;
  const network = observation<Snapshot>(async (previous) => {
    const next = await api.networkStatus();
    now = Date.now();
    if (!next.gateway.error) {
      return { ...next, routesAt: now };
    }
    return {
      ...next,
      routes: previous?.routes ?? [],
      forwards: previous?.forwards ?? [],
      routesAt: previous?.routesAt ?? null,
    };
  });
  let snapshot = $derived(network.data);
  let gateway = $derived(snapshot?.gateway);
  let install = $derived(snapshot?.install);
  let loading = $derived(network.reading && !snapshot);
  let probeError = $derived(network.error ?? gateway?.error);
  let diagnostics = $derived([
    ...(probeError ? [probeError] : []),
    ...(install?.state === "error" && install.detail ? [install.detail] : []),
  ]);
  let routes = $derived.by(() => {
    const rows = new Map<string, RouteRow>();
    for (const route of snapshot?.routes ?? []) {
      rows.set(route.name, { name: route.name, route });
    }
    for (const forward of snapshot?.forwards ?? []) {
      const name = forward.route_name;
      rows.set(name, { ...rows.get(name), name, forward });
    }
    return [...rows.values()];
  });
  let selectedRoute = $derived.by(() => {
    const item = selection.item;
    return item?.kind === "route"
      ? (routes.find((row) => row.name === item.value.name) ?? item.value)
      : null;
  });
  let gatewayState = $derived(
    probeError
      ? { label: "Gateway status unavailable", tone: "warning" as const }
      : gateway?.running
        ? { label: "Gateway up", tone: "success" as const }
        : { label: "Gateway stopped", tone: "neutral" as const },
  );
  let gatewayHost = $derived(
    probeError
      ? "Local control socket"
      : gateway?.running
        ? gateway.hosted_by_barge
          ? "Hosted by Barge"
          : `Hosted by ${gateway.identity ?? "external host"}`
        : "Local control socket",
  );

  function installLabel(state: GatewayInstallView["state"]): string {
    switch (state) {
      case "installed":
        return "Installed";
      case "partial":
        return "Partial install";
      case "error":
        return "Install status unavailable";
      case "not_installed":
        return "Not installed";
    }
  }

  function protocol(row: RouteRow) {
    if (row.route?.tcp_bind && !row.route.tls) {
      return "TCP";
    }
    if (row.route?.tls || row.forward?.url) {
      return "HTTPS";
    }
    return "HTTP";
  }

  function context(row: RouteRow) {
    const owner = row.route?.owner_tool;
    return [
      owner,
      row.forward ? "Service forward" : undefined,
      owner || row.forward ? undefined : "Registered route",
    ]
      .filter(Boolean)
      .join(" · ");
  }

  function routeValue(row: RouteRow) {
    const expiry =
      row.route?.expires_at_ms ?? row.forward?.expires_at_ms ?? null;
    if (expiry !== null) {
      return expiry <= now
        ? "Expired"
        : `${formatRemainingMs(expiry - now)} left`;
    }
    return row.route?.tcp_bind?.split(":").at(-1);
  }

  async function openInBrowser(url: string) {
    const request = ++openRequest;
    action = { kind: "working" };
    try {
      await api.openUrl(url);
      if (request === openRequest) {
        action = null;
      }
    } catch (error) {
      if (request === openRequest) {
        action = { kind: "error", message: describeError(error) };
      }
    }
  }

  $effect(() => {
    void visit;
    untrack(() => void network.read());
  });
  onMount(() => {
    const clock = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(clock);
  });
</script>

{#snippet routeList(rows: RouteRow[])}
  <ul class="overview-list">
    {#each rows as row (row.name)}
      <OverviewRow
        itemKey={`route:${row.name}`}
        name={row.name}
        context={context(row)}
        icon="link"
        status={{ label: protocol(row), tone: "neutral" }}
        value={routeValue(row)}
        selected={selection.key === `route:${row.name}`}
        onSelect={(trigger) => {
          openRequest += 1;
          action = null;
          selection.open({ kind: "route", value: row }, trigger);
        }}
      />
    {/each}
  </ul>
{/snippet}

<OverviewHeader
  title="Network"
  at={snapshot?.routesAt ?? null}
  {now}
  reading={network.reading}
  stale={!!probeError && (snapshot?.routesAt ?? null) !== null}
  retry={diagnostics.length > 0}
  onRefresh={() => void network.read()}
/>
{#if diagnostics.length}
  <ReadIssue
    title={probeError
      ? "Gateway status unavailable"
      : "Install status unavailable"}
    {diagnostics}
    reading={network.reading}
    onRetry={() => void network.read()}
  />
{/if}

{#if snapshot && install}
  <div class="overview-summary">
    {#if !probeError}
      <StatusIndicator
        size="sm"
        status={gatewayState.tone}
        label={gatewayState.label}
      />
    {/if}
    {#if !probeError || snapshot.routesAt !== null}<strong>
        {countLabel(routes.length, "route")}
      </strong>{/if}
    {#if snapshot.forwards.length}<span>
        {countLabel(snapshot.forwards.length, "service forward")}
      </span>{/if}
    {#if install.state !== "installed" && (install.state !== "error" || !install.detail)}
      <div class="summary-end">
        <StatusIndicator
          size="sm"
          status="warning"
          label={installLabel(install.state)}
        />
      </div>
    {/if}
  </div>
{/if}

{#if loading || snapshot}
  {#if !probeError || ((snapshot?.routesAt ?? null) !== null && routes.length)}
    {@const forwards = routes.filter((row) => row.forward)}
    {@const registered = routes.filter((row) => !row.forward)}
    <OverviewGroup
      title="Routes"
      count={routes.length}
      {loading}
      empty={routes.length ? undefined : "No routes registered"}
    >
      {#if forwards.length}
        <div class="route-subgroup">
          <h3>Service forwards</h3>
          {@render routeList(forwards)}
        </div>
      {/if}
      {#if registered.length}
        <div class="route-subgroup">
          {#if forwards.length}<h3>Other routes</h3>{/if}
          {@render routeList(registered)}
        </div>
      {/if}
    </OverviewGroup>
  {/if}
  <OverviewGroup title="Gateway" {loading}>
    {#if install}
      <ul class="overview-list">
        <OverviewRow
          itemKey="gateway"
          name="Local gateway"
          context={gatewayHost}
          icon="link"
          status={{
            label: installLabel(install.state),
            tone: install.state === "installed" ? "success" : "warning",
          }}
          selected={selection.key === "gateway"}
          onSelect={(trigger) => selection.open({ kind: "gateway" }, trigger)}
        />
      </ul>
    {/if}
  </OverviewGroup>
{/if}

<ItemDetail
  title={selectedRoute?.name ?? "Local gateway"}
  context={selectedRoute ? context(selectedRoute) : gatewayHost}
  open={selection.item !== null}
  onClose={() => void selection.close()}
>
  {#if selectedRoute}
    {@const expiry =
      selectedRoute.route?.expires_at_ms ??
      selectedRoute.forward?.expires_at_ms ??
      null}
    {@const upstream =
      selectedRoute.route?.upstream ?? selectedRoute.forward?.upstream}
    {@const url = selectedRoute.route?.url ?? selectedRoute.forward?.url}
    <dl class="detail-facts">
      <DetailFact label="Protocol" value={protocol(selectedRoute)} />
      {#if upstream}<DetailFact label="Upstream" value={upstream} />{/if}
      {#if selectedRoute.route?.tcp_bind}<DetailFact
          label="TCP bind"
          value={selectedRoute.route.tcp_bind}
        />{/if}
      {#if selectedRoute.route?.tcp_target}<DetailFact
          label="TCP target"
          value={selectedRoute.route.tcp_target}
        />{/if}
      {#if selectedRoute.route}
        <DetailFact
          label="Owner"
          value={`${selectedRoute.route.owner_tool} · ${selectedRoute.route.owner_token}`}
        />
        {#if selectedRoute.route.checkout}<DetailFact
            label="Checkout"
            value={selectedRoute.route.checkout}
          />{/if}
      {/if}
      {#if selectedRoute.forward}<DetailFact
          label="Service ID"
          value={selectedRoute.forward.service_id}
        />{/if}
      {#if expiry !== null}<DetailFact
          label="Lease expiry"
          value={new Date(expiry).toLocaleString()}
        />{/if}
      {#if url}<DetailFact label="URL" value={url} />{/if}
    </dl>
    {#if url && protocol(selectedRoute) === "HTTPS"}
      <div class="detail-controls">
        <Button
          variant="secondary"
          disabled={action?.kind === "working"}
          onClick={() => void openInBrowser(url)}
        >
          {action?.kind === "working" ? "Opening…" : "Open in browser"}
        </Button>
      </div>
    {/if}
    {#if action?.kind === "error"}<p class="note" role="alert">
        Could not open URL. {action.message}
      </p>{/if}
  {:else if gateway && install}
    <StatusIndicator status={gatewayState.tone} label={gatewayState.label} />
    <dl class="detail-facts">
      <DetailFact label="Installation" value={installLabel(install.state)} />
      {#if install.detail}<DetailFact
          label="Diagnosis"
          value={install.detail}
        />{/if}
      {#if install.suffixes.length}<DetailFact
          label="Installed suffixes"
          value={install.suffixes.map((suffix) => `.${suffix}`).join(", ")}
        />{/if}
      {#if install.state === "installed"}<DetailFact
          label="Port mode"
          value={install.high_ports ? "High ports" : "Standard ports"}
        />{/if}
      <DetailFact label="Control socket" value={gateway.control} />
      {#if gateway.running && !probeError}
        <DetailFact label="PID" value={String(gateway.pid ?? "—")} />
        {#if gateway.uptime_secs !== null}<DetailFact
            label="Uptime"
            value={formatUptime(gateway.uptime_secs)}
          />{/if}
        {#if gateway.dns}<DetailFact
            label="DNS listener"
            value={gateway.dns}
          />{/if}
        {#if gateway.http}<DetailFact
            label="HTTP listener"
            value={gateway.http}
          />{/if}
        {#if gateway.https}<DetailFact
            label="HTTPS listener"
            value={gateway.https}
          />{/if}
        {#if gateway.local_tlds.length}<DetailFact
            label="Active suffixes"
            value={gateway.local_tlds.map((suffix) => `.${suffix}`).join(", ")}
          />{/if}
        <DetailFact
          label="Routes"
          value={`${gateway.route_count} · ${gateway.tls_route_count} HTTPS · ${gateway.tcp_listener_count} TCP`}
        />
      {/if}
    </dl>
  {/if}
</ItemDetail>

<style>
  .route-subgroup + .route-subgroup {
    margin-top: 12px;
  }
  .route-subgroup h3 {
    color: var(--poodle-color-text-secondary);
    font-size: 12px;
    font-weight: 500;
    margin: 6px 0;
  }
  .route-subgroup:only-of-type h3 {
    display: none;
  }
</style>
