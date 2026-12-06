import type { ApiError, BlockedOn, Deletion, DeletionRequest, Device, DeviceLedger, LedgerEntry, LedgerList, LedgerSignal, SessionLedger, SessionLedgerDetail, DeviceList, DeviceWatermark, Heartbeat, InputEvent, RefusedSegment, SegmentRow, SegmentState, SessionDetail, SessionState, SessionSummary, Watermark } from "./types";

export interface Api {
  readonly demo: boolean;
  listSessions(): Promise<SessionSummary[]>;
  getSession(id: string): Promise<SessionDetail>;
  /**
   * How far the server has processed the session, and what it waits on.
   * null when the server does not have the route (an older server).
   */
  getWatermark(id: string): Promise<Watermark | null>;
  /**
   * Input events of one segment. The server serves them only for verified
   * segments and answers 404/409 otherwise; callers treat a failure as
   * "no events yet" and try again later.
   */
  segmentEvents(id: string, index: number): Promise<InputEvent[]>;
  /**
   * Every device, read page by page. `truncated` says the fleet has more
   * devices than were read; the view has to say so too.
   */
  listDevices(): Promise<DeviceList>;
  /** Sessions with their ledger, newest first: one page. */
  listLedgerSessions(deviceId?: string): Promise<LedgerList<SessionLedger>>;
  /** Devices with their ledger sums: one page. */
  listLedgerDevices(): Promise<LedgerList<DeviceLedger>>;
  /** One session's ledger, or null when it has none yet (or the server is older). */
  getSessionLedger(id: string): Promise<SessionLedgerDetail | null>;
  /**
   * Ask for a deletion (or, with `dry_run`, for what it would cover).
   * Takes the admin token for this one request; it is never stored.
   */
  requestDeletion(adminToken: string, req: DeletionRequest): Promise<Deletion>;
  /** Absolute playlist URL, or null when there is no real video (demo mode). */
  playlistUrl(d: SessionDetail): string | null;
  /** Bearer token for media requests made by hls.js. */
  token(): string | null;
}

export class ApiFailure extends Error {
  constructor(
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(message);
  }
  get unauthorized(): boolean {
    return this.status === 401 || this.code === "unauthorized";
  }
  get offline(): boolean {
    return this.status === 0;
  }
}

const AUTH_KEY = "segcap.auth";

// Earlier builds kept the token and API base under separate keys. Remove
// them so a stale token never lingers in local storage.
try {
  localStorage.removeItem("segcap.viewer_token");
  localStorage.removeItem("segcap.api_base");
} catch {
  /* storage disabled */
}

/** The viewer token and the server it belongs to, stored as one record. */
export interface AuthRecord {
  /** Origin of the API server, or "" for the same origin as the dashboard. */
  base: string;
  token: string;
}

/** Build-time API base (`VITE_API_BASE`); same origin when unset. */
export const DEFAULT_BASE: string = normalizeBase(import.meta.env.VITE_API_BASE ?? "") ?? "";

/**
 * Validates a server address and returns its origin. https is required,
 * except plain http on localhost or 127.0.0.1 (IPv6 literals are refused:
 * CSP source lists cannot name them). "" means same origin. User info,
 * paths, queries and fragments are refused, as in the recorder app. Returns
 * null when invalid. The base is never read from the page URL, so a crafted
 * link cannot send the token to another host.
 */
export function normalizeBase(raw: string): string | null {
  const t = raw.trim();
  if (!t) return "";
  let u: URL;
  try {
    u = new URL(t);
  } catch {
    return null;
  }
  const loopback = u.hostname === "localhost" || u.hostname === "127.0.0.1";
  if (u.protocol !== "https:" && !(u.protocol === "http:" && loopback)) return null;
  if (u.username || u.password) return null;
  if (u.pathname !== "/" || u.search || u.hash || t.includes("#") || t.includes("?")) return null;
  return u.origin;
}

/* ------------------------------------------------------------------ */
/* Wire to view: defaults for missing or null fields                   */
/* ------------------------------------------------------------------ */

const num = (v: unknown, d = 0): number => (typeof v === "number" && Number.isFinite(v) ? v : d);
const str = (v: unknown, d = ""): string => (typeof v === "string" ? v : d);
type Loose = Record<string, unknown>;
const isObj = (v: unknown): v is Loose => !!v && typeof v === "object" && !Array.isArray(v);
/** Object elements of an array; null and other non-object elements are skipped. */
const objects = (v: unknown): Loose[] => (Array.isArray(v) ? v.filter(isObj) : []);

