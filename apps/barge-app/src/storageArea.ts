import { formatBytes } from "./format";
import type { AreaStatus } from "./types";

export function areaState(item: AreaStatus, isScratch: boolean, measuring: boolean) {
  if (item.unavailable) {
    return { label: "Unavailable", tone: "warning" as const };
  }
  if (item.fallback) {
    return { label: "Fallback", tone: "warning" as const };
  }
  if (item.soft_cap_bytes !== undefined && item.bytes > item.soft_cap_bytes) {
    return { label: "Over soft cap", tone: "warning" as const };
  }
  if (isScratch && item.unmeasured_roots) {
    return {
      label: measuring ? "Measuring" : "Partial size",
      tone: measuring ? ("pending" as const) : ("warning" as const),
    };
  }
  return undefined;
}

export function areaValue(item: AreaStatus) {
  if (
    item.unavailable ||
    (item.unmeasured_roots === item.roots && item.bytes === 0 && item.roots > 0)
  ) {
    return "—";
  }
  return `${item.unmeasured_roots ? "≥ " : ""}${formatBytes(item.bytes)}`;
}
