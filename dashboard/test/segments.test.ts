import { describe, expect, it } from "vitest";
import type { SegmentRow, SegmentState } from "../src/api/types";
import { CELL_STYLES, countSegments, eventLabel, markers, segmentLabel } from "../src/lib/segments";

const S = 10_000_000;
const seg = (index: number, state: SegmentState, recovered = false): SegmentRow => ({
  index,
  state,
  start_hns: index * 10 * S,
  duration_hns: 10 * S,
  size_bytes: 1,
  sha256: "",
  recovered,
  error: null,
});

describe("segment states", () => {
  it("has a style for every server state, each distinguishable without color", () => {
    const states: SegmentState[] = ["pending", "uploaded", "verified", "failed", "lost"];
    const shapes = states.map((s) => {
      const c = CELL_STYLES[s];
      return `${c.fill}|${c.outline}|${c.hatch}|${c.crossed}`;
    });
    expect(new Set(shapes).size).toBe(states.length);
  });

  it("labels recovered segments", () => {
    expect(segmentLabel({ state: "verified", recovered: false })).toBe("Verified");
    expect(segmentLabel({ state: "verified", recovered: true })).toBe("Verified, recovered after crash");
    expect(segmentLabel({ state: "pending", recovered: false })).toBe("Uploading");
  });

  it("counts pending as uploading and recovered on top of state", () => {
    const c = countSegments([seg(0, "verified"), seg(1, "verified", true), seg(2, "pending"), seg(3, "uploaded"), seg(4, "lost"), seg(5, "failed")]);
    expect(c).toEqual({ verified: 2, uploaded: 1, uploading: 1, failed: 1, lost: 1, recovered: 1 });
  });

  it("puts a crash marker at the end of a recovered segment and event markers at t_hns", () => {
    const m = markers([seg(0, "verified"), seg(1, "verified", true)], [
      { client_event_id: 1, kind: "logging_paused", received_at: "", detail: { t_hns: 5 * S } },
      { client_event_id: 2, kind: "crash_recovered", received_at: "", detail: {} },
    ]);
    expect(m.map((x) => [x.kind, x.t])).toEqual([
      ["event", 5 * S],
      ["crash", 20 * S],
    ]);
    expect(eventLabel({ kind: "logging_paused" })).toBe("Input logging paused");
    expect(eventLabel({ kind: "something_new" })).toBe("Something new");
  });
});