const SESSION_STATES: readonly SessionState[] = ["recording", "stopped", "interrupted"];
const SEGMENT_STATES: readonly SegmentState[] = ["pending", "uploaded", "verified", "failed", "lost"];

export function toSummary(w: Loose): SessionSummary {
  const c = (w.segment_counts ?? {}) as Loose;
  return {
    ...(w as unknown as SessionSummary),
    session_id: str(w.session_id),
    device_name: str(w.device_name, "Unknown device"),
    // A state this build does not know is shown as stopped: nothing here
    // claims a live recording it cannot confirm.
    state: SESSION_STATES.includes(w.state as SessionState) ? (w.state as SessionState) : "stopped",
    started_at: str(w.started_at),
    segment_counts: {
      total: num(c.total),
      pending: num(c.pending),
      uploaded: num(c.uploaded),
      verified: num(c.verified),
      failed: num(c.failed),
      lost: num(c.lost),
    },
    verified_duration_hns: num(w.verified_duration_hns),
    verified_bytes: num(w.verified_bytes),
    final_through: num(w.final_through),
    lost_in_prefix: num(w.lost_in_prefix),
    watermark_hns: num(w.watermark_hns),
    watermark_at: typeof w.watermark_at === "string" ? w.watermark_at : null,
    stale: w.stale === true,
  };
}

function toBlockedOn(w: unknown): BlockedOn | null {
  if (!isObj(w) || typeof w.index !== "number") return null;
  return {
    index: w.index,
    state: str(w.state, "absent"),
    since: typeof w.since === "string" ? w.since : null,
    error_code: typeof w.error_code === "string" ? w.error_code : null,
  };
}

export function toWatermark(w: Loose): Watermark {
  return {
    session_id: str(w.session_id),
    state: SESSION_STATES.includes(w.state as SessionState) ? (w.state as SessionState) : "stopped",
    segment_count: typeof w.segment_count === "number" ? w.segment_count : null,
    final_through: num(w.final_through),
    lost_in_prefix: num(w.lost_in_prefix),
    watermark_hns: num(w.watermark_hns),
    advanced_at: typeof w.advanced_at === "string" ? w.advanced_at : null,
    complete: w.complete === true,
    stale: w.stale === true,
    blocked_on: toBlockedOn(w.blocked_on),
  };
}

function toDeviceWatermark(w: unknown): DeviceWatermark | null {
  if (!isObj(w)) return null;
  const head = w.recorded_head;
  // The device list carries the oldest incomplete session's view; the
  // device route puts `blocked_on` at the top level as well.
  const oldest = isObj(w.oldest_incomplete) ? w.oldest_incomplete : null;
  return {
    sessions_behind: num(w.sessions_behind),
    lag_seconds: typeof w.lag_seconds === "number" && Number.isFinite(w.lag_seconds) ? Math.max(0, w.lag_seconds) : null,
    recorded_head:
      isObj(head) && typeof head.session_id === "string"
        ? {
            session_id: head.session_id,
            last_sealed_index: num(head.last_sealed_index),
            sealed_hns: num(head.sealed_hns),
            reported_at: typeof head.reported_at === "string" ? head.reported_at : null,
          }
        : null,
    blocked_on: toBlockedOn(w.blocked_on) ?? toBlockedOn(oldest?.blocked_on),
  };
}

export function toSegment(w: Loose): SegmentRow {
  return {
    ...(w as unknown as SegmentRow),
    index: num(w.index),
    // A state this build does not know gets its own neutral "Unknown" cell;
    // nothing here claims an upload that may not be happening.
    state: SEGMENT_STATES.includes(w.state as SegmentState) ? (w.state as SegmentState) : "unknown",
    start_hns: num(w.start_hns),
    duration_hns: num(w.duration_hns),
    size_bytes: num(w.size_bytes),
    recovered: w.recovered === true,
    error: typeof w.error === "string" ? w.error : null,
    video_expired_at: typeof w.video_expired_at === "string" ? w.video_expired_at : null,
    events_expired_at: typeof w.events_expired_at === "string" ? w.events_expired_at : null,
  };
}

