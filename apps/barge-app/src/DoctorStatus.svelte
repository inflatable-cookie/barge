<script lang="ts">
  import { Callout, Pill, StatusIndicator, TimeAgo } from "@inflatable-cookie/poodle-svelte";
  import type { DoctorFinding, DoctorStatus } from "./types";

  let { status }: { status: DoctorStatus | null } = $props();

  function kindLabel(kind: DoctorFinding["kind"]): string {
    if (kind === "volume") {return "Volume";}
    if (kind === "binding") {return "Binding";}
    return "Misplaced area";
  }
</script>

<section class="area-section" aria-label="Doctor">
  <h2 class="section-label">Doctor</h2>
  {#if status?.error}
    <Callout tone="danger" title="Doctor could not be completed" message={status.error} />
  {/if}
  {#if status?.observation}
    <div class="doctor-summary">
      <StatusIndicator
        status={status.observation.findings === 0 ? "success" : "warning"}
        label={status.observation.findings === 0
          ? "Doctor OK"
          : `${status.observation.findings} ${status.observation.findings === 1 ? "finding" : "findings"}`}
      />
      <span class="muted">
        <TimeAgo datetime={status.observation.observed_at_unix_ms} live />{#if status.error} · earlier result{/if}
      </span>
    </div>
    {#if status.observation.items.length > 0}
      <ul class="data-list" aria-label="Doctor findings">
        {#each status.observation.items as item (`${item.kind}:${item.target}:${item.summary}`)}
          <li class="data-row">
            <div class="row-main">
              <div class="row-title">
                <strong>{item.target}</strong>
                <Pill size="sm" tone="warning">{kindLabel(item.kind)}</Pill>
              </div>
              <p class="row-sub">{item.summary}</p>
              {#if item.detail}
                <p class="muted mono">{item.detail}</p>
              {/if}
            </div>
          </li>
        {/each}
      </ul>
    {/if}
  {:else if !status?.error}
    <p class="muted">Doctor has not been checked.</p>
  {/if}
</section>
