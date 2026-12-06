<script lang="ts">
  import { Button, StatusIndicator } from "@inflatable-cookie/poodle-svelte";
  import ObservedAge from "./ObservedAge.svelte";

  let {
    title,
    at,
    now,
    reading,
    stale = false,
    retry = false,
    onRefresh,
  }: {
    title: string;
    at: number | null;
    now: number;
    reading: boolean;
    stale?: boolean;
    retry?: boolean;
    onRefresh: () => void;
  } = $props();
</script>

<header class="overview-heading">
  <div>
    <h1 tabindex="-1">{title}</h1>
    <p class="observed">
      {#if at !== null}
        Last read <ObservedAge {at} {now} />
        {#if stale}<StatusIndicator
            size="sm"
            status="warning"
            label="Stale"
          />{/if}
      {:else if reading}
        <span role="status">Checking {title.toLowerCase()}…</span>
      {/if}
    </p>
  </div>
  {#if !retry}
    <Button
      variant="secondary"
      size="sm"
      leadingIcon="refresh-cw"
      disabled={reading}
      onClick={onRefresh}
    >
      {reading ? "Refreshing…" : "Refresh"}
    </Button>
  {/if}
</header>
