/** Mirrors app/src-tauri/src/engine.rs (serde snake_case). */

/**
 * "resuming": the recording was interrupted (sleep, a lost display) and a new
 * session starts on its own; Status.resuming says what is awaited.
 */
export type RecorderState = "idle" | "starting" | "recording" | "stopping" | "resuming";
/** Client-side segment lifecycle, segcap_core::model::SegmentState. */
export type SegmentState = "recording" | "sealed" | "uploading" | "uploaded" | "verified" | "lost";

export interface SegmentTile {
  index: number;
  state: SegmentState;
  recovered: boolean;
  duration_hns: number;
  size_bytes: number;
}

export interface RecoveryReport {
  session_id: string;
  kept_segments: number;
  /** Sealed segments whose video file is certainly gone: not kept, not lost yet. */
  missing_segments: number;
  /** Sealed segments on storage that is away: uploaded when it is back. */
  unreachable_segments: number;
  repaired_segments: number;
  lost_segments: number;
  recovered_at: string;
}

/** Why uploads wait although there is a server. Mirrors engine/src/uploads.rs. */
export type UploadWait = "needs_enrollment" | "paused" | "metered" | "battery";

export interface UploadsStatus {
  waiting: UploadWait | null;
  /** The sentence that goes with `waiting`. */
  message: string | null;
  /** The server no longer accepts this device: enroll again to upload. */
  needs_enrollment: boolean;
  /** Sessions the server refuses for this device; their segments stay on this PC. */
  refused_sessions: number;
  /** The user paused uploads. */
  paused: boolean;
  /** The cap in force, in bytes per second; 0 is none. */
  limit_bytes_per_sec: number;
  /** Windows says the connection is metered. */
  metered: boolean;
  /** The PC runs on battery. */
  on_battery: boolean;
}

/** What to do on a metered connection. */
export type MeteredPolicy = "pause" | "limit" | "allow";

/** Mirrors engine/src/uploads.rs. Limits are in kbit/s. */
export interface UploadSettings {
  paused: boolean;
  /** 0 is no limit. */
  limit_kbps: number;
  metered: MeteredPolicy;
  metered_limit_kbps: number;
  on_battery: boolean;
}

/** Which disk limit holds the recording back. Mirrors engine/src/disk.rs. */
export type DiskBlock = "disk_low" | "backlog_full";

export interface StorageStatus {
  /** Free space of the data volume; null when the volume does not say. */
  free_bytes: number | null;
  min_free_bytes: number;
  /** null when there is no limit. */
  backlog_quota_bytes: number | null;
  blocked: DiskBlock | null;
  /** While blocked: what is the matter and what happens next. */
  message: string | null;
}

/** Whether the recorder window is left out of recordings ("visible": this Windows cannot). */
export type SelfCapture = "excluded" | "visible" | "failed" | "unsupported";

export interface Status {
  state: RecorderState;
  session_id: string | null;
  elapsed_hns: number;
  /** What the session records at; a limit can make it lower than the setting. */
  fps: number;
  current_segment: number | null;
  recent_segments: SegmentTile[];
  cpu_percent: number;
  /** null when GPU load is not measured. */
  gpu_percent: number | null;
  encoder_name: string;
  hardware_encoder: boolean;
  input_logging: boolean;
  /** Why the recording is being redacted right now; null while nothing is. */
  redaction: RedactionReason | null;
  backlog_segments: number;
  backlog_bytes: number;
  /** Bytes per second. */
  upload_rate_bps: number;
  /** Since the app started. */
  uploaded_bytes: number;
  verified_segments: number;
  /** Why uploads are not getting through right now. */
  upload_error: string | null;
  uploads: UploadsStatus;
  /** Backlog segments with a file that is not in the data folder; they wait for it. */
  waiting_for_files_segments: number;
  /** Segments uploaded without their input events: the events file was gone. */
  events_lost_segments: number;
  /** How many of those have an events file on this PC again. */
  events_files_returned: number;
  /** Lost segments whose file is back on this PC; kept, not uploaded. */
  lost_files_kept: number;
  /** Why the last recording stopped on its own, or why the recorder cannot run. */
  last_error: string | null;
  /** While state is "resuming": what the recorder waits for, e.g. "Resuming after sleep". */
  resuming: string | null;
  /** About the running session, not errors: an encoder fallback, an applied limit, a continued recording. */
  notices: string[];
  /** False when no server is connected: nothing uploads, backlog_* counts segments kept on this PC. */
  enrolled: boolean;
  /** The user chose "Record without a server"; stored, so the window no longer opens on enrollment. */
  local_only: boolean;
  device_name: string;
  /** Set while a data folder or server change waits for a restart: where and for whom recording continues. */
  restart_required: string | null;
  storage: StorageStatus;
  recovery: RecoveryReport | null;
  /** The simulated engine is running: nothing is captured or uploaded. */
  simulated: boolean;
  /** The pause shortcut is registered with the OS and works from any app. */
  hotkey_registered: boolean;
  self_capture: SelfCapture;
}

/**
 * segcap_core::redaction::RedactionReason. "password_field" and
 * "unknown_focus" leave out keys only; the others also black the video and
 * silence the audio.
 */
export type RedactionReason = "password_field" | "blocked_app" | "not_allowed_app" | "secure_desktop" | "unknown_app" | "unknown_focus" | "other";

/** One program, optionally only the windows whose title contains `title`. */
export interface AppRule {
  exe: string;
  title?: string;
}

