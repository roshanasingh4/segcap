/**
 * Sample dataset for `?demo=1`. Deterministic (seeded) and anchored to the
 * current time, so the live session keeps growing while you watch.
 *
 * Contents: one live session on EDIT-BAY-04, one session on COLOR-SUITE-02
 * that was interrupted by a crash (one segment recovered, one lost), three
 * older clean sessions, and two devices.
 *
 * Responses use the server's exact wire shapes (docs/api.md, "Response
 * shapes") and go through the same `to*` mapping as real responses.
 */
import { toDetail, toDevice, toSummary, type Api } from "./client";
import {
  HNS_PER_SEC,
  type ClientEvent,
  type Deletion,
  type DeviceLedger,
  type DeviceList,
  type LedgerList,
  type LedgerSignal,
  type SessionLedger,
  type SessionLedgerDetail,
  type Hns,
  type InputEvent,
  type SegmentRow,
  type SegmentState,
  type Watermark,
  type Heartbeat,
  type SessionDetail,
  type SessionMeta,
  type SessionState,
  type SessionSummary,
} from "./types";
import { countSegments, segmentsEnd } from "../lib/segments";
import { watermarkFromSegments } from "../lib/watermark";

const SEC = HNS_PER_SEC;
const MIN = 60 * SEC;

function rng(seed: number): () => number {
  let a = seed >>> 0;
  return () => {
    a = (a + 0x6d2b79f5) >>> 0;
    let t = a;
    t = Math.imul(t ^ (t >>> 15), t | 1);
    t ^= t + Math.imul(t ^ (t >>> 7), t | 61);
    return ((t ^ (t >>> 14)) >>> 0) / 4294967296;
  };
}

function hashSeed(s: string): number {
  let h = 2166136261;
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 16777619);
  return h >>> 0;
}

function hex(r: () => number, n: number): string {
  let s = "";
  for (let i = 0; i < n; i++) s += Math.floor(r() * 16).toString(16);
  return s;
}

interface DemoSession {
  meta: SessionMeta;
  /** Wall-clock ms at session start. */
  startMs: number;
  /** Fixed length, or null while live. */
  lengthHns: Hns | null;
  state: SessionState;
  /** Crash at the end of `recoveredIndex`; `lostIndex` was rejected after the retry budget. */
  crash?: { recoveredIndex: number; recoveredDuration: Hns; lostIndex: number };
  /** Lifecycle events as the server stores them (receive time, no session time). */
  events: (startMs: number) => ClientEvent[];
  /** Input logging paused over this session-clock span (written as input events). */
  paused?: { start: Hns; end: Hns };
  deviceId: string;
  bytesPerSec: number;
}

const DAY_MS = 86_400_000;
const DEVICE_EDIT = "5f0c2a9e-3b71-4d6a-b0e4-1a7c9d22e801";
const DEVICE_COLOR = "a81d77c4-0e2f-4b19-9c5a-6f3e2b8d4c10";

function meta(id: string, startMs: number, device: string, p: Partial<SessionMeta>): SessionMeta {
  return {
    session_id: id,
    started_at: new Date(startMs).toISOString(),
    device_name: device,
    os_version: "Windows 11 Pro 26100",
    width: 2560,
    height: 1440,
    fps: 30,
    video_codec: "h264",
    encoder_name: "NVIDIA H.264 Encoder MFT",
    hardware_encoder: true,
    audio: true,
    input_events: true,
    segment_target_hns: 10 * SEC,
    ...p,
  };
}

