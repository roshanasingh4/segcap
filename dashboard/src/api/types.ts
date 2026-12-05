/**
 * Wire types for the read routes in docs/api.md. Field names follow
 * crates/segcap-core/src/model.rs. The read-route response shapes
 * (SessionSummary, SessionDetail, Device) are this dashboard's reading of
 * the API doc; if the server differs, adapt it in `client.ts` only.
 */

/** 100-nanosecond units on the session clock. */
export type Hns = number;
export const HNS_PER_SEC = 10_000_000;
export const HNS_PER_MS = 10_000;

export type SessionState = "recording" | "stopped" | "interrupted";

/**
 * Server-side segment state. `pending`: upload started. `failed`: verification
 * failed; the client re-uploads. `lost`: tombstone from a `segment_lost` event.
 */
export type SegmentState = "pending" | "uploaded" | "verified" | "failed" | "lost";

export type VideoCodec = "h264" | "hevc" | "av1";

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
  verified: number;
  uploaded: number;
  uploading: number;
  failed: number;
  lost: number;
  recovered: number;
}

export interface SessionSummary {
  session_id: string;
  device_name: string;
  started_at: string;
  state: SessionState;
  duration_hns: Hns;
  segment_count: number;
  counts: SegmentCounts;
  size_bytes: number;
}

export interface SegmentRow {
  index: number;
  state: SegmentState;
  start_hns: Hns;
  duration_hns: Hns;
  size_bytes: number;
  sha256: string;
  recovered: boolean;
  error: string | null;
}

export interface ClientEvent {
  client_event_id: number;
  kind: string;
  /** Wall-clock time the server received it. */
  received_at: string;
  /** Free-form. `t_hns` (session clock) and `segment_index` are used when present. */
  detail: Record<string, unknown>;
}

export interface Heartbeat {
  at: string;
  backlog_segments: number;
  backlog_bytes: number;
  cpu_percent: number;
  gpu_percent: number;
  encoder: string;
  app_version: string;
}

export interface SessionDetail {
  meta: SessionMeta;
  state: SessionState;
  segments: SegmentRow[];
  events: ClientEvent[];
  last_heartbeat: Heartbeat | null;
}

export interface Device {
  device_id: string;
  name: string;
  os_version: string;
  last_heartbeat: (Heartbeat & { session_id: string | null }) | null;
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
