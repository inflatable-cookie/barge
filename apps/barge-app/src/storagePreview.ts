import type { CleanupPreview, HousekeepingPreview } from "./types";

const previewLifetimeMs = 60_000;

export function isPreviewFresh(
  preview: { at: number | null; reading: boolean; error: string | null },
  sameRefresh: boolean,
  now: number,
): boolean {
  if (preview.at === null || preview.reading || preview.error !== null) {
    return false;
  }
  return sameRefresh && now - preview.at < previewLifetimeMs;
}

export function pruneEstimate(
  preview: CleanupPreview,
): { bytes: number; approximate: boolean } | null {
  let bytes = 0;
  let approximate = false;
  // Each prune covers a different volume.
  for (const pass of preview.prune) {
    if (pass.state === "failed") {
      return null;
    }
    if (pass.state === "ready") {
      bytes += pass.report.freed_bytes;
      approximate ||= pass.report.evicted.some((root) => root.bytes_approximate);
    }
  }
  return bytes > 0 ? { bytes, approximate } : null;
}

export function hasNothingToReclaim(
  preview: CleanupPreview,
  housekeeping: HousekeepingPreview,
): boolean {
  if (housekeeping.state !== "ready") {
    return false;
  }
  const report = housekeeping.report;
  if (
    !report.complete ||
    report.straggler_scan_incomplete ||
    report.reclaimed_entries > 0 ||
    report.entry_error
  ) {
    return false;
  }
  if (report.stragglers.some(({ action }) => action === "would_delete" || action === "pending")) {
    return false;
  }
  return preview.prune.every(
    (pass) =>
      pass.state === "skipped" || (pass.state === "ready" && pass.report.evicted.length === 0),
  );
}
