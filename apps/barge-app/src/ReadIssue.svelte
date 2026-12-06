<script lang="ts">
  import { Button, StatusIndicator } from "@inflatable-cookie/poodle-svelte";
  let {
    title,
    diagnostics,
    reading,
    onRetry,
  }: {
    title: string;
    diagnostics: Array<string>;
    reading: boolean;
    onRetry: () => void;
  } = $props();
</script>

<div class="read-issue">
  <div class="issue-heading">
    <div role="alert"><StatusIndicator status="warning" label={title} /></div>
    <Button variant="secondary" size="sm" disabled={reading} onClick={onRetry}>
      {reading ? "Retrying…" : "Retry"}
    </Button>
  </div>
  <details>
    <summary>Diagnostics</summary>
    <ul>
      {#each diagnostics as diagnostic, index (index)}
        <li>{diagnostic}</li>
      {/each}
    </ul>
  </details>
</div>
