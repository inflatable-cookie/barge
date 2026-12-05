import { mount } from "svelte";
import { invoke } from "@tauri-apps/api/core";
import App from "./App.svelte";
import type {
  AppApi,
  DiscoveredMachineView,
  DoctorStatus,
  MachineView,
  PairPollView,
  PairStartView,
  PairedClientView,
  PendingPairPrompt,
  Preferences,
  VolumeSummary,
} from "./types";
import "@inflatable-cookie/poodle-core/tokens/styles.css";
import "@inflatable-cookie/poodle-core/tokens/themes.css";
import "./style.css";

const api: AppApi = {
  volumes: () => invoke<Array<VolumeSummary>>("storage_volumes"),
  doctorStatus: () => invoke<DoctorStatus>("doctor_status"),
  preferences: () => invoke<Preferences>("preferences_get"),
  savePreferences: (preferences) => invoke<Preferences>("preferences_set", { preferences }),
  openWindow: () => invoke("open_main_window"),
  quit: () => invoke("quit_app"),
  machines: () => invoke<Array<MachineView>>("machines_list"),
  refreshMachines: () => invoke<Array<MachineView>>("machines_refresh"),
  discoverMachines: () => invoke<Array<DiscoveredMachineView>>("machines_discover"),
  startPair: (input) => invoke<PairStartView>("machines_pair_start", { input }),
  pollPair: (requestId) => invoke<PairPollView>("machines_pair_poll", { requestId }),
  cancelPair: (requestId) => invoke("machines_pair_cancel", { requestId }),
  pendingPairs: () => invoke<Array<PendingPairPrompt>>("machines_pending_pairs"),
  approvePair: (machineName, requestId) =>
    invoke("machines_approve_pair", { machineName, requestId }),
  denyPair: (machineName, requestId) => invoke("machines_deny_pair", { machineName, requestId }),
  machineClients: (name) => invoke<Array<PairedClientView>>("machines_clients", { name }),
  revokeClient: (name, clientId) => invoke("machines_revoke_client", { name, clientId }),
  removeMachine: (name) => invoke("machines_remove", { name }),
  beginMachineAction: (name, operation) =>
    invoke<Array<MachineView>>("machines_begin", { name, operation }),
  machineAction: (name, operation) => invoke("machines_action", { name, operation }),
  presenceAllow: (name) => invoke("machines_presence_allow", { name }),
  presenceAuto: (name) => invoke("machines_presence_auto", { name }),
  moonlight: () => invoke("open_moonlight"),
};
declare global {
  interface Window {
    __BARGE_CHROME__?: string;
  }
}

// The window builder marks a frameless macOS window (commands/window.rs).
if (window.__BARGE_CHROME__ === "overlay") {
  document.documentElement.dataset.chrome = "overlay";
}
const target = document.getElementById("app");
// The menu opens the window on a view by its hash (see commands/window.rs).
const views = ["machines", "storage", "activity", "settings"];
const hashView = location.hash.slice(1);
if (target) {
  mount(App, {
    target,
    props: { api, initialView: views.includes(hashView) ? hashView : "machines" },
  });
}
