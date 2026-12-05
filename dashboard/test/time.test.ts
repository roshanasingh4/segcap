import { describe, expect, it } from "vitest";
import type { SegmentRow, SegmentState } from "../src/api/types";
import { buildMediaMap, formatClock, formatDuration, formatTimecode, mediaToSession, normalizeSegments, segmentAt, sessionToMedia } from "../src/lib/time";

const S = 10_000_000;

function seg(index: number, state: SegmentState, start = index * 10 * S, duration = 10 * S, recovered = false): SegmentRow {
  return { index, state, start_hns: start, duration_hns: duration, size_bytes: 1, sha256: "", recovered, error: null };
}

describe("timecode", () => {
  it("formats HH:MM:SS:FF at the session frame rate", () => {
    expect(formatTimecode(0, 30)).toBe("00:00:00:00");
    expect(formatTimecode(3723 * S + S / 2, 30)).toBe("01:02:03:15");
    expect(formatTimecode(S - 1, 60)).toBe("00:00:00:59");
  });
  it("formats clocks and durations", () => {
    expect(formatClock(75 * S)).toBe("1:15");
    expect(formatClock(3675 * S)).toBe("1:01:15");
    expect(formatDuration(38 * S)).toBe("38 s");
    expect(formatDuration(250 * S)).toBe("4 min 10 s");
    expect(formatDuration(4320 * S)).toBe("1 h 12 min");
  });
});

describe("normalizeSegments", () => {
  it("gives a lost tombstone the gap between its neighbours", () => {
    const rows = [seg(2, "verified"), seg(1, "lost", 0, 0), seg(0, "verified", 0, 8 * S)];
    const n = normalizeSegments(rows);
    expect(n.map((s) => s.index)).toEqual([0, 1, 2]);
    expect(n[1]).toMatchObject({ start_hns: 8 * S, duration_hns: 12 * S });
  });
  it("keeps a trailing tombstone at the previous end with zero length", () => {
    const n = normalizeSegments([seg(0, "verified"), seg(1, "lost", 0, 0)]);
    expect(n[1]).toMatchObject({ start_hns: 10 * S, duration_hns: 0 });
  });
});

describe("media map", () => {
  it("covers only the contiguous prefix of final segments", () => {
    const map = buildMediaMap([seg(0, "verified"), seg(1, "lost"), seg(2, "verified"), seg(3, "pending"), seg(4, "verified")]);
    expect(map.ranges.map((r) => [r.index, r.gap])).toEqual([
      [0, false],
      [1, true],
      [2, false],
    ]);
    expect(map.playableEnd).toBe(30 * S);
    expect(map.firstPending).toBe(3);
  });

  it("stops at a failed segment and at an index gap", () => {
    expect(buildMediaMap([seg(0, "verified"), seg(1, "failed"), seg(2, "verified")]).firstPending).toBe(1);
    expect(buildMediaMap([seg(0, "verified"), seg(2, "verified")]).firstPending).toBe(1);
  });

  it("maps media time to session time and back, across a recovered short segment", () => {
    const map = buildMediaMap([seg(0, "verified"), seg(1, "verified", 10 * S, 4 * S, true), seg(2, "verified", 20 * S)]);
    // Media 14 s is the start of segment 2, which starts at session 20 s.
    expect(mediaToSession(map, 14 * S)).toBe(20 * S);
    expect(mediaToSession(map, 12 * S)).toBe(12 * S);
    expect(sessionToMedia(map, 25 * S)).toBe(19 * S);
    // Session 16 s fell in the hole after the recovered segment.
    expect(sessionToMedia(map, 16 * S)).toBeNull();
    // Beyond the playlist.
    expect(sessionToMedia(map, 31 * S)).toBeNull();
  });

  it("finds the segment at a time", () => {
    const segs = [seg(0, "verified"), seg(1, "verified", 10 * S, 4 * S)];
    expect(segmentAt(segs, 12 * S)?.index).toBe(1);
    expect(segmentAt(segs, 15 * S)).toBeNull();
  });
});
