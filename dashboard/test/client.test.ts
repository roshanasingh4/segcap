import { describe, expect, it, vi } from "vitest";
import { ApiFailure, HttpApi, REREAD_SETTLED_MS, SegmentCache, normalizeBase, readPages, toDetail, toDevice, toSegment, toSummaries, toSummary } from "../src/api/client";
import { formatDateTime } from "../src/lib/format";
import { byLastSeen, truncatedNote } from "../src/views/devices";
import { CELL_STYLES, countSegments, segmentLabel } from "../src/lib/segments";
import { liveElapsed } from "../src/lib/time";

describe("server address", () => {
  it("accepts https and loopback http, and returns the origin", () => {
    expect(normalizeBase("")).toBe("");
    expect(normalizeBase(" https://Capture.Example.com/ ")).toBe("https://capture.example.com");
    expect(normalizeBase("http://localhost:8080")).toBe("http://localhost:8080");
    expect(normalizeBase("http://127.0.0.1:8080/")).toBe("http://127.0.0.1:8080");
  });
  it("refuses other hosts over http, user info, paths, queries and fragments", () => {
    for (const bad of [
      "http://capture.example.com",
      "http://[::1]:8080",
      "https://u:p@capture.example.com",
      "https://capture.example.com/api",
      "https://capture.example.com/?a=1",
      "https://capture.example.com/#x",
      "capture.example.com",
    ]) {
      expect(normalizeBase(bad), bad).toBeNull();
    }
  });
});

