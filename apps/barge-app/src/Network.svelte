<script lang="ts">
  import { onMount } from "svelte";
  import {
    Button,
    Callout,
    DetailItem,
    EmptyState,
    Pill,
    StatusIndicator,
    TimeAgo,
  } from "@inflatable-cookie/poodle-svelte";
  import { formatRemainingMs, formatUptime } from "./format";
  import type { AppApi, GatewayInstallView, NetworkSnapshot } from "./types";

  let { api }: { api: AppApi } = $props();

  let snapshot = $state<NetworkSnapshot | null>(null);
  let loading = $state(true);
  let reading = $state(false);
  let observedAt = $state<number | null>(null);
  let loadError = $state("");
  let actionError = $state("");
  let now = $state(Date.now());
  let readEpoch = 0;

  function describe(reason: unknown) {
    return reason instanceof Error ? reason.message : String(reason);
  }

  function installTone(state: GatewayInstallView["state"]): "success" | "warning" | "danger" | "neutral" {
    if (state === "installed") {return "success";}
    if (state === "partial") {return "warning";}
    if (state === "error") {return "danger";}
    return "neutral";
  }

  function installLabel(state: GatewayInstallView["state"]): string {
    switch (state) {
      case "installed":
        return "Installed";
      case "partial":
        return "Partial";
      case "error":
        return "Error";
      default:
        return "Not installed";
    }
  }

  async function readNetwork() {
    const epoch = (readEpoch += 1);
    reading = true;
    try {
      const next = await api.networkStatus();
      if (epoch !== readEpoch) {return;}
      snapshot = next;
      observedAt = Date.now();
      now = observedAt;
      loadError = "";
    } catch (error) {
      if (epoch !== readEpoch) {return;}
      loadError = `Could not read network: ${describe(error)}`;
    } finally {
      if (epoch === readEpoch) {
        loading = false;
        reading = false;
      }
    }
  }

  async function openInBrowser(url: string) {
    actionError = "";
    try {
      await api.openUrl(url);
    } catch (error) {
      actionError = `Could not open ${url}: ${describe(error)}`;
    }
  }

  onMount(() => {
    void readNetwork();
    const clock = setInterval(() => (now = Date.now()), 1000);
    return () => clearInterval(clock);
  });
</script>

<div class="heading">
  <h1>Network</h1>
  <Button variant="ghost" size="sm" disabled={reading} onClick={() => void readNetwork()}>
    {reading ? "Refreshing…" : "Refresh"}
  </Button>
</div>