function toHeartbeat(w: unknown): Heartbeat | null {
  if (!w || typeof w !== "object") return null;
  const h = w as Loose;
  return {
    session_id: typeof h.session_id === "string" ? h.session_id : null,
    backlog_segments: num(h.backlog_segments),
    backlog_bytes: num(h.backlog_bytes),
    cpu_percent: num(h.cpu_percent),
    gpu_percent: num(h.gpu_percent),
    encoder: typeof h.encoder === "string" && h.encoder ? h.encoder : null,
    app_version: typeof h.app_version === "string" && h.app_version ? h.app_version : null,
    received_at: str(h.received_at),
    parked: objects(h.parked)
      .filter((p) => typeof p.session_id === "string")
      .map((p) => ({ session_id: str(p.session_id), reason: str(p.reason, "No reason given") })),
    refused: objects(h.refused)
      .filter((r) => typeof r.session_id === "string" && typeof r.index === "number")
      .map((r): RefusedSegment => ({ session_id: str(r.session_id), index: num(r.index), reason: str(r.reason, "No reason given") })),
    events_lost: objects(h.events_lost)
      .filter((r) => typeof r.session_id === "string" && typeof r.index === "number")
      .map((r) => ({
        session_id: str(r.session_id),
        index: num(r.index),
        sealed_count: num(r.sealed_count),
        sealed_size: num(r.sealed_size),
        file_returned: r.file_returned === true,
      })),
    lost_files_kept: objects(h.lost_files_kept)
      .filter((r) => typeof r.session_id === "string" && typeof r.index === "number")
      .map((r) => ({ session_id: str(r.session_id), index: num(r.index) })),
    waiting_for_files: num(h.waiting_for_files),
  };
}

export function toDetail(w: Loose): SessionDetail {
  if (!isObj(w.meta)) {
    throw new ApiFailure(200, "bad_response", "the session detail has no meta object, so the recording cannot be shown");
  }
  const segments = objects(w.segments).map(toSegment).sort((a, b) => a.index - b.index);
  const events = objects(w.events).map((e) => ({
    client_event_id: num(e.client_event_id),
    kind: str(e.kind, "unknown"),
    detail: e.detail && typeof e.detail === "object" ? (e.detail as Loose) : {},
    created_at: str(e.created_at),
  }));
  return {
    ...toSummary(w),
    // A null or missing start time becomes "", which formats as "Unknown"
    // (new Date(null) would be 1 Jan 1970).
    meta: { ...(w.meta as unknown as SessionDetail["meta"]), started_at: str(w.meta.started_at) },
    segments,
    segments_truncated: false,
    events,
    events_total: Math.max(num(w.events_total), events.length),
    segment_count: typeof w.segment_count === "number" ? w.segment_count : null,
    last_heartbeat: toHeartbeat(w.last_heartbeat),
    playlist_url: str(w.playlist_url),
  };
}

/** Summaries without a usable id are dropped: they cannot be opened or keyed. */
export function toSummaries(v: unknown): SessionSummary[] {
  return objects(v)
    .filter((w) => typeof w.session_id === "string" && w.session_id !== "")
    .map(toSummary);
}

export function toDevice(w: Loose): Device {
  return {
    device_id: str(w.device_id),
    name: str(w.name),
    os_version: str(w.os_version),
    created_at: str(w.created_at),
    last_seen_at: typeof w.last_seen_at === "string" ? w.last_seen_at : null,
    last_heartbeat: toHeartbeat(w.last_heartbeat),
    watermark: toDeviceWatermark(w.watermark),
  };
}

export function toSignal(w: Loose): LedgerSignal {
  const spans: [number, number][] = [];
  if (Array.isArray(w.spans)) {
    for (const p of w.spans) {
      if (Array.isArray(p) && typeof p[0] === "number" && typeof p[1] === "number" && p[1] > p[0]) spans.push([p[0], p[1]]);
    }
  }
  return {
    kind: str(w.kind, "unknown"),
    rejects: w.rejects === true,
    seconds: num(w.seconds),
    spans,
    spans_truncated: w.spans_truncated === true,
    evidence: isObj(w.evidence) ? w.evidence : {},
  };
}