function buildSessions(now: number): DemoSession[] {
  const liveStart = now - (24 * 60 + 13) * 1000;
  const crashStart = new Date(now - DAY_MS).setHours(15, 10, 4, 0);
  const mk = (daysAgo: number, h: number, m: number) => new Date(now - daysAgo * DAY_MS).setHours(h, m, 0, 0);
  return [
    {
      meta: meta("0193a8f2-6c1e-7b3a-9d40-2f6e8c1a7b55", liveStart, "EDIT-BAY-04", {}),
      startMs: liveStart,
      lengthHns: null,
      state: "recording",
      bytesPerSec: 1_020_000,
      deviceId: DEVICE_EDIT,
      paused: { start: 6 * MIN + 12 * SEC, end: 7 * MIN + 40 * SEC },
      events: () => [],
    },
    {
      meta: meta("0193a3b0-1f52-7c88-8e21-94d0b6f3a210", crashStart, "COLOR-SUITE-02", {
        width: 1920,
        height: 1080,
        fps: 30,
        encoder_name: "Microsoft H.264 Video Encoder MFT",
        hardware_encoder: false,
        os_version: "Windows 10 Pro 19045",
      }),
      startMs: crashStart,
      lengthHns: 14 * MIN + 28 * SEC,
      state: "interrupted",
      bytesPerSec: 640_000,
      crash: { recoveredIndex: 86, recoveredDuration: 8 * SEC, lostIndex: 41 },
      deviceId: DEVICE_COLOR,
      events: (s) => [
        {
          client_event_id: 1,
          kind: "gpu_converter_fallback",
          created_at: new Date(s + 900).toISOString(),
          detail: { index: 0, message: "The GPU color converter did not start; converting on the CPU." },
        },
        {
          client_event_id: 2,
          kind: "segment_lost",
          created_at: new Date(s + 9 * 60_000 + 2_000).toISOString(),
          detail: { index: 41, reason: "Server rejected the file 5 times: checksum mismatch" },
        },
        {
          client_event_id: 3,
          kind: "crash_recovered",
          created_at: new Date(s + 14 * 60_000 + 28_000 + 41 * 60_000).toISOString(),
          detail: { salvaged: [86], lost: [], bytes_dropped: 184_320 },
        },
      ],
    },
    ...[
      [1, 9, 2, 52],
      [2, 13, 40, 118],
      [3, 10, 15, 71],
    ].map(([d, h, m, mins], i) => {
      const s = mk(d, h, m);
      return {
        meta: meta(`0193${(9 - i).toString(16)}e10-${hex(rng(i + 7), 4)}-7${hex(rng(i + 11), 3)}-a${hex(rng(i + 13), 3)}-${hex(rng(i + 17), 12)}`, s, i === 1 ? "COLOR-SUITE-02" : "EDIT-BAY-04", i === 1 ? { width: 1920, height: 1080, encoder_name: "Intel Quick Sync H.264 Encoder MFT", os_version: "Windows 10 Pro 19045" } : {}),
        startMs: s,
        lengthHns: mins * MIN + 4 * SEC,
        state: "stopped" as SessionState,
        bytesPerSec: 980_000,
        deviceId: i === 1 ? DEVICE_COLOR : DEVICE_EDIT,
        events: () => [],
      };
    }),
  ];
}

function segmentsFor(s: DemoSession, now: number): SegmentRow[] {
  const target = s.meta.segment_target_hns;
  const length = s.lengthHns ?? Math.max(0, (now - s.startMs) * 10_000);
  const r = rng(hashSeed(s.meta.session_id));
  const rows: SegmentRow[] = [];
  // A live session's newest segment is still being written and is unknown to the server.
  const count = s.lengthHns === null ? Math.floor(length / target) : Math.ceil(length / target);
  for (let i = 0; i < count; i++) {
    const start = i * target;
    let duration = Math.min(target, length - start);
    let state: SegmentState = "verified";
    let recovered = false;
    if (s.lengthHns === null) {
      const age = count - 1 - i;
      state = age <= 1 ? "pending" : age === 2 ? "uploaded" : "verified";
    }
    if (s.crash) {
      if (i === s.crash.recoveredIndex) {
        duration = s.crash.recoveredDuration;
        recovered = true;
      } else if (i === s.crash.lostIndex) {
        state = "lost";
      } else if (i > s.crash.recoveredIndex) break;
    }
    const size = state === "lost" ? 0 : Math.round((s.bytesPerSec * duration) / SEC * (0.8 + r() * 0.4));
    const at = new Date(s.startMs + (start + duration) / 10_000 + 4000).toISOString();
    const done = state === "verified" || state === "uploaded";
    // Tombstones carry no timing; the dashboard derives the span from neighbours.
    rows.push({
      index: i,
      state,
      start_hns: state === "lost" ? 0 : start,
      duration_hns: state === "lost" ? 0 : duration,
      size_bytes: size,
      sha256: state === "lost" ? null : hex(r, 64),
      recovered,
      error: null,
      fragment_count: state === "verified" ? Math.max(1, Math.round(duration / (2 * SEC))) : null,
      width: state === "verified" ? s.meta.width : null,
      height: state === "verified" ? s.meta.height : null,
      has_audio: state === "verified" ? s.meta.audio : null,
      uploaded_at: done ? at : null,
      verified_at: state === "verified" ? at : null,
    });
  }
  return rows;
}

