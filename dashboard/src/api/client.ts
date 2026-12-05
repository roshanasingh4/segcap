import type { ApiError, Device, Heartbeat, InputEvent, SegmentRow, SegmentState, SessionDetail, SessionState, SessionSummary } from "./types";

export interface Api {
  readonly demo: boolean;
  listSessions(): Promise<SessionSummary[]>;
  getSession(id: string): Promise<SessionDetail>;
  /**
   * Input events of one segment. The server serves them only for verified
   * segments and answers 404/409 otherwise; callers treat a failure as
   * "no events yet" and try again later.
   */
  segmentEvents(id: string, index: number): Promise<InputEvent[]>;
  listDevices(): Promise<Device[]>;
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
  };
}

function toSegment(w: Loose): SegmentRow {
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
    events,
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
  };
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

  async getSession(id: string): Promise<SessionDetail> {
    return toDetail(await this.get<Loose>(`/v1/sessions/${encodeURIComponent(id)}`));
  }

  async segmentEvents(id: string, index: number): Promise<InputEvent[]> {
    const r = await this.get<unknown>(`/v1/sessions/${encodeURIComponent(id)}/segments/${index}/events`);
    return Array.isArray(r) ? (r as InputEvent[]) : [];
  }

  async listDevices(): Promise<Device[]> {
    const r = await this.get<{ devices?: Loose[] }>("/v1/devices");
    return objects(r.devices).map(toDevice);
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