{#if loading}
  <p class="muted">Checking network…</p>
{:else}
  {#if loadError}
    <Callout
      tone="danger"
      announceMode="assertive"
      title="Network could not be read"
      message={loadError}
    />
  {/if}
  {#if actionError}
    <Callout
      tone="danger"
      announceMode="assertive"
      title="Browser open failed"
      message={actionError}
    />
  {/if}

  {#if snapshot && observedAt !== null}
    <p class="observed">
      Last read <TimeAgo datetime={observedAt} live={false} />{#if loadError} · showing an earlier observation{/if}
    </p>

    <section class="area-section" aria-label="Gateway">
      <h2 class="section-label">Gateway</h2>
      {#if snapshot.gateway.error}
        <Callout tone="danger" title="Gateway error" message={snapshot.gateway.error} />
      {/if}
      <div class="gateway-grid">
        <div class="gateway-status-row">
          <StatusIndicator
            status={snapshot.gateway.running ? "success" : "neutral"}
            label={snapshot.gateway.running ? "Running" : "Stopped"}
          />
          {#if snapshot.gateway.running}
            <Pill size="sm" tone={snapshot.gateway.hosted_by_barge ? "success" : "neutral"}>
              {snapshot.gateway.hosted_by_barge
                ? "Hosted by Barge"
                : `Hosted by ${snapshot.gateway.identity ?? "external host"}`}
            </Pill>
          {/if}
        </div>
        {#if snapshot.gateway.running}
          <div class="facts">
            <DetailItem presentation="simple" label="PID" value={String(snapshot.gateway.pid ?? "—")} />
            <DetailItem
              presentation="simple"
              label="Uptime"
              value={snapshot.gateway.uptime_secs !== null ? formatUptime(snapshot.gateway.uptime_secs) : "—"}
            />
            <DetailItem presentation="simple" label="DNS listener" value={snapshot.gateway.dns ?? "—"} />
            <DetailItem presentation="simple" label="HTTP listener" value={snapshot.gateway.http ?? "—"} />
            <DetailItem presentation="simple" label="HTTPS listener" value={snapshot.gateway.https ?? "—"} />
            <DetailItem
              presentation="simple"
              label="Routes"
              value={`${snapshot.gateway.route_count} (${snapshot.gateway.tls_route_count} TLS, ${snapshot.gateway.tcp_listener_count} TCP)`}
            />
          </div>
        {:else}
          <p class="muted">No gateway host is listening on {snapshot.gateway.control}.</p>
        {/if}
      </div>
    </section>

    <section class="area-section" aria-label="Install state">
      <h2 class="section-label">Install state</h2>
      <div class="gateway-status-row">
        <StatusIndicator
          status={installTone(snapshot.install.state)}
          label={installLabel(snapshot.install.state)}
        />
        {#if snapshot.install.suffixes.length > 0}
          <Pill size="sm" tone="neutral">
            {snapshot.install.suffixes.map((suffix) => `.${suffix}`).join(", ")}
          </Pill>
        {/if}
        {#if snapshot.install.state === "installed"}
          <Pill size="sm" tone="neutral">
            {snapshot.install.high_ports ? "High ports" : "Standard ports"}
          </Pill>
        {/if}
      </div>
      {#if snapshot.install.detail}
        <p class="muted">{snapshot.install.detail}</p>
      {/if}
    </section>

    <section class="area-section" aria-label="Service forwards">
      <h2 class="section-label">Service forwards</h2>
      {#if snapshot.forwards.length === 0}
        <EmptyState
          title="No active service forwards"
          message="Forwarded remote service ports registered with the gateway appear here."
        />
      {:else}
        <ul class="data-list">
          {#each snapshot.forwards as forward (forward.route_name)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{forward.route_name}</strong>
                  <Pill size="sm" tone="neutral">{forward.service_id}</Pill>
                </div>
                <div class="threshold-line">
                  <span class="muted mono">{forward.upstream}</span>
                  {#if forward.expires_at_ms !== null}
                    <span class="muted tabular">
                      Lease {formatRemainingMs(forward.expires_at_ms - now)} left
                    </span>
                  {/if}
                </div>
              </div>
              {#if forward.url}
                <div class="row-actions">
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => void openInBrowser(forward.url!)}
                  >
                    Open in browser
                  </Button>
                </div>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </section>

    <section class="area-section" aria-label="Routes">
      <h2 class="section-label">Routes</h2>
      {#if snapshot.routes.length === 0}
        <EmptyState
          title={snapshot.gateway.running ? "No routes registered" : "Gateway is not running"}
          message={snapshot.gateway.running
            ? "Routes registered by Barge, Effigy, and other local tools appear here."
            : "Start the gateway host to inspect active DNS, HTTPS, and TCP routes."}
        />
      {:else}
        <ul class="data-list">
          {#each snapshot.routes as route (route.name)}
            <li class="data-row">
              <div class="row-main">
                <div class="row-title">
                  <strong>{route.name}</strong>
                  <Pill size="sm" tone="neutral">{route.owner_tool}</Pill>
                  {#if route.tls}
                    <Pill size="sm" tone="success">TLS</Pill>
                  {/if}
                  {#if route.tcp_bind}
                    <Pill size="sm" tone="neutral">TCP alias</Pill>
                  {/if}
                </div>
                <div class="threshold-line">
                  {#if route.upstream}
                    <span class="muted mono">{route.upstream}</span>
                  {/if}
                  {#if route.tcp_bind && route.tcp_target}
                    <span class="muted mono">{route.tcp_bind} → {route.tcp_target}</span>
                  {/if}
                  {#if route.expires_at_ms !== null}
                    <span class="muted tabular">
                      Lease {formatRemainingMs(route.expires_at_ms - now)} left
                    </span>
                  {/if}
                </div>
                {#if route.checkout}
                  <p class="muted mono">{route.checkout}</p>
                {/if}
              </div>
              {#if route.tls && route.url}
                <div class="row-actions">
                  <Button
                    variant="secondary"
                    size="sm"
                    onClick={() => void openInBrowser(route.url!)}
                  >
                    Open in browser
                  </Button>
                </div>
              {/if}
            </li>
          {/each}
        </ul>
      {/if}
    </section>
  {/if}
{/if}