describe("wire mapping", () => {
  it("fills defaults for null and missing fields", () => {
    const s = toSummary({ session_id: "a", state: "recording", segment_counts: { total: 3, verified: 2 } });
    expect(s.segment_counts).toEqual({ total: 3, pending: 0, uploaded: 0, verified: 2, failed: 0, lost: 0 });
    expect(s.verified_duration_hns).toBe(0);

    const d = toDetail({
      session_id: "a",
      state: "stopped",
      meta: { segment_target_hns: 1 },
      segments: [
        { index: 1, state: "lost", start_hns: null, duration_hns: null, size_bytes: null, sha256: null, recovered: false, error: null },
        { index: 0, state: "verified", start_hns: 0, duration_hns: 5, size_bytes: 9, sha256: "x", recovered: false, error: null, error_code: null },
      ],
      events: [{ client_event_id: 4, kind: "segment_lost", detail: { index: 1 }, created_at: "2026-12-05T10:00:00Z" }],
      last_heartbeat: null,
      playlist_url: "/v1/sessions/a/playlist.m3u8",
    });
    expect(d.segments.map((x) => [x.index, x.start_hns, x.size_bytes])).toEqual([
      [0, 0, 9],
      [1, 0, 0],
    ]);
    expect(d.events[0].created_at).toBe("2026-12-05T10:00:00Z");
    expect(d.last_heartbeat).toBeNull();
  });

  it("maps devices", () => {
    const d = toDevice({
      device_id: "d",
      name: "DESKTOP-ABC",
      os_version: "Windows 11 26100",
      created_at: "2026-12-05T10:00:00Z",
      last_seen_at: "2026-12-05T10:05:00Z",
      last_heartbeat: { session_id: null, backlog_segments: 3, backlog_bytes: 5, cpu_percent: 4.2, gpu_percent: 7, encoder: "e", app_version: "0.1.0", received_at: "2026-12-05T10:05:00Z" },
    });
    expect(d.last_heartbeat?.received_at).toBe("2026-12-05T10:05:00Z");
    expect(d.last_seen_at).toBe("2026-12-05T10:05:00Z");
  });

  it("draws a segment state it does not know as a neutral unknown cell", () => {
    const d = toDetail({
      session_id: "a",
      meta: { segment_target_hns: 1 },
      segments: [{ index: 0, state: "quarantined" }, { index: 1, state: null }, { index: 2 }, { index: 3, state: "lost" }],
    });
    expect(d.segments.map((x) => x.state)).toEqual(["unknown", "unknown", "unknown", "lost"]);
    for (const seg of d.segments) expect(CELL_STYLES[seg.state]).toBeDefined();
    expect(segmentLabel(d.segments[0])).toBe("Unknown");
    expect(CELL_STYLES.unknown.tone).toBe("faint");
    const c = countSegments(d.segments);
    expect([c.unknown, c.pending, c.lost, c.total]).toEqual([3, 0, 1, 4]);
  });

  it("renders a null or missing meta.started_at as Unknown, and keeps it out of the live length", () => {
    for (const meta of [{ started_at: null }, {}, { started_at: 0 }]) {
      const d = toDetail({ session_id: "a", state: "recording", meta });
      expect(d.meta.started_at).toBe("");
      expect(formatDateTime(d.meta.started_at)).toBe("Unknown");
      expect(liveElapsed(d.meta.started_at, Date.parse("2026-12-05T10:00:00Z"), 50, 10)).toBe(50);
    }
    const ok = toDetail({ session_id: "a", meta: { started_at: "2026-12-05T10:00:00Z", fps: 30 } });
    expect(ok.meta.started_at).toBe("2026-12-05T10:00:00Z");
    expect(ok.meta.fps).toBe(30);
    const now = Date.parse("2026-12-05T10:00:01Z");
    expect(liveElapsed(ok.meta.started_at, now, 0, 100_000_000)).toBe(10_000_000);
    expect(liveElapsed(ok.meta.started_at, now, 0, 2_000_000)).toBe(4_000_000);
    expect(liveElapsed(ok.meta.started_at, now, 30_000_000, 2_000_000)).toBe(30_000_000);
  });

  it("drops summaries without a non-empty string session_id", () => {
    const list = toSummaries([{ session_id: "a" }, { session_id: "" }, { session_id: null }, { session_id: 7 }, { state: "recording" }, null, { session_id: "b" }]);
    expect(list.map((s) => s.session_id)).toEqual(["a", "b"]);
    expect(toSummaries(undefined)).toEqual([]);
  });

  it("tolerates null summary fields, and the list still sorts and formats", () => {
    const list = [
      toSummary({ session_id: "a", started_at: null, state: null, device_name: null }),
      toSummary({ session_id: "b", started_at: "2026-12-05T10:00:00Z", state: "recording", device_name: "PC" }),
      toSummary({ session_id: "c", state: "archived" }),
    ];
    expect(() => list.sort((x, y) => y.started_at.localeCompare(x.started_at))).not.toThrow();
    expect(list[0].session_id).toBe("b");
    const a = list.find((x) => x.session_id === "a")!;
    expect([a.started_at, a.state, a.device_name]).toEqual(["", "stopped", "Unknown device"]);
    expect(list.find((x) => x.session_id === "c")!.state).toBe("stopped");
    expect(formatDateTime(a.started_at)).toBe("Unknown");
  });

  it("fails clearly when the detail has no meta", () => {
    for (const meta of [undefined, null, "x", []]) {
      expect(() => toDetail({ session_id: "a", state: "stopped", meta })).toThrow(/no meta object/);
    }
    try {
      toDetail({ session_id: "a" });
    } catch (err) {
      expect(err).toBeInstanceOf(ApiFailure);
      expect((err as ApiFailure).unauthorized).toBe(false);
    }
  });

  it("skips null elements in segments and events", () => {
    const d = toDetail({
      session_id: "a",
      state: "stopped",
      meta: { segment_target_hns: 1 },
      segments: [null, { index: 0, state: "verified" }, 7],
      events: [null, { client_event_id: 1, kind: "recorder_error", detail: null }, "x"],
    });
    expect(d.segments.map((x) => x.index)).toEqual([0]);
    expect(d.events).toEqual([{ client_event_id: 1, kind: "recorder_error", detail: {}, created_at: "" }]);
  });

  it("leaves encoder and app version null when the heartbeat lacks them", () => {
    const d = toDevice({ device_id: "d", name: "PC", last_heartbeat: { backlog_segments: 1, encoder: null } });
    expect(d.last_heartbeat?.encoder).toBeNull();
    expect(d.last_heartbeat?.app_version).toBeNull();
    const full = toDevice({ device_id: "d", last_heartbeat: { encoder: "e", app_version: "0.1.0" } });
    expect([full.last_heartbeat?.encoder, full.last_heartbeat?.app_version]).toEqual(["e", "0.1.0"]);
  });
});

