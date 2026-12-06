<script lang="ts">
  import { Icon, StatusIndicator } from "@inflatable-cookie/poodle-svelte";
  import type { IconProp, StatusTone } from "@inflatable-cookie/poodle-svelte";

  let {
    itemKey,
    name,
    context,
    icon,
    status,
    value,
    selected = false,
    onSelect,
  }: {
    itemKey: string;
    name: string;
    context?: string;
    icon: IconProp;
    status?: { label: string; tone: StatusTone };
    value?: string;
    selected?: boolean;
    onSelect: (trigger: HTMLButtonElement) => void;
  } = $props();
  const id = $props.id();
</script>

<li>
  <button
    class="overview-row"
    type="button"
    aria-haspopup="dialog"
    aria-label={`Details for ${name}${context ? `, ${context}` : ""}`}
    aria-describedby={status || value ? `${id}-state` : undefined}
    data-item-key={itemKey}
    data-selected={selected}
    onclick={(event) => onSelect(event.currentTarget)}
  >
    <span class="row-icon"><Icon {icon} size="sm" /></span>
    <span class="row-labels">
      <strong>{name}</strong>
      {#if context}<span class="row-context">{context}</span>{/if}
    </span>
    <span class="row-reading" id={`${id}-state`}>
      <span class="row-state">
        {#if status}<StatusIndicator
            status={status.tone}
            label={status.label}
            size="sm"
          />{/if}
      </span>
      <span class="row-value">{value ?? ""}</span>
    </span>
    <Icon icon="chevron-right" size="sm" />
  </button>
</li>
