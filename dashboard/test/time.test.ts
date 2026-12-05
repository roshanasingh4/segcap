import { describe, expect, it } from "vitest";
import type { SegmentRow, SegmentState } from "../src/api/types";
import { buildMediaMap, formatClock, formatDuration, formatTimecode, mediaToSession, normalizeSegments, resolveSeek, segmentAt, sessionToMedia } from "../src/lib/time";

const S = 10_000_000;

function seg(index: number, state: SegmentState, start = index * 10 * S, duration = 10 * S, recovered = false): SegmentRow {
  return { index, state, start_hns: start, duration_hns: duration, size_bytes: 1, sha256: "", recovered, error: null, fragment_count: null, width: null, height: null, has_audio: null, uploaded_at: null, verified_at: null };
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
  const T = 10 * S;
  it("gives a lost tombstone the gap between its neighbours", () => {
    const rows = [seg(2, "verified"), seg(1, "lost", 0, 0), seg(0, "verified", 0, 8 * S)];
    const n = normalizeSegments(rows, T);
    expect(n.map((s) => s.index)).toEqual([0, 1, 2]);
    expect(n[1]).toMatchObject({ start_hns: 8 * S, duration_hns: 12 * S });
  });
  it("splits the gap evenly across consecutive lost segments", () => {
    const n = normalizeSegments([seg(0, "verified"), seg(1, "lost", 0, 0), seg(2, "lost", 0, 0), seg(3, "verified", 30 * S)], T);
    expect(n.map((s) => [s.start_hns, s.duration_hns])).toEqual([
      [0, 10 * S],
      [10 * S, 10 * S],
      [20 * S, 10 * S],
      [30 * S, 10 * S],
    ]);
  });
  it("starts a leading lost segment at zero", () => {
    const n = normalizeSegments([seg(0, "lost", 0, 0), seg(1, "verified", 10 * S)], T);
    expect(n[0]).toMatchObject({ start_hns: 0, duration_hns: 10 * S });
  });
  it("gives trailing lost segments the segment target", () => {
    const n = normalizeSegments([seg(0, "verified"), seg(1, "lost", 0, 0), seg(2, "lost", 0, 0)], T);
    expect(n.slice(1).map((s) => [s.start_hns, s.duration_hns])).toEqual([
      [10 * S, T],
      [20 * S, T],
    ]);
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

describe("resolveSeek", () => {
  const map = buildMediaMap([seg(0, "verified", 0, 4 * S), seg(1, "verified", 10 * S), seg(2, "lost", 20 * S), seg(3, "verified", 30 * S), seg(4, "pending", 40 * S)]);
  it("plays inside a verified segment", () => {
    expect(resolveSeek(map, 12 * S)).toEqual({ kind: "ok", t: 12 * S });
  });
  it("snaps out of a hole after a short segment", () => {
    expect(resolveSeek(map, 6 * S)).toEqual({ kind: "hole", t: 10 * S });
  });
  it("snaps out of a lost segment to the next playable one", () => {
    expect(resolveSeek(map, 25 * S)).toEqual({ kind: "lost", index: 2, t: 30 * S });
  });
  it("reports the segment holding the playlist back", () => {
    expect(resolveSeek(map, 45 * S)).toEqual({ kind: "pending", index: 4 });
  });
});

describe("segments whose video retention deleted", () => {
  const gone = (index: number): SegmentRow => ({ ...seg(index, "verified"), video_expired_at: "2026-12-05T10:00:00Z" });
  const segs = [gone(0), gone(1), seg(2, "verified"), { ...seg(3, "verified"), events_expired_at: "2026-12-05T10:00:00Z" }, seg(4, "lost"), gone(5)];
  const map = buildMediaMap(segs);

  it("stay in the playlist as gaps, in place and at full length", () => {
    expect(map.ranges.map((r) => [r.index, r.gap, r.expired ?? false])).toEqual([
      [0, true, true],
      [1, true, true],
      [2, false, false],
      // Only the events file went: the video plays.
      [3, false, false],
      [4, true, false],
      [5, true, true],
    ]);
    // The prefix is as long as before the expiry, and media time still
    // lines up with session time for what is left.
    expect(map.playableEnd).toBe(60 * S);
    expect(map.firstPending).toBeNull();
    expect(mediaToSession(map, 25 * S)).toBe(25 * S);
    expect(sessionToMedia(map, 35 * S)).toBe(35 * S);
    expect(map).toEqual({ ...buildMediaMap(segs.map((s) => ({ ...s, video_expired_at: null }))), ranges: map.ranges });
  });

  it("send a seek to the next segment that still has video, and say why", () => {
    expect(resolveSeek(map, 5 * S)).toEqual({ kind: "expired", index: 0, t: 20 * S });
    expect(resolveSeek(map, 15 * S)).toEqual({ kind: "expired", index: 1, t: 20 * S });
    expect(resolveSeek(map, 22 * S)).toEqual({ kind: "ok", t: 22 * S });
    expect(resolveSeek(map, 45 * S)).toEqual({ kind: "lost", index: 4, t: null });
    // Nothing playable follows the last expired segment.
    expect(resolveSeek(map, 55 * S)).toEqual({ kind: "expired", index: 5, t: null });
  });
});