describe("paged reads", () => {
  const row = (index: number, state: string) => ({ index, state, start_hns: index * 10, duration_hns: 10, size_bytes: 1, sha256: null, recovered: false, error: null });

  it("follows cursors to the end and stops at the page cap", async () => {
    const asked: number[] = [];
    const all = await readPages<number, number>(0, async (c) => {
      asked.push(c);
      return { items: [c], next: c < 3 ? c + 1 : null };
    });
    expect(all).toEqual({ items: [0, 1, 2, 3], truncated: false });
    expect(asked).toEqual([0, 1, 2, 3]);

    const capped = await readPages<number, number>(0, async (c) => ({ items: [c], next: c + 1 }), 5);
    expect(capped.items).toHaveLength(5);
    expect(capped.truncated).toBe(true);

    const stuck = await readPages<number, string>("a", async () => ({ items: [1], next: "a" }));
    expect(stuck).toEqual({ items: [1], truncated: true });
  });

  it("pages devices and the segment rows past the detail", async () => {
    const store = new Map<string, string>();
    const storage = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v), removeItem: (k: string) => void store.delete(k) };
    vi.stubGlobal("sessionStorage", storage);
    vi.stubGlobal("localStorage", storage);
    vi.stubGlobal("location", { origin: "http://localhost" });
    const urls: string[] = [];
    let tailState = "uploaded";
    vi.stubGlobal("fetch", async (url: string) => {
      urls.push(url);
      const u = new URL(url, "http://localhost");
      let body: unknown;
      if (u.pathname === "/v1/devices") {
        const after = u.searchParams.get("after");
        body = after === null ? { devices: [{ device_id: "a", name: "A" }], next_after: "c1 &x" } : { devices: [{ device_id: "b", name: "B" }], next_after: null };
        if (after !== null) expect(after).toBe("c1 &x");
      } else if (u.pathname === "/v1/sessions/s") {
        body = { session_id: "s", state: "recording", meta: { segment_target_hns: 10 }, segments: [row(0, "verified"), row(1, "verified")], segments_next_from: 2, events: [] };
      } else {
        const from = Number(u.searchParams.get("from"));
        const rows = [row(2, "verified"), row(3, "lost"), row(4, tailState)].filter((r) => r.index >= from);
        body = { segments: rows.slice(0, 2), next_from: rows.length > 2 ? rows[2].index : null };
      }
      return { ok: true, status: 200, statusText: "OK", json: async () => body };
    });
    try {
      const api = new HttpApi();
      const list = await api.listDevices();
      expect(list.devices.map((d) => d.device_id)).toEqual(["a", "b"]);
      expect(list.truncated).toBe(false);

      urls.length = 0;
      const d = await api.getSession("s");
      expect(d.segments.map((s) => s.index)).toEqual([0, 1, 2, 3, 4]);
      expect(d.segments_truncated).toBe(false);
      expect(urls.filter((u) => u.includes("/segments?")).map((u) => new URL(u, "http://localhost").searchParams.get("from"))).toEqual(["2", "4"]);

      // Settled rows are kept; the next refresh reads from the first row that can still change.
      urls.length = 0;
      tailState = "verified";
      const again = await api.getSession("s");
      expect(again.segments.map((s) => [s.index, s.state])).toEqual([
        [0, "verified"],
        [1, "verified"],
        [2, "verified"],
        [3, "lost"],
        [4, "verified"],
      ]);
      expect(urls.filter((u) => u.includes("/segments?")).map((u) => new URL(u, "http://localhost").searchParams.get("from"))).toEqual(["4"]);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("reads when retention deleted a segment's files", () => {
    const at = "2026-12-05T10:00:00Z";
    const s = toSegment({ index: 0, state: "verified", video_expired_at: at, events_expired_at: null });
    expect([s.video_expired_at, s.events_expired_at]).toEqual([at, null]);
    // An older server sends neither field; junk is not a date.
    const old = toSegment({ index: 0, state: "verified" });
    expect([old.video_expired_at, old.events_expired_at]).toEqual([null, null]);
    expect(toSegment({ index: 0, state: "verified", video_expired_at: 5 }).video_expired_at).toBeNull();
    expect(segmentLabel(s)).toBe("Verified, video deleted by retention");
  });

  it("reads settled rows again after a while, because retention can still change them", () => {
    const cache = new SegmentCache();
    const rows = [0, 1, 2].map((i) => toSegment(row(i, "verified")));
    const t0 = 1_000_000;
    expect(cache.resume("s", 0, t0)).toBe(0);
    cache.merge(0, 0, rows);
    // Soon after: the verified rows are trusted and skipped.
    expect(cache.resume("s", 0, t0 + 1000)).toBe(3);
    expect(cache.resume("s", 0, t0 + REREAD_SETTLED_MS - 1)).toBe(3);
    // Later: everything is read again, so an expiry shows up.
    expect(cache.resume("s", 0, t0 + REREAD_SETTLED_MS)).toBe(0);
    const expired = rows.map((r) => (r.index === 1 ? { ...r, video_expired_at: "2026-12-05T10:00:00Z" } : r));
    expect(cache.merge(0, 0, expired).map((r) => r.video_expired_at ?? null)).toEqual([null, "2026-12-05T10:00:00Z", null]);
    expect(cache.resume("s", 0, t0 + REREAD_SETTLED_MS + 1000)).toBe(3);
    // Another session never inherits rows.
    expect(cache.resume("other", 0, t0 + REREAD_SETTLED_MS + 2000)).toBe(0);
  });

  it("treats 410 for a segment's input events as nothing to show, not as a failure", async () => {
    const store = new Map<string, string>();
    const storage = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v), removeItem: (k: string) => void store.delete(k) };
    vi.stubGlobal("sessionStorage", storage);
    vi.stubGlobal("localStorage", storage);
    vi.stubGlobal("location", { origin: "http://localhost" });
    vi.stubGlobal("fetch", async (url: string) => {
      const index = Number(/segments\/(\d+)\/events/.exec(url)?.[1]);
      if (index === 0) return { ok: true, status: 200, statusText: "OK", json: async () => [{ t: 1 }] };
      if (index === 1) return { ok: false, status: 410, statusText: "Gone", json: async () => ({ error: "gone", message: "the events file was deleted after its retention window" }) };
      return { ok: false, status: 409, statusText: "Conflict", json: async () => ({ error: "conflict", message: "segment is not verified" }) };
    });
    try {
      const api = new HttpApi();
      expect(await api.segmentEvents("s", 0)).toHaveLength(1);
      expect(await api.segmentEvents("s", 1)).toEqual([]);
      // Any other refusal is still an error the caller retries later.
      await expect(api.segmentEvents("s", 2)).rejects.toBeInstanceOf(ApiFailure);
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("says when the device list was cut short", async () => {
    const store = new Map<string, string>();
    const storage = { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => void store.set(k, v), removeItem: (k: string) => void store.delete(k) };
    vi.stubGlobal("sessionStorage", storage);
    vi.stubGlobal("localStorage", storage);
    vi.stubGlobal("location", { origin: "http://localhost" });
    let requests = 0;
    // A server whose cursor never ends: the client stops and reports it.
    vi.stubGlobal("fetch", async () => {
      requests++;
      const body = { devices: [{ device_id: `d${requests}`, name: "D" }], next_after: "same" };
      return { ok: true, status: 200, statusText: "OK", json: async () => body };
    });
    try {
      const list = await new HttpApi().listDevices();
      expect(list.truncated).toBe(true);
      expect(list.devices.map((d) => d.device_id)).toEqual(["d1", "d2"]);
      expect(truncatedNote(list.devices.length)).toBe("There are more devices than one view loads. The 2 enrolled most recently are shown and counted here.");
    } finally {
      vi.unstubAllGlobals();
    }
  });

  it("shows devices most recently heard from first, whatever order they were paged in", () => {
    const dev = (id: string, created: string, seen: string | null, heartbeat: string | null) =>
      toDevice({ device_id: id, created_at: created, last_seen_at: seen, last_heartbeat: heartbeat ? { received_at: heartbeat } : null });
    const paged = [
      dev("new-never-seen", "2026-12-04T00:00:00Z", null, null),
      dev("seen-long-ago", "2026-12-03T00:00:00Z", "2026-12-03T01:00:00Z", null),
      dev("old-never-seen", "2026-12-02T00:00:00Z", null, null),
      dev("just-seen", "2026-12-01T00:00:00Z", "2026-12-01T00:00:00Z", "2026-12-05T09:00:00Z"),
    ];
    expect(byLastSeen(paged).map((d) => d.device_id)).toEqual(["just-seen", "seen-long-ago", "new-never-seen", "old-never-seen"]);
    expect(paged[0].device_id).toBe("new-never-seen");
  });

  it("reads refused segments from a heartbeat", () => {
    const d = toDevice({ device_id: "d", last_heartbeat: { refused: [{ session_id: "s", index: 7, reason: "too large" }, { index: 1 }] } });
    expect(d.last_heartbeat?.refused).toEqual([{ session_id: "s", index: 7, reason: "too large" }]);
    expect(toDevice({ device_id: "d", last_heartbeat: {} }).last_heartbeat?.refused).toEqual([]);
  });

  it("reads segments without events and kept files from a heartbeat", () => {
    const d = toDevice({
      device_id: "d",
      last_heartbeat: {
        events_lost: [{ session_id: "s", index: 0, sealed_count: 12, sealed_size: 900, file_returned: true }, { index: 1 }, { session_id: "s", index: 2 }],
        lost_files_kept: [{ session_id: "s", index: 5 }, { session_id: "s" }],
        waiting_for_files: 2,
      },
    });
    expect(d.last_heartbeat?.events_lost).toEqual([
      { session_id: "s", index: 0, sealed_count: 12, sealed_size: 900, file_returned: true },
      { session_id: "s", index: 2, sealed_count: 0, sealed_size: 0, file_returned: false },
    ]);
    expect(d.last_heartbeat?.lost_files_kept).toEqual([{ session_id: "s", index: 5 }]);
    expect(d.last_heartbeat?.waiting_for_files).toBe(2);
    const empty = toDevice({ device_id: "d", last_heartbeat: {} }).last_heartbeat;
    expect([empty?.events_lost, empty?.lost_files_kept, empty?.waiting_for_files]).toEqual([[], [], 0]);
  });
});