/* ------------------------------------------------------------------ */
/* Simulated input: an editor cutting in Premiere Pro, with detours    */
/* ------------------------------------------------------------------ */

const APPS: { app: string; title: string; weight: number; keys: number; clicks: number }[] = [
  { app: "Adobe Premiere Pro.exe", title: "Adobe Premiere Pro 2025 - brand_spot_v7.prproj", weight: 0.52, keys: 2.6, clicks: 0.9 },
  { app: "chrome.exe", title: "Frame.io - Review", weight: 0.14, keys: 1.4, clicks: 0.6 },
  { app: "Adobe After Effects.exe", title: "Adobe After Effects 2025 - titles.aep", weight: 0.12, keys: 1.1, clicks: 1.3 },
  { app: "explorer.exe", title: "Footage", weight: 0.08, keys: 0.2, clicks: 1.1 },
  { app: "slack.exe", title: "Slack", weight: 0.08, keys: 3.2, clicks: 0.3 },
  { app: "Resolve.exe", title: "DaVinci Resolve - grade", weight: 0.06, keys: 0.9, clicks: 1.6 },
];

interface FocusSpan {
  start: Hns;
  app: (typeof APPS)[number];
}

function focusSchedule(seed: number, length: Hns): FocusSpan[] {
  const r = rng(seed ^ 0x9e3779b9);
  const spans: FocusSpan[] = [];
  let t = 0;
  let prev = -1;
  while (t < length + 10 * MIN) {
    let pick = 0;
    do {
      let x = r();
      pick = 0;
      while (pick < APPS.length - 1 && x > APPS[pick].weight) {
        x -= APPS[pick].weight;
        pick++;
      }
    } while (pick === prev);
    prev = pick;
    spans.push({ start: t, app: APPS[pick] });
    const isMain = pick === 0;
    t += Math.round((isMain ? 60 + r() * 220 : 12 + r() * 70) * SEC);
  }
  return spans;
}

