<script lang="ts">
  import type { Snippet } from "svelte";
  let {
    label,
    value,
    children,
  }: { label: string; value?: string; children?: Snippet } = $props();
</script>

<div class="detail-fact">
  <dt>{label}</dt>
  <dd>{value}{@render children?.()}</dd>
</div>