export interface RedactionRules {
  /** Programs that are never recorded. */
  blocklist: AppRule[];
  /** Record only the programs on `allowlist`. */
  allow_only: boolean;
  allowlist: AppRule[];
}

export type EncoderPreference = "auto" | "hardware" | "software";
export type CaptureMethod = "auto" | "graphics_capture" | "desktop_duplication";

export interface StorageSettings {
  /** Recording is held while the data volume has less than this free. 1 to 1024. */
  min_free_gb: number;
  /** Recording is held while more than this waits to upload. 0 is no limit. */
  backlog_quota_gb: number;
}

export interface StartupSettings {
  /** Start with Windows, in the tray. */
  autostart: boolean;
  /** Consent: start recording again at launch if a recording was cut off. */
  resume_recording: boolean;
}

export interface Settings {
  server_url: string;
  /** The first-run choice to record without a server. Saving settings never clears it. */
  local_only: boolean;
  fps: number;
  /** kbit/s; null derives it from the screen size and frame rate. */
  bitrate_kbps: number | null;
  segment_seconds: number;
  encoder: EncoderPreference;
  capture_method: CaptureMethod;
  audio: boolean;
  data_dir: string;
  storage: StorageSettings;
  startup: StartupSettings;
  uploads: UploadSettings;
  input_logging: boolean;
  record_window_titles: boolean;
  pause_hotkey: string;
  redaction: RedactionRules;
}

export interface Enrollment {
  device_id: string;
  device_name: string;
  server_url: string;
}

export interface RecentSession {
  session_id: string;
  started_at: string;
  duration_hns: number;
  state: "recording" | "stopped" | "interrupted";
  segments: number;
  verified_segments: number;
  lost_segments: number;
}

export interface SegmentSealed {
  index: number;
  duration_hns: number;
  size_bytes: number;
  recovered: boolean;
}

export interface UploadProgress {
  index: number;
  state: SegmentState;
  bytes_sent: number;
  bytes_total: number;
  backlog_segments: number;
  backlog_bytes: number;
  rate_bps: number;
}

export interface EngineError {
  code: string;
  message: string;
}

/** Segments a command would leave behind; sent with code "needs_confirmation". */
export interface BacklogAtRisk {
  pending_segments: number;
  pending_bytes: number;
  /** The server they were recorded for. */
  old_server: string;
  /** The data folder they stay in. */
  folder: string;
}

export interface CommandError {
  code: string;
  message: string;
  backlog?: BacklogAtRisk;
}

/** Mirrors app/src-tauri/engine/src/update.rs (serde snake_case). */
export type Channel = "canary" | "dev" | "stable";
export type UpdatePhase = "idle" | "checking" | "downloading" | "ready" | "installing";
export type UpdateOutcomeKind = "up_to_date" | "available" | "held" | "halted" | "refused" | "failed";

export interface UpdateOutcome {
  kind: UpdateOutcomeKind;
  /** One or two sentences for the window. */
  message: string;
}

export interface AvailableUpdate {
  version: string;
  notes: string | null;
  /** The installed version is older than the channel still supports. */
  required: boolean;
}

export interface UpdateStatus {
  /** The running version. */
  version: string;
  /** null for a local build. */
  channel: Channel | null;
  /** Short commit id the build was made from. */
  commit: string | null;
  /** Whether this build updates itself. */
  enabled: boolean;
  disabled_reason: string | null;
  phase: UpdatePhase;
  /** Unix seconds of the last check that got an answer. */
  last_check: number | null;
  outcome: UpdateOutcome | null;
  available: AvailableUpdate | null;
  downloaded_bytes: number;
  total_bytes: number | null;
}

export interface Events {
  update: UpdateStatus;
  status: Status;
  segment_sealed: SegmentSealed;
  upload_progress: UploadProgress;
  recovery_report: RecoveryReport;
  error: EngineError;
}

export interface Commands {
  get_status: { args: undefined; result: Status };
  start_recording: { args: undefined; result: Status };
  stop_recording: { args: undefined; result: Status };
  set_input_logging: { args: { enabled: boolean }; result: Status };
  /** Pause or resume uploads; recording is not affected. Persisted. */
  set_uploads_paused: { args: { paused: boolean }; result: Status };
  /** "Record without a server" on the first run. Persisted with the settings. */
  choose_local_only: { args: undefined; result: Status };
  /** Called once when the page has loaded: errors raised while no window was open. */
  take_missed_errors: { args: undefined; result: EngineError[] };
  get_settings: { args: undefined; result: Settings };
  /** The programs that are never recorded out of the box. */
  builtin_blocklist: { args: undefined; result: AppRule[] };
  /** confirmAbandonBacklog is sent only from the confirmation step. */
  save_settings: { args: { settings: Settings; confirmAbandonBacklog?: boolean }; result: Settings };
  enroll: { args: { serverUrl: string; enrollKey: string; confirmAbandonBacklog?: boolean }; result: Enrollment };
  list_recent_sessions: { args: undefined; result: RecentSession[] };
  dismiss_recovery: { args: undefined; result: null };
  open_dashboard: { args: { sessionId: string | null }; result: null };
  get_update_status: { args: undefined; result: UpdateStatus };
  /** Resolves when the channel manifest is answered; a download continues and reports through `update` events. */
  check_for_updates: { args: undefined; result: UpdateStatus };
  /** Only while the recorder is idle. On success the app exits and the installer starts the new version. */
  install_update: { args: undefined; result: null };
}
