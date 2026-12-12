<script lang="ts">
  import { Button } from "@inflatable-cookie/poodle-svelte";
  import DetailFact from "./DetailFact.svelte";

  let {
    label,
    value,
    path,
    onCopy,
  }: {
    label: string;
    value: string | undefined;
    path: string | undefined;
    onCopy: (path: string) => void;
  } = $props();
</script>

<DetailFact {label}>
  <div class="path-fact">
    <span>{value}</span>
    {#if path}
      <Button size="sm" variant="ghost" ariaLabel={`Copy ${label.toLowerCase()} path`} onClick={() => onCopy(path)}>
        Copy path
      </Button>
    {/if}
  </div>
</DetailFact>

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
</style>
