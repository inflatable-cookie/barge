import { describe, expect, it } from "vitest";
import { hasNothingToReclaim, isPreviewFresh, pruneEstimate } from "./storagePreview";
import type { CleanupPreview } from "./types";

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
} as const satisfies Extract<CleanupPreview["housekeeping"], { state: "ready" }>["report"];

const emptyPreview: CleanupPreview = {
  prune: [
    { volume: "disk", state: "ready", report: pruneReport },
    { volume: "archive", state: "skipped", reason: "Volume absent" },
  ],
  housekeeping: { state: "ready", report: housekeepingReport },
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
      housekeeping: {
        state: "ready",
        report: { ...housekeepingReport, reclaimed_bytes: 40, reclaimed_entries: 1 },
      },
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
    expect(hasNothingToReclaim(emptyPreview)).toBe(true);
  });

  it("requires a result for each available policy", () => {
    expect(
      hasNothingToReclaim({
        ...emptyPreview,
        housekeeping: { state: "failed", error: "bad config" },
      }),
    ).toBe(false);
    expect(
      hasNothingToReclaim({
        ...emptyPreview,
        prune: [{ volume: "disk", state: "failed", error: "mount changed" }],
      }),
    ).toBe(false);
  });

  it.each([{ complete: false }, { straggler_scan_incomplete: true }, { reclaimed_entries: 1 }])(
    "requires a completed, empty housekeeping report (%j)",
    (fields) => {
      expect(
        hasNothingToReclaim({
          ...emptyPreview,
          housekeeping: { state: "ready", report: { ...housekeepingReport, ...fields } },
        }),
      ).toBe(false);
    },
  );
});
