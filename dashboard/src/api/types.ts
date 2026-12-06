/**
 * Wire types for the read routes, matching the server's "Response shapes"
 * in docs/api.md. Unknown fields are ignored; `null` means "not known yet".
 * `client.ts` (`toSummary`, `toDetail`, `toDevice`) fills defaults for
 * missing or null fields, so views can rely on these types.
 */

/** 100-nanosecond units on the session clock. */
export type Hns = number;
export const HNS_PER_SEC = 10_000_000;
export const HNS_PER_MS = 10_000;

export type SessionState = "recording" | "stopped" | "interrupted";

/**
 * Server-side segment state. `pending`: upload started. `failed`: verification
 * failed; the client re-uploads. `lost`: tombstone from a `segment_lost` event.
 * `unknown` is never sent by the server: `client.ts` maps any state this
 * build does not recognise to it, and it is drawn as a neutral cell.
 */
export type SegmentState = "pending" | "uploaded" | "verified" | "failed" | "lost" | "unknown";

export type VideoCodec = "h264" | "hevc" | "av1";

/** crates/segcap-core/src/model.rs `SessionMeta`. */
export interface SessionMeta {
  session_id: string;
  started_at: string;
  device_name: string;
  os_version: string;
  width: number;
  height: number;
  fps: number;
  video_codec: VideoCodec;
  encoder_name: string;
  hardware_encoder: boolean;
  audio: boolean;
  input_events: boolean;
  segment_target_hns: Hns;
}

export interface SegmentCounts {
  total: number;
  pending: number;
  uploaded: number;
  verified: number;
  failed: number;
  lost: number;
}

/** `GET /v1/sessions` element. */
export interface SessionSummary {
  session_id: string;
  device_id: string;
  device_name: string;
  state: SessionState;
  started_at: string;
  created_at: string;
  updated_at: string;
  width: number;
  height: number;
  fps: number;
  video_codec: VideoCodec;
  encoder_name: string;
  hardware_encoder: boolean;
  segment_counts: SegmentCounts;
  verified_duration_hns: Hns;
  verified_bytes: number;
  /** Every index below this is verified or lost on the server. */
  final_through: number;
  lost_in_prefix: number;
  /** Session time the last verified segment below `final_through` ends at. */
  watermark_hns: Hns;
  watermark_at: string | null;
  /** Still `recording`, but nothing was heard from the recorder for a while. */
  stale: boolean;
}

/** What a session's processed watermark is waiting on. */
export interface BlockedOn {
  index: number;
  /** `absent`: the server has never heard of the segment. */
  state: "pending" | "uploaded" | "failed" | "absent" | string;
  /** When the segment entered that state; null for `absent`. */
  since: string | null;
  error_code: string | null;
}

/** `GET /v1/sessions/{id}/watermark`. */
export interface Watermark {
  session_id: string;
  state: SessionState;
  segment_count: number | null;
  final_through: number;
  lost_in_prefix: number;
  watermark_hns: Hns;
  advanced_at: string | null;
  complete: boolean;
  stale: boolean;
  blocked_on: BlockedOn | null;
}

/** The recorder's head as last reported in a heartbeat. */
export interface RecordedHead {
  session_id: string;
  last_sealed_index: number;
  sealed_hns: Hns;
  reported_at: string | null;
}

/** `watermark` of a `GET /v1/devices` element. */
export interface DeviceWatermark {
  /** Sessions of the device that are not completely processed. */
  sessions_behind: number;
  /** Recorded but not yet processed, in seconds; null when not known. */
  lag_seconds: number | null;
  recorded_head: RecordedHead | null;
  /** Of the oldest incomplete session. */
  blocked_on: BlockedOn | null;
}

export interface ParkedSession {
  session_id: string;
  reason: string;
}

/** A segment the server will not take as it is; the rest of its session uploads. */
export interface RefusedSegment {
  session_id: string;
  index: number;
  reason: string;
}

