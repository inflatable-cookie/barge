<script lang="ts">
  import type { Snippet } from "svelte";
  import { Skeleton } from "@inflatable-cookie/poodle-svelte";

  let {
    title,
    count,
    loading = false,
    empty,
    children,
  }: {
    title: string;
    count?: number;
    loading?: boolean;
    empty?: string;
    children?: Snippet;
  } = $props();
  const id = $props.id();
</script>

<section class="overview-group" aria-labelledby={id} aria-busy={loading}>
  <div class="group-heading">
    <h2 {id}>
      {title}{#if count}<span class="group-count">{count}</span>{/if}
    </h2>
  </div>
  {#if loading}
    <div class="group-placeholder" aria-hidden="true">
      <Skeleton width="8rem" height="0.8rem" />
      <Skeleton width="4rem" height="0.8rem" />
    </div>
  {:else if empty}
    <p class="muted">{empty}</p>
  {:else}
    {@render children?.()}
  {/if}
</section>
