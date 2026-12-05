import { describe, expect, it } from "vitest";
import type { SegmentRow, SegmentState } from "../src/api/types";
import { CELL_STYLES, EXPIRED_STYLE, cellStyle, countSegments, eventLabel, eventSegment, eventsIssues, eventsStatusLabel, markers, segmentLabel, videoExpired } from "../src/lib/segments";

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
  fragment_count: null,
  width: null,
  height: null,
  has_audio: null,
  uploaded_at: null,
  verified_at: null,
});
const ev = (kind: string, detail: Record<string, unknown>) => ({ client_event_id: 1, kind, detail, created_at: "2026-12-05T10:00:00Z" });

describe("segment states", () => {
  it("has a style for every state, each distinguishable without color", () => {
    const states: SegmentState[] = ["pending", "uploaded", "verified", "failed", "lost", "unknown"];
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

  it("counts in the server's segment_counts shape, with recovered on top", () => {
    const c = countSegments([seg(0, "verified"), seg(1, "verified", true), seg(2, "pending"), seg(3, "uploaded"), seg(4, "lost"), seg(5, "failed")]);
    expect(c).toEqual({ total: 6, verified: 2, uploaded: 1, pending: 1, failed: 1, lost: 1, unknown: 0, recovered: 1, expired: 0 });
  });

  it("draws a verified segment whose video retention deleted as its own shape", () => {
    const gone = { ...seg(0, "verified"), video_expired_at: "2026-12-05T10:00:00Z" };
    expect(videoExpired(gone)).toBe(true);
    expect(cellStyle(gone)).toBe(EXPIRED_STYLE);
    expect(cellStyle(seg(0, "verified"))).toBe(CELL_STYLES.verified);
    expect(cellStyle({ ...seg(0, "verified"), video_expired_at: null })).toBe(CELL_STYLES.verified);
    // Only the events file expired: the video plays, the cell is verified.
    const eventsGone: SegmentRow = { ...seg(0, "verified"), events_expired_at: "2026-12-05T10:00:00Z" };
    expect(cellStyle(eventsGone)).toBe(CELL_STYLES.verified);
    // The mark belongs to verified rows; any other state keeps its own.
    expect(cellStyle({ ...seg(0, "lost"), video_expired_at: "2026-12-05T10:00:00Z" })).toBe(CELL_STYLES.lost);

    // Different from every state in shape, not only in color.
    const shape = (c: typeof EXPIRED_STYLE) => `${c.fill}|${c.outline}|${c.hatch}|${c.crossed}`;
    const others = (["pending", "uploaded", "verified", "failed", "lost", "unknown"] as SegmentState[]).map((s) => shape(CELL_STYLES[s]));
    expect(others).not.toContain(shape(EXPIRED_STYLE));

    expect(segmentLabel(gone)).toBe("Verified, video deleted by retention");
    expect(segmentLabel({ ...gone, recovered: true })).toBe("Verified, video deleted by retention, recovered after crash");
  });

  it("counts expired segments as verified, and separately", () => {
    const gone = { ...seg(1, "verified"), video_expired_at: "2026-12-05T10:00:00Z" };
    const c = countSegments([seg(0, "verified"), gone, seg(2, "lost")]);
    expect([c.total, c.verified, c.lost, c.expired]).toEqual([3, 2, 1, 1]);
  });
});

describe("markers", () => {
  it("marks a crash at the end of a recovered segment and ignores the matching crash_recovered event", () => {
    const m = markers([seg(0, "verified"), seg(1, "verified", true)], [ev("crash_recovered", { salvaged: [1], lost: [], bytes_dropped: 10 })]);
    expect(m.map((x) => [x.kind, x.t])).toEqual([["crash", 20 * S]]);
  });

  it("places crash_recovered by its last salvaged segment when no segment is marked recovered", () => {
    const m = markers([seg(0, "verified"), seg(1, "verified"), seg(2, "verified")], [ev("crash_recovered", { salvaged: [0, 1], lost: [2] })]);
    expect(m.map((x) => [x.kind, x.t])).toEqual([["crash", 20 * S]]);
  });

  it("places events that name a segment at its start, and leaves others to the side panel", () => {
    const m = markers(
      [seg(0, "verified"), seg(1, "verified"), seg(2, "lost")],
      [ev("recorder_error", { index: 1, message: "x" }), ev("gpu_converter_fallback", {}), ev("segment_lost", { index: 2, reason: "r" })],
    );
    expect(m.map((x) => [x.kind, x.t])).toEqual([["event", 10 * S]]);
  });

  it("finds the segment an event is about", () => {
    expect(eventSegment(ev("segment_lost", { index: 7 }))).toBe(7);
    expect(eventSegment(ev("crash_recovered", { salvaged: [3, 9], lost: [10] }))).toBe(9);
    expect(eventSegment(ev("crash_recovered", { salvaged: [], lost: [4, 5] }))).toBe(4);
    expect(eventSegment(ev("recorder_error", {}))).toBeNull();
  });

  it("labels known and unknown kinds", () => {
    expect(eventLabel({ kind: "crash_recovered" })).toBe("Recovered after crash");
    expect(eventLabel({ kind: "something_new" })).toBe("Something new");
  });
});

describe("input events of a segment", () => {
  it("says nothing for segments whose events are there or not known yet", () => {
    expect(eventsStatusLabel("ok")).toBeNull();
    expect(eventsStatusLabel(null)).toBeNull();
    expect(eventsStatusLabel(undefined)).toBeNull();
  });

  it("names every status the server sends", () => {
    expect(eventsStatusLabel("missing")).toBe("No input events");
    expect(eventsStatusLabel("paused")).toBe("Input logging paused");
    expect(eventsStatusLabel("count_mismatch")).toBe("Input events changed after recording");
    expect(eventsStatusLabel("dropped:12")).toBe("Input events dropped by the recorder");
    expect(eventsStatusLabel("invalid:3")).toBe("Unreadable input event lines");
    expect(eventsStatusLabel("something_new")).toBe("Input events: something_new");
  });

  it("groups the segments without events by cause", () => {
    const rows = [
      { ...seg(4, "verified"), events_status: "missing" },
      { ...seg(0, "verified"), events_status: "ok" },
      { ...seg(1, "verified"), events_status: "missing" },
      { ...seg(2, "verified"), events_status: "paused" },
      { ...seg(3, "lost") },
    ];
    expect(eventsIssues(rows)).toEqual([
      { label: "No input events", indexes: [1, 4] },
      { label: "Input logging paused", indexes: [2] },
    ]);
    expect(eventsIssues([seg(0, "verified")])).toEqual([]);
  });

  it("labels the events a recorder sends about files it gave up", () => {
    expect(eventLabel({ kind: "events_lost" })).toBe("Input events lost");
    expect(eventLabel({ kind: "segment_recovered" })).toBe("Lost segment found again");
    expect(eventSegment(ev("events_lost", { index: 3, sealed_count: 12, sealed_size: 900, sealed_sha256: "ab" }))).toBe(3);
  });
});