/**
 * A segment the recorder uploaded without the input events it had recorded
 * for it: the events file was gone from its disk for good. `sealed_count`
 * and `sealed_size` are what the file held when the segment was sealed.
 */
export interface EventsLostSegment {
  session_id: string;
  index: number;
  sealed_count: number;
  sealed_size: number;
  /** An events file has turned up on the device since; it is kept there. */
  file_returned: boolean;
}

/** A lost segment whose file reappeared on the device too late; it is kept there. */
export interface KeptLostFile {
  session_id: string;
  index: number;
}

export interface SegmentRow {
  index: number;
  state: SegmentState;
  /** 0 for lost tombstones: the dashboard derives their span from neighbours. */
  start_hns: Hns;
  duration_hns: Hns;
  size_bytes: number;
  sha256: string | null;
  recovered: boolean;
  /** Verification failure text, e.g. "checksum_mismatch: ...". */
  error: string | null;
  error_code?: string | null;
  fragment_count: number | null;
  width: number | null;
  height: number | null;
  has_audio: boolean | null;
  uploaded_at: string | null;
  verified_at: string | null;
  /** Input events in the segment's events file, once verified. */
  events_count?: number | null;
  /** `ok`, `missing`, `paused`, `dropped:<n>`, `invalid:<n>` or `count_mismatch`. */
  events_status?: string | null;
  /** SHA-256 (hex) and size in bytes of the events file the row is about. */
  events_sha256?: string | null;
  events_size?: number | null;
  /**
   * When retention deleted the verified segment file; null while it is
   * stored. The row stays `verified`, the media route answers 410 and the
   * playlist lists the segment as a gap.
   */
  video_expired_at?: string | null;
  /** The same for the events file. */
  events_expired_at?: string | null;
}

/**
 * Recorder lifecycle event. Kinds the recorder emits: `crash_recovered`
 * ({salvaged: [index], lost: [index], bytes_dropped}), `segment_lost`
 * ({index, reason}), `events_lost` ({index, sealed_count, sealed_size,
 * sealed_sha256}: the segment went up without its input events),
 * `events_found`, `segment_recovered`, `lost_file_kept`, `recorder_error`,
 * `gpu_converter_fallback`. Events carry
 * the server's receive time, not a session time, so the timeline places them
 * by segment index when they name one.
 */
export interface ClientEvent {
  client_event_id: number;
  kind: string;
  detail: Record<string, unknown>;
  created_at: string;
}

export interface Heartbeat {
  session_id: string | null;
  backlog_segments: number;
  backlog_bytes: number;
  cpu_percent: number;
  gpu_percent: number;
  /** null when the recorder did not report it. */
  encoder: string | null;
  app_version: string | null;
  received_at: string;
  /** Sessions the uploader stopped sending because the server refuses them. */
  parked: ParkedSession[];
  /** Single segments the server refused; their files stay on the device. */
  refused: RefusedSegment[];
  /** Segments that went up without their input events. */
  events_lost: EventsLostSegment[];
  /** Lost segments whose file is back on the device and kept there. */
  lost_files_kept: KeptLostFile[];
  /** Sealed segments with a file that is missing, not yet given up. */
  waiting_for_files: number;
}

/** `GET /v1/sessions/{id}`: summary fields plus detail. */
export interface SessionDetail extends SessionSummary {
  meta: SessionMeta;
  /**
   * Segment rows by index. The server sends the first 500 with the detail
   * and the rest through the paged segments route; the client joins them.
   */
  segments: SegmentRow[];
  /** True when the session has more rows than the client is willing to read. */
  segments_truncated: boolean;
  /** The newest events (at most 1000), oldest first. */
  events: ClientEvent[];
  /** All events the session has, including those not in `events`. */
  events_total: number;
  /** Segments the session produced; null until it ended and said so. */
  segment_count: number | null;
  last_heartbeat: Heartbeat | null;
  /** Absolute, or relative to the API server. */
  playlist_url: string;
}