export function toSessionLedger(w: Loose): SessionLedger {
  const reasons: Record<string, number> = {};
  if (isObj(w.rejected_by_reason)) {
    for (const [k, v] of Object.entries(w.rejected_by_reason)) if (typeof v === "number" && v > 0) reasons[k] = v;
  }
  return {
    session_id: str(w.session_id),
    device_id: str(w.device_id),
    started_at: str(w.started_at),
    accepted_seconds: num(w.accepted_seconds),
    adjusted_seconds: num(w.adjusted_seconds),
    payable_seconds: num(w.payable_seconds, num(w.accepted_seconds) + num(w.adjusted_seconds)),
    rejected_seconds: num(w.rejected_seconds),
    rejected_by_reason: reasons,
    pending_seconds: num(w.pending_seconds),
    assessed_at: typeof w.assessed_at === "string" ? w.assessed_at : null,
    deleted_at: typeof w.deleted_at === "string" ? w.deleted_at : null,
    signals: objects(w.signals).map(toSignal),
  };
}

export function toLedgerEntry(w: Loose): LedgerEntry {
  return {
    id: num(w.id),
    seq: num(w.seq),
    created_at: str(w.created_at),
    kind: str(w.kind, "assessment"),
    rule_version: num(w.rule_version),
    accepted_delta_seconds: num(w.accepted_delta_seconds),
    actor: typeof w.actor === "string" ? w.actor : null,
    reason: typeof w.reason === "string" ? w.reason : null,
  };
}

export function toDeviceLedger(w: Loose): DeviceLedger {
  return {
    device_id: str(w.device_id),
    name: typeof w.name === "string" ? w.name : null,
    sessions: num(w.sessions),
    accepted_seconds: num(w.accepted_seconds),
    adjusted_seconds: num(w.adjusted_seconds),
    payable_seconds: num(w.payable_seconds, num(w.accepted_seconds) + num(w.adjusted_seconds)),
    rejected_seconds: num(w.rejected_seconds),
    pending_seconds: num(w.pending_seconds),
    sessions_with_rejections: num(w.sessions_with_rejections),
  };
}

export function toDeletion(w: Loose): Deletion {
  const f = isObj(w.found) ? w.found : {};
  return {
    id: num(w.id),
    scope: w.scope === "device" ? "device" : "session",
    dry_run: w.dry_run === true,
    state: str(w.state, "pending"),
    found: {
      sessions: num(f.sessions),
      segments: num(f.segments),
      stored_bytes: num(f.stored_bytes),
      uploads_in_progress: num(f.uploads_in_progress),
      ledger_payable_seconds: num(f.ledger_payable_seconds),
    },
  };
}

/** Rows per ledger view. */
export const LEDGER_PAGE = 100;

/** Rows per request of the paged segments route (the server's maximum). */
export const SEGMENTS_PAGE = 1000;
/** Devices per request of `GET /v1/devices` (the server's maximum). */
export const DEVICES_PAGE = 500;
/**
 * Most pages one refresh follows. A session of more rows than this many
 * pages is shown cut short, and says so, rather than read without end.
 */
export const MAX_PAGES = 100;

/** One page of a cursor-paged list: its items and where the next page starts. */
export interface Page<T, C> {
  items: T[];
  next: C | null;
}

/**
 * Follows a paged list from `start` until the server names no next page.
 * Stops after `maxPages` requests, or when a cursor repeats, and reports
 * the list as cut short.
 */
export async function readPages<T, C>(start: C, fetchPage: (cursor: C) => Promise<Page<T, C>>, maxPages = MAX_PAGES): Promise<{ items: T[]; truncated: boolean }> {
  const items: T[] = [];
  let cursor: C | null = start;
  for (let n = 0; cursor !== null; n++) {
    if (n >= maxPages) return { items, truncated: true };
    const page: Page<T, C> = await fetchPage(cursor);
    items.push(...page.items);
    if (page.next === cursor) return { items, truncated: true };
    cursor = page.next;
  }
  return { items, truncated: false };
}

/**
 * The state of a verified or lost row never changes again, so such a row
 * is not read on every refresh. One thing about a verified row can still
 * change, rarely: retention can delete its files (`video_expired_at`,
 * `events_expired_at`). `SegmentCache` therefore reads everything again
 * every `REREAD_SETTLED_MS`.
 */
function isFinal(s: SegmentRow): boolean {
  return s.state === "verified" || s.state === "lost";
}

