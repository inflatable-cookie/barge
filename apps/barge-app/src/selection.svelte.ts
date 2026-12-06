import { tick } from "svelte";

/** Keep selection and scroll in the mounted view while its dialog is open. */
export function itemSelection<T>() {
  let item = $state.raw<T | null>(null);
  let key = $state<string | null>(null);
  let trigger: HTMLButtonElement | undefined;
  let scroller: HTMLElement | null = null;
  let scrollTop = 0;

  return {
    get item() {
      return item;
    },
    get key() {
      return key;
    },
    open(record: T, element: HTMLButtonElement) {
      item = record;
      key = element.dataset.itemKey ?? null;
      trigger = element;
      scroller = element.closest("main");
      scrollTop = scroller?.scrollTop ?? 0;
    },
    async close() {
      item = null;
      await tick();
      if (item || !scroller?.isConnected) {
        return;
      }
      const row = Array.from(scroller.querySelectorAll<HTMLButtonElement>("[data-item-key]")).find(
        (element) => element.dataset.itemKey === key,
      );
      scroller.scrollTop = scrollTop;
      const control = trigger?.isConnected ? trigger : row;
      const collapsed = control?.closest("details:not([open])");
      const target =
        collapsed?.querySelector<HTMLElement>("summary") ?? control ?? scroller.querySelector("h1");
      target?.focus({ preventScroll: true });
    },
  };
}
