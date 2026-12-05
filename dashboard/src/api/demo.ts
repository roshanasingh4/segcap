/**
 * Sample dataset for `?demo=1`. Deterministic (seeded) and anchored to the
 * current time, so the live session keeps growing while you watch.
 *
 * Contents: one live session on EDIT-BAY-04, one session on COLOR-SUITE-02
 * that was interrupted by a crash (one segment recovered, one lost), three
 * older clean sessions, and two devices.
 */
import type { Api } from "./client";
import {
  HNS_PER_SEC,
  type ClientEvent,
  type Device,
  type Hns,
  type InputEvent,
  type SegmentRow,
  type SegmentState,
  type SessionDetail,
  type SessionMeta,
  type SessionState,
  type SessionSummary,
} from "./types";
import { countSegments, segmentsEnd } from "../lib/segments";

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
  events: (startMs: number) => ClientEvent[];
  bytesPerSec: number;
}

const DAY_MS = 86_400_000;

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
      events: (s) => [
        { client_event_id: 1, kind: "recording_started", received_at: new Date(s + 400).toISOString(), detail: { t_hns: 0 } },
        { client_event_id: 2, kind: "logging_paused", received_at: new Date(s + 6 * 60_000 + 12_000).toISOString(), detail: { t_hns: 6 * MIN + 12 * SEC } },
        { client_event_id: 3, kind: "logging_resumed", received_at: new Date(s + 7 * 60_000 + 40_000).toISOString(), detail: { t_hns: 7 * MIN + 40 * SEC } },
      ],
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
      events: (s) => [
        { client_event_id: 1, kind: "recording_started", received_at: new Date(s + 300).toISOString(), detail: { t_hns: 0 } },
        { client_event_id: 2, kind: "encoder_fallback", received_at: new Date(s + 900).toISOString(), detail: { from: "Intel Quick Sync H.264 Encoder MFT", reason: "device_removed" } },
        {
          client_event_id: 3,
          kind: "segment_lost",
          received_at: new Date(s + 9 * 60_000 + 2_000).toISOString(),
          detail: { index: 41, reason: "Server rejected the file 5 times: checksum mismatch" },
        },
        {
          client_event_id: 4,
          kind: "crash_recovered",
          received_at: new Date(s + 14 * 60_000 + 28_000 + 41 * 60_000).toISOString(),
          detail: { segment_index: 86, kept_segments: 86, repaired_segments: 1 },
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
        events: (st: number) => [{ client_event_id: 1, kind: "recording_started", received_at: new Date(st + 350).toISOString(), detail: { t_hns: 0 } }],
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
    // Tombstones carry no timing; the dashboard derives the span from neighbours.
    rows.push({
      index: i,
      state,
      start_hns: state === "lost" ? 0 : start,
      duration_hns: state === "lost" ? 0 : duration,
      size_bytes: size,
      sha256: state === "lost" ? "" : hex(r, 64),
      recovered,
      error: null,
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

  // Pause window from the live session's client events.
  const paused = (t: Hns) => s.lengthHns === null && t >= 6 * MIN + 12 * SEC && t < 7 * MIN + 40 * SEC;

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

  playlistUrl(): null {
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

  async listSessions(): Promise<SessionSummary[]> {
    await delay(120);
    const now = Date.now();
    return this.sessions().map((s) => {
      const segs = segmentsFor(s, now);
      return {
        session_id: s.meta.session_id,
        device_name: s.meta.device_name,
        started_at: s.meta.started_at,
        state: s.state,
        duration_hns: s.lengthHns ?? (now - s.startMs) * 10_000,
        segment_count: segs.length,
        counts: countSegments(segs),
        size_bytes: segs.reduce((a, x) => a + x.size_bytes, 0),
      };
    });
  }

  async getSession(id: string): Promise<SessionDetail> {
    await delay(140);
    const now = Date.now();
    const s = this.find(id);
    const segs = segmentsFor(s, now);
    const live = s.state === "recording";
    return {
      meta: s.meta,
      state: s.state,
      segments: segs,
      events: s.events(s.startMs),
      last_heartbeat: live
        ? { at: new Date(now - 1800).toISOString(), backlog_segments: 3, backlog_bytes: 31_400_000, cpu_percent: 4.2, gpu_percent: 6.8, encoder: s.meta.encoder_name, app_version: "0.1.0" }
        : null,
    };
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

  async listDevices(): Promise<Device[]> {
    await delay(100);
    const now = Date.now();
    const live = this.sessions()[0];
    return [
      {
        device_id: "5f0c2a9e-3b71-4d6a-b0e4-1a7c9d22e801",
        name: "EDIT-BAY-04",
        os_version: "Windows 11 Pro 26100",
        last_heartbeat: {
          at: new Date(now - 1800).toISOString(),
          session_id: live.meta.session_id,
          backlog_segments: 3,
          backlog_bytes: 31_400_000,
          cpu_percent: 4.2,
          gpu_percent: 6.8,
          encoder: "NVIDIA H.264 Encoder MFT",
          app_version: "0.1.0",
        },
      },
      {
        device_id: "a81d77c4-0e2f-4b19-9c5a-6f3e2b8d4c10",
        name: "COLOR-SUITE-02",
        os_version: "Windows 10 Pro 19045",
        last_heartbeat: {
          at: new Date(now - 2 * 3600_000 - 17 * 60_000).toISOString(),
          session_id: null,
          backlog_segments: 0,
          backlog_bytes: 0,
          cpu_percent: 11.6,
          gpu_percent: 0,
          encoder: "Microsoft H.264 Video Encoder MFT",
          app_version: "0.1.0",
        },
      },
    ];
  }
}