/**
 * How long settled rows are trusted. Retention runs with the storage job
 * (hourly by default) and its windows are days, so a view that is a few
 * minutes behind on an expiry is accurate enough; the player and the
 * events lane handle a file that went in the meantime.
 */
export const REREAD_SETTLED_MS = 5 * 60_000;

/**
 * Rows of one session past the first page, kept between refreshes. A
 * refresh reads again only from the first row that can still change,
 * and from the start once the kept rows are `REREAD_SETTLED_MS` old.
 */
export class SegmentCache {
  private id: string | null = null;
  private rows = new Map<number, SegmentRow>();
  private keptSince = 0;

  /** The index to read from: `from`, moved past the settled rows kept from before. */
  resume(id: string, from: number, now: number = Date.now()): number {
    if (this.id !== id || now - this.keptSince >= REREAD_SETTLED_MS) {
      this.id = id;
      this.rows.clear();
      this.keptSince = now;
    }
    let at = from;
    for (let row = this.rows.get(at); row && isFinal(row); row = this.rows.get(at)) at++;
    return at;
  }

  /** Replaces everything from `from` on with `rows`, and returns all rows at or past `first`. */
  merge(first: number, from: number, rows: SegmentRow[]): SegmentRow[] {
    for (const k of [...this.rows.keys()]) if (k >= from || k < first) this.rows.delete(k);
    for (const r of rows) this.rows.set(r.index, r);
    return [...this.rows.values()].sort((a, b) => a.index - b.index);
  }
}

/**
 * Session storage by default; local storage only when the user ticks
 * "Keep me signed in on this browser". Changing the base always drops the
 * token, because a token is only ever sent to the server it was entered for.
 */
export const authStore = {
  get(): AuthRecord | null {
    for (const store of [sessionStorage, localStorage]) {
      const raw = store.getItem(AUTH_KEY);
      if (!raw) continue;
      try {
        const r = JSON.parse(raw) as AuthRecord;
        if (typeof r.token === "string" && r.token && normalizeBase(r.base) === r.base) return r;
      } catch {
        /* corrupt record */
      }
      store.removeItem(AUTH_KEY);
    }
    return null;
  },
  set(r: AuthRecord, keep: boolean): void {
    authStore.clear();
    (keep ? localStorage : sessionStorage).setItem(AUTH_KEY, JSON.stringify({ base: r.base, token: r.token.trim() }));
  },
  clear(): void {
    sessionStorage.removeItem(AUTH_KEY);
    localStorage.removeItem(AUTH_KEY);
  },
};

export class HttpApi implements Api {
  readonly demo = false;

  private get base(): string {
    return authStore.get()?.base ?? DEFAULT_BASE;
  }

  token(): string | null {
    return authStore.get()?.token ?? null;
  }

  private async get<T>(path: string): Promise<T> {
    let res: Response;
    try {
      res = await fetch(this.base + path, {
        headers: { Authorization: `Bearer ${this.token() ?? ""}`, Accept: "application/json" },
      });
    } catch {
      throw new ApiFailure(0, "offline", `Could not reach the server at ${this.base || location.origin}.`);
    }
    if (!res.ok) {
      let body: Partial<ApiError> = {};
      try {
        body = (await res.json()) as ApiError;
      } catch {
        /* non-JSON error body */
      }
      throw new ApiFailure(res.status, body.error ?? "internal", body.message ?? `${res.status} ${res.statusText}`);
    }
    return (await res.json()) as T;
  }

  async listSessions(): Promise<SessionSummary[]> {
    const r = await this.get<{ sessions?: Loose[] }>("/v1/sessions?limit=50");
    return toSummaries(r.sessions);
  }

  private readonly segmentCache = new SegmentCache();

  async getSession(id: string): Promise<SessionDetail> {
    const raw = await this.get<Loose>(`/v1/sessions/${encodeURIComponent(id)}`);
    const d = toDetail(raw);
    // The detail carries the first rows only; the rest come in pages.
    const first = typeof raw.segments_next_from === "number" ? raw.segments_next_from : null;
    if (first === null) return d;
    const from = this.segmentCache.resume(id, first);
    const rest = await readPages<SegmentRow, number>(from, async (cursor) => {
      const r = await this.get<Loose>(`/v1/sessions/${encodeURIComponent(id)}/segments?from=${cursor}&limit=${SEGMENTS_PAGE}`);
      return { items: objects(r.segments).map(toSegment), next: typeof r.next_from === "number" ? r.next_from : null };
    });
    const later = this.segmentCache.merge(first, from, rest.items);
    return { ...d, segments: [...d.segments.filter((s) => s.index < first), ...later], segments_truncated: rest.truncated };
  }

