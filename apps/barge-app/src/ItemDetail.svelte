<script lang="ts">
  import type { Snippet } from "svelte";
  import { Dialog } from "@inflatable-cookie/poodle-svelte";

  let {
    title,
    context,
    open,
    onClose,
    children,
  }: {
    title: string;
    context?: string;
    open: boolean;
    onClose: () => void;
    children: Snippet;
  } = $props();
</script>

<Dialog
  {open}
  {title}
  description={context}
  width="md"
  contentClassName="item-detail"
  overlayClassName="item-detail-overlay"
  showCloseButton
  closeLabel={`Close details for ${title}`}
  initialFocus=".item-detail-body"
  onOpenChange={(value) => {
    if (!value) {
      onClose();
    }
  }}
>
  <div class="item-detail-body" tabindex="-1">
    {@render children()}
  </div>
</Dialog>
