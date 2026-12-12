<script lang="ts">
  import { Button, Pill } from "@inflatable-cookie/poodle-svelte";
  import { formatBytes } from "./format";
  import { observedAge } from "./machineModel";
  import ObservedAge from "./ObservedAge.svelte";
  import type { StorageRoot } from "./types";

  let {
    roots,
    now,
    measuring,
    onCopy,
  }: {
    roots: Array<StorageRoot>;
    now: number;
    measuring: boolean;
    onCopy: (path: string) => void;
  } = $props();

  function expiry(at: number) {
    if (at <= now) {
      return now - at < 5000 ? "Expired just now" : `Expired ${observedAge(at, now)}`;
    }
    const remaining = Math.ceil((at - now) / 60_000);
    if (remaining >= 1440) {
      return `Expires in ${Math.floor(remaining / 1440)} d`;
    }
    if (remaining >= 60) {
      return `Expires in ${Math.floor(remaining / 60)} h`;
    }
    return `Expires in ${remaining} min`;
  }
</script>

<section class="root-list" aria-label="Roots">
  <h3>Roots{roots.length ? ` · ${roots.length}` : ""}</h3>
  {#if roots.length}
    <ul>
      {#each roots as root (root.path)}
        <li>
          <div class="root-identity">
            <strong>{root.label}</strong>
            <span class="muted">{root.id} · Last used <ObservedAge at={root.last_used_unix_ms} {now} />{root.on_volume ? "" : " · Fallback"}</span>
          </div>
          <div class="root-reading">
            {#if root.held}
              <Pill size="sm" tone="warning">Held</Pill>
            {:else if root.pinned}
              <Pill size="sm" tone="warning">Pinned</Pill>
            {:else if root.expires_unix_ms !== undefined}
              <Pill size="sm" tone={root.expires_unix_ms <= now ? "warning" : "neutral"}>
                {expiry(root.expires_unix_ms)}
              </Pill>
            {/if}
            <span class="tabular size">
              {#if root.bytes_approximate && root.bytes === 0}
                <span class="muted">{measuring ? "Measuring…" : "Size unknown"}</span>
              {:else}{root.bytes_approximate ? "≥ " : ""}{formatBytes(root.bytes)}{/if}
            </span>
            <Button size="sm" variant="ghost" ariaLabel={`Copy path for ${root.label} (${root.id})`} onClick={() => onCopy(root.path)}>
              Copy path
            </Button>
          </div>
        </li>
      {/each}
    </ul>
  {:else}
    <p class="muted">No roots recorded</p>
  {/if}
</section>

<style>
  .root-list {
    margin-block-start: var(--poodle-space-inline-md);
    font-size: 13px;
  }

  h3, p, ul {
    margin: 0;
  }

  h3 {
    font-size: inherit;
    margin-block-end: 6px;
  }

  ul {
    list-style: none;
    padding: 0;
  }

  li {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    justify-content: space-between;
    gap: 4px 12px;
    padding-block: 7px;
    border-top: 1px solid var(--poodle-color-border-subtle);
  }

  .root-identity {
    display: grid;
    gap: 2px;
    flex: 1 1 10rem;
    min-width: 0;
    overflow-wrap: anywhere;
  }

  .root-identity .muted {
    font-size: 12px;
  }

  .root-reading {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 4px 8px;
    margin-inline-start: auto;
  }

  .size {
    white-space: nowrap;
  }
</style>