  async getWatermark(id: string): Promise<Watermark | null> {
    try {
      return toWatermark(await this.get<Loose>(`/v1/sessions/${encodeURIComponent(id)}/watermark`));
    } catch (err) {
      // An older server has no such route; the session view then shows
      // what it can work out from the segment list alone.
      if (err instanceof ApiFailure && err.status === 404) return null;
      throw err;
    }
  }

  async segmentEvents(id: string, index: number): Promise<InputEvent[]> {
    try {
      const r = await this.get<unknown>(`/v1/sessions/${encodeURIComponent(id)}/segments/${index}/events`);
      return Array.isArray(r) ? (r as InputEvent[]) : [];
    } catch (err) {
      // 410: retention deleted the events file since the segment list was
      // read. That is final and there is nothing to show; it is not a
      // failure to retry.
      if (err instanceof ApiFailure && err.status === 410) return [];
      throw err;
    }
  }

  async listDevices(): Promise<DeviceList> {
    const all = await readPages<Device, string>("", async (cursor) => {
      const after = cursor ? `&after=${encodeURIComponent(cursor)}` : "";
      const r = await this.get<Loose>(`/v1/devices?limit=${DEVICES_PAGE}${after}`);
      return { items: objects(r.devices).map(toDevice), next: typeof r.next_after === "string" && r.next_after ? r.next_after : null };
    });
    return { devices: all.items, truncated: all.truncated };
  }

  async listLedgerSessions(deviceId?: string): Promise<LedgerList<SessionLedger>> {
    const device = deviceId ? `&device_id=${encodeURIComponent(deviceId)}` : "";
    const r = await this.get<Loose>(`/v1/ledger/sessions?limit=${LEDGER_PAGE}${device}`);
    return { items: objects(r.sessions).map(toSessionLedger), truncated: typeof r.next_cursor === "string" };
  }

  async listLedgerDevices(): Promise<LedgerList<DeviceLedger>> {
    const r = await this.get<Loose>(`/v1/ledger/devices?limit=${LEDGER_PAGE}`);
    return { items: objects(r.devices).map(toDeviceLedger), truncated: typeof r.next_after === "string" };
  }

  async getSessionLedger(id: string): Promise<SessionLedgerDetail | null> {
    try {
      const r = await this.get<Loose>(`/v1/ledger/sessions/${encodeURIComponent(id)}?limit=20`);
      return { ...toSessionLedger(r), entry_list: objects(r.entry_list).map(toLedgerEntry) };
    } catch (err) {
      // Not assessed yet, or a server without a ledger.
      if (err instanceof ApiFailure && err.status === 404) return null;
      throw err;
    }
  }

  async requestDeletion(adminToken: string, req: DeletionRequest): Promise<Deletion> {
    let res: Response;
    try {
      res = await fetch(this.base + "/v1/admin/deletions", {
        method: "POST",
        headers: { Authorization: `Bearer ${adminToken}`, Accept: "application/json", "Content-Type": "application/json" },
        body: JSON.stringify(req),
      });
    } catch {
      throw new ApiFailure(0, "offline", `Could not reach the server at ${this.base || location.origin}.`);
    }
    let body: unknown = null;
    try {
      body = await res.json();
    } catch {
      /* non-JSON body */
    }
    if (!res.ok) {
      const e = isObj(body) ? body : {};
      throw new ApiFailure(res.status, str(e.error, "internal"), str(e.message, `${res.status} ${res.statusText}`));
    }
    return toDeletion(isObj(body) ? body : {});
  }

  /**
   * Always built on the API base the token belongs to. The server's
   * `playlist_url` may name a public URL on another origin; following it
   * would send the viewer token there, so it is not used.
   */
  playlistUrl(d: SessionDetail): string {
    const base = this.base || location.origin;
    return `${base}/v1/sessions/${encodeURIComponent(d.session_id)}/playlist.m3u8`;
  }
}