/** `GET /v1/devices` element. */
export interface Device {
  device_id: string;
  name: string;
  os_version: string;
  created_at: string;
  last_seen_at: string | null;
  last_heartbeat: Heartbeat | null;
  /** null from a server that does not report it. */
  watermark: DeviceWatermark | null;
}

/** Every page of `GET /v1/devices` the client read, joined. */
export interface DeviceList {
  /** In the server's order: most recently enrolled first. */
  devices: Device[];
  /** True when the fleet has more devices than the client is willing to read. */
  truncated: boolean;
}

export type MouseButton = "left" | "right" | "middle" | "x1" | "x2";

export interface Modifiers {
  ctrl: boolean;
  shift: boolean;
  alt: boolean;
  win: boolean;
}

export type InputEvent =
  | { t_hns: Hns; type: "mouse_move"; x: number; y: number }
  | { t_hns: Hns; type: "mouse_button"; x: number; y: number; button: MouseButton; down: boolean }
  | { t_hns: Hns; type: "mouse_wheel"; x: number; y: number; delta: number; horizontal: boolean }
  | { t_hns: Hns; type: "key"; vk: number; scan: number; down: boolean; modifiers: Modifiers }
  | { t_hns: Hns; type: "focus_change"; app: string; title: string; pid: number }
  | { t_hns: Hns; type: "input_logging"; enabled: boolean };

export interface ApiError {
  error: string;
  message: string;
}

/** One thing the ledger saw in a session, with the numbers behind it. */
export interface LedgerSignal {
  kind: string;
  /** True when time was rejected for it; otherwise it is evidence only. */
  rejects: boolean;
  seconds: number;
  /** `[start, end]` in seconds of session time. */
  spans: [number, number][];
  spans_truncated: boolean;
  evidence: Record<string, unknown>;
}

/** Where one session stands in the ledger (`GET /v1/ledger/sessions`). */
export interface SessionLedger {
  session_id: string;
  device_id: string;
  started_at: string;
  accepted_seconds: number;
  adjusted_seconds: number;
  /** Accepted plus adjustments: what the session counts for. */
  payable_seconds: number;
  rejected_seconds: number;
  rejected_by_reason: Record<string, number>;
  pending_seconds: number;
  assessed_at: string | null;
  deleted_at: string | null;
  signals: LedgerSignal[];
}

export interface LedgerEntry {
  id: number;
  seq: number;
  created_at: string;
  kind: "assessment" | "adjustment" | "deletion" | string;
  rule_version: number;
  accepted_delta_seconds: number;
  actor: string | null;
  reason: string | null;
}

export interface SessionLedgerDetail extends SessionLedger {
  /** Newest first. */
  entry_list: LedgerEntry[];
}

/** One device's sums over its sessions (`GET /v1/ledger/devices`). */
export interface DeviceLedger {
  device_id: string;
  /** null when the device no longer exists. */
  name: string | null;
  sessions: number;
  accepted_seconds: number;
  adjusted_seconds: number;
  payable_seconds: number;
  rejected_seconds: number;
  pending_seconds: number;
  sessions_with_rejections: number;
  /** Sessions whose adjustments now outweigh their accepted time. */
  sessions_below_zero?: number;
}

export interface LedgerList<T> {
  items: T[];
  /** True when the server has more than one view loads. */
  truncated: boolean;
}

/** What a deletion covers, counted when it was asked for. */
export interface DeletionFound {
  sessions: number;
  segments: number;
  stored_bytes: number;
  uploads_in_progress: number;
  ledger_payable_seconds: number;
  /** Uploaded but not final: never assessed, goes with the recording. */
  not_final_seconds?: number;
}

export interface Deletion {
  id: number;
  scope: "session" | "device";
  dry_run: boolean;
  state: "preview" | "pending" | "sweeping" | "completed" | string;
  found: DeletionFound;
}

export interface DeletionRequest {
  scope: "session" | "device";
  session_id?: string;
  device_id?: string;
  actor: string;
  reason: string;
  dry_run: boolean;
}