function eventsFor(s: DemoSession, seg: SegmentRow, schedule: FocusSpan[]): InputEvent[] {
  if (seg.state === "lost") return [];
  const r = rng(hashSeed(s.meta.session_id) + seg.index * 7919);
  const out: InputEvent[] = [];
  const start = seg.start_hns;
  const end = seg.start_hns + seg.duration_hns;
  let current = schedule[0];
  for (const sp of schedule) if (sp.start <= start) current = sp;
  out.push({ t_hns: start, type: "focus_change", app: current.app.app, title: current.app.title, pid: 4000 + APPS.indexOf(current.app) * 112 });

  // Input logging pause, written into the stream as the recorder does.
  const p = s.paused;
  const paused = (t: Hns) => !!p && t >= p.start && t < p.end;
  if (p && p.start >= start && p.start < end) out.push({ t_hns: p.start, type: "input_logging", enabled: false });
  if (p && p.end >= start && p.end < end) out.push({ t_hns: p.end, type: "input_logging", enabled: true });

  for (let sec = start; sec < end; sec += SEC) {
    for (const sp of schedule) {
      if (sp.start > sec && sp.start < sec + SEC && sp.start < end) {
        current = sp;
        out.push({ t_hns: sp.start, type: "focus_change", app: sp.app.app, title: sp.app.title, pid: 4000 + APPS.indexOf(sp.app) * 112 });
      }
    }
    if (paused(sec)) continue;
    // Bursty activity: a slow wave times a per-second roll, with idle stretches.
    const wave = 0.5 + 0.5 * Math.sin(sec / (37 * SEC) + seg.index * 0.13) * Math.cos(sec / (11 * SEC));
    const idle = r() < 0.18;
    if (idle) continue;
    const kRate = current.app.keys * wave * (0.4 + r() * 1.6);
    const cRate = current.app.clicks * (1 - wave * 0.5) * (0.3 + r() * 1.4);
    const nk = Math.floor(kRate + r());
    const nc = Math.floor(cRate + r() * 0.7);
    for (let k = 0; k < nk; k++) {
      const t = sec + Math.floor(r() * SEC);
      if (t >= end) continue;
      const vk = [74, 75, 76, 67, 86, 32, 37, 39, 83, 90][Math.floor(r() * 10)];
      out.push({ t_hns: t, type: "key", vk, scan: vk - 30, down: true, modifiers: { ctrl: vk === 83 || vk === 90, shift: false, alt: false, win: false } });
      out.push({ t_hns: Math.min(end - 1, t + 900_000), type: "key", vk, scan: vk - 30, down: false, modifiers: { ctrl: false, shift: false, alt: false, win: false } });
    }
    for (let c = 0; c < nc; c++) {
      const t = sec + Math.floor(r() * SEC);
      if (t >= end) continue;
      const x = Math.floor(r() * s.meta.width);
      const y = Math.floor(r() * s.meta.height);
      out.push({ t_hns: t, type: "mouse_button", x, y, button: r() < 0.9 ? "left" : "right", down: true });
      out.push({ t_hns: Math.min(end - 1, t + 1_100_000), type: "mouse_button", x, y, button: "left", down: false });
    }
  }
  return out.sort((a, b) => a.t_hns - b.t_hns);
}

const delay = (ms: number) => new Promise((res) => setTimeout(res, ms));

export class DemoApi implements Api {
  readonly demo = true;
  private schedules = new Map<string, FocusSpan[]>();

  token(): string | null {
    return "demo";
  }

  playlistUrl(_d: SessionDetail): null {
    return null;
  }

  private sessions(): DemoSession[] {
    return buildSessions(Date.now());
  }

  private find(id: string): DemoSession {
    const s = this.sessions().find((x) => x.meta.session_id === id);
    if (!s) throw Object.assign(new Error("No sample session has this id."), { status: 404 });
    return s;
  }

  private summary(s: DemoSession, now: number): Record<string, unknown> {
    const segs = segmentsFor(s, now);
    const c = countSegments(segs);
    const verified = segs.filter((x) => x.state === "verified");
    const last = segs[segs.length - 1];
    const mark = this.watermarkOf(s, segs);
    return {
      session_id: s.meta.session_id,
      device_id: s.deviceId,
      device_name: s.meta.device_name,
      state: s.state,
      started_at: s.meta.started_at,
      created_at: s.meta.started_at,
      updated_at: last?.uploaded_at ?? s.meta.started_at,
      width: s.meta.width,
      height: s.meta.height,
      fps: s.meta.fps,
      video_codec: s.meta.video_codec,
      encoder_name: s.meta.encoder_name,
      hardware_encoder: s.meta.hardware_encoder,
      segment_counts: { total: c.total, pending: c.pending, uploaded: c.uploaded, verified: c.verified, failed: c.failed, lost: c.lost },
      verified_duration_hns: verified.reduce((a, x) => a + x.duration_hns, 0),
      verified_bytes: verified.reduce((a, x) => a + x.size_bytes, 0),
      final_through: mark.final_through,
      lost_in_prefix: mark.lost_in_prefix,
      watermark_hns: mark.watermark_hns,
      watermark_at: null,
      stale: false,
      segment_count: mark.segment_count,
    };
  }

