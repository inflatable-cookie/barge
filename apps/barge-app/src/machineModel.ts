//! How a machine's state reads in the window. The states and the offers come
//! from the Rust state model (`machine_state.rs`); this file only words them.
//! The card menu's labels are plain ("Restart"); the native menu keeps its
//! ellipses (`menu_plan.rs`), so the two wordings differ on purpose.

import type { MachineKind, MachineStatus, Offer } from "./types";

export type Tone = "neutral" | "info" | "success" | "warning" | "danger" | "pending";

export function countdownSeconds(deadline: number, now: number): number {
  return Math.max(0, Math.ceil((deadline - now) / 1000));
}

/** Format an active post-run awake deadline in the operator's local time. */
export function awakeUntilLabel(deadline: number | null, now: number): string | null {
  if (deadline === null || deadline <= now) {
    return null;
  }
  const time = new Date(deadline).toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  return `Awake until ${time}`;
}

export function stateLabel(
  status: MachineStatus,
  now: number,
  kind: MachineKind = "machine",
): string {
  switch (status.phase) {
    case "offline": {
      // The last observation folds into the label, so the card needs no
      // separate last-seen line. A fresh or future stamp reads plain.
      if (status.last_seen_unix_ms === null) {
        return "Offline";
      }
      if (now - status.last_seen_unix_ms < 5000) {
        return "Offline";
      }
      return `Offline for ${offlineFor(status.last_seen_unix_ms, now)}`;
    }
    case "checking":
      return "Checking…";
    case "waking":
      return "Waking…";
    case "awake":
      return "Awake";
    case "unknown":
      return "Unknown";
    case "did_not_wake":
      return "Didn't wake";
    case "still_on":
      return "Still on";
    case "restarting":
      return "Restarting…";
    case "going_down":
      return status.action === "shutdown"
        ? kind === "vm"
          ? "Stopping…"
          : "Shutting down…"
        : status.action === "unknown"
          ? "Power action in progress…"
          : "Going to sleep…";
    case "pending": {
      const verb =
        status.action === "restart"
          ? "Restarting"
          : status.action === "shutdown"
            ? kind === "vm"
              ? "Stopping"
              : "Shutting down"
            : status.action === "unknown"
              ? "Power action"
              : "Sleeping";
      const seconds =
        status.deadline_unix_ms === null ? 0 : countdownSeconds(status.deadline_unix_ms, now);
      return `${verb} in ${seconds} s`;
    }
  }
}

export function tone(status: MachineStatus): Tone {
  switch (status.phase) {
    case "awake":
      return "success";
    case "checking":
    case "waking":
    case "pending":
    case "going_down":
    case "restarting":
      return "pending";
    case "did_not_wake":
    case "still_on":
      return "warning";
    default:
      return "neutral";
  }
}

export function offerLabel(offer: Offer, kind: MachineKind = "machine"): string {
  switch (offer) {
    case "wake":
      return "Wake";
    case "sleep":
      return "Sleep";
    case "restart":
      return "Restart";
    case "shutdown":
      return kind === "vm" ? "Stop" : "Shut down";
    case "cancel":
      return "Cancel";
    case "moonlight":
      return "Open Moonlight";
  }
}

/** The one most likely action, shown prominently: Wake, Sleep or Cancel. */
function primaryOffer(status: MachineStatus): Offer | null {
  if (status.phase === "checking") {
    return null;
  }
  return (
    (["wake", "sleep", "cancel"] as const).find((offer) => status.offers.includes(offer)) ?? null
  );
}

/** Restart and shut down name the machine and ask first. */
export function needsConfirmation(offer: Offer): boolean {
  return offer === "restart" || offer === "shutdown";
}

/**
 * How long ago an observation was, on the app's own clock. A last observation
 * is never in the future: if the clocks disagree slightly, it reads "now".
 * (Poodle's `TimeAgo` keeps a private clock that ticks every 30 s, so a fresh
 * poll read as "in 5s"; this follows the window's one-second clock instead.)
 */
export function observedAge(at: number, now: number): string {
  const seconds = Math.floor(Math.max(0, now - at) / 1000);
  if (seconds < 5) {
    return "now";
  }
  if (seconds < 60) {
    return `${seconds} s ago`;
  }
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) {
    return `${minutes} min ago`;
  }
  const hours = Math.floor(minutes / 60);
  if (hours < 24) {
    return `${hours} h ago`;
  }
  return `${Math.floor(hours / 24)} d ago`;
}

/**
 * How long the machine has been offline, from its last observation: "27 s",
 * "5 min", "2 h", "3 d". The stamp is clamped, never in the future.
 */
function offlineFor(at: number, now: number): string {
  const seconds = Math.floor(Math.max(0, now - at) / 1000);
  if (seconds < 60) {
    return `${seconds} s`;
  }
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) {
    return `${minutes} min`;
  }
  const hours = Math.floor(minutes / 60);
  if (hours < 48) {
    return `${hours} h`;
  }
  return `${Math.floor(hours / 24)} d`;
}

/** The power button shows an action's icon, even while it waits on one. */
type PowerIcon = Exclude<Offer, "moonlight">;

/** The card's large round button, in the avatar position. */
export interface PowerButton {
  /** What a press sends, or null while there is nothing to press. */
  offer: Offer | null;
  icon: PowerIcon;
  label: string;
  tooltip: string;
}

/**
 * Wake when offline, Sleep when awake, Cancel while a countdown runs.
 * Otherwise the machine is waiting (or unknown): the button shows what is
 * happening and can't be pressed.
 */
export function powerButton(
  status: MachineStatus,
  now: number,
  kind: MachineKind = "machine",
): PowerButton {
  const offer = primaryOffer(status);
  if (offer === "cancel") {
    const action =
      status.action === "restart" ? "restart" : status.action === "shutdown" ? "shutdown" : "sleep";
    const actionLabel = action === "shutdown" ? (kind === "vm" ? "stop" : "shut down") : action;
    return {
      offer,
      icon: "cancel",
      label: "Cancel",
      tooltip: `Cancel the ${actionLabel}`,
    };
  }
  if (offer === "wake") {
    return { offer, icon: "wake", label: "Wake", tooltip: "Wake" };
  }
  if (offer === "sleep") {
    return { offer, icon: "sleep", label: "Sleep", tooltip: "Sleep" };
  }
  const label = stateLabel(status, now, kind);
  const icon: PowerIcon =
    status.phase === "restarting"
      ? "restart"
      : status.phase === "going_down"
        ? status.action === "shutdown"
          ? "shutdown"
          : "sleep"
        : "wake";
  return { offer: null, icon, label, tooltip: label };
}

/** The smaller actions beside the power button: everything else the state offers. */
export function secondaryOffers(status: MachineStatus): Array<Offer> {
  const primary = primaryOffer(status);
  return status.offers.filter((offer) => offer !== primary);
}
