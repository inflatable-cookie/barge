import { describe, expect, it } from "vitest";
import { hasNothingToReclaim, isPreviewFresh, pruneEstimate } from "./storagePreview";
import type { CleanupPreview, HousekeepingPreview } from "./types";

const pruneReport = {
  free_before_bytes: 100,
  free_after_bytes: 100,
  target_bytes: 100,
  floor_bytes: 0,
  freed_bytes: 0,
  evicted: [],
  kept: [],
};

const housekeepingReport = {
  reclaimed_bytes: 0,
  reclaimed_entries: 0,
  complete: true,
  deleted: [],
  kept: [],
  straggler_mode: "report",
  straggler_scan_incomplete: false,
  stragglers: [],
  excluded: [],
} as const satisfies Extract<HousekeepingPreview, { state: "ready" }>["report"];

const emptyHousekeeping: HousekeepingPreview = {
  state: "ready",
  report: housekeepingReport,
};

const emptyPreview: CleanupPreview = {
  prune: [
    { volume: "disk", state: "ready", report: pruneReport },
    { volume: "archive", state: "skipped", reason: "Volume absent" },
  ],
};

describe("cleanup preview freshness", () => {
  it("expires after one minute and on a new Storage refresh", () => {
    const observation = { at: 100, reading: false, error: null };
    expect(isPreviewFresh(observation, true, 60_099)).toBe(true);
    expect(isPreviewFresh(observation, true, 60_100)).toBe(false);
    expect(isPreviewFresh(observation, false, 100)).toBe(false);
  });

  it("requires a successful finished observation", () => {
    const observation = { at: 100, reading: false, error: null };
    expect(isPreviewFresh({ ...observation, at: null }, true, 100)).toBe(false);
    expect(isPreviewFresh({ ...observation, reading: true }, true, 100)).toBe(false);
    expect(isPreviewFresh({ ...observation, error: "offline" }, true, 100)).toBe(false);
  });
});

describe("prune estimate", () => {
  it("adds present volumes and keeps a lower bound without adding housekeeping", () => {
    const root = {
      area: "builder/outputs",
      id: "old",
      label: "old",
      path: "/disk/old",
      reason: "reserve",
      bytes: 40,
      bytes_approximate: true,
    } as const;
    const preview: CleanupPreview = {
      prune: [
        ...emptyPreview.prune,
        {
          volume: "cache",
          state: "ready",
          report: { ...pruneReport, freed_bytes: 40, evicted: [root] },
        },
        {
          volume: "ram",
          state: "ready",
          report: {
            ...pruneReport,
            freed_bytes: 60,
            evicted: [{ ...root, bytes: 60, bytes_approximate: false, path: "/ram/old" }],
          },
        },
      ],
    };
    expect(pruneEstimate(preview)).toEqual({ bytes: 100, approximate: true });
    expect(
      pruneEstimate({
        ...preview,
        prune: [...preview.prune, { volume: "busy", state: "failed", error: "mount changed" }],
      }),
    ).toBeNull();
    expect(pruneEstimate(emptyPreview)).toBeNull();
  });
});

describe("nothing to reclaim", () => {
  it("accepts a complete empty preview with an absent volume", () => {
    expect(hasNothingToReclaim(emptyPreview, emptyHousekeeping)).toBe(true);
  });

  it("requires a result for each available policy", () => {
    expect(hasNothingToReclaim(emptyPreview, { state: "failed", error: "bad config" })).toBe(false);
    expect(
      hasNothingToReclaim(
        { prune: [{ volume: "disk", state: "failed", error: "mount changed" }] },
        emptyHousekeeping,
      ),
    ).toBe(false);
  });

  it.each([
    { complete: false },
    { straggler_scan_incomplete: true },
    { reclaimed_entries: 1 },
    { entry_error: "cannot create the trash" },
  ])("requires a completed, empty housekeeping report (%j)", (fields) => {
    expect(
      hasNothingToReclaim(emptyPreview, {
        state: "ready",
        report: { ...housekeepingReport, ...fields },
      }),
    ).toBe(false);
  });
});
