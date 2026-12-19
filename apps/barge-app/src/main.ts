import { mount } from "svelte";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import App from "./App.svelte";
import type {
  AppApi,
  CleanupPreview,
  ContainerReleasePreview,
  DiscoveredMachineView,
  DoctorStatus,
  HousekeepingPreview,
  MachineView,
  NetworkSnapshot,
  PairPollView,
  PairStartView,
  PairedClientView,
  PendingPairPrompt,
  Preferences,
  StorageOverview,
  StorageArea,
  WorkSnapshot,
} from "./types";
import "@inflatable-cookie/poodle-core/tokens/styles.css";
import "@inflatable-cookie/poodle-core/tokens/themes.css";
import "./style.css";

const api: AppApi = {
  storageOverview: () => invoke<StorageOverview>("storage_overview"),
  storageAreas: (measureMissing) => invoke<Array<StorageArea>>("storage_areas", { measureMissing }),
  storageCleanupPreview: () => invoke<CleanupPreview>("storage_cleanup_preview"),
  storageHousekeepingPreview: () => invoke<HousekeepingPreview>("storage_housekeeping_preview"),
  storageCancelHousekeepingPreview: () => invoke("storage_cancel_housekeeping_preview"),
  doctorStatus: () => invoke<DoctorStatus>("doctor_status"),
  appVersion: () => invoke("app_version"),
  workStatus: () => invoke<WorkSnapshot>("work_status"),
  stopService: (machine, id) => invoke("work_service_stop", { machine, id }),
  renewService: (machine, id) => invoke("work_service_renew", { machine, id }),
  releaseContainer: (id, undetermined = false) =>
    invoke("work_container_release", { id, undetermined }),
  containerReleasePreview: (id) =>
    invoke<ContainerReleasePreview>("work_container_release_preview", { id }),
  networkStatus: () => invoke<NetworkSnapshot>("network_status"),
  openUrl: (url) => invoke("open_url", { url }),
  preferences: () => invoke<Preferences>("preferences_get"),
  savePreferences: (preferences) => invoke<Preferences>("preferences_set", { preferences }),
  openWindow: () => invoke("open_main_window"),
  quit: () => invoke("quit_app"),
  machines: () => invoke<Array<MachineView>>("machines_list"),
  watchMachines: (onChange) => listen("machines-changed", onChange),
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
const views = ["storage", "machines", "work", "network", "settings"];
const hashView = location.hash.slice(1);
if (target) {
  mount(App, {
    target,
    props: { api, initialView: views.includes(hashView) ? hashView : "machines" },
  });
}
