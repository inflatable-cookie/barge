<script lang="ts">
  import { Button, Callout, Dialog, Spinner } from "@inflatable-cookie/poodle-svelte";
  import { formatRemainingMs } from "./format";
  import type { PairOutcome } from "./types";

  export interface PairingState {
    requestId: string;
    machineName: string;
    code: string;
    expiresAtUnixMs: number;
    status: PairOutcome | "error";
    error?: string;
    retry: () => void;
  }

  let { pairing, onClose }: {
    pairing: PairingState | null;
    onClose: () => void;
  } = $props();

  let now = $state(Date.now());
  $effect(() => {
    if (pairing?.status !== "pending") {return;}
    now = Date.now();
    const timer = setInterval(() => { now = Date.now(); }, 1000);
    return () => clearInterval(timer);
  });
</script>

<Dialog
  open={pairing !== null}
  onOpenChange={(open) => { if (!open) onClose(); }}
  title={pairing ? `Pair ${pairing.machineName}` : "Pair machine"}
  description={pairing?.status === "pending"
    ? `Check that ${pairing.machineName} shows the same code`
    : undefined}
  width="sm"
>
  {#if pairing}
    {#if pairing.status === "pending"}
      <div class="pair-code-panel">
        <div class="pair-code-box">
          <span class="pair-code" aria-label="Pairing code">{pairing.code}</span>
        </div>
        <p class="pair-instruction">
          Approve it from the notification on {pairing.machineName}, or run
          <code>barged pair</code> there.
        </p>
        <p class="pair-waiting">
          <Spinner size="sm" variant="ring" />
          <span>Waiting for approval… <span class="pair-time-left">{formatRemainingMs(pairing.expiresAtUnixMs - now)} left</span></span>
        </p>
      </div>
    {:else if pairing.status === "approved"}
      <Callout
        tone="success"
        announceMode="polite"
        title="Paired"
        message={`${pairing.machineName} is paired and ready.`}
      />
    {:else if pairing.status === "denied"}
      <Callout
        tone="danger"
        announceMode="assertive"
        title="Pairing denied"
        message={`The pairing request for ${pairing.machineName} was denied.`}
      />
    {:else if pairing.status === "expired"}
      <Callout
        tone="warning"
        announceMode="polite"
        title="Pairing expired"
        message={`The request for ${pairing.machineName} expired before it was approved. Choose Try again for a new code.`}
      />
    {:else}
      <Callout
        tone="danger"
        announceMode="assertive"
        title="Pairing failed"
        message={pairing.error ?? "Pairing could not be completed."}
      />
    {/if}
  {/if}
  {#snippet footer()}
    {#if pairing}
      <div class="dialog-actions dialog-actions-end">
        {#if pairing.status === "pending"}
          <Button variant="secondary" onClick={onClose}>Cancel</Button>
        {:else if pairing.status === "approved"}
          <Button variant="primary" onClick={onClose}>Done</Button>
        {:else}
          <Button variant="secondary" onClick={onClose}>Close</Button>
          <Button variant="primary" onClick={pairing.retry}>Try again</Button>
        {/if}
      </div>
    {/if}
  {/snippet}
</Dialog>
