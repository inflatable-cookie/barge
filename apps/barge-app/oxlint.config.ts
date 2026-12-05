import cloudflare from "@cloudflare/oxlint-config";
import { defineConfig } from "oxlint";

export default defineConfig({
  ...cloudflare,
  // Svelte 5 runes are compiler-injected globals inside .svelte files.
  globals: {
    $state: "readonly",
    $derived: "readonly",
    $props: "readonly",
    $effect: "readonly",
  },
});
