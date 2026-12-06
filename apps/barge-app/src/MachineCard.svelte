<script lang="ts">
  import { Card, IconButton, Menu, Pill, StatusIndicator, Switch } from '@inflatable-cookie/poodle-svelte';
import type { MenuItem } from '@inflatable-cookie/poodle-svelte';
  import { offerIcons } from "./icons";
  import { awakeUntilLabel, countdownSeconds, offerLabel, powerButton, secondaryOffers, stateLabel, tone } from "./machineModel";
  import type { MachineView, Offer } from "./types";

  let { machine, now, busy, stale, presencePending, onPresenceChange, onOffer, onDetails }: {
    machine: MachineView;
    now: number;
    busy: boolean;
    stale: boolean;
    presencePending: boolean;
    onPresenceChange: (allow: boolean) => void;
    onOffer: (offer: Offer) => void;
    onDetails: () => void;
  } = $props();

  let status = $derived(machine.status);
  let power = $derived(powerButton(status, now, machine.kind));
  let awakeUntil = $derived(status.phase === "awake" ? awakeUntilLabel(machine.keep_awake_until_unix_ms, now) : null);
  /** The ring runs while a countdown or a send is in flight, and nothing else repeats it. */
  let ring = $derived(busy || status.waiting || status.phase === "pending");
  /** Everything the state offers beside the power button, then Details. */
  let actions = $derived(secondaryOffers(status));
  let menu = $derived<Array<MenuItem>>([
    ...actions.map((offer) => ({ value: offer, label: offerLabel(offer, machine.kind), disabled: busy || stale })),
    ...(actions.length > 0 ? [{ value: "separator", label: "", kind: "separator" as const }] : []),
    { value: "details", label: "Details" },
  ]);
  let actionName = $derived(power.offer === "cancel" ? `${power.tooltip} on ${machine.name}` : `${power.label} ${machine.name}`);
  let announcement = $derived(status.phase === "pending" ? `${machine.name}: Power action pending` :
    `${machine.name}: ${stateLabel({ ...status, last_seen_unix_ms: null }, 0, machine.kind)}`);
  let unreachablePending = $derived(status.phase === "pending" && !machine.reachable);
  const presenceNoteId = $props.id();
  let presenceExpiry = $derived(machine.presence_override_expires_at_unix_ms);
  let presenceAllowed = $derived(machine.presence_override && (presenceExpiry === null || presenceExpiry > now));
  let switchChecked = $state(false);
  $effect(() => {
    // The switch responds to the click immediately, then follows the daemon's observation.
    if (!presencePending) {switchChecked = presenceAllowed;}
  });
  let holdActive = $derived((machine.presence_hold_until_unix_ms ?? 0) > now);
  let presenceNote = $derived.by(() => {
    if (presencePending) {return "Updating presence…";}
    if (holdActive) {return "A client presence hold is active.";}
    if (!presenceAllowed || presenceExpiry === null) {return null;}
    const seconds = countdownSeconds(presenceExpiry, now);
    return seconds < 60 ? `${seconds} s left` : `${Math.ceil(seconds / 60)} min left`;
  });
</script>

<Card variant="outlined" ariaLabel={`${machine.name} machine`}>
  <div class="machine">
    <div class="power" data-tone={tone(status)} data-waiting={ring}>
      <IconButton
        variant="secondary"
        icon={offerIcons[power.icon]}
        ariaLabel={actionName}
        tooltip={actionName}
        tooltipPlacement="bottom"
        disabled={busy || power.offer === null || (stale && power.offer !== "cancel")}
        onClick={() => { if (power.offer) onOffer(power.offer); }}
      />
      {#if power.offer}<span class="power-caption" aria-hidden="true">{power.label}</span>{/if}
    </div>
    <div class="body">
      <div class="head">
        <div class="identity">
          <h2>{machine.name}</h2>
          {#if machine.kind === "vm"}<Pill size="sm" tone="neutral">{machine.vm_provider ? `${machine.vm_provider} VM` : "VM"}</Pill>{/if}
          {#if machine.display_only}<Pill size="sm" tone="neutral">Display only</Pill>{/if}
        </div>
        <div class="actions-menu">
          <Menu items={menu} size="sm" placement="bottom-end" ariaLabel={`${machine.name} actions`} triggerAriaLabel={`Actions for ${machine.name}`} onAction={(value) => { if (value === "details") onDetails(); else { const action = actions.find((offer) => offer === value); if (action) onOffer(action); } }}>
            {#snippet trigger()}
              <IconButton variant="ghost" size="sm" icon="ellipsis" ariaLabel={`Actions for ${machine.name}`} tooltip="More actions" />
            {/snippet}
          </Menu>
        </div>
      </div>
      <StatusIndicator status={tone(status)} label={stateLabel(status, now, machine.kind)} />
      <span class="sr-only" role="status">{announcement}</span>
      <p class="muted">{machine.mode === "lan" ? "LAN" : "Tailscale"}{machine.platform ? ` · ${machine.platform}` : ""}</p>
      {#if awakeUntil}<p class="note">{awakeUntil}</p>{/if}
      {#if machine.presence_supported}
      <div class="presence-control">
        <Switch
          label="Allow runs while active"
          size="sm"
          bind:checked={switchChecked}
          disabled={busy || presencePending || !machine.reachable || holdActive}
          describedBy={presenceNote ? presenceNoteId : null}
          onCheckedChange={onPresenceChange}
        />
        {#if presenceNote}<p class="muted" id={presenceNoteId}>{presenceNote}</p>{/if}
      </div>
      {/if}
      {#if unreachablePending}
        <p class="note">Can't reach the machine. A cancel can't be confirmed until it answers again.</p>
      {/if}
    </div>
  </div>
</Card>

<style>
  .identity { display: flex; flex-wrap: wrap; align-items: center; gap: 6px; min-width: 0; }

  .presence-control {
    display: flex;
    flex-direction: column;
    gap: 2px;
    margin-top: 4px;
  }

  .presence-control p {
    margin: 0;
  }
</style>