  private watermarkOf(s: DemoSession, segs: SegmentRow[]): Watermark {
    const ended = s.state !== "recording";
    return watermarkFromSegments({ session_id: s.meta.session_id, state: s.state }, segs, ended ? segs.length : null);
  }

  async getWatermark(id: string): Promise<Watermark | null> {
    await delay(60);
    const s = this.find(id);
    return this.watermarkOf(s, segmentsFor(s, Date.now()));
  }

  private heartbeat(now: number, sessionId: string | null): Heartbeat {
    return {
      session_id: sessionId,
      backlog_segments: 3,
      backlog_bytes: 31_400_000,
      cpu_percent: 4.2,
      gpu_percent: 6.8,
      encoder: "NVIDIA H.264 Encoder MFT",
      app_version: "0.1.0",
      received_at: new Date(now - 1800).toISOString(),
      parked: [],
      refused: [],
      events_lost: [],
      lost_files_kept: [],
      waiting_for_files: 0,
    };
  }

  async listSessions(): Promise<SessionSummary[]> {
    await delay(120);
    const now = Date.now();
    return this.sessions().map((s) => toSummary(this.summary(s, now)));
  }

  async getSession(id: string): Promise<SessionDetail> {
    await delay(140);
    const now = Date.now();
    const s = this.find(id);
    const live = s.state === "recording";
    return toDetail({
      ...this.summary(s, now),
      meta: s.meta,
      segments: segmentsFor(s, now),
      segments_truncated: false,
      events: s.events(s.startMs),
      events_total: s.events(s.startMs).length,
      last_heartbeat: live ? this.heartbeat(now, s.meta.session_id) : null,
      playlist_url: `/v1/sessions/${s.meta.session_id}/playlist.m3u8`,
    });
  }

  async segmentEvents(id: string, index: number): Promise<InputEvent[]> {
    await delay(60 + Math.random() * 120);
    const s = this.find(id);
    const segs = segmentsFor(s, Date.now());
    const seg = segs.find((x) => x.index === index);
    if (!seg) return [];
    let sched = this.schedules.get(id);
    if (!sched) {
      sched = focusSchedule(hashSeed(id), s.lengthHns ?? segmentsEnd(segs) + 60 * MIN);
      this.schedules.set(id, sched);
    }
    return eventsFor(s, seg, sched);
  }

  private ledgerOf(s: DemoSession, now: number): SessionLedgerDetail {
    const segs = segmentsFor(s, now).filter((x) => x.state === "verified");
    const total = segs.reduce((a, x) => a + x.duration_hns, 0) / HNS_PER_SEC;
    // A sample: one idle stretch in every session long enough to hold it,
    // and a short burst of injected input in the second device's.
    const signals: LedgerSignal[] = [];
    const rejected: Record<string, number> = {};
    if (total > 900) {
      const a = Math.round(total * 0.4);
      rejected.idle = 184;
      signals.push({ kind: "idle", rejects: true, seconds: 184, spans: [[a, a + 184]], spans_truncated: false, evidence: { stretches: 1, longest_seconds: 184, allowed_seconds: 120 } });
    }
    if (s.deviceId === DEVICE_COLOR && total > 300) {
      rejected.injected = 60;
      signals.push({ kind: "injected", rejects: true, seconds: 60, spans: [[120, 180]], spans_truncated: false, evidence: { injected_events: 48, of_events: 52, windows: 1 } });
    }
    const rejectedTotal = Object.values(rejected).reduce((a, v) => a + v, 0);
    const accepted = Math.max(0, Math.round(total - rejectedTotal));
    return {
      session_id: s.meta.session_id,
      device_id: s.deviceId,
      started_at: s.meta.started_at,
      accepted_seconds: accepted,
      adjusted_seconds: 0,
      payable_seconds: accepted,
      rejected_seconds: rejectedTotal,
      rejected_by_reason: rejected,
      pending_seconds: s.state === "recording" ? 8 : 0,
      assessed_at: new Date(now - 40_000).toISOString(),
      deleted_at: null,
      signals,
      entry_list: [{ id: 1, seq: 1, created_at: new Date(now - 40_000).toISOString(), kind: "assessment", rule_version: 1, accepted_delta_seconds: accepted, actor: null, reason: null }],
    };
  }

  async listLedgerSessions(deviceId?: string): Promise<LedgerList<SessionLedger>> {
    await delay(100);
    const now = Date.now();
    const items = this.sessions()
      .filter((s) => !deviceId || s.deviceId === deviceId)
      .map((s) => this.ledgerOf(s, now));
    return { items, truncated: false };
  }

  async listLedgerDevices(): Promise<LedgerList<DeviceLedger>> {
    await delay(100);
    const now = Date.now();
    const by = new Map<string, DeviceLedger>();
    for (const s of this.sessions()) {
      const l = this.ledgerOf(s, now);
      const d = by.get(s.deviceId) ?? { device_id: s.deviceId, name: s.meta.device_name, sessions: 0, accepted_seconds: 0, adjusted_seconds: 0, payable_seconds: 0, rejected_seconds: 0, pending_seconds: 0, sessions_with_rejections: 0 };
      d.sessions += 1;
      d.accepted_seconds += l.accepted_seconds;
      d.payable_seconds += l.payable_seconds;
      d.rejected_seconds += l.rejected_seconds;
      d.pending_seconds += l.pending_seconds;
      if (l.rejected_seconds > 0) d.sessions_with_rejections += 1;
      by.set(s.deviceId, d);
    }
    return { items: [...by.values()], truncated: false };
  }

  async getSessionLedger(id: string): Promise<SessionLedgerDetail | null> {
    await delay(80);
    return this.ledgerOf(this.find(id), Date.now());
  }

  async requestDeletion(): Promise<Deletion> {
    throw new Error("Sample data cannot be deleted.");
  }

  async listDevices(): Promise<DeviceList> {
    await delay(100);
    const now = Date.now();
    const live = this.sessions()[0];
    const liveSegs = segmentsFor(live, now);
    const liveMark = this.watermarkOf(live, liveSegs);
    const sealed = segmentsEnd(liveSegs);
    const colorSeen = new Date(now - 2 * 3600_000 - 17 * 60_000).toISOString();
    const devices = [
      {
        device_id: DEVICE_EDIT,
        name: "EDIT-BAY-04",
        os_version: "Windows 11 Pro 26100",
        created_at: new Date(now - 40 * DAY_MS).toISOString(),
        last_seen_at: new Date(now - 1800).toISOString(),
        last_heartbeat: this.heartbeat(now, live.meta.session_id),
        watermark: {
          sessions_behind: 1,
          lag_seconds: Math.max(0, (sealed - liveMark.watermark_hns) / 10_000_000),
          recorded_head: { session_id: live.meta.session_id, last_sealed_index: liveSegs.length - 1, sealed_hns: sealed, reported_at: new Date(now - 1800).toISOString() },
          blocked_on: liveMark.blocked_on,
        },
      },
      {
        device_id: DEVICE_COLOR,
        name: "COLOR-SUITE-02",
        os_version: "Windows 10 Pro 19045",
        created_at: new Date(now - 32 * DAY_MS).toISOString(),
        last_seen_at: colorSeen,
        last_heartbeat: {
          session_id: null,
          backlog_segments: 0,
          backlog_bytes: 0,
          cpu_percent: 11.6,
          gpu_percent: 0,
          encoder: "Microsoft H.264 Video Encoder MFT",
          app_version: "0.1.0",
          received_at: colorSeen,
          parked: [],
          refused: [],
          events_lost: [],
          lost_files_kept: [],
          waiting_for_files: 0,
        },
        watermark: { sessions_behind: 0, lag_seconds: 0, recorded_head: null, blocked_on: null },
      },
    ].map((d) => toDevice(d));
    return { devices, truncated: false };
  }
}
