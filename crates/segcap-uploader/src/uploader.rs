//! The upload loop.
//!
//! Every decision is driven by the journal, so the uploader can be killed
//! at any instant and picks up where it left off:
//!
//! ```text
//! Sealed ----start----> Uploading --parts, events, complete--> Uploaded --poll--> Verified
//!   |  ^                   |  ^                                   |
//!   |  +---reset_upload----+  +-- same upload id: resume          +-- server `failed`:
//!   |      (upload gone, or      skipping journaled parts             reset and re-upload,
//!   |       file went missing)                                        then Lost after
//!   |                                                                 max_retries
//!   +-- file changed --> Lost (+ `segment_lost` event)
//!   +-- file gone for the whole grace period --> Lost (+ `segment_lost` event)
//!          ^                                       |
//!          +---- the file is back, the server ----+
//!                has no tombstone for it yet
//! ```
//!
//! Each part's ETag is written to the journal the moment storage accepts
//! it, so a crash costs at most the parts in flight.
//!
//! A segment is only given up (tombstoned) for reasons that no retry can
//! fix: its file changed, its file is gone and stayed gone for the grace
//! period, the server reports it `lost`, or the server's verifier
//! returned a definite verdict (`failed`) on `max_retries + 1` uploads in
//! a row. Everything else (network trouble, conflicts, rejected or
//! expired uploads) is retried with backoff, forever.
//!
//! # Files that are not there
//!
//! A sealed segment has two files, the video and the events sidecar.
//! Before a byte of a segment leaves, on every pass and also when an
//! upload is resumed, both are looked for. What a file that is not found
//! means is decided in one place ([`segcap_core::fsutil::classify_absence`]):
//!
//! - *Unsure*: its directory cannot be seen either and may only be away
//!   (an unplugged or not yet mounted volume, a network share that is
//!   down). The segment is retried with backoff for as long as it takes;
//!   nothing is ever given up for this.
//! - *Gone*: the session directory is there without the file, or the
//!   directory itself is missing from a recordings root (the journal's
//!   directory) that is there. That is what a deleted file looks like,
//!   and also a file or folder that is being renamed, moved or restored.
//!
//! So *gone* is not acted on at once. Every look that finds a file gone
//! is written to the journal (per file: when it was first seen gone,
//! when it was last looked for, and how long it has been waited for),
//! and the segment is looked at again every
//! [`UploaderConfig::absence_relook`]. Only when the looks have found it
//! gone for [`UploaderConfig::absence_grace`] (an hour by default) is
//! the file given up. A look that finds the file, or that cannot tell,
//! ends the wait, and a later absence is timed afresh.
//!
//! The wait counts time in which the file was looked for, not time on
//! the clock: each look adds the time since the look before it, and at
//! most three relooks of it ([`Journal::note_gone`]). So the time the
//! uploader was not running, the machine was off or asleep, or by which
//! the clock was set forward, does not count: a folder that was seen
//! gone once before the machine was switched off for the night is not
//! given up by the first look in the morning. The wait is in the
//! journal, so a restart does not start it over either. It can take
//! longer than `absence_grace` on the clock, and never less. A segment
//! that waits is looked at, not read: the video is hashed only once both
//! files say the segment can go up. Waiting is not a failed upload: the
//! row's `last_error` says once what the segment waits for, and its
//! `attempts` do not count the looks.
//!
//! Giving up means, for the two files:
//!
//! - The video: the segment is `Lost` and a `segment_lost` event tells
//!   the server (which then passes its watermark over the index). The
//!   journal remembers that this tombstone was for a missing file. If
//!   the file is found again later and is, by its checksum, the file
//!   that was sealed, the tombstone is taken back and the segment
//!   uploaded, unless the server has already recorded the loss, which is
//!   final there: then the file is kept, nothing is deleted, and the
//!   stats, the heartbeat and a `lost_file_kept` event say so. See
//!   [`Uploader::look_for_returned_files`].
//! - The events sidecar, when the journal recorded at seal that it held
//!   events: the video is uploaded with an empty events file declared
//!   `missing`, and one `events_lost` event tells the server what was
//!   sealed, once the server has agreed to take the segment that way.
//!   A lost sidecar costs the events of one segment, never the video or
//!   the rest of the session. The seal-time record stays in the journal,
//!   so the pruner never deletes this segment's video (the server does
//!   not hold its events), nor an events file that turns up later. See
//!   [`Inner::sealed_events`], which also covers sidecars the journal
//!   knows no events of and rows older than the seal-time record.
//!
//! A video file that is there with other bytes than were sealed is not a
//! case for waiting: the segment is `Lost` at once.
//!
//! The server may turn out to hold a segment already, from an upload
//! whose completion never reached the journal, with another events file
//! than the one offered now. Uploaded events are never replaced, so the
//! segment ends as `Uploaded` by what the server holds: the sealed
//! events (nothing was lost), an empty file (the events are lost, and
//! said so), or anything else (one `events_mismatch` event). See
//! [`Inner::settle_with_server_copy`].
//!
//! A file found again in the place of a lost segment's video is taken
//! for the sealed one only by its checksum, and for another file only
//! when it cannot be a copy in progress: see [`judge_returned`]. While
//! that is open the tombstone is held back, for at most the grace
//! period in all, counted in the journal like the waits above.
//!
//! Verification is followed per session, not per segment: one long poll
//! of the session's processed watermark tells the uploader that every
//! index below `final_through` is final on the server. Per-segment status
//! is only asked for what the watermark cannot answer: the segment it is
//! blocked on, and segments above it that have waited unusually long.
//!
//! Upload slots are split in two lanes so a backlog never delays the
//! recording in progress: the newest recording session (newest segment
//! first) and everything else (oldest session first, by session id, which
//! is a UUIDv7 and so does not depend on the wall clock).
//!
//! The server can say no in two ways, and they are kept apart.
//!
//! It refuses the session as a whole when it refuses this device for it
//! (401 or 403 on any request about the session) or will not register it
//! (any answer to the registration that is neither success nor transient,
//! such as the per-device session quota). The session is then parked:
//! nothing is sent for it, no segment, event or watermark poll, until the
//! park runs out after [`UploaderConfig::park_retry`] or the uploader is
//! restarted (parks are kept in memory). Then it is tried again, and
//! parked again if the answer is the same. The reason shows in the stats
//! and in every heartbeat. A session the server does not know (404) is
//! not parked: it is registered again.
//!
//! It refuses a single segment when it will never take that segment as
//! it is: status 400, 413 or 422, or the error code `limit_exceeded`
//! with any status (the server answers 413 for a size cap and 429
//! `limit_exceeded` for the session's index limit; a plain 429 is rate
//! limiting and is retried). Only that segment is set aside, as
//! `refused`. Its state in the journal does not change, its files stay,
//! it is not marked lost, and the rest of the session carries on. It is
//! offered again once per [`UploaderConfig::park_retry`] in case the
//! server's limits changed, and once after a restart. It shows in the
//! stats, the heartbeat, the segment's `last_error` and one
//! `segment_refused` journal event per distinct reason. A refused
//! segment is still in the backlog, and the server's watermark does not
//! pass its index while it is.
//!
//! Local pruning fails closed. A segment's files (its video and its
//! events sidecar; there are no others) are deleted only when, in the
//! same prune pass,
//!
//! 1. a watermark answer that is about this session and this device puts
//!    the index below `final_through`,
//! 2. a segment range read lists the index as `verified` with the
//!    SHA-256 and size the journal recorded for the video, and
//! 3. both files, read and hashed at that moment, are the bytes that row
//!    names: the video by `sha256` and `size_bytes`, the events file by
//!    `events_sha256` and `events_size` (and by the journal's seal-time
//!    digest where there is one).
//!
//! Nothing remembered from an earlier answer counts, and any doubt (no
//! answer, an answer about something else, a different checksum, storage
//! that cannot be seen) means that both files stay: a video whose events
//! the server does not hold is kept with them. Segments the pruner could
//! not prune are set aside for a growing while, so they are neither asked
//! about in a loop nor in the way of the ones behind them, and they are
//! counted in the stats. See [`Uploader::prune`].

use crate::client::{
    ApiClient, ApiError, ApiResult, EventsDecl, EventsLostSegment, Heartbeat, KeptLostFile,
    ParkedSession, PartUrl, RefusedSegment, RemoteSegment, SessionWatermark, StartUpload,
    MAX_SEGMENTS_PAGE,
};
use crate::throttle::{RateMeter, Throttle};
use bytes::Bytes;
use futures_util::FutureExt;
use segcap_core::events::JsonlSummary;
use segcap_core::fsutil::Absence;
use segcap_core::journal::{
    AbsenceRecord, Journal, JournalError, PartRow, SegmentFile, SegmentRow, ServerCopy, SessionRow,
};
use segcap_core::model::{SegmentIndex, SegmentState, SessionId, SessionState};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PART_SIZE: u64 = 8 * 1024 * 1024;
/// The server rejects smaller parts (S3 minimum).
pub const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
const HEARTBEAT_EVERY: Duration = Duration::from_secs(15);
const IDLE_WAKE: Duration = Duration::from_secs(10);
const STREAM_CHUNK: usize = 64 * 1024;
/// Fresh-URL requests in a row without any part getting through.
const MAX_URL_REFRESHES: u32 = 3;
/// Sessions registered or updated per pass of the loop, so a journal full
/// of old sessions cannot monopolize it after a restart.
const SESSION_SYNC_BATCH: usize = 16;
/// Ceiling for API backoff (session sync, events, heartbeats).
const MAX_API_BACKOFF: Duration = Duration::from_secs(300);
/// How long one watermark long poll may be held by the server.
const WATERMARK_WAIT: Duration = Duration::from_secs(20);
/// Sessions long-polled at once. Each holds a request on the server.
const MAX_WATERMARK_TASKS: usize = 4;
/// Pause before asking again after an answer that changed nothing.
const WATERMARK_MIN_GAP: Duration = Duration::from_secs(2);
/// An uploaded segment the watermark has not reached after this long is
/// also asked about directly (and again at this interval).
const SLOW_POLL_AFTER: Duration = Duration::from_secs(30);
/// Default for [`UploaderConfig::prune_interval`].
pub const DEFAULT_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
/// How long the pruner leaves a session alone after the server did not
/// vouch for everything it asked about.
const PRUNE_RELOOK: Duration = Duration::from_secs(600);
/// Sessions the pruner asks the server about per pass (each costs a
/// watermark request and a few segment range reads).
const PRUNE_LOOKUPS: usize = 8;
/// Segment range reads per session and prune pass. What they do not
/// cover is where the next pass starts: candidates that were looked at
/// and not pruned are set aside for a while (see [`PruneHold`]), so the
/// reads always begin at the first candidate not looked at yet.
const PRUNE_CONFIRM_PAGES: usize = 4;
/// Longest wait before a segment whose files the server did not vouch
/// for is asked about again.
const PRUNE_HOLD_MAX: Duration = Duration::from_secs(6 * 3600);
/// Segment range reads per watermark answer when lost segments have to
/// be told apart from verified ones.
const RECONCILE_PAGES: usize = 8;
/// Default for [`UploaderConfig::local_retention`].
pub const DEFAULT_LOCAL_RETENTION: Duration = Duration::from_secs(24 * 3600);
/// Default for [`UploaderConfig::park_retry`].
pub const DEFAULT_PARK_RETRY: Duration = Duration::from_secs(3600);
/// How long a sealed file that is certainly not there is waited for.
pub const DEFAULT_ABSENCE_GRACE: Duration = Duration::from_secs(3600);
/// How often a segment that waits for a file is looked at again.
pub const DEFAULT_ABSENCE_RELOOK: Duration = Duration::from_secs(60);
/// Lost segments whose file is back that are asked about per look.
/// A look at a file that is gone adds at most this many
/// [`UploaderConfig::absence_relook`] to its wait, however long ago the
/// look before it was.
const ABSENCE_GAP_LOOKS: u32 = 3;
const LOST_LOOKUPS: usize = 8;
/// Segments without events and kept lost files listed in a heartbeat.
const HEARTBEAT_ABSENT: usize = 16;
/// Parked sessions listed in a heartbeat, and the length of each reason.
const HEARTBEAT_PARKED: usize = 16;
/// Refused segments listed in a heartbeat.
const HEARTBEAT_REFUSED: usize = 16;
const HEARTBEAT_REASON_CHARS: usize = 300;

pub struct UploaderConfig {
    pub server_url: String,
    pub device_token: String,
    /// This device's id on the server (from enrollment), if the caller
    /// knows it. Answers about sessions are then also checked to be about
    /// this device. `None`: all answers must at least name the same
    /// device.
    pub device_id: Option<String>,
    /// The uploader opens its own connection to this journal
    /// ([`Journal::open_additional`]), so it never waits on the recorder's.
    pub journal: Journal,
    /// Multipart part size; at least 5 MiB. Independent of the bandwidth
    /// limit: uploads are cut off for lack of progress, never for taking
    /// long, so a large part on a slow or throttled link is fine.
    pub part_size: u64,
    pub max_concurrent_segments: usize,
    /// Retries per request (parts, API calls), and re-uploads per segment
    /// after the server's verifier rejects it.
    pub max_retries: u32,
    /// Shared upload bandwidth limit. `None` or `Some(0)`: unlimited.
    pub bandwidth_limit_bytes_per_sec: Option<u64>,
    /// Start with segment uploads paused (see [`UploadLimits`]); resume
    /// with [`UploaderHandle::set_limits`].
    pub start_paused: bool,
    /// An upload that makes no progress for this long is abandoned and
    /// retried.
    pub stall_timeout: Duration,
    /// Delete the local files of a segment once it was verified at least
    /// this long ago and the server confirms, when asked at that moment,
    /// that its processed watermark has passed the segment and that it
    /// holds a verified copy with the recorded SHA-256. `None`: never
    /// delete anything. Default: 24 hours.
    pub local_retention: Option<Duration>,
    /// How often expired local files are looked for. Default: a minute.
    pub prune_interval: Duration,
    /// How long a session the server refuses stays parked before it is
    /// tried again, and how long a refused segment waits for its next
    /// try. Default: an hour.
    pub park_retry: Duration,
    /// How long a sealed segment's video or events file may be certainly
    /// not there (deleted, renamed, or its whole session directory gone
    /// from a recordings root that is there) before it is given up: the
    /// segment marked lost for a missing video, or uploaded without its
    /// events for a missing events file. The wait counts the time in
    /// which the file was looked for and found gone, and it is kept in
    /// the journal: a restart does not start it over, and time in which
    /// the uploader did not look (it was not running, the machine was
    /// off or asleep, the clock was set forward) is not part of it. So
    /// it is never shorter than this on the clock, and can be longer. A
    /// file that is back within it is uploaded as if nothing had
    /// happened. Storage that cannot be seen at all (an unplugged
    /// volume) is never given up, whatever this is. It is also the
    /// longest a `segment_lost` event is held back over a file that is
    /// back but is not (yet) the sealed one. Default: an hour.
    pub absence_grace: Duration,
    /// How often a segment that waits for a file is looked at again, and
    /// how often lost segments are checked for a file that came back.
    /// Default: a minute.
    pub absence_relook: Duration,
    /// How long after the server refused the device token (401) the
    /// first probe goes out; the wait doubles from there up to fifteen
    /// minutes. Nothing else is sent meanwhile: see [`crate::auth`].
    /// Default: a minute.
    pub auth_probe_delay: Duration,
}

impl UploaderConfig {
    pub fn new(
        server_url: impl Into<String>,
        device_token: impl Into<String>,
        journal: Journal,
    ) -> Self {
        Self {
            server_url: server_url.into(),
            device_token: device_token.into(),
            device_id: None,
            journal,
            part_size: DEFAULT_PART_SIZE,
            max_concurrent_segments: 2,
            max_retries: 5,
            bandwidth_limit_bytes_per_sec: None,
            start_paused: false,
            stall_timeout: crate::client::DEFAULT_STALL_TIMEOUT,
            local_retention: Some(DEFAULT_LOCAL_RETENTION),
            prune_interval: DEFAULT_PRUNE_INTERVAL,
            park_retry: DEFAULT_PARK_RETRY,
            absence_grace: DEFAULT_ABSENCE_GRACE,
            absence_relook: DEFAULT_ABSENCE_RELOOK,
            auth_probe_delay: crate::auth::DEFAULT_PROBE_DELAY,
        }
    }
}

// Hand-written so the device token never ends up in logs.
impl std::fmt::Debug for UploaderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploaderConfig")
            .field("server_url", &self.server_url)
            .field("device_id", &self.device_id)
            .field("journal", &self.journal.path())
            .field("part_size", &self.part_size)
            .field("max_concurrent_segments", &self.max_concurrent_segments)
            .field("max_retries", &self.max_retries)
            .field(
                "bandwidth_limit_bytes_per_sec",
                &self.bandwidth_limit_bytes_per_sec,
            )
            .field("stall_timeout", &self.stall_timeout)
            .field("local_retention", &self.local_retention)
            .field("prune_interval", &self.prune_interval)
            .field("park_retry", &self.park_retry)
            .field("absence_grace", &self.absence_grace)
            .field("absence_relook", &self.absence_relook)
            .field("auth_probe_delay", &self.auth_probe_delay)
            .finish_non_exhaustive()
    }
}

/// Snapshot published on the stats channel.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct UploaderStats {
    /// Segments not yet verified (sealed, uploading or uploaded).
    pub backlog_segments: u64,
    pub backlog_bytes: u64,
    /// Bytes sent to storage by this process.
    pub bytes_uploaded: u64,
    /// Smoothed upload rate, bytes per second.
    pub rate_bytes_per_sec: f64,
    pub in_flight_segments: u64,
    /// Segment uploads are paused (see [`UploadLimits`]).
    pub paused: bool,
    /// Segments verified by this process.
    pub verified_segments: u64,
    pub last_error: Option<String>,
    /// Sessions the server refuses, with the reason. Nothing is sent for
    /// them until the park runs out or the app restarts.
    pub parked_sessions: Vec<ParkedSession>,
    /// Segments the server will not take as they are, with the reason.
    /// Their files are kept and nothing is marked lost; each is tried
    /// again once per park interval.
    pub refused_segments: Vec<RefusedSegment>,
    /// Local files deleted by this process after the server verified
    /// them (see [`UploaderConfig::local_retention`]).
    pub pruned_segments: u64,
    pub pruned_bytes: u64,
    /// Verified segments past their retention whose local files are kept
    /// because the server, asked about them, did not vouch for the very
    /// bytes that are on disk (it has no verified row, another checksum,
    /// or an events file that is not the local one). Each is asked about
    /// again after a growing wait, and a mismatch of bytes is also
    /// written to the journal as a `prune_unconfirmed` event.
    pub prune_unconfirmed_segments: u64,
    /// Verified segments the server vouches for whose local files could
    /// not be deleted (in use, access denied). Tried again with backoff.
    pub prune_failed_segments: u64,
    /// Sealed segments with a video or events file that is certainly not
    /// there, waiting out [`UploaderConfig::absence_grace`].
    pub waiting_for_files_segments: u64,
    /// Segments uploaded (or about to be) with an empty events file
    /// declared `missing`, because the events file sealed with them was
    /// gone for the whole grace period. Each says whether an events file
    /// has turned up again since: it is kept then, with the video.
    pub events_lost_segments: Vec<EventsLostSegment>,
    /// Lost segments whose video file is on disk again, after the server
    /// had recorded the loss. The files are kept; nothing is uploaded.
    pub lost_files_kept: Vec<KeptLostFile>,
    /// Set while the server refuses the device token (401), once a probe
    /// a few seconds after the first refusal was refused too: nothing is
    /// sent but a probe now and then, the backlog waits, and the device
    /// has to be enrolled again. See [`crate::auth`].
    pub auth_rejected: Option<String>,
}

/// Host facts reported in heartbeats; set by the app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostMetrics {
    pub cpu_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub encoder: Option<String>,
}

/// What may be changed while the uploader runs: whether segment uploads
/// are paused, and how fast they may go.
///
/// A pause stops the bytes, not the bookkeeping: sessions are still
/// registered, events and heartbeats still go out (a few hundred bytes
/// each), so the server keeps seeing the device and its backlog. Segment
/// uploads that are under way are abandoned at once and resume later
/// from the last part the journal has. Nothing is deleted or given up
/// while paused.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadLimits {
    /// No segment is uploaded or polled.
    pub paused: bool,
    /// Upload cap in bytes per second over all segments; 0 is unlimited.
    pub bytes_per_sec: u64,
}

/// Cheap handle for the recorder and UI.
#[derive(Clone)]
pub struct UploaderHandle {
    notify: Arc<Notify>,
    stats: watch::Receiver<UploaderStats>,
    metrics: Arc<watch::Sender<HostMetrics>>,
    limits: Arc<watch::Sender<UploadLimits>>,
}

impl UploaderHandle {
    /// Wake the uploader now (call when a segment is sealed or a session
    /// changes state).
    pub fn notify(&self) {
        self.notify.notify_one();
    }

    pub fn stats(&self) -> watch::Receiver<UploaderStats> {
        self.stats.clone()
    }

    pub fn set_host_metrics(&self, m: HostMetrics) {
        self.metrics.send_replace(m);
    }

    /// Pauses or resumes segment uploads and sets the bandwidth cap,
    /// from now on. See [`UploadLimits`].
    pub fn set_limits(&self, limits: UploadLimits) {
        let changed = self.limits.send_if_modified(|current| {
            let changed = *current != limits;
            *current = limits;
            changed
        });
        if changed {
            self.notify.notify_one();
        }
    }

    /// The limits in force.
    pub fn limits(&self) -> UploadLimits {
        *self.limits.borrow()
    }
}

type Key = (SessionId, SegmentIndex);

struct Inner {
    api: ApiClient,
    journal: Journal,
    part_size: u64,
    max_retries: u32,
    throttle: Option<Arc<Throttle>>,
    meter: Arc<RateMeter>,
    verified: AtomicU64,
    in_flight: AtomicU64,
    /// Segment uploads are paused (see [`UploadLimits`]).
    paused: AtomicBool,
    last_error: Mutex<Option<String>>,
    parked: Mutex<Vec<ParkedSession>>,
    refused: Mutex<Vec<RefusedSegment>>,
    pruned_segments: AtomicU64,
    pruned_bytes: AtomicU64,
    prune_unconfirmed: AtomicU64,
    prune_failed: AtomicU64,
    absence_grace: Duration,
    absence_relook: Duration,
    waiting_for_files: AtomicU64,
    events_lost: Mutex<Vec<EventsLostSegment>>,
    lost_files_kept: Mutex<Vec<KeptLostFile>>,
    /// The configured device id, if any.
    device_id: Option<String>,
    /// Without one: the device the server's first answer named. Every
    /// later answer has to name the same one.
    seen_device: Mutex<Option<String>>,
}

pub struct Uploader {
    inner: Arc<Inner>,
    max_concurrent: usize,
    local_retention: Option<Duration>,
    prune_interval: Duration,
    park_retry: Duration,
    absence_relook: Duration,
    notify: Arc<Notify>,
    stats_tx: Arc<watch::Sender<UploaderStats>>,
    stats_rx: watch::Receiver<UploaderStats>,
    metrics_tx: Arc<watch::Sender<HostMetrics>>,
    limits_tx: Arc<watch::Sender<UploadLimits>>,
}

/// What a segment task achieved; decides when the segment is looked at next.
#[derive(Debug)]
enum Outcome {
    /// State moved forward; look again right away.
    Progress,
    /// Uploaded, waiting for the server to verify.
    AwaitVerify,
    /// The verifier rejected the upload; re-upload scheduled.
    Rejected,
    /// Something went wrong that a later try may fix; back off.
    Retry(String),
    /// A file of the segment is certainly not there and its grace period
    /// is running: look again after this long. Not a failure.
    Hold(Duration, String),
    /// The server does not know the session: register it again.
    SessionMissing(String),
    /// The server refuses the session: park it.
    Park(String),
    /// The server refuses this segment as it is: set it aside.
    Refused(String),
    Cancelled,
}

/// Something a segment task or a watermark poll learned about its session.
enum Signal {
    Missing(String),
    Park(String),
}

#[derive(Default)]
struct Sched {
    not_before: Option<Instant>,
    failures: u32,
    polls: u32,
    /// Definite verifier verdicts in a row. In memory on purpose: the
    /// journal's `attempts` also counts transient errors.
    rejections: u32,
    /// When the segment was uploaded or its status last asked for (or
    /// when this process first saw it `Uploaded`).
    asked_at: Option<Instant>,
    /// The watermark cannot settle this segment: ask for its status.
    force_poll: bool,
}

impl Sched {
    /// Ask for this uploaded segment's own status on the next pass.
    fn ask_now(&mut self) {
        self.force_poll = true;
        self.not_before = None;
    }
}

/// Exponential backoff with jitter for a request or segment.
fn backoff(attempt: u32) -> Duration {
    let base = 0.5 * 2f64.powi(attempt.min(10) as i32);
    let capped = base.min(300.0);
    // Full jitter in [capped/2, capped].
    Duration::from_secs_f64(capped * (0.5 + fastrand::f64() * 0.5))
}

fn poll_delay(polls: u32) -> Duration {
    Duration::from_millis((250u64 << polls.min(7)).min(30_000))
}

/// Backoff state for a recurring API task (session sync, heartbeats).
#[derive(Default)]
struct Gate {
    failures: u32,
    not_before: Option<Instant>,
}

impl Gate {
    fn ready(&self, now: Instant) -> bool {
        self.not_before.is_none_or(|t| t <= now)
    }
    fn ok(&mut self) {
        self.failures = 0;
        self.not_before = None;
    }
    fn fail(&mut self, now: Instant) {
        let d = backoff(self.failures).min(MAX_API_BACKOFF);
        self.not_before = Some(now + d);
        self.failures += 1;
    }
}

/// What the server last acknowledged for a session. In memory only: the
/// journal has no column for it, so after a restart every session's state
/// is sent once more (idempotent on the server, and bounded per pass by
/// [`SESSION_SYNC_BATCH`]). A `state_acked` column in the journal's
/// sessions table would remove even that.
type Acked = HashMap<SessionId, (SessionState, Option<u32>)>;

struct Parked {
    reason: String,
    until: Instant,
}

/// What the uploader knows about its sessions on the server.
#[derive(Default)]
struct Sessions {
    registered: HashSet<SessionId>,
    acked: Acked,
    parked: HashMap<SessionId, Parked>,
}

impl Sessions {
    /// Registered and not parked: requests for it may be sent.
    fn usable(&self, id: SessionId) -> bool {
        self.registered.contains(&id) && !self.parked.contains_key(&id)
    }

    fn park(&mut self, inner: &Inner, id: SessionId, reason: String, retry: Duration) {
        if !self.parked.contains_key(&id) {
            tracing::error!(session = %id, %reason, retry = ?retry, "session parked: the server refuses it");
            inner.note_error(format!("session {id} parked: {reason}"));
        }
        self.parked.insert(
            id,
            Parked {
                reason,
                until: Instant::now() + retry,
            },
        );
        self.publish(inner);
    }

    /// Lift parks that ran out. Returns when the next one does.
    fn unpark_due(&mut self, inner: &Inner, now: Instant) -> Option<Instant> {
        let before = self.parked.len();
        self.parked.retain(|id, p| {
            let keep = p.until > now;
            if !keep {
                tracing::info!(session = %id, "park ran out; trying the session again");
            }
            keep
        });
        if self.parked.len() != before {
            self.publish(inner);
        }
        self.parked.values().map(|p| p.until).min()
    }

    fn parked_list(&self) -> Vec<ParkedSession> {
        let mut list: Vec<ParkedSession> = self
            .parked
            .iter()
            .map(|(id, p)| ParkedSession {
                session_id: *id,
                reason: p.reason.clone(),
            })
            .collect();
        list.sort_by_key(|p| p.session_id);
        list
    }

    fn publish(&self, inner: &Inner) {
        *inner.parked.lock().unwrap_or_else(|e| e.into_inner()) = self.parked_list();
    }
}

/// Why the server's answer to a request about a segment means the whole
/// session should be parked, if it does: the device is refused for it
/// (401, 403). A size cap or the index quota (`limit_exceeded`) is about
/// that one segment and does not park anything: see [`refusal_reason`].
fn park_reason(e: &ApiError) -> Option<String> {
    e.is_refused().then(|| e.to_string())
}

/// Why the server's answer to a request about a segment means the server
/// will never take that segment as it is, if it does: a size cap (413),
/// the session's index quota (429 `limit_exceeded`) or a validation error
/// (400, 422).
fn refusal_reason(e: &ApiError) -> Option<String> {
    e.is_permanent().then(|| e.to_string())
}

/// Segments the server refuses as they are. In memory: after a restart
/// each is offered once more and refused again.
#[derive(Default)]
struct Refusals {
    segments: BTreeMap<Key, String>,
    /// A refusal the server has not been told about in a heartbeat yet:
    /// the next heartbeat goes out without waiting for its turn.
    unreported: bool,
}

impl Refusals {
    fn set(&mut self, inner: &Inner, key: Key, reason: String) {
        if self.segments.insert(key, reason.clone()).as_ref() != Some(&reason) {
            tracing::error!(session = %key.0, index = key.1, %reason, "segment refused by the server; kept on disk, the rest of the session goes on");
            inner.note_error(format!("segment {}/{} refused: {reason}", key.0, key.1));
            self.unreported = true;
            self.publish(inner);
        }
    }

    fn clear(&mut self, inner: &Inner, key: &Key) {
        if self.segments.remove(key).is_some() {
            self.publish(inner);
        }
    }

    /// Forget segments that are no longer waiting to be uploaded.
    fn retain_pending(&mut self, inner: &Inner, pending: &HashSet<Key>) {
        let before = self.segments.len();
        self.segments.retain(|k, _| pending.contains(k));
        if self.segments.len() != before {
            self.publish(inner);
        }
    }

    fn list(&self) -> Vec<RefusedSegment> {
        self.segments
            .iter()
            .map(|(k, reason)| RefusedSegment {
                session_id: k.0,
                index: k.1,
                reason: reason.clone(),
            })
            .collect()
    }

    fn publish(&self, inner: &Inner) {
        *inner.refused.lock().unwrap_or_else(|e| e.into_inner()) = self.list();
    }
}

/// What is known about one session's processed watermark.
#[derive(Default)]
struct Mark {
    /// The server's `final_through` as of the last long poll. Only used
    /// as the `after` of the next one: never to decide what may be
    /// deleted (see [`Uploader::prune`]).
    final_through: Option<u32>,
    /// Names the view this was taken from; sent with the next long poll.
    etag: Option<String>,
    complete: bool,
    running: bool,
    gate: Gate,
    not_before: Option<Instant>,
    /// The pruner asked about this session's files and the server did
    /// not vouch for all of them: not asked again before this.
    prune_not_before: Option<Instant>,
    /// The same for the session's journal rows.
    rows_not_before: Option<Instant>,
    /// The server waits for a segment this journal has not delivered yet
    /// (still recording, or uploads running out of order), so the
    /// watermark will not speak for the uploaded segments above it any
    /// time soon: those are asked about directly meanwhile.
    gapped: bool,
}

struct Watermarks {
    /// `false` once the server turned out not to have the route (an older
    /// server): every uploaded segment is polled on its own, as before.
    supported: bool,
    sessions: HashMap<SessionId, Mark>,
    /// The last session the pruner asked the server about: the next pass
    /// starts after it, so no session waits behind others forever.
    prune_cursor: Option<SessionId>,
    /// Verified segments the pruner looked at and could not prune.
    prune_holds: HashMap<Key, PruneHold>,
}

impl Default for Watermarks {
    fn default() -> Self {
        Self {
            supported: true,
            sessions: HashMap::new(),
            prune_cursor: None,
            prune_holds: HashMap::new(),
        }
    }
}

/// Why the pruner set a segment aside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HoldKind {
    /// The server did not vouch for the bytes on disk.
    Unconfirmed,
    /// The server did, but a file could not be read or deleted.
    Failed,
}

/// A verified segment the pruner looked at and did not prune: it is not
/// a candidate again before `until`. This is what moves the pruner's
/// window forward: the segment range reads of a pass start at the lowest
/// candidate that is not held, so candidates that can never be confirmed
/// do not keep the reads from ever reaching the ones behind them. In
/// memory: after a restart each is looked at once more.
#[derive(Debug, Clone)]
struct PruneHold {
    kind: HoldKind,
    until: Instant,
    /// Looks in a row that ended this way.
    looks: u32,
    /// What the journal's check last refused to prune, if it was that
    /// check (which reads and hashes both files) that set the segment
    /// aside. See [`PruneLook`].
    refused: Option<PruneLook>,
}

/// Everything a refusal of [`Journal::prune_segment_files`] to prune a
/// segment was made of, apart from the journal's own record, which does
/// not change: the two files as they were (size and modification time)
/// and the copy the server named. While a later look finds all of it
/// unchanged, the answer would be the same refusal, so the files are
/// not read and hashed again for it. This only ever keeps files: a
/// deletion always goes through the full check, with both files hashed
/// at that moment.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PruneLook {
    video: (u64, Option<SystemTime>),
    events: Option<(u64, Option<SystemTime>)>,
    server: ServerCopy,
}

impl PruneHold {
    fn wait(kind: HoldKind, looks: u32) -> Duration {
        match kind {
            // The server's rows do not change by themselves: 10 minutes,
            // then twice as long each time, up to PRUNE_HOLD_MAX.
            HoldKind::Unconfirmed => PRUNE_RELOOK
                .saturating_mul(1 << looks.min(8))
                .min(PRUNE_HOLD_MAX),
            // A file in use is usually released soon.
            HoldKind::Failed => backoff(looks + 2).min(MAX_API_BACKOFF),
        }
    }
}

impl Watermarks {
    /// Set a segment aside. Returns whether this is news (the segment
    /// was not held for the same kind of reason before).
    fn hold(&mut self, key: Key, kind: HoldKind, now: Instant) -> bool {
        let before = self.prune_holds.get(&key).filter(|h| h.kind == kind);
        let looks = before.map_or(0, |h| h.looks + 1);
        self.prune_holds.insert(
            key,
            PruneHold {
                kind,
                until: now + PruneHold::wait(kind, looks),
                looks,
                refused: None,
            },
        );
        looks == 0
    }

    fn publish_holds(&self, inner: &Inner) {
        let count = |kind| self.prune_holds.values().filter(|h| h.kind == kind).count() as u64;
        inner
            .prune_unconfirmed
            .store(count(HoldKind::Unconfirmed), Ordering::Relaxed);
        inner
            .prune_failed
            .store(count(HoldKind::Failed), Ordering::Relaxed);
    }
}

/// Size and modification time of a file that is there. `None`: it is
/// not, or that cannot be told.
async fn file_stamp(path: &Path) -> Option<(u64, Option<SystemTime>)> {
    let m = tokio::fs::metadata(path).await.ok()?;
    Some((m.len(), m.modified().ok()))
}

/// What was found in the place of a lost segment's video file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Returned {
    /// The file that was sealed. The server is still to be asked.
    Sealed,
    /// Some other bytes.
    Other,
    /// It cannot be told yet: the file is shorter than the one that was
    /// sealed (it may still be being copied back), it could not be read
    /// (it may be open elsewhere), or it has the sealed size and other
    /// bytes and was written to lately (a copy into a file that was
    /// given its full size first). Looked at again on every look.
    Undecided,
    /// The file that was sealed, and the server holds the segment as
    /// lost: kept, and not asked about again while the file is the same.
    Tombstoned,
}

#[derive(Debug, Clone)]
struct ReturnedFile {
    /// The file's size and modification time when it was judged.
    stamp: (u64, Option<SystemTime>),
    verdict: Returned,
    /// When it was last judged (looked at and, at the sealed size,
    /// read). An undecided file is judged again no sooner than
    /// [`UploaderConfig::absence_relook`] after that, however often
    /// the look runs.
    judged_at: Instant,
    /// The SHA-256 of its bytes when it was last read at the sealed
    /// size and they were not the sealed ones.
    content: Option<String>,
    /// How many times in a row it was judged with those same bytes.
    /// Judgements are at least a relook apart, so this many looks say
    /// the bytes held still for that many relooks, less one.
    looks: u32,
}

/// A file of the sealed size with other bytes is another file once it
/// was read this many times in a row, each at least
/// [`UploaderConfig::absence_relook`] after the one before, and had the
/// same bytes every time. Before that it may be a copy in progress into
/// a file that was given its full size first. The bytes are compared,
/// by their checksum, and not the modification time: a file system may
/// not update that while the writer still has the file open.
const RETURNED_STABLE_LOOKS: u32 = 3;

/// What a file found in the place of a lost segment's video is, from
/// its size and, only if the size is the sealed one, from reading it.
/// `stable`: the bytes read now are the ones the last
/// [`RETURNED_STABLE_LOOKS`] reads found, so nobody is writing to it.
///
/// Only a file that is longer than the sealed one, or one of the sealed
/// size whose bytes are different and have stopped changing, is another
/// file. Everything else that is not the sealed file may be the sealed
/// file on its way back: a shorter file (a copy in progress), a file of
/// the sealed size with other bytes that was written to lately (a copy
/// into a file that was given its full size first), a file that cannot
/// be read (held open by whatever is putting it back). None of those
/// says the segment is lost. How long that doubt may last is not
/// decided here: see [`Journal::note_returned_undecided`].
fn judge_returned(
    size_on_disk: u64,
    sealed: &segcap_core::model::SegmentInfo,
    stable: bool,
    read: impl FnOnce() -> std::io::Result<(u64, String)>,
) -> Returned {
    match size_on_disk.cmp(&sealed.size_bytes) {
        std::cmp::Ordering::Less => Returned::Undecided,
        std::cmp::Ordering::Greater => Returned::Other,
        std::cmp::Ordering::Equal => match read() {
            Ok((size, sha)) if size == sealed.size_bytes && sha == sealed.sha256 => {
                Returned::Sealed
            }
            // It changed size while it was read: still being written.
            Ok((size, _)) if size != sealed.size_bytes => Returned::Undecided,
            Ok(_) if stable => Returned::Other,
            Ok(_) | Err(_) => Returned::Undecided,
        },
    }
}

/// Files found in the place of lost segments' videos, so each is hashed
/// once and not on every look. In memory: after a restart each is
/// looked at once more.
#[derive(Default)]
struct ReturnedFiles {
    seen: HashMap<Key, ReturnedFile>,
}

/// What one session's part of a prune pass came to.
#[derive(Debug, Default)]
struct SessionPrune {
    pruned: usize,
    /// Every candidate was pruned or set aside: nothing is left to ask
    /// the server about for now.
    settled: bool,
    /// Candidates below the watermark that this pass's range reads did
    /// not get to: the next pass goes on with them.
    more: bool,
}

impl Watermarks {
    /// Whether the session's watermark is expected to settle its
    /// uploaded segments, so their own status is only a slow second look.
    fn covers(&self, id: SessionId) -> bool {
        self.supported && !self.sessions.get(&id).is_some_and(|m| m.gapped)
    }

    fn record(&mut self, id: SessionId, w: &SessionWatermark) {
        let m = self.sessions.entry(id).or_default();
        m.final_through = Some(w.final_through);
        m.complete = w.complete;
        m.etag = w.etag.clone();
    }
}

/// The session whose recording is in progress: the newest one still
/// `Recording`. By session id (UUIDv7), not by the wall clock stamp.
fn live_session(sessions: &[SessionRow]) -> Option<SessionId> {
    sessions
        .iter()
        .filter(|s| s.state == SessionState::Recording)
        .map(|s| s.meta.session_id)
        .max()
}

/// Split pending work in the two lanes, each in the order it is taken:
/// the live session newest segment first, everything else oldest first.
fn lanes(rows: Vec<SegmentRow>, live: Option<SessionId>) -> (Vec<SegmentRow>, Vec<SegmentRow>) {
    let (mut live_rows, mut backfill): (Vec<_>, Vec<_>) =
        rows.into_iter().partition(|r| Some(r.session_id) == live);
    live_rows.sort_by_key(|r| std::cmp::Reverse(r.index));
    backfill.sort_by_key(|r| (r.session_id, r.index));
    (live_rows, backfill)
}

/// How many segments each lane may have in flight. One slot is kept for
/// the live session while there is one, whether or not it has work right
/// now, so a segment sealed a moment from now does not wait for a backlog
/// upload to finish. With a single slot the live lane simply goes first.
fn lane_caps(
    max: usize,
    has_live_session: bool,
    live_busy: bool,
    backfill_busy: bool,
) -> (usize, usize) {
    let live_cap = if backfill_busy { (max - 1).max(1) } else { max };
    let backfill_cap = if !has_live_session {
        max
    } else if max > 1 {
        max - 1
    } else {
        usize::from(!live_busy)
    };
    (live_cap, backfill_cap)
}

impl Uploader {
    pub fn new(cfg: UploaderConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            cfg.part_size >= MIN_PART_SIZE,
            "part_size must be at least {MIN_PART_SIZE} bytes"
        );
        anyhow::ensure!(!cfg.device_token.is_empty(), "device token is empty");
        let journal = cfg.journal.open_additional()?;
        let (stats_tx, stats_rx) = watch::channel(UploaderStats::default());
        let (metrics_tx, _) = watch::channel(HostMetrics::default());
        let (limits_tx, _) = watch::channel(UploadLimits {
            paused: cfg.start_paused,
            bytes_per_sec: cfg.bandwidth_limit_bytes_per_sec.unwrap_or(0),
        });
        Ok(Self {
            inner: Arc::new(Inner {
                api: ApiClient::new(&cfg.server_url, &cfg.device_token)
                    .with_stall_timeout(cfg.stall_timeout)
                    .with_auth_probe_delay(cfg.auth_probe_delay),
                journal,
                part_size: cfg.part_size,
                max_retries: cfg.max_retries,
                // Always there: the cap can be set while uploads run.
                throttle: Some(Arc::new(Throttle::new(
                    cfg.bandwidth_limit_bytes_per_sec.unwrap_or(0),
                ))),
                meter: Arc::new(RateMeter::default()),
                verified: AtomicU64::new(0),
                in_flight: AtomicU64::new(0),
                paused: AtomicBool::new(cfg.start_paused),
                last_error: Mutex::new(None),
                parked: Mutex::new(Vec::new()),
                refused: Mutex::new(Vec::new()),
                pruned_segments: AtomicU64::new(0),
                pruned_bytes: AtomicU64::new(0),
                prune_unconfirmed: AtomicU64::new(0),
                prune_failed: AtomicU64::new(0),
                absence_grace: cfg.absence_grace,
                absence_relook: cfg.absence_relook.max(Duration::from_millis(50)),
                waiting_for_files: AtomicU64::new(0),
                events_lost: Mutex::new(Vec::new()),
                lost_files_kept: Mutex::new(Vec::new()),
                device_id: cfg.device_id.filter(|d| !d.trim().is_empty()),
                seen_device: Mutex::new(None),
            }),
            max_concurrent: cfg.max_concurrent_segments.max(1),
            local_retention: cfg.local_retention,
            prune_interval: cfg.prune_interval.max(Duration::from_millis(100)),
            park_retry: cfg.park_retry,
            absence_relook: cfg.absence_relook.max(Duration::from_millis(50)),
            notify: Arc::new(Notify::new()),
            stats_tx: Arc::new(stats_tx),
            stats_rx,
            metrics_tx: Arc::new(metrics_tx),
            limits_tx: Arc::new(limits_tx),
        })
    }

    pub fn handle(&self) -> UploaderHandle {
        UploaderHandle {
            notify: self.notify.clone(),
            stats: self.stats_rx.clone(),
            metrics: self.metrics_tx.clone(),
            limits: self.limits_tx.clone(),
        }
    }

    /// Run until `shutdown` is cancelled. In-flight part uploads are
    /// abandoned on shutdown; they are resumed (from the last journaled
    /// part) on the next run.
    pub async fn run(self, shutdown: CancellationToken) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        let mut tasks_cancel = shutdown.child_token();
        let mut was_paused = false;
        let mut tasks: JoinSet<(Key, Outcome)> = JoinSet::new();
        let mut wm_tasks: JoinSet<WatermarkTaskOutput> = JoinSet::new();
        let mut wm_ids: HashMap<tokio::task::Id, SessionId> = HashMap::new();
        let mut refusals = Refusals::default();
        let mut inflight: HashSet<Key> = HashSet::new();
        let mut sched: HashMap<Key, Sched> = HashMap::new();
        let mut sessions = Sessions::default();
        let mut marks = Watermarks::default();
        let mut signals: Vec<(SessionId, Signal)> = Vec::new();
        let mut event_gates: HashMap<i64, Gate> = HashMap::new();
        let mut retombstoned: HashSet<Key> = HashSet::new();
        let mut api_gate = Gate::default();
        let mut hb_gate = Gate::default();
        let mut last_heartbeat: Option<Instant> = None;
        let mut last_prune: Option<Instant> = None;
        let mut last_absence_look: Option<Instant> = None;
        let mut returned = ReturnedFiles::default();
        let mut absence_unreported = false;
        // A tombstone was held back because its file is back: look now.
        let mut look_now = false;
        let mut backlog = (0u64, 0u64);

        let stats_task = tokio::spawn(publish_stats(
            inner.clone(),
            self.stats_tx.clone(),
            shutdown.clone(),
        ));
        let metrics_rx = self.metrics_tx.subscribe();

        while !shutdown.is_cancelled() {
            let now = Instant::now();
            let mut next_wake = now + IDLE_WAKE;

            // The server refuses the device token: nothing is sent for
            // sessions or segments until a probe is accepted (or the
            // device is enrolled again, which starts a new uploader).
            // The heartbeat below is that probe.
            let auth = inner.api.auth();
            let locked_out = auth.rejected().is_some();

            // The limits may have changed (see `UploadLimits`). A pause
            // ends the segment uploads under way at once; they resume
            // from the last journaled part when uploads are let go again.
            let limits = *self.limits_tx.borrow();
            if let Some(t) = &inner.throttle {
                t.set_rate(limits.bytes_per_sec);
            }
            inner.paused.store(limits.paused, Ordering::Relaxed);
            if limits.paused && !was_paused {
                tasks_cancel.cancel();
                tasks_cancel = shutdown.child_token();
            }
            was_paused = limits.paused;
            // No segment work while the token is refused or uploads are
            // paused.
            let hold_segments = locked_out || limits.paused;
            if auth.take_recovered() {
                tracing::info!("the server accepts the device token again");
                // Parks made while the token was refused say nothing
                // about the sessions.
                sessions.parked.clear();
                sessions.publish(&inner);
                api_gate.ok();
                hb_gate.ok();
            }

            // What segment tasks and watermark polls learned about their
            // sessions since the last pass.
            for (id, signal) in signals.drain(..) {
                self.apply_signal(&mut sessions, &mut marks, id, signal)
                    .await;
            }
            if let Some(t) = sessions.unpark_due(&inner, now) {
                next_wake = next_wake.min(t);
            }

            // Sessions and events. Backs off as a whole while the server
            // is unreachable, and gives way to shutdown at any point.
            if !locked_out && api_gate.ready(now) {
                let sync = async {
                    self.sync_sessions(&mut sessions).await?;
                    self.sync_events(
                        &mut sessions,
                        &mut marks,
                        &mut event_gates,
                        &returned,
                        &mut look_now,
                    )
                    .await
                };
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    r = sync => match r {
                        Ok(wake) => {
                            api_gate.ok();
                            if let Some(t) = wake {
                                next_wake = next_wake.min(t);
                            }
                        }
                        Err(e) => {
                            inner.note_error(format!("sync: {e:#}"));
                            api_gate.fail(Instant::now());
                        }
                    },
                }
            }
            if let Some(t) = api_gate.not_before {
                next_wake = next_wake.min(t);
            }

            // Files that were given up: which are back, and which lost
            // segments can be taken up again.
            if !locked_out
                && (look_now
                    || last_absence_look.is_none_or(|t| t.elapsed() >= self.absence_relook))
            {
                look_now = false;
                last_absence_look = Some(Instant::now());
                let server_ok = api_gate.failures == 0;
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    r = self.look_for_returned_files(&sessions, &mut returned, server_ok) => match r {
                        Ok(news) => absence_unreported |= news,
                        Err(e) => inner.note_error(format!("returned files: {e:#}")),
                    },
                }
            }
            if let Some(t) = last_absence_look {
                next_wake = next_wake.min(t + self.absence_relook);
            }

            // Local files the server has long since verified.
            if self.local_retention.is_some()
                && !locked_out
                && api_gate.failures == 0
                && last_prune.is_none_or(|t| t.elapsed() >= self.prune_interval)
            {
                last_prune = Some(Instant::now());
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    r = self.prune(&sessions, &mut marks) => if let Err(e) = r {
                        inner.note_error(format!("prune: {e:#}"));
                    },
                }
            }

            if let (Some(_), Some(t)) = (self.local_retention, last_prune) {
                next_wake = next_wake.min(t + self.prune_interval);
            }

            // Schedule segment work.
            let mut live = None;
            match inner.j(|j| Ok((j.pending_uploads()?, j.sessions()?))).await {
                Ok((rows, journal_sessions)) => {
                    backlog = (
                        rows.len() as u64,
                        rows.iter()
                            .filter_map(|r| r.info.as_ref().map(|i| i.size_bytes))
                            .sum(),
                    );
                    live = live_session(&journal_sessions);
                    // Forget segments that are done (verified or lost).
                    let pending: HashSet<Key> =
                        rows.iter().map(|r| (r.session_id, r.index)).collect();
                    sched.retain(|k, _| pending.contains(k) || inflight.contains(k));
                    refusals.retain_pending(&inner, &pending);

                    let now = Instant::now();
                    // One watermark long poll per session that has
                    // uploaded segments waiting for the server's verdict.
                    if marks.supported && !locked_out {
                        let mut waiting: Vec<SessionId> = rows
                            .iter()
                            .filter(|r| r.state == SegmentState::Uploaded)
                            .map(|r| r.session_id)
                            .collect();
                        waiting.sort_by_key(|id| (Some(*id) != live, *id));
                        waiting.dedup();
                        for id in waiting {
                            if !sessions.usable(id) {
                                continue;
                            }
                            let m = marks.sessions.entry(id).or_default();
                            if m.running {
                                continue;
                            }
                            let due = [m.not_before, m.gate.not_before]
                                .into_iter()
                                .flatten()
                                .max();
                            if let Some(t) = due.filter(|t| *t > now) {
                                next_wake = next_wake.min(t);
                                continue;
                            }
                            if wm_tasks.len() >= MAX_WATERMARK_TASKS {
                                break;
                            }
                            m.running = true;
                            let after = m.final_through;
                            let known = m.etag.clone();
                            let api = inner.api.clone();
                            let cancel = tasks_cancel.clone();
                            let task = wm_tasks.spawn(async move {
                                let wait = after.map(|_| WATERMARK_WAIT);
                                tokio::select! {
                                    _ = cancel.cancelled() => (id, None),
                                    r = api.session_watermark(id, after, wait, known.as_deref()) => {
                                        (id, Some(r))
                                    }
                                }
                            });
                            wm_ids.insert(task.id(), id);
                        }
                    }

                    // Rows that may start now, per lane.
                    let (live_rows, backfill_rows) = lanes(rows, live);
                    let mut ready: [Vec<SegmentRow>; 2] = [Vec::new(), Vec::new()];
                    for (lane, lane_rows) in [live_rows, backfill_rows].into_iter().enumerate() {
                        for row in lane_rows {
                            let key = (row.session_id, row.index);
                            if hold_segments
                                || inflight.contains(&key)
                                || !sessions.usable(row.session_id)
                            {
                                continue;
                            }
                            let s = sched.entry(key).or_default();
                            let mut due = s.not_before;
                            if row.state == SegmentState::Uploaded && marks.covers(row.session_id) {
                                // The watermark answers for this segment;
                                // only ask directly when told to, or when
                                // it has waited unusually long.
                                let since = *s.asked_at.get_or_insert(now);
                                if !s.force_poll {
                                    due = Some(due.unwrap_or(now).max(since + SLOW_POLL_AFTER));
                                }
                            }
                            if let Some(t) = due.filter(|t| *t > now) {
                                next_wake = next_wake.min(t);
                                continue;
                            }
                            ready[lane].push(row);
                        }
                    }
                    let in_lane = |inflight: &HashSet<Key>, live_lane: bool| {
                        inflight
                            .iter()
                            .filter(|k| (Some(k.0) == live) == live_lane)
                            .count()
                    };
                    let (live_cap, backfill_cap) = lane_caps(
                        self.max_concurrent,
                        live.is_some(),
                        !ready[0].is_empty() || in_lane(&inflight, true) > 0,
                        !ready[1].is_empty() || in_lane(&inflight, false) > 0,
                    );
                    let [live_ready, backfill_ready] = ready;
                    for (live_lane, cap, lane_rows) in [
                        (true, live_cap, live_ready),
                        (false, backfill_cap, backfill_ready),
                    ] {
                        for row in lane_rows {
                            if inflight.len() >= self.max_concurrent
                                || in_lane(&inflight, live_lane) >= cap
                            {
                                break;
                            }
                            let key = (row.session_id, row.index);
                            inflight.insert(key);
                            inner
                                .in_flight
                                .store(inflight.len() as u64, Ordering::Relaxed);
                            let rejections = sched.get(&key).map_or(0, |s| s.rejections);
                            let inner = inner.clone();
                            let cancel = tasks_cancel.clone();
                            tasks.spawn(async move {
                                // A panic becomes a retryable failure, so
                                // the segment is never stuck as "in flight".
                                let work =
                                    std::panic::AssertUnwindSafe(inner.drive(row, rejections))
                                        .catch_unwind();
                                let out = tokio::select! {
                                    _ = cancel.cancelled() => Outcome::Cancelled,
                                    o = work => o.unwrap_or_else(|_| {
                                        Outcome::Retry("segment task panicked".into())
                                    }),
                                };
                                (key, out)
                            });
                        }
                    }
                }
                Err(e) => inner.note_error(format!("journal: {e:#}")),
            }

            // Heartbeat: every HEARTBEAT_EVERY, backing off on failure.
            let now = Instant::now();
            let hb_due = refusals.unreported
                || absence_unreported
                || last_heartbeat.is_none_or(|t| t.elapsed() >= HEARTBEAT_EVERY);
            // While the token is refused the heartbeat is the probe, and
            // goes by the probe's schedule alone.
            let probe_at = auth.next_probe();
            let hb_now = match probe_at {
                Some(at) => at <= now,
                None => hb_due && hb_gate.ready(now),
            };
            if hb_now {
                last_heartbeat = Some(now);
                refusals.unreported = false;
                absence_unreported = false;
                let m = metrics_rx.borrow().clone();
                let head = match live {
                    Some(id) => inner.j(move |j| j.sealed_head(id)).await.ok().flatten(),
                    None => None,
                };
                let hb = Heartbeat {
                    session_id: live,
                    backlog_segments: backlog.0,
                    backlog_bytes: backlog.1,
                    cpu_percent: m.cpu_percent,
                    gpu_percent: m.gpu_percent,
                    encoder: m.encoder,
                    app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
                    last_sealed_index: head.map(|h| h.0),
                    sealed_hns: head.map(|h| h.1),
                    parked: sessions
                        .parked_list()
                        .into_iter()
                        .take(HEARTBEAT_PARKED)
                        .map(|mut p| {
                            p.reason = p.reason.chars().take(HEARTBEAT_REASON_CHARS).collect();
                            p
                        })
                        .collect(),
                    refused: refusals
                        .list()
                        .into_iter()
                        .take(HEARTBEAT_REFUSED)
                        .map(|mut r| {
                            r.reason = r.reason.chars().take(HEARTBEAT_REASON_CHARS).collect();
                            r
                        })
                        .collect(),
                    events_lost: inner
                        .events_lost
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .take(HEARTBEAT_ABSENT)
                        .cloned()
                        .collect(),
                    lost_files_kept: inner
                        .lost_files_kept
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .iter()
                        .take(HEARTBEAT_ABSENT)
                        .cloned()
                        .collect(),
                    waiting_for_files: inner.waiting_for_files.load(Ordering::Relaxed),
                };
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    r = inner.api.heartbeat(&hb) => match r {
                        Ok(()) => hb_gate.ok(),
                        Err(e) => {
                            inner.note_error(format!("heartbeat: {e}"));
                            hb_gate.fail(Instant::now());
                        }
                    },
                }
            }
            match inner.api.auth().next_probe() {
                Some(at) => next_wake = next_wake.min(at),
                None => {
                    if let Some(t) = last_heartbeat {
                        let due = (t + HEARTBEAT_EVERY).max(hb_gate.not_before.unwrap_or(t));
                        next_wake = next_wake.min(due);
                    }
                }
            }
            inner.publish_backlog(&self.stats_tx, backlog);

            // Wait for something to happen.
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep_until(next_wake.into()) => {}
                Some(res) = tasks.join_next(), if !tasks.is_empty() => {
                    let mut done = |res| handle_done(
                        res, &mut inflight, &mut sched, &inner, &mut signals,
                        &mut refusals, self.park_retry,
                    );
                    done(res);
                    // Drain whatever else finished without blocking.
                    while let Some(res) = tasks.try_join_next() {
                        done(res);
                    }
                }
                Some(res) = wm_tasks.join_next_with_id(), if !wm_tasks.is_empty() => {
                    if let Some((id, res)) =
                        watermark_task_ended(res, &mut wm_ids, &mut marks, &inner)
                    {
                        self.watermark_done(
                            id, res, &mut marks, &mut sched, &mut retombstoned, &mut signals,
                        )
                        .await;
                    }
                }
            }
        }

        tasks_cancel.cancel();
        while let Some(res) = tasks.join_next().await {
            handle_done(
                res,
                &mut inflight,
                &mut sched,
                &inner,
                &mut signals,
                &mut refusals,
                self.park_retry,
            );
        }
        while wm_tasks.join_next().await.is_some() {}
        let _ = stats_task.await;
        inner.publish_backlog(&self.stats_tx, backlog);
        tracing::info!("uploader stopped");
        Ok(())
    }

    /// The regular look at files that were given up
    /// ([`UploaderConfig::absence_relook`]). Returns whether what the
    /// stats and the heartbeat say about them changed.
    ///
    /// It refreshes the lists of segments that went up without their
    /// events (and whether an events file is back on disk since) and the
    /// count of segments waiting out their grace period.
    ///
    /// And it takes lost segments up again. A segment that was sealed
    /// and then given up because its video file was not there
    /// ([`Journal::mark_lost_absent`]) is looked for on disk. If the
    /// file is back and is, hashed now, the file that was sealed, the
    /// server is asked for the segment's status:
    ///
    /// - It holds the segment as `lost`: the tombstone was applied and
    ///   is final there (uploads for the index are refused). The row
    ///   stays `Lost`, the file stays on disk, nothing is deleted, and
    ///   the segment is listed in the stats, in the heartbeat, and once
    ///   in the journal as a `lost_file_kept` event.
    /// - Anything else (no row, no such session, `pending`, `failed`,
    ///   or it has the bytes): the tombstone is taken back
    ///   ([`Journal::recover_lost`], which also withdraws a `segment_lost`
    ///   event that was not sent yet) and the segment is uploaded like
    ///   any sealed one.
    /// - No answer: nothing changes; asked again on the next look.
    ///
    /// This runs on the uploader's main task, the one that also sends
    /// the journal's events, so a tombstone cannot be sent between the
    /// server's answer and the journal's change.
    ///
    /// A file that is back with other bytes is left alone; it is read
    /// again only when its size or modification time changes. A file
    /// that may still become the sealed one (see [`judge_returned`]:
    /// shorter, unreadable, or of the sealed size with bytes that were
    /// written lately) is neither: it is looked at again on every look,
    /// and its tombstone is held back meanwhile (see
    /// [`Uploader::sync_events`]), because that is what a file looks
    /// like while it is being copied back.
    ///
    /// Not for ever, though. The journal counts for how long a
    /// segment's tombstone has been held back this way
    /// ([`Journal::note_returned_undecided`]): across restarts, and
    /// whatever the file does in the meantime (grow, be touched, go and
    /// come back). Once that reaches [`UploaderConfig::absence_grace`],
    /// a file that is not the sealed one is taken for other bytes and
    /// the tombstone is sent.
    async fn look_for_returned_files(
        &self,
        sessions: &Sessions,
        returned: &mut ReturnedFiles,
        server_ok: bool,
    ) -> anyhow::Result<bool> {
        let inner = &self.inner;
        let (events_lost, waiting, lost) = inner
            .j(|j| {
                Ok((
                    j.events_lost_segments()?,
                    j.waiting_for_files()?,
                    j.lost_for_absence()?,
                ))
            })
            .await?;
        inner.waiting_for_files.store(waiting, Ordering::Relaxed);
        let mut list = Vec::with_capacity(events_lost.len());
        for r in events_lost {
            let file_returned = matches!(
                tokio::fs::try_exists(&r.segment.events_path).await,
                Ok(true)
            );
            list.push(EventsLostSegment {
                session_id: r.segment.session_id,
                index: r.segment.index,
                sealed_count: r.sealed.count,
                sealed_size: r.sealed.size_bytes,
                file_returned,
            });
        }
        let mut news = {
            let mut shown = inner.events_lost.lock().unwrap_or_else(|e| e.into_inner());
            let changed = *shown != list;
            *shown = list;
            changed
        };

        let candidates: HashSet<Key> = lost.iter().map(|r| (r.session_id, r.index)).collect();
        returned.seen.retain(|k, _| candidates.contains(k));
        let mut asked = 0;
        for row in lost {
            let (id, idx) = (row.session_id, row.index);
            let key = (id, idx);
            let Some(info) = &row.info else { continue };
            let Some(stamp) = file_stamp(&row.path).await else {
                // Not back (or not to be seen).
                returned.seen.remove(&key);
                continue;
            };
            let prev = returned.seen.get(&key);
            let verdict = match prev {
                // Decided, and the file has not changed since.
                Some(seen) if seen.stamp == stamp && seen.verdict != Returned::Undecided => {
                    seen.verdict
                }
                // Not decided, and judged a moment ago: this look was
                // brought forward (a held tombstone asks for one on
                // every pass, and anything can wake the loop). It
                // neither reads the file again nor counts as a look
                // that found it unchanged.
                Some(seen)
                    if seen.verdict == Returned::Undecided
                        && seen.judged_at.elapsed() < self.absence_relook =>
                {
                    Returned::Undecided
                }
                _ => {
                    let read = if stamp.0 == info.size_bytes {
                        let path = row.path.clone();
                        tokio::task::spawn_blocking(move || digest_file(&path)).await?
                    } else {
                        // Not the sealed size: decided without reading.
                        Err(std::io::Error::other("not read"))
                    };
                    // Other bytes at the sealed size: how often in a
                    // row these very bytes were found.
                    let content = match &read {
                        Ok((size, sha)) if *size == info.size_bytes && *sha != info.sha256 => {
                            Some(sha.clone())
                        }
                        _ => None,
                    };
                    let looks = match (&content, prev) {
                        (Some(sha), Some(seen)) if seen.content.as_ref() == Some(sha) => {
                            seen.looks + 1
                        }
                        (Some(_), _) => 1,
                        (None, _) => 0,
                    };
                    let stable = looks >= RETURNED_STABLE_LOOKS;
                    let mut verdict = judge_returned(stamp.0, info, stable, || read);
                    let known = prev.map(|seen| seen.verdict);
                    if verdict == Returned::Undecided {
                        // The doubt is timed in the journal, so that
                        // neither a restart nor a file that keeps
                        // changing can hold the tombstone back for ever.
                        let gap = inner.look_gap();
                        let held = inner
                            .j(move |j| j.note_returned_undecided(id, idx, gap))
                            .await?;
                        if segcap_core::journal::grace_left(inner.absence_grace, held).is_none() {
                            if known != Some(Returned::Other) {
                                tracing::warn!(session = %id, index = idx, size = stamp.0, sealed_size = info.size_bytes, held_ms = held, "a file in the place of a lost segment did not become the sealed file within the grace period; left alone, and the loss stands");
                            }
                            verdict = Returned::Other;
                        } else if known != Some(Returned::Undecided) {
                            tracing::info!(session = %id, index = idx, size = stamp.0, sealed_size = info.size_bytes, "a file is back in the place of a lost segment, but it is incomplete, unreadable or still being written; looking again");
                        }
                    } else if verdict == Returned::Other && known != Some(Returned::Other) {
                        tracing::warn!(session = %id, index = idx, "a file is back in the place of a lost segment, but it is not the file that was sealed; left alone");
                    }
                    returned.seen.insert(
                        key,
                        ReturnedFile {
                            stamp,
                            verdict,
                            judged_at: Instant::now(),
                            content,
                            looks,
                        },
                    );
                    verdict
                }
            };
            if verdict != Returned::Sealed {
                continue; // other bytes, not decided yet, or the server has its tombstone
            }
            if !server_ok || !sessions.usable(id) || asked >= LOST_LOOKUPS {
                continue; // asked on a later look
            }
            asked += 1;
            let server_lost = match inner.api.segment_status(id, idx).await {
                Ok(status) => status.state == "lost",
                Err(e) if e.is_session_missing() || e.code() == Some("not_found") => false,
                Err(e) => {
                    // No verdict from the server: nothing is changed.
                    tracing::debug!(session = %id, index = idx, error = %e, "lost segment's file is back; the server could not be asked yet");
                    if e.is_transient() {
                        break;
                    }
                    continue;
                }
            };
            if server_lost {
                tracing::error!(session = %id, index = idx, path = %row.path.display(), "the file of a lost segment is back, but the server has recorded the segment as lost; the file is kept");
                inner.note_error(format!(
                    "segment {id}/{idx}: its file is back, but the server has it as lost; file kept"
                ));
                if let Some(seen) = returned.seen.get_mut(&key) {
                    seen.verdict = Returned::Tombstoned;
                }
                inner
                    .j(move |j| {
                        let known = j
                            .events(id)?
                            .iter()
                            .any(|(_, kind, detail)| kind == "lost_file_kept" && detail["index"] == idx);
                        if !known {
                            let detail = serde_json::json!({
                                "index": idx,
                                "reason": "the segment's file is back on disk after the server recorded the segment as lost; the file is kept",
                            });
                            j.log_event(id, "lost_file_kept", &detail)?;
                        }
                        Ok(())
                    })
                    .await?;
            } else if inner.j(move |j| j.recover_lost(id, idx)).await? {
                tracing::warn!(session = %id, index = idx, "the file of a lost segment is back and is the one that was sealed; the segment is uploaded after all");
                returned.seen.remove(&key);
                self.notify.notify_one();
            }
        }
        let kept: Vec<KeptLostFile> = {
            let mut kept: Vec<Key> = returned
                .seen
                .iter()
                .filter(|(_, f)| f.verdict == Returned::Tombstoned)
                .map(|(k, _)| *k)
                .collect();
            kept.sort();
            kept.into_iter()
                .map(|(session_id, index)| KeptLostFile { session_id, index })
                .collect()
        };
        {
            let mut shown = inner
                .lost_files_kept
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            news |= *shown != kept;
            *shown = kept;
        }
        Ok(news)
    }

    /// Act on what a task learned about its session.
    async fn apply_signal(
        &self,
        sessions: &mut Sessions,
        marks: &mut Watermarks,
        id: SessionId,
        signal: Signal,
    ) {
        match signal {
            Signal::Missing(why) => {
                if !sessions.registered.contains(&id) {
                    return; // already being registered again
                }
                tracing::warn!(session = %id, %why, "the server does not know the session; registering it again");
                self.inner.note_error(format!(
                    "session {id}: not found on the server, registering it again"
                ));
                if let Err(e) = self.inner.j(move |j| j.clear_session_registered(id)).await {
                    self.inner.note_error(format!("journal: {e:#}"));
                    return;
                }
                sessions.registered.remove(&id);
                sessions.acked.remove(&id);
                marks.sessions.remove(&id);
            }
            Signal::Park(reason) => sessions.park(&self.inner, id, reason, self.park_retry),
        }
    }

    /// A watermark poll returned.
    async fn watermark_done(
        &self,
        id: SessionId,
        res: ApiResult<Option<SessionWatermark>>,
        marks: &mut Watermarks,
        sched: &mut HashMap<Key, Sched>,
        retombstoned: &mut HashSet<Key>,
        signals: &mut Vec<(SessionId, Signal)>,
    ) {
        let now = Instant::now();
        let m = marks.sessions.entry(id).or_default();
        m.running = false;
        match res {
            // Nothing changed while the server held the request.
            Ok(None) => {
                m.gate.ok();
                m.not_before = Some(now + WATERMARK_MIN_GAP);
            }
            // An answer about another session or device is not this
            // session's watermark, whatever it says: nothing is taken
            // from it.
            Ok(Some(w)) if !self.inner.accepts(id, w.session_id, &w.device_id) => {
                m.gate.fail(now);
            }
            Ok(Some(w)) => match self.apply_watermark(id, &w, sched, retombstoned).await {
                Ok(gapped) => {
                    let m = marks.sessions.entry(id).or_default();
                    m.gate.ok();
                    // An answer that is no news (a complete session never
                    // waits) must not turn into a busy loop.
                    let news = m.etag.is_none() || m.etag != w.etag;
                    m.not_before = (!news).then_some(now + WATERMARK_MIN_GAP);
                    m.gapped = gapped;
                    if m.final_through != Some(w.final_through) || m.complete != w.complete {
                        // The watermark moved: worth asking again on the
                        // next prune pass. (What may be deleted is decided
                        // by what the server says then, not by this.)
                        m.prune_not_before = None;
                        m.rows_not_before = None;
                    }
                    marks.record(id, &w);
                }
                Err(e) => {
                    // Not recorded: the same answer is asked for and
                    // applied again after a backoff.
                    self.inner.note_error(format!("watermark {id}: {e:#}"));
                    marks.sessions.entry(id).or_default().gate.fail(now);
                }
            },
            Err(e) if e.is_session_missing() => {
                signals.push((id, Signal::Missing(e.to_string())));
            }
            Err(e) if e.is_route_missing() => {
                tracing::info!("the server has no watermark route; polling each segment instead");
                marks.supported = false;
            }
            Err(e) => {
                if let Some(reason) = park_reason(&e) {
                    signals.push((id, Signal::Park(reason)));
                } else {
                    self.inner.note_error(format!("watermark {id}: {e}"));
                }
                m.gate.fail(now);
            }
        }
    }

    /// Bring the journal in line with the server's watermark for one
    /// session: everything below `final_through` is final there, that is,
    /// verified or lost. Returns whether the server waits for a segment
    /// this journal has not uploaded yet (see [`Mark::gapped`]).
    ///
    /// Which of the two an uploaded segment is, is never guessed from
    /// counts. With no lost segment in the prefix (`lost_in_prefix` 0)
    /// every index below the watermark is verified. Otherwise the server
    /// is asked for those rows (a bounded range read) and each segment
    /// follows its own row: `verified` with the recorded SHA-256 here,
    /// `lost` there is lost here, anything else is left to the segment's
    /// own status poll.
    async fn apply_watermark(
        &self,
        id: SessionId,
        w: &SessionWatermark,
        sched: &mut HashMap<Key, Sched>,
        retombstoned: &mut HashSet<Key>,
    ) -> anyhow::Result<bool> {
        let inner = &self.inner;
        let segs = inner.j(move |j| j.segments(id)).await?;
        let uploaded: Vec<&SegmentRow> = segs
            .iter()
            .filter(|r| r.index < w.final_through && r.state == SegmentState::Uploaded)
            .collect();
        if w.lost_in_prefix == 0 {
            for r in &uploaded {
                inner.verified_now(id, r.index).await?;
            }
        } else if !uploaded.is_empty() {
            match inner.remote_rows(id, &uploaded, RECONCILE_PAGES).await {
                Ok((remote, _)) => {
                    for r in &uploaded {
                        let idx = r.index;
                        match remote.get(&idx) {
                            Some(row) if row.state == "verified" => {
                                if holds_same_file(r, row) {
                                    inner.verified_now(id, idx).await?;
                                } else {
                                    inner.note_error(format!(
                                        "segment {id}/{idx}: the server's verified copy is not the file uploaded from here; left as uploaded"
                                    ));
                                }
                            }
                            Some(row) if row.state == "lost" => {
                                let reason = row
                                    .error
                                    .clone()
                                    .unwrap_or_else(|| "marked lost on the server".into());
                                tracing::warn!(session = %id, index = idx, %reason, "server reports the segment lost");
                                inner.j(move |j| j.mark_lost(id, idx, &reason)).await?;
                            }
                            // Not final after all, or the server has no
                            // row for it: its own status decides.
                            Some(_) => sched.entry((id, idx)).or_default().ask_now(),
                            // Not covered by the pages read this time:
                            // the slow status poll gets to it.
                            None => {}
                        }
                    }
                }
                // An older server without the range read: ask about
                // each segment on its own.
                Err(e) if e.is_route_missing() => {
                    for r in &uploaded {
                        sched.entry((id, r.index)).or_default().ask_now();
                    }
                }
                Err(e) => return Err(e.into()),
            }
        }
        let Some(blocked) = &w.blocked_on else {
            return Ok(false);
        };
        let key = (id, blocked.index);
        let blocker = segs.iter().find(|r| r.index == blocked.index);
        let gapped = blocker.is_none_or(|r| r.state != SegmentState::Uploaded);
        match blocker {
            // Uploaded here, but the server is not simply still verifying
            // it (`failed`, or it has no such upload): the segment's own
            // status says what to do.
            Some(r) if r.state == SegmentState::Uploaded && blocked.state != "uploaded" => {
                sched.entry(key).or_default().ask_now();
            }
            // Given up here, yet the server still waits for it: its
            // tombstone never arrived (or went to a database that has
            // since been restored). Send it again, once per run.
            Some(r) if r.state == SegmentState::Lost && retombstoned.insert(key) => {
                let index = blocked.index;
                let unsent = inner.j(|j| j.unsent_events()).await?;
                let queued = unsent.iter().any(|(_, s, kind, detail)| {
                    *s == id && kind == "segment_lost" && detail["index"] == index
                });
                if !queued {
                    let reason = r
                        .last_error
                        .clone()
                        .unwrap_or_else(|| "segment lost".into());
                    tracing::warn!(session = %id, index, "the server still waits for a lost segment; sending its tombstone again");
                    let detail = serde_json::json!({"index": index, "reason": reason});
                    inner
                        .j(move |j| j.log_event(id, "segment_lost", &detail))
                        .await?;
                    self.notify.notify_one();
                }
            }
            _ => {}
        }
        Ok(gapped)
    }

    /// The session's watermark as the server gives it right now, for the
    /// pruner. `None`: the server did not give one that can be trusted
    /// (no such session, refused, about another session or device).
    /// Never served from anything remembered. `Err`: trouble worth
    /// stopping the pass for.
    async fn fresh_watermark(
        &self,
        id: SessionId,
        marks: &mut Watermarks,
    ) -> anyhow::Result<Option<SessionWatermark>> {
        // No `If-None-Match`: the full answer, every time.
        match self.inner.api.session_watermark(id, None, None, None).await {
            Ok(Some(w)) if self.inner.accepts(id, w.session_id, &w.device_id) => Ok(Some(w)),
            Ok(_) => Ok(None),
            Err(e) if e.is_route_missing() => {
                marks.supported = false;
                Ok(None)
            }
            Err(e) if e.is_transient() => Err(e.into()),
            Err(e) => {
                // Not found, refused: the server does not vouch for
                // anything of this session.
                tracing::debug!(session = %id, error = %e, "no watermark; nothing pruned");
                Ok(None)
            }
        }
    }

    /// Delete local files the server has verified and whose retention has
    /// run out, then the journal rows of sessions that are complete on
    /// the server and have no local files left.
    ///
    /// Everything deleted here is confirmed by the server during this
    /// very pass; nothing remembered from long polls or earlier passes is
    /// used. For a segment's files, all of these must hold:
    ///
    /// 1. A watermark fetched now, which names this session (and this
    ///    device), puts the index below `final_through`.
    /// 2. A segment range read made now, which names this session (and
    ///    this device), lists the index as `verified` with the SHA-256
    ///    and size the journal recorded when the segment was sealed.
    /// 3. The files can be reached, and each of them, hashed now, is
    ///    what that row names: the video by `sha256` and `size_bytes`,
    ///    the events sidecar by `events_sha256` and `events_size` (see
    ///    [`Journal::prune_segment_files`]). If the events file is not
    ///    the one the server holds, the video stays as well.
    ///
    /// These two are all the files a segment has. A session directory
    /// holds nothing else, and it is only removed once it is empty.
    ///
    /// A segment that was asked about and not pruned is set aside (see
    /// [`PruneHold`]): the server not vouching for it for 10 minutes and
    /// then longer, a file that could not be deleted for seconds to
    /// minutes. The other segments of the pass are not affected, and
    /// the range reads of the next pass start behind it.
    ///
    /// For a session's journal rows: none of its verified segments has
    /// local files left (certainly, not merely out of sight), no segment
    /// that was given up for a missing file has that file on disk again
    /// (the row is all that says what such a file is), and a
    /// watermark fetched now for this session says it is complete with
    /// the same number of segments the journal has.
    ///
    /// Any doubt keeps the files and the rows. A server whose database
    /// was restored from before these segments answers with a lower
    /// watermark or without their rows, so nothing is deleted and the
    /// segments are still there to be uploaded again.
    async fn prune(&self, sessions: &Sessions, marks: &mut Watermarks) -> anyhow::Result<()> {
        let Some(retention) = self.local_retention else {
            return Ok(());
        };
        // Without the server's watermark nothing proves that a session's
        // earlier segments are safe there: keep everything.
        if !marks.supported {
            return Ok(());
        }
        let inner = &self.inner;
        let rows = inner.j(move |j| j.verified_with_files(retention)).await?;
        // Holds of segments that are no candidates any more are over.
        let candidates: HashSet<Key> = rows.iter().map(|r| (r.session_id, r.index)).collect();
        marks.prune_holds.retain(|k, _| candidates.contains(k));
        marks.publish_holds(inner);
        let started = Instant::now();
        let mut by_session: BTreeMap<SessionId, Vec<SegmentRow>> = BTreeMap::new();
        for r in rows {
            let held = marks
                .prune_holds
                .get(&(r.session_id, r.index))
                .is_some_and(|h| h.until > started);
            if !held {
                by_session.entry(r.session_id).or_default().push(r);
            }
        }
        let mut lookups = 0;
        for id in rotated(by_session.keys().copied().collect(), marks.prune_cursor) {
            let now = Instant::now();
            let waiting = marks
                .sessions
                .get(&id)
                .and_then(|m| m.prune_not_before)
                .is_some_and(|t| t > now);
            if !marks.supported || !sessions.usable(id) || waiting {
                continue;
            }
            if lookups >= PRUNE_LOOKUPS {
                break;
            }
            lookups += 1;
            marks.prune_cursor = Some(id);
            let candidates = &by_session[&id];
            let done = self.prune_session_files(id, candidates, marks).await;
            marks.publish_holds(inner);
            let done = done?;
            if !done.settled && !done.more {
                // Candidates remain that this pass could do nothing
                // about (above the watermark, no answer from the server,
                // storage that is away): no point in asking every pass.
                // A watermark that moves lifts this.
                marks.sessions.entry(id).or_default().prune_not_before = Some(now + PRUNE_RELOOK);
            }
        }

        // Finished sessions with nothing left on disk: their rows go once
        // the server confirms, now, that it holds the complete session.
        let emptied: Vec<(SessionId, PathBuf)> = inner
            .j(move |j| {
                let files = j.clone();
                let found = Mutex::new(Vec::new());
                // Nothing is deleted here: the filter only collects.
                j.prune_verified_where(0, false, |s| {
                    let id = s.meta.session_id;
                    if files.verified_files_all_gone(id).unwrap_or(false)
                        && files.lost_files_all_gone(id).unwrap_or(false)
                    {
                        found
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .push((id, s.dir.clone()));
                    }
                    false
                })?;
                Ok(found.into_inner().unwrap_or_else(|e| e.into_inner()))
            })
            .await?;
        let mut confirmed: HashMap<SessionId, PathBuf> = HashMap::new();
        for (id, dir) in emptied {
            let now = Instant::now();
            let waiting = marks
                .sessions
                .get(&id)
                .and_then(|m| m.rows_not_before)
                .is_some_and(|t| t > now);
            if !marks.supported || !sessions.usable(id) || waiting {
                continue;
            }
            if lookups >= PRUNE_LOOKUPS {
                break;
            }
            lookups += 1;
            let count = inner
                .j(move |j| Ok(j.segments(id)?.iter().map(|r| r.index + 1).max()))
                .await?
                .unwrap_or(0);
            let complete = self.fresh_watermark(id, marks).await?.is_some_and(|w| {
                w.complete && w.segment_count == Some(count) && w.final_through >= count
            });
            if complete {
                confirmed.insert(id, dir);
            } else {
                marks.sessions.entry(id).or_default().rows_not_before = Some(now + PRUNE_RELOOK);
            }
        }
        if confirmed.is_empty() {
            return Ok(());
        }
        let ids: HashSet<SessionId> = confirmed.keys().copied().collect();
        let pruned = inner
            .j(move |j| {
                let files = j.clone();
                // Files are never deleted here, only rows; and only if
                // the session still has no local files left.
                j.prune_verified_where(0, false, |s| {
                    let id = s.meta.session_id;
                    ids.contains(&id)
                        && files.verified_files_all_gone(id).unwrap_or(false)
                        && files.lost_files_all_gone(id).unwrap_or(false)
                })
            })
            .await?;
        for id in pruned {
            tracing::info!(session = %id, "pruned a finished session from the journal");
            marks.sessions.remove(&id);
            if let Some(dir) = confirmed.remove(&id) {
                // Only succeeds if the directory is empty.
                let _ = tokio::fs::remove_dir(&dir).await;
            }
        }
        Ok(())
    }

    /// One session's part of a prune pass: ask the server now, delete what
    /// it vouches for, set aside what it does not (see [`PruneHold`]).
    /// One segment's trouble never ends the pass for the others: only
    /// storage that is away does, since the whole session is on it.
    async fn prune_session_files(
        &self,
        id: SessionId,
        candidates: &[SegmentRow],
        marks: &mut Watermarks,
    ) -> anyhow::Result<SessionPrune> {
        let inner = &self.inner;
        let mut out = SessionPrune::default();
        let Some(w) = self.fresh_watermark(id, marks).await? else {
            return Ok(out);
        };
        let below: Vec<&SegmentRow> = candidates
            .iter()
            .filter(|r| r.index < w.final_through)
            .collect();
        if below.is_empty() {
            return Ok(out);
        }
        let (remote, covered) = match inner.remote_rows(id, &below, PRUNE_CONFIRM_PAGES).await {
            Ok(remote) => remote,
            Err(e) if e.is_transient() => return Err(e.into()),
            Err(e) => {
                // No range read (an older server), not found, refused:
                // the copies cannot be confirmed, so the files stay.
                tracing::debug!(session = %id, error = %e, "segments not confirmed; nothing pruned");
                return Ok(out);
            }
        };
        let mut unreachable = false;
        for r in &below {
            let idx = r.index;
            let key = (id, idx);
            if covered.is_some_and(|end| idx >= end) {
                out.more = true; // not read this pass
                continue;
            }
            let now = Instant::now();
            // What the server holds for this index, if it holds the
            // video the journal recorded as a verified copy.
            let server = remote
                .get(&idx)
                .filter(|row| row.state == "verified" && holds_same_file(r, row))
                .and_then(server_copy);
            let Some(server) = server else {
                if marks.hold(key, HoldKind::Unconfirmed, now) {
                    tracing::warn!(
                        session = %id, index = idx,
                        state = remote.get(&idx).map_or("absent", |row| row.state.as_str()),
                        "the server does not hold a verified copy of this segment as recorded here; local files kept"
                    );
                }
                continue;
            };
            // A segment set aside because its files are not what the
            // server holds is not read again while neither file nor the
            // server's row has changed: the answer would be the same.
            let look = match file_stamp(&r.path).await {
                Some(video) => Some(PruneLook {
                    video,
                    events: file_stamp(&r.events_path).await,
                    server: server.clone(),
                }),
                None => None,
            };
            let same_refusal = look.is_some()
                && marks
                    .prune_holds
                    .get(&key)
                    .is_some_and(|h| h.kind == HoldKind::Unconfirmed && h.refused == look);
            if same_refusal {
                marks.hold(key, HoldKind::Unconfirmed, now);
                if let Some(h) = marks.prune_holds.get_mut(&key) {
                    h.refused = look;
                }
                continue;
            }
            match inner
                .j(move |j| j.prune_segment_files(id, idx, &server))
                .await
            {
                Ok(freed) => {
                    out.pruned += 1;
                    marks.prune_holds.remove(&key);
                    inner.pruned_segments.fetch_add(1, Ordering::Relaxed);
                    inner.pruned_bytes.fetch_add(freed, Ordering::Relaxed);
                    tracing::debug!(session = %id, index = idx, freed, "pruned verified segment files");
                }
                Err(e) => match e.downcast_ref::<JournalError>() {
                    Some(JournalError::FilesUnreachable { .. }) => {
                        // The storage is away: nothing was changed. The
                        // whole session is on it, so stop here until
                        // the next look.
                        tracing::debug!(session = %id, index = idx, "segment files are not reachable; nothing pruned");
                        unreachable = true;
                        break;
                    }
                    Some(JournalError::NotConfirmed { reason, .. }) => {
                        // The video is on the server, yet not all of
                        // what is on disk here: both files stay.
                        if marks.hold(key, HoldKind::Unconfirmed, now) {
                            inner.record_unconfirmed(id, idx, reason).await;
                        }
                        if let Some(h) = marks.prune_holds.get_mut(&key) {
                            h.refused = look;
                        }
                    }
                    _ => {
                        // A file in use, access denied, a read error:
                        // this segment waits, the others go on.
                        if marks.hold(key, HoldKind::Failed, now) {
                            inner.note_error(format!("prune {id}/{idx}: {e:#}"));
                        } else {
                            tracing::debug!(session = %id, index = idx, error = %format!("{e:#}"), "segment files still cannot be pruned");
                        }
                    }
                },
            }
        }
        out.settled = !unreachable && !out.more && below.len() == candidates.len();
        out.more &= !unreachable;
        Ok(out)
    }

    /// Register new sessions and forward state changes, at most
    /// [`SESSION_SYNC_BATCH`] requests per call, newest sessions first.
    /// `Err` only for trouble worth backing off for (journal errors, or
    /// the server being unreachable).
    async fn sync_sessions(&self, sessions: &mut Sessions) -> anyhow::Result<()> {
        let inner = &self.inner;
        let mut rows = inner.j(|j| j.sessions()).await?;
        rows.sort_by_key(|s| std::cmp::Reverse(s.meta.session_id));
        let mut budget = SESSION_SYNC_BATCH;
        for s in rows {
            let id = s.meta.session_id;
            if sessions.parked.contains_key(&id) {
                continue;
            }
            if s.registered {
                sessions.registered.insert(id);
            }
            if sessions.registered.contains(&id) {
                // Settled: the acknowledged state is current, and a final
                // one already carried the segment count.
                let settled = sessions.acked.get(&id).is_some_and(|(st, count)| {
                    *st == s.state && (s.state == SessionState::Recording || count.is_some())
                });
                if settled {
                    continue;
                }
            }
            let want = (s.state, self.final_segment_count(&s).await?);
            if sessions.registered.contains(&id) && sessions.acked.get(&id) == Some(&want) {
                continue;
            }
            if budget == 0 {
                continue; // next pass
            }
            budget -= 1;
            if !sessions.registered.contains(&id) {
                match inner.api.register_session(&s.meta).await {
                    Ok(_) => {
                        inner.j(move |j| j.mark_session_registered(id)).await?;
                        tracing::info!(session = %id, "session registered");
                        sessions.registered.insert(id);
                    }
                    Err(e) if e.is_transient() => return Err(e.into()),
                    Err(e) => {
                        // Refused, over a quota, or rejected outright:
                        // nothing of this session can be sent until that
                        // changes.
                        let reason = format!("register: {e}");
                        sessions.park(inner, id, reason, self.park_retry);
                        continue;
                    }
                }
            }
            match inner.api.set_session_state(id, want.0, want.1).await {
                Ok(()) => {
                    sessions.acked.insert(id, want);
                }
                Err(e) if e.is_transient() => return Err(e.into()),
                Err(e) if e.is_session_missing() => {
                    inner.j(move |j| j.clear_session_registered(id)).await?;
                    sessions.registered.remove(&id);
                    sessions.acked.remove(&id);
                    inner.note_error(format!(
                        "session {id}: not found on the server, registering it again"
                    ));
                    self.notify.notify_one();
                }
                Err(e) if e.is_refused() => {
                    sessions.park(inner, id, format!("state: {e}"), self.park_retry);
                }
                Err(e) => {
                    // Not retried until the journal state changes: the
                    // server's answer would not either.
                    inner.note_error(format!("session {id} state: {e}"));
                    sessions.acked.insert(id, want);
                }
            }
        }
        Ok(())
    }

    /// For a session in a final state whose segments are all sealed: how
    /// many segments it has. Sent with the final state so the server knows
    /// when its playlist is complete.
    async fn final_segment_count(&self, s: &SessionRow) -> anyhow::Result<Option<u32>> {
        if s.state == SessionState::Recording {
            return Ok(None);
        }
        let id = s.meta.session_id;
        let segs = self.inner.j(move |j| j.segments(id)).await?;
        if segs.iter().any(|r| r.state == SegmentState::Recording) {
            return Ok(None);
        }
        Ok(Some(segs.iter().map(|r| r.index + 1).max().unwrap_or(0)))
    }

    /// Forward journaled client events. Returns when an event that was
    /// held back should be tried again.
    async fn sync_events(
        &self,
        sessions: &mut Sessions,
        marks: &mut Watermarks,
        gates: &mut HashMap<i64, Gate>,
        returned: &ReturnedFiles,
        look_now: &mut bool,
    ) -> anyhow::Result<Option<Instant>> {
        let inner = &self.inner;
        let events = inner.j(|j| j.unsent_events()).await?;
        let unsent: HashSet<i64> = events.iter().map(|e| e.0).collect();
        gates.retain(|id, _| unsent.contains(id));
        let mut wake: Option<Instant> = None;
        // Tombstones for missing files that have not been sent yet (the
        // server was out of reach, say) and whose file is on disk again:
        // held back until the look at returned files has decided whether
        // the segment is uploaded after all. Once the server has the
        // tombstone, that is no longer possible. A file that look could
        // not decide about (it is shorter than what was sealed, or it
        // cannot be read: a copy in progress) keeps its tombstone held.
        let mut back: HashSet<Key> = HashSet::new();
        if events.iter().any(|e| e.2 == "segment_lost") {
            for row in inner.j(|j| j.lost_for_absence()).await? {
                let key = (row.session_id, row.index);
                let other = returned
                    .seen
                    .get(&key)
                    .is_some_and(|f| matches!(f.verdict, Returned::Other | Returned::Tombstoned));
                if !other && file_stamp(&row.path).await.is_some() {
                    back.insert(key);
                }
            }
        }
        for (event_id, session, kind, detail) in events {
            if !sessions.usable(session) {
                continue;
            }
            let now = Instant::now();
            if kind == "segment_lost"
                && back
                    .iter()
                    .any(|(id, idx)| *id == session && detail["index"] == *idx)
            {
                *look_now = true;
                let t = now + self.absence_relook.min(Duration::from_secs(5));
                wake = Some(wake.map_or(t, |w| w.min(t)));
                continue;
            }
            if let Some(t) = gates.get(&event_id).and_then(|g| g.not_before) {
                if t > now {
                    wake = Some(wake.map_or(t, |w| w.min(t)));
                    continue;
                }
            }
            match inner
                .api
                .post_event(session, &kind, &detail, event_id)
                .await
            {
                Ok(()) => inner.j(move |j| j.mark_event_sent(event_id)).await?,
                Err(e) if e.is_transient() => return Err(e.into()),
                Err(e) if e.is_session_missing() => {
                    self.apply_signal(sessions, marks, session, Signal::Missing(e.to_string()))
                        .await;
                    self.notify.notify_one();
                }
                Err(e) if e.is_refused() => {
                    sessions.park(inner, session, format!("event: {e}"), self.park_retry);
                }
                Err(e) if kind == "segment_lost" => {
                    // Never dropped: without its tombstone the server
                    // waits for the segment forever and the session's
                    // watermark never passes it. Kept and tried again,
                    // less and less often.
                    inner.note_error(format!("tombstone {event_id} not accepted yet: {e}"));
                    let g = gates.entry(event_id).or_default();
                    g.fail(now);
                    if let Some(t) = g.not_before {
                        wake = Some(wake.map_or(t, |w| w.min(t)));
                    }
                }
                Err(e) if e.is_permanent() => {
                    // The server will never take it (too large, over the
                    // quota, ...): drop it rather than retry forever.
                    tracing::error!(event_id, %kind, error = %e, "event rejected by the server; dropped");
                    inner.note_error(format!("event {event_id} dropped: {e}"));
                    inner.j(move |j| j.mark_event_sent(event_id)).await?;
                }
                Err(e) => inner.note_error(format!("event {event_id}: {e}")),
            }
        }
        Ok(wake)
    }
}

/// What a watermark long poll task returns: its session, and the answer
/// unless it was cancelled.
type WatermarkTaskOutput = (SessionId, Option<ApiResult<Option<SessionWatermark>>>);

/// A watermark task ended. Returns its session and answer, if it has one.
/// A task that ended without returning (it panicked) still frees its
/// session for the next poll, after a backoff: otherwise that session
/// would never be asked about again.
fn watermark_task_ended(
    res: Result<(tokio::task::Id, WatermarkTaskOutput), tokio::task::JoinError>,
    ids: &mut HashMap<tokio::task::Id, SessionId>,
    marks: &mut Watermarks,
    inner: &Inner,
) -> Option<(SessionId, ApiResult<Option<SessionWatermark>>)> {
    match res {
        Ok((task, (id, answer))) => {
            ids.remove(&task);
            if answer.is_none() {
                // Cancelled (shutdown).
                marks.sessions.entry(id).or_default().running = false;
            }
            answer.map(|a| (id, a))
        }
        Err(e) => {
            if let Some(id) = ids.remove(&e.id()) {
                let m = marks.sessions.entry(id).or_default();
                m.running = false;
                m.gate.fail(Instant::now());
                inner.note_error(format!("watermark task for {id} ended abnormally: {e}"));
            }
            None
        }
    }
}

/// `ids` (sorted) starting just after `after`, wrapping around.
fn rotated(mut ids: Vec<SessionId>, after: Option<SessionId>) -> Vec<SessionId> {
    ids.sort();
    if let Some(after) = after {
        let split = ids.partition_point(|id| *id <= after);
        ids.rotate_left(split);
    }
    ids
}

/// Whether the server's row is about the very file the journal recorded
/// for this segment: same SHA-256, same size. `false` whenever either
/// side does not say.
fn holds_same_file(local: &SegmentRow, remote: &RemoteSegment) -> bool {
    let (Some(info), Some(sha), Some(size)) = (&local.info, &remote.sha256, remote.size_bytes)
    else {
        return false;
    };
    local.index == remote.index && sha.eq_ignore_ascii_case(&info.sha256) && size == info.size_bytes
}

/// The server's row as the journal's pruning check takes it. `None` if
/// the row does not say which video it is about.
fn server_copy(remote: &RemoteSegment) -> Option<segcap_core::journal::ServerCopy> {
    Some(segcap_core::journal::ServerCopy {
        sha256: remote.sha256.clone()?,
        size_bytes: remote.size_bytes?,
        events_sha256: remote.events_sha256.clone(),
        events_size: remote.events_size,
    })
}

fn handle_done(
    res: Result<(Key, Outcome), tokio::task::JoinError>,
    inflight: &mut HashSet<Key>,
    sched: &mut HashMap<Key, Sched>,
    inner: &Inner,
    signals: &mut Vec<(SessionId, Signal)>,
    refusals: &mut Refusals,
    refused_retry: Duration,
) {
    let (key, outcome) = match res {
        Ok(v) => v,
        Err(e) => {
            // Tasks catch their own panics and are never aborted, so this
            // only happens if the runtime is shutting down.
            inner.note_error(format!("segment task ended abnormally: {e}"));
            return;
        }
    };
    inflight.remove(&key);
    inner
        .in_flight
        .store(inflight.len() as u64, Ordering::Relaxed);
    let s = sched.entry(key).or_default();
    let now = Instant::now();
    match outcome {
        Outcome::Progress => {
            s.failures = 0;
            s.polls = 0;
            s.not_before = None;
            s.force_poll = false;
            refusals.clear(inner, &key);
        }
        Outcome::Refused(reason) => {
            // Not a failure to back off from and not a reason to hold
            // the session: this segment waits, everything else goes on.
            s.failures = 0;
            s.not_before = Some(now + refused_retry);
            refusals.set(inner, key, reason);
        }
        Outcome::AwaitVerify => {
            refusals.clear(inner, &key);
            s.failures = 0;
            s.force_poll = false;
            s.asked_at = Some(now);
            s.not_before = Some(now + poll_delay(s.polls));
            s.polls += 1;
        }
        Outcome::Rejected => {
            s.rejections += 1;
            s.polls = 0;
            s.not_before = None;
            s.force_poll = false;
            s.asked_at = None;
        }
        Outcome::Hold(wait, why) => {
            // Not an error: the stats count the segment among those that
            // wait for a file (`waiting_for_files_segments`).
            tracing::info!(session = %key.0, index = key.1, wait = ?wait, %why, "segment waits for a file");
            s.failures = 0;
            s.not_before = Some(now + wait);
        }
        Outcome::Retry(err) => {
            tracing::warn!(session = %key.0, index = key.1, attempt = s.failures, %err, "segment upload failed; backing off");
            inner.note_error(err);
            s.not_before = Some(now + backoff(s.failures));
            s.failures += 1;
        }
        Outcome::SessionMissing(why) => {
            // Backed off as well, so a server that keeps forgetting the
            // session cannot make this spin.
            s.not_before = Some(now + backoff(s.failures));
            s.failures += 1;
            signals.push((key.0, Signal::Missing(why)));
        }
        Outcome::Park(reason) => {
            s.not_before = Some(now + backoff(s.failures));
            s.failures += 1;
            signals.push((key.0, Signal::Park(reason)));
        }
        Outcome::Cancelled => {}
    }
}

async fn publish_stats(
    inner: Arc<Inner>,
    tx: Arc<watch::Sender<UploaderStats>>,
    shutdown: CancellationToken,
) {
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tick.tick() => {}
        }
        let rate = inner.meter.rate();
        tx.send_if_modified(|s| {
            let next = UploaderStats {
                bytes_uploaded: inner.meter.total(),
                rate_bytes_per_sec: rate,
                in_flight_segments: inner.in_flight.load(Ordering::Relaxed),
                paused: inner.paused.load(Ordering::Relaxed),
                verified_segments: inner.verified.load(Ordering::Relaxed),
                last_error: inner.last_error.lock().unwrap().clone(),
                parked_sessions: inner
                    .parked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                refused_segments: inner
                    .refused
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                pruned_segments: inner.pruned_segments.load(Ordering::Relaxed),
                pruned_bytes: inner.pruned_bytes.load(Ordering::Relaxed),
                prune_unconfirmed_segments: inner.prune_unconfirmed.load(Ordering::Relaxed),
                prune_failed_segments: inner.prune_failed.load(Ordering::Relaxed),
                waiting_for_files_segments: inner.waiting_for_files.load(Ordering::Relaxed),
                events_lost_segments: inner
                    .events_lost
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                lost_files_kept: inner
                    .lost_files_kept
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                auth_rejected: inner.api.auth().confirmed(),
                ..s.clone()
            };
            let changed = *s != next;
            *s = next;
            changed
        });
    }
}

/// Called for every segment file that is opened to be read from start to
/// end (hashing, uploading).
pub type BulkReadHook = Arc<dyn Fn(&std::fs::File) + Send + Sync>;

static BULK_READ_HOOK: std::sync::OnceLock<BulkReadHook> = std::sync::OnceLock::new();

/// Sets what is done to every segment file opened for hashing or
/// uploading, for the whole process: the app lowers the disk priority of
/// such reads, so they queue behind the editing application's. The first
/// call wins.
pub fn set_bulk_read_hook(hook: BulkReadHook) {
    let _ = BULK_READ_HOOK.set(hook);
}

/// What is done around bulk CPU work (hashing a segment file) on a thread
/// that is shared with journal calls: called with `true` before the work
/// and `false` after it. The app lowers the thread's CPU priority for the
/// work only, so that a thread that later runs a journal call (and holds
/// the journal's lock) runs it at normal priority.
pub type BulkWorkHook = Arc<dyn Fn(bool) + Send + Sync>;

static BULK_WORK_HOOK: std::sync::OnceLock<BulkWorkHook> = std::sync::OnceLock::new();

/// Sets the [`BulkWorkHook`] for the whole process. The first call wins.
pub fn set_bulk_work_hook(hook: BulkWorkHook) {
    let _ = BULK_WORK_HOOK.set(hook);
}

/// Bulk work under way on this thread, until dropped.
struct BulkWork;

impl BulkWork {
    fn begin() -> Self {
        if let Some(hook) = BULK_WORK_HOOK.get() {
            hook(true);
        }
        Self
    }
}

impl Drop for BulkWork {
    fn drop(&mut self) {
        if let Some(hook) = BULK_WORK_HOOK.get() {
            hook(false);
        }
    }
}

/// Opens a segment file that is about to be read through.
fn open_for_bulk_read(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::File::open(path)?;
    if let Some(hook) = BULK_READ_HOOK.get() {
        hook(&file);
    }
    Ok(file)
}

/// SHA-256 and size of a file, streaming.
fn digest_file(path: &Path) -> std::io::Result<(u64, String)> {
    let _bulk = BulkWork::begin();
    let mut f = open_for_bulk_read(path)?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut total = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        total += n as u64;
    }
    Ok((total, hex::encode(h.finalize())))
}

/// Parts already uploaded for this layout: part number -> ETag. Entries
/// whose size does not match the layout are ignored (re-uploaded).
pub fn completed_parts(layout: &[PartUrl], done: &[PartRow]) -> HashMap<u32, String> {
    done.iter()
        .filter(|d| {
            layout
                .iter()
                .any(|p| p.part_number == d.part_number && p.size == d.size)
        })
        .map(|d| (d.part_number, d.etag.clone()))
        .collect()
}

/// How a segment ends whose video the server already holds with
/// another events file than the one offered: see
/// [`Inner::settle_with_server_copy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// The server holds the events the journal sealed.
    Sealed,
    /// The server holds an empty events file, and the journal sealed
    /// events: they are lost.
    WithoutEvents,
    /// The server holds exactly what was offered.
    AsOffered,
    /// The server holds some events file; there is none here and no
    /// seal-time record, so nothing says it is the wrong one.
    NothingKnown,
    /// The server holds events that are known not to be the right ones.
    Mismatch,
}

/// Decide [`Settled`] from the events file the server names (`held`),
/// the one the journal sealed, the one that was offered (each as
/// SHA-256 and size) and whether an events file is on disk. A server
/// that does not say what it holds vouches for nothing: a mismatch,
/// unless nothing is known here either.
fn settle_events(
    held: Option<(&str, u64)>,
    sealed: Option<(&str, u64)>,
    offered: (&str, u64),
    sidecar_present: bool,
) -> Settled {
    let same = |a: (&str, u64), b: (&str, u64)| a.1 == b.1 && a.0.eq_ignore_ascii_case(b.0);
    if let (Some(held), Some(sealed)) = (held, sealed) {
        if same(held, sealed) {
            return Settled::Sealed;
        }
    }
    let sealed_had_events = sealed.is_some_and(|s| s.1 > 0);
    if held.is_some_and(|h| h.1 == 0) && sealed_had_events {
        return Settled::WithoutEvents;
    }
    if held.is_some_and(|h| same(h, offered)) {
        return Settled::AsOffered;
    }
    if sealed.is_none() && !sidecar_present {
        return Settled::NothingKnown;
    }
    Settled::Mismatch
}

/// What goes up as a segment's events file.
enum Sidecar {
    /// The file, as it is on disk.
    Present(Vec<u8>),
    /// There certainly is no file and the journal knows of no events in
    /// it: an empty one, declared `missing` or `paused`.
    Absent,
    /// The journal sealed events with the segment and their file has
    /// been given up after its grace period: an empty one, declared
    /// `missing`.
    Lost,
    /// The file is certainly not there, the journal sealed events with
    /// the segment, and the grace period has this long to run: nothing
    /// is uploaded yet.
    Wait(Duration, String),
}

impl Sidecar {
    fn bytes(&self) -> Bytes {
        match self {
            Sidecar::Present(d) => Bytes::from(d.clone()),
            _ => Bytes::new(),
        }
    }
}

enum StepError {
    /// Presigned URLs were refused: fetch fresh ones and continue.
    RefreshUrls,
    /// The segment file is no longer there to read.
    FileMissing,
    Fail(String),
}

/// Whether a path is certainly absent. Any doubt (permission trouble, an
/// I/O error) counts as "may exist".
async fn is_missing(path: &Path) -> bool {
    matches!(tokio::fs::try_exists(path).await, Ok(false))
}

/// Decide what a missing segment file means: see
/// [`segcap_core::fsutil::classify_absence`], which this runs off the
/// async workers. If that cannot run, nothing is called gone.
async fn classify(path: &Path, root: &Path, marker: &Path) -> Absence {
    let (path, root, marker) = (path.to_owned(), root.to_owned(), marker.to_owned());
    tokio::task::spawn_blocking(move || {
        segcap_core::fsutil::classify_absence(&path, &root, &marker)
    })
    .await
    .unwrap_or(Absence::Unsure)
}

async fn classify_absence(path: &Path, journal: &Journal) -> Absence {
    classify(path, journal.base_dir(), journal.path()).await
}

/// Body of one part: `size` bytes of `path` from `offset`, read from disk
/// in [`STREAM_CHUNK`] pieces as the connection asks for them, through the
/// bandwidth limiter and the rate meter.
fn part_body(
    path: PathBuf,
    offset: u64,
    size: u64,
    throttle: Option<Arc<Throttle>>,
    meter: Arc<RateMeter>,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    struct St {
        file: Option<tokio::fs::File>,
        path: PathBuf,
        offset: u64,
        left: u64,
        throttle: Option<Arc<Throttle>>,
        meter: Arc<RateMeter>,
    }
    let st = St {
        file: None,
        path,
        offset,
        left: size,
        throttle,
        meter,
    };
    futures_util::stream::try_unfold(st, |mut st| async move {
        if st.left == 0 {
            return Ok(None);
        }
        if st.file.is_none() {
            let path = st.path.clone();
            let opened = tokio::task::spawn_blocking(move || open_for_bulk_read(&path))
                .await
                .map_err(std::io::Error::other)??;
            let mut f = tokio::fs::File::from_std(opened);
            f.seek(std::io::SeekFrom::Start(st.offset)).await?;
            st.file = Some(f);
        }
        let n = st.left.min(STREAM_CHUNK as u64) as usize;
        let mut buf = vec![0u8; n];
        st.file
            .as_mut()
            .expect("opened above")
            .read_exact(&mut buf)
            .await?;
        if let Some(t) = &st.throttle {
            t.acquire(n as u64).await;
        }
        st.meter.add(n as u64);
        st.left -= n as u64;
        Ok(Some((Bytes::from(buf), st)))
    })
}

impl Inner {
    /// Journal calls are synchronous SQLite; keep them off the async workers.
    async fn j<T, F>(&self, f: F) -> anyhow::Result<T>
    where
        T: Send + 'static,
        F: FnOnce(&Journal) -> anyhow::Result<T> + Send + 'static,
    {
        let j = self.journal.clone();
        tokio::task::spawn_blocking(move || f(&j)).await?
    }

    /// Whether an answer naming `session` and `device` may be used for
    /// session `asked`: it is about that session, and about this device
    /// (the configured id, or else the one every answer so far named).
    fn accepts(&self, asked: SessionId, session: SessionId, device: &str) -> bool {
        let mut seen = self.seen_device.lock().unwrap_or_else(|e| e.into_inner());
        let expected = self.device_id.as_deref().or(seen.as_deref());
        let ok = session == asked
            && !device.is_empty()
            && expected.is_none_or(|d| d.eq_ignore_ascii_case(device));
        if !ok {
            drop(seen);
            tracing::error!(asked = %asked, answered = %session, device, "the server's answer is about another session or device; discarded");
            self.note_error(format!(
                "session {asked}: the server answered about session {session} of device {device:?}; discarded"
            ));
        } else if self.device_id.is_none() && seen.is_none() {
            *seen = Some(device.to_owned());
        }
        ok
    }

    async fn verified_now(&self, id: SessionId, idx: SegmentIndex) -> anyhow::Result<()> {
        self.j(move |j| j.mark_verified(id, idx)).await?;
        self.verified.fetch_add(1, Ordering::Relaxed);
        tracing::info!(session = %id, index = idx, "segment verified");
        Ok(())
    }

    /// The server's rows for the indexes of `rows`, read now in at most
    /// `max_pages` range requests, and how far those reads got: `None`
    /// if they covered every index asked about, else the first index
    /// they did not get to. An index below that without a row in the
    /// result is one the server has no row for. Every page has to be
    /// about this session and device.
    async fn remote_rows(
        &self,
        id: SessionId,
        rows: &[&SegmentRow],
        max_pages: usize,
    ) -> ApiResult<(HashMap<SegmentIndex, RemoteSegment>, Option<SegmentIndex>)> {
        let wanted: HashSet<SegmentIndex> = rows.iter().map(|r| r.index).collect();
        let (Some(mut from), Some(last)) =
            (wanted.iter().copied().min(), wanted.iter().copied().max())
        else {
            return Ok((HashMap::new(), None));
        };
        let mut found = HashMap::new();
        for _ in 0..max_pages {
            let page = self
                .api
                .session_segments(id, from, MAX_SEGMENTS_PAGE)
                .await?;
            if !self.accepts(id, page.session_id, &page.device_id) {
                return Err(ApiError::Protocol(
                    "segment rows of another session or device".into(),
                ));
            }
            for seg in page.segments {
                if seg.index >= from && wanted.contains(&seg.index) {
                    found.insert(seg.index, seg);
                }
            }
            match page.next_from {
                Some(next) if next > from && next <= last => from = next,
                // The end of the session's rows, or past everything
                // asked about.
                None => return Ok((found, None)),
                Some(next) if next > last => return Ok((found, None)),
                // A cursor that does not advance: nothing beyond this
                // page is known.
                Some(_) => {
                    return Err(ApiError::Protocol(
                        "segment range cursor does not advance".into(),
                    ))
                }
            }
        }
        Ok((found, Some(from)))
    }

    /// Write down, once per segment, that its files are kept because the
    /// server does not hold the bytes that are on disk: an error for the
    /// stats and a `prune_unconfirmed` journal event, which also reaches
    /// the server.
    async fn record_unconfirmed(&self, id: SessionId, idx: SegmentIndex, reason: &str) {
        tracing::error!(session = %id, index = idx, %reason, "local files kept: the server does not hold the same bytes");
        self.note_error(format!("segment {id}/{idx}: local files kept, {reason}"));
        let reason = reason.to_owned();
        let logged = self
            .j(move |j| {
                let known = j
                    .events(id)?
                    .iter()
                    .any(|(_, kind, detail)| kind == "prune_unconfirmed" && detail["index"] == idx);
                if !known {
                    let detail = serde_json::json!({"index": idx, "reason": reason});
                    j.log_event(id, "prune_unconfirmed", &detail)?;
                }
                Ok(())
            })
            .await;
        if let Err(e) = logged {
            self.note_error(format!("journal: {e:#}"));
        }
    }

    fn note_error(&self, e: impl Into<String>) {
        let e = e.into();
        tracing::warn!(error = %e, "uploader");
        *self.last_error.lock().unwrap() = Some(e);
    }

    fn publish_backlog(&self, tx: &watch::Sender<UploaderStats>, backlog: (u64, u64)) {
        tx.send_if_modified(|s| {
            let changed = (s.backlog_segments, s.backlog_bytes) != backlog;
            s.backlog_segments = backlog.0;
            s.backlog_bytes = backlog.1;
            changed
        });
    }

    async fn drive(self: Arc<Self>, row: SegmentRow, rejections: u32) -> Outcome {
        let result = match row.state {
            SegmentState::Sealed | SegmentState::Uploading => self.upload(&row).await,
            SegmentState::Uploaded => self.poll(&row, rejections).await,
            _ => Ok(Outcome::Progress),
        };
        match result {
            Ok(o) => o,
            Err(e) => {
                if let Some(api) = e.downcast_ref::<ApiError>() {
                    if api.is_session_missing() {
                        return Outcome::SessionMissing(api.to_string());
                    }
                    if let Some(reason) = park_reason(api) {
                        return Outcome::Park(reason);
                    }
                    if let Some(reason) = refusal_reason(api) {
                        self.record_refusal(&row, &reason).await;
                        return Outcome::Refused(reason);
                    }
                }
                let msg = format!("segment {}/{}: {e:#}", row.session_id, row.index);
                let (id, idx, m) = (row.session_id, row.index, msg.clone());
                let _ = self.j(move |j| j.record_attempt_error(id, idx, &m)).await;
                Outcome::Retry(msg)
            }
        }
    }

    /// Write a refusal down where it outlives this process and reaches
    /// the server: the segment's `last_error`, and one `segment_refused`
    /// event per distinct reason. The segment's state does not change.
    async fn record_refusal(&self, row: &SegmentRow, reason: &str) {
        let (id, idx) = (row.session_id, row.index);
        let reason = reason.to_owned();
        let logged = self
            .j(move |j| {
                j.record_attempt_error(id, idx, &format!("refused by the server: {reason}"))?;
                let known = j.events(id)?.iter().any(|(_, kind, detail)| {
                    kind == "segment_refused"
                        && detail["index"] == idx
                        && detail["reason"] == reason.as_str()
                });
                if !known {
                    let detail = serde_json::json!({"index": idx, "reason": reason});
                    j.log_event(id, "segment_refused", &detail)?;
                }
                Ok(())
            })
            .await;
        if let Err(e) = logged {
            self.note_error(format!("journal: {e:#}"));
        }
    }

    /// Terminal path: mark the segment lost and tell the server.
    async fn lose(&self, row: &SegmentRow, reason: String) -> anyhow::Result<Outcome> {
        tracing::error!(session = %row.session_id, index = row.index, %reason, "segment lost");
        let (id, idx) = (row.session_id, row.index);
        // One transaction: the tombstone and the event that reports it.
        self.j(move |j| j.mark_lost_with_event(id, idx, &reason))
            .await?;
        Ok(Outcome::Progress)
    }

    /// [`Inner::lose`] for a segment whose video file was certainly not
    /// there for the whole grace period. This tombstone is taken back if
    /// the file returns before the server has recorded the loss (see
    /// [`Uploader::look_for_returned_files`]).
    async fn lose_absent(&self, row: &SegmentRow, reason: String) -> anyhow::Result<Outcome> {
        tracing::error!(session = %row.session_id, index = row.index, %reason, "segment lost");
        let (id, idx) = (row.session_id, row.index);
        self.j(move |j| j.mark_lost_absent(id, idx, &reason))
            .await?;
        Ok(Outcome::Progress)
    }

    /// The most one look adds to the wait for a file that is gone: see
    /// [`Journal::note_gone`]. Looks are [`UploaderConfig::absence_relook`]
    /// apart when nothing is in their way, so a gap of more than a few
    /// of those is time in which nobody looked.
    fn look_gap(&self) -> Duration {
        self.absence_relook * ABSENCE_GAP_LOOKS
    }

    /// Write down a look that found `file` of a segment certainly gone,
    /// and return how much of the grace period is left. `None`: it is
    /// over.
    async fn look_found_gone(
        &self,
        id: SessionId,
        idx: SegmentIndex,
        file: SegmentFile,
    ) -> anyhow::Result<Option<Duration>> {
        let gap = self.look_gap();
        let wait = self.j(move |j| j.note_gone(id, idx, file, gap)).await?;
        Ok(wait.left(self.absence_grace))
    }

    /// The segment waits for a file that is certainly not there: write
    /// down why and say when to look again (when the grace period ends,
    /// or sooner, to notice a file that came back).
    ///
    /// Waiting is not a failed upload: it counts no attempt. And `why`
    /// is the same on every look of one wait (how long is left is said
    /// in the stats, not in the journal), so the row's `last_error` is
    /// written when the wait begins and not again on every look.
    async fn hold(&self, row: &SegmentRow, left: Duration, why: &str) -> Outcome {
        let (id, idx) = (row.session_id, row.index);
        let msg = format!("segment {id}/{idx}: {why}");
        let m = msg.clone();
        if let Err(e) = self.j(move |j| j.note_waiting(id, idx, &m)).await {
            self.note_error(format!("journal: {e:#}"));
        }
        // A little past the end, so the next look finds the grace over.
        let wait = left.min(self.absence_relook) + Duration::from_millis(20);
        Outcome::Hold(wait, format!("{msg} ({} s left)", left.as_secs()))
    }

    /// After a 409: the server's view decides. A segment the server holds
    /// as `lost` is lost here too (the server already knows, so no event);
    /// anything else is retried later.
    async fn after_conflict(&self, row: &SegmentRow, e: &ApiError) -> anyhow::Result<Outcome> {
        let (id, idx) = (row.session_id, row.index);
        let status = self.api.segment_status(id, idx).await?;
        if status.state == "lost" {
            let reason = status
                .error
                .unwrap_or_else(|| "marked lost on the server".into());
            tracing::warn!(session = %id, index = idx, %reason, "server reports the segment lost");
            self.j(move |j| j.mark_lost(id, idx, &reason)).await?;
            return Ok(Outcome::Progress);
        }
        let msg = format!(
            "segment {id}/{idx}: server conflict while {}: {e}",
            status.state
        );
        // On the row too, where it outlives this process and whoever
        // looks at the journal sees why the segment does not move.
        let m = msg.clone();
        if let Err(e) = self.j(move |j| j.record_attempt_error(id, idx, &m)).await {
            self.note_error(format!("journal: {e:#}"));
        }
        Ok(Outcome::Retry(msg))
    }

    /// The server's row for this segment, if it holds, uploaded or
    /// verified, the very video the journal sealed (by SHA-256 and
    /// size). Asked after a conflict, to tell "the server has this
    /// segment with another events file" from "the server has another
    /// segment here".
    async fn server_holds_video(&self, row: &SegmentRow) -> ApiResult<Option<RemoteSegment>> {
        let (mut found, _) = self.remote_rows(row.session_id, &[row], 1).await?;
        Ok(found.remove(&row.index).filter(|remote| {
            matches!(remote.state.as_str(), "uploaded" | "verified") && holds_same_file(row, remote)
        }))
    }

    /// SHA-256 of the events bytes about to be sent, and what the server
    /// is told to expect in them. The count is the one journaled when the
    /// segment was sealed, if there is one, so the server's verifier
    /// notices a file that lost or gained lines since.
    async fn describe_events(
        &self,
        id: SessionId,
        idx: SegmentIndex,
        sidecar: &Sidecar,
    ) -> anyhow::Result<(String, EventsDecl)> {
        let events = match sidecar {
            Sidecar::Present(d) => Some(d.as_slice()),
            _ => None,
        };
        let (digest, summary) = segcap_core::events::digest_bytes(events.unwrap_or_default());
        let (sealed, session) = self
            .j(move |j| Ok((j.events_digest(id, idx)?, j.session(id)?)))
            .await?;
        if let (Some(sealed), Some(_)) = (&sealed, events) {
            if sealed.sha256 != digest.sha256 {
                tracing::warn!(
                    session = %id, index = idx,
                    sealed_events = sealed.count, events_now = digest.count,
                    "events file changed after the segment was sealed"
                );
            }
        }
        let logs_input = session.is_none_or(|s| s.meta.input_events);
        // No file (see `sealed_events` for when that is accepted): an
        // empty one is sent and declared as such.
        let count = match (events, sealed) {
            (Some(_), Some(sealed)) => sealed.count,
            _ => digest.count,
        };
        let status = match sidecar {
            // The journal knows the file held events: they are missing,
            // whatever the session's settings say.
            Sidecar::Lost => "missing".to_owned(),
            _ => events_status(events.map(|_| &summary), logs_input),
        };
        let decl = EventsDecl {
            count: Some(count),
            status: Some(status),
        };
        Ok((digest.sha256, decl))
    }

    /// What to send as the segment's events file: see [`Sidecar`]. An
    /// error means "not now": nothing is uploaded for the segment and it
    /// is tried again later.
    ///
    /// An events file that reads as not found is never quietly replaced
    /// by an empty one:
    ///
    /// 1. While its absence is not certain ([`Absence::Unsure`]: storage
    ///    that is away), the segment is retried, for as long as it
    ///    takes. Nothing is read or hashed for such a try beyond the
    ///    looks that find the storage away.
    /// 2. When the absence is certain ([`Absence::Gone`]: the session
    ///    directory is there without the file) and the journal does not
    ///    know of events in it (it recorded an empty file at seal, or
    ///    nothing), an empty file is sent, declared `missing` or
    ///    `paused`.
    /// 3. When the absence is certain and the journal recorded at seal
    ///    that the file held events, the segment waits for the file, but
    ///    not for ever: a lost events file must not cost more than a
    ///    lost video, which costs one segment. Every look that finds it
    ///    gone is written to the journal. Once the looks have found it
    ///    gone for [`UploaderConfig::absence_grace`], the file is given
    ///    up: the video goes up with an empty events file declared
    ///    `missing`, and when the server has agreed to take it so, the
    ///    journal flags the segment and logs one `events_lost` event
    ///    with what was sealed ([`Inner::give_up_events`]). A look that
    ///    finds the file, or that cannot tell, ends the wait; the next
    ///    absence is timed afresh.
    ///
    /// The seal-time record stays in the journal either way, so the
    /// pruner keeps the video of a segment that went up without its
    /// events, and an events file that turns up later with it: the
    /// server does not hold those events (see
    /// [`Journal::prune_segment_files`]).
    ///
    /// Rows without a seal-time record are rows sealed by a build whose
    /// journal did not have one (schema v2 and older) and rows sealed
    /// while the events file could not be read. Nothing says whether
    /// such a segment had events, so rule 2 applies. A file moved away
    /// and put back after the upload is covered by the pruner in the
    /// same way: it hashes what is on disk and deletes nothing the
    /// server does not hold.
    async fn sealed_events(
        &self,
        row: &SegmentRow,
        record: &AbsenceRecord,
    ) -> anyhow::Result<Sidecar> {
        let (id, idx) = (row.session_id, row.index);
        // A wait that is running and not yet decided.
        let timed = record.events_gone_ms.is_some() && !record.events_lost;
        match tokio::fs::read(&row.events_path).await {
            Ok(d) => {
                if timed {
                    self.j(move |j| j.clear_gone(id, idx, SegmentFile::Events))
                        .await?;
                }
                return Ok(Sidecar::Present(d));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
        if classify_absence(&row.events_path, &self.journal).await == Absence::Unsure {
            if timed {
                self.j(move |j| j.clear_gone(id, idx, SegmentFile::Events))
                    .await?;
            }
            anyhow::bail!(
                "events file and its session directory {} are not reachable",
                row.events_path
                    .parent()
                    .unwrap_or(&row.events_path)
                    .display()
            );
        }
        let sealed = match self.j(move |j| j.events_digest(id, idx)).await? {
            Some(sealed) if sealed.size_bytes > 0 => sealed,
            _ => return Ok(Sidecar::Absent),
        };
        if record.events_lost {
            return Ok(Sidecar::Lost);
        }
        match self.look_found_gone(id, idx, SegmentFile::Events).await? {
            Some(left) => Ok(Sidecar::Wait(
                left,
                format!(
                    "events file is missing: it was sealed with {} events ({} bytes); the segment is uploaded without them after the grace period unless the file returns",
                    sealed.count, sealed.size_bytes,
                ),
            )),
            // Given up. The journal is told so once the server has
            // agreed to take the segment without its events: see
            // `give_up_events`.
            None => Ok(Sidecar::Lost),
        }
    }

    /// The server holds this segment's video, uploaded or verified, with
    /// an events file that is not the one offered (see the conflict in
    /// [`Inner::upload`]). Nothing can be sent any more. The segment
    /// becomes `Uploaded`, and what the journal says about its events
    /// follows from the events file the server names:
    ///
    /// - The one the journal sealed (same SHA-256 and size): all is
    ///   well. If the sidecar had been given up, that is taken back and
    ///   an `events_found` event says so.
    /// - The empty file, while the journal sealed events: the server
    ///   has the video without its events, as after a sidecar that was
    ///   given up. The segment is flagged and one `events_lost` event
    ///   logged, if that was not done already. An events file on disk
    ///   stays there: the pruner keeps it with the video.
    /// - The file that was just offered: another start of this upload
    ///   got there first. A plain `Uploaded`.
    /// - Some events file, while none is here and the journal recorded
    ///   none at seal: nothing is known to be wrong. A plain `Uploaded`.
    /// - Anything else, or the server does not say: the server holds
    ///   events that are neither. One `events_mismatch` event with
    ///   detail `{"index", "reason", "server_events_sha256",
    ///   "server_events_size", "sealed_events_sha256", "local_events"}`
    ///   says so. Nothing is flagged as lost or found. Where the
    ///   journal has a seal-time record, the pruner never deletes this
    ///   segment's files: the server does not hold those events.
    async fn settle_with_server_copy(
        &self,
        row: &SegmentRow,
        record: &AbsenceRecord,
        sidecar: &Sidecar,
        remote: &RemoteSegment,
        offered: (&str, u64),
        found_again: bool,
    ) -> anyhow::Result<Outcome> {
        let (id, idx) = (row.session_id, row.index);
        let sealed = self.j(move |j| j.events_digest(id, idx)).await?;
        let held = match (&remote.events_sha256, remote.events_size) {
            (Some(sha), Some(size)) => Some((sha.as_str(), size)),
            _ => None,
        };
        let present = matches!(sidecar, Sidecar::Present(_));
        let settled = settle_events(
            held,
            sealed.as_ref().map(|d| (d.sha256.as_str(), d.size_bytes)),
            offered,
            present,
        );
        // The wait for the events file is over either way: there is
        // nothing left to wait for.
        if record.events_gone_ms.is_some() && !record.events_lost {
            self.j(move |j| j.clear_gone(id, idx, SegmentFile::Events))
                .await?;
        }
        match settled {
            Settled::Sealed => {
                tracing::warn!(
                    session = %id, index = idx, server_state = %remote.state,
                    "the server already holds this segment with the events that were sealed; nothing to upload"
                );
                self.uploaded(id, idx, record.events_lost).await?;
            }
            Settled::WithoutEvents => {
                tracing::warn!(
                    session = %id, index = idx, server_state = %remote.state,
                    "the server already holds this segment with an empty events file; nothing to upload"
                );
                if !record.events_lost {
                    self.give_up_events(id, idx).await?;
                }
                self.uploaded(id, idx, false).await?;
            }
            Settled::AsOffered => {
                // Another start of this very upload got there first.
                tracing::info!(
                    session = %id, index = idx, server_state = %remote.state,
                    "the server already holds this segment as it was offered; nothing to upload"
                );
                self.uploaded(id, idx, found_again).await?;
            }
            Settled::NothingKnown => {
                tracing::info!(
                    session = %id, index = idx, server_state = %remote.state,
                    "the server already holds this segment with an events file; none is here and none was recorded at seal; nothing to upload"
                );
                self.uploaded(id, idx, false).await?;
            }
            Settled::Mismatch => {
                let local_events = if present { "present" } else { "missing" };
                let reason = "the server already holds this video with an events file that is neither the one sealed here nor the one that is here; it cannot be replaced";
                tracing::error!(
                    session = %id, index = idx, server_state = %remote.state,
                    server_events_sha256 = ?remote.events_sha256, server_events_size = ?remote.events_size,
                    local_events,
                    "the server already holds this video with an events file that is neither the one sealed here nor the one that is here; it cannot be replaced"
                );
                self.note_error(format!("segment {id}/{idx}: {reason}"));
                let detail = serde_json::json!({
                    "index": idx,
                    "reason": reason,
                    "server_events_sha256": remote.events_sha256,
                    "server_events_size": remote.events_size,
                    "sealed_events_sha256": sealed.as_ref().map(|d| d.sha256.clone()),
                    "local_events": local_events,
                });
                self.j(move |j| {
                    let known = j.events(id)?.iter().any(|(_, kind, detail)| {
                        kind == "events_mismatch" && detail["index"] == idx
                    });
                    if !known {
                        j.log_event(id, "events_mismatch", &detail)?;
                    }
                    j.mark_uploaded(id, idx)
                })
                .await?;
            }
        }
        Ok(Outcome::AwaitVerify)
    }

    /// The events file of a segment was gone for the whole grace period
    /// and the server has agreed to take the video with an empty events
    /// file: flag the segment and log the `events_lost` event
    /// ([`Journal::mark_events_lost`]).
    ///
    /// This is done after the start of the upload and not when the
    /// grace period ends, because the server may refuse the empty file:
    /// it may already hold this segment with the events that were
    /// sealed (see the conflict in [`Inner::upload`]), and then nothing
    /// was lost and nothing must say so.
    async fn give_up_events(&self, id: SessionId, idx: SegmentIndex) -> anyhow::Result<()> {
        let sealed = self.j(move |j| j.events_digest(id, idx)).await?;
        let (count, size) = sealed.map_or((0, 0), |d| (d.count, d.size_bytes));
        if self.j(move |j| j.mark_events_lost(id, idx)).await? {
            tracing::error!(
                session = %id, index = idx,
                sealed_events = count, sealed_bytes = size,
                "events file gone for the whole grace period; the segment is uploaded without it"
            );
            self.note_error(format!(
                "segment {id}/{idx}: events file lost ({count} events, {size} bytes); uploaded without it"
            ));
        }
        Ok(())
    }

    async fn upload(&self, row: &SegmentRow) -> anyhow::Result<Outcome> {
        let Some(info) = row.info.clone() else {
            anyhow::bail!("sealed segment has no info in the journal");
        };

        // Before a byte leaves, make sure the files are still what was
        // sealed. This is done on every pass, also when an upload is
        // resumed: the parts already sent prove nothing about what is on
        // disk now, and a resumed upload whose parts are all journaled
        // would otherwise never look at the storage again.
        //
        // The cheap looks come first (is the video there, is the events
        // file there) and the video is only read and hashed once both
        // say the segment can go up now: a segment that waits for a file
        // or for its storage is looked at, not read, on every retry.
        let (id, idx) = (row.session_id, row.index);
        let record = self.j(move |j| j.absence(id, idx)).await?;
        match tokio::fs::metadata(&row.path).await {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if row.state == SegmentState::Uploading {
                    // Back to `Sealed`, where the very same check
                    // decides between lost and "the volume is away".
                    let m = "segment file went missing during the upload";
                    tracing::warn!(
                        session = %id,
                        index = idx,
                        "segment file went missing during the upload"
                    );
                    self.j(move |j| j.reset_upload(id, idx, m)).await?;
                    return Ok(Outcome::Progress);
                }
                return match classify_absence(&row.path, &self.journal).await {
                    // Certainly not there. Given up only once every look
                    // for the grace period has found it so: a folder
                    // that is being renamed or moved looks the same.
                    Absence::Gone => {
                        match self.look_found_gone(id, idx, SegmentFile::Video).await? {
                            None => {
                                self.lose_absent(row, "segment file is missing".into())
                                    .await
                            }
                            Some(left) => Ok(self
                                .hold(
                                    row,
                                    left,
                                    "segment file is missing; the segment is given up as lost after the grace period unless the file returns",
                                )
                                .await),
                        }
                    }
                    // Transient: retried with backoff until the
                    // directory is back, then decided again. The wait
                    // for a file that is gone starts over then.
                    Absence::Unsure => {
                        if record.video_gone_ms.is_some() {
                            self.j(move |j| j.clear_gone(id, idx, SegmentFile::Video))
                                .await?;
                        }
                        Err(anyhow::anyhow!(
                            "segment file and its session directory {} are not reachable",
                            row.path.parent().unwrap_or(&row.path).display()
                        ))
                    }
                };
            }
            Err(e) => return Err(e.into()),
            Ok(_) => {
                if record.video_gone_ms.is_some() {
                    self.j(move |j| j.clear_gone(id, idx, SegmentFile::Video))
                        .await?;
                }
            }
        }
        let sidecar = match self.sealed_events(row, &record).await? {
            Sidecar::Wait(left, why) => return Ok(self.hold(row, left, &why).await),
            other => other,
        };
        let path = row.path.clone();
        match tokio::task::spawn_blocking(move || digest_file(&path)).await? {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // It was there a moment ago: the next pass decides.
                anyhow::bail!("segment file went away while it was read");
            }
            Err(e) => return Err(e.into()),
            Ok((size, sha)) if size != info.size_bytes || sha != info.sha256 => {
                return self
                    .lose(
                        row,
                        format!("segment file changed after sealing (size {size}, sha256 {sha})"),
                    )
                    .await;
            }
            Ok(_) => {}
        }
        let (events_sha, decl) = self.describe_events(id, idx, &sidecar).await?;
        let events = sidecar.bytes();
        let sealed_events = self.j(move |j| j.events_digest(id, idx)).await?;
        // The events file had been given up and is there after all: it
        // goes up, and if it is, by its checksum, the file that was
        // sealed, the journal takes the verdict back with the upload.
        // Any other file goes up as it is and changes nothing about the
        // loss.
        let found_again = record.events_lost
            && matches!(sidecar, Sidecar::Present(_))
            && sealed_events
                .as_ref()
                .is_some_and(|sealed| sealed.sha256.eq_ignore_ascii_case(&events_sha));

        let mut refreshes = 0;
        loop {
            let start = match self
                .api
                .start_upload_with(
                    &info,
                    events.len() as u64,
                    &events_sha,
                    self.part_size,
                    &decl,
                )
                .await
            {
                Ok(s) => s,
                Err(e) if e.code() == Some("conflict") => {
                    // The server holds something else for this index
                    // than what was offered. If it is this very video,
                    // uploaded or verified, then it has the segment
                    // from an upload this journal never got to write
                    // down (a crash or a lost answer between the
                    // upload's completion and its journal entry), with
                    // another events file than the one offered now.
                    // Uploaded events are never replaced, so offering
                    // again would be refused for ever: what the server
                    // holds decides how the segment ends.
                    let Some(remote) = self.server_holds_video(row).await? else {
                        return self.after_conflict(row, &e).await;
                    };
                    return self
                        .settle_with_server_copy(
                            row,
                            &record,
                            &sidecar,
                            &remote,
                            (&events_sha, events.len() as u64),
                            found_again,
                        )
                        .await;
                }
                Err(e) => return Err(e.into()),
            };

            // The server takes the segment with an empty events file in
            // the place of the one that was sealed: now it is given up.
            if matches!(sidecar, Sidecar::Lost) && !record.events_lost {
                self.give_up_events(id, idx).await?;
            }

            if start.already_uploaded {
                self.uploaded(id, idx, found_again).await?;
                return Ok(Outcome::AwaitVerify);
            }

            // Bind the journal to the server's upload id.
            let current = self.j(move |j| j.segment(id, idx)).await?;
            let Some(current) = current else {
                anyhow::bail!("segment vanished from the journal");
            };
            let upload_id = start.upload_id.clone();
            match (current.state, current.upload_id.as_deref()) {
                (SegmentState::Uploading, Some(u)) if u == upload_id => {}
                // New upload, or the server replaced a dead one: the journal
                // discards parts recorded under a different upload id.
                (SegmentState::Sealed | SegmentState::Uploading, _) => {
                    let u = upload_id.clone();
                    self.j(move |j| j.start_upload(id, idx, &u)).await?;
                }
                (other, _) => anyhow::bail!("unexpected journal state {other:?} during upload"),
            }

            let before = self.j(move |j| j.parts(id, idx)).await?.len();
            match self.send_all(row, &start, &events).await {
                Ok(()) => {}
                Err(StepError::RefreshUrls) => {
                    // Only refusals in a row count: a part that got
                    // through proves fresh URLs help.
                    let after = self.j(move |j| j.parts(id, idx)).await?.len();
                    if after > before {
                        refreshes = 0;
                    }
                    refreshes += 1;
                    if refreshes > MAX_URL_REFRESHES {
                        anyhow::bail!("storage keeps refusing fresh URLs");
                    }
                    tracing::info!(session = %id, index = idx, "presigned URLs refused; refreshing");
                    continue;
                }
                Err(StepError::FileMissing) => {
                    // Without the file this upload can never finish, and
                    // retrying its parts would go on forever. Back to
                    // `Sealed`: the check there decides between lost and
                    // "the volume is away", and a file that comes back is
                    // uploaded from scratch.
                    let m = "segment file went missing during the upload";
                    tracing::warn!(
                        session = %id,
                        index = idx,
                        "segment file went missing during the upload"
                    );
                    self.j(move |j| j.reset_upload(id, idx, m)).await?;
                    return Ok(Outcome::Progress);
                }
                Err(StepError::Fail(e)) => anyhow::bail!(e),
            }

            // Complete with every journaled part.
            let parts = self.j(move |j| j.parts(id, idx)).await?;
            let mut list: Vec<(u32, String)> =
                parts.into_iter().map(|p| (p.part_number, p.etag)).collect();
            list.sort_by_key(|p| p.0);
            return match self.api.complete_upload(id, idx, &upload_id, &list).await {
                Ok(_) => {
                    self.uploaded(id, idx, found_again).await?;
                    tracing::info!(session = %id, index = idx, "segment uploaded");
                    Ok(Outcome::AwaitVerify)
                }
                Err(e) if matches!(e.code(), Some("upload_expired" | "invalid")) => {
                    // Start over with a fresh upload, after a backoff: if
                    // the server keeps refusing, this must not spin.
                    let m = format!("complete rejected: {e}");
                    let m2 = m.clone();
                    self.j(move |j| j.reset_upload(id, idx, &m2)).await?;
                    Ok(Outcome::Retry(format!("segment {id}/{idx}: {m}")))
                }
                Err(e) if e.code() == Some("conflict") => self.after_conflict(row, &e).await,
                Err(e) => Err(e.into()),
            };
        }
    }

    /// The server has the segment: `Uploaded` in the journal. With
    /// `events_found`, the events file that had been given up went up
    /// with it after all, and the journal takes that verdict back.
    async fn uploaded(
        &self,
        id: SessionId,
        idx: SegmentIndex,
        events_found: bool,
    ) -> anyhow::Result<()> {
        self.j(move |j| {
            if events_found {
                j.mark_uploaded_events_found(id, idx)
            } else {
                j.mark_uploaded(id, idx)
            }
        })
        .await
    }

    /// Upload missing parts and the events file.
    async fn send_all(
        &self,
        row: &SegmentRow,
        start: &StartUpload,
        events: &Bytes,
    ) -> Result<(), StepError> {
        let (id, idx) = (row.session_id, row.index);
        let done = self
            .j(move |j| j.parts(id, idx))
            .await
            .map_err(|e| StepError::Fail(format!("{e:#}")))?;
        let done = completed_parts(&start.video_parts, &done);
        for part in &start.video_parts {
            if done.contains_key(&part.part_number) {
                continue;
            }
            let etag = self.put_part(&row.path, part).await?;
            let rec = PartRow {
                part_number: part.part_number,
                etag,
                size: part.size,
            };
            self.j(move |j| j.record_part(id, idx, &rec))
                .await
                .map_err(|e| StepError::Fail(format!("{e:#}")))?;
        }
        self.with_retries("events PUT", || {
            self.api
                .put_presigned_bytes(&start.events_url, events.clone())
        })
        .await?;
        Ok(())
    }

    async fn put_part(&self, path: &Path, part: &PartUrl) -> Result<String, StepError> {
        // The body is read from disk while it is sent, so a missing file
        // shows up as a failed request, which looks transient. Check for it
        // directly, before sending and after any failure.
        if is_missing(path).await {
            return Err(StepError::FileMissing);
        }
        let sent = self
            .with_retries("part PUT", || async {
                let body = part_body(
                    path.to_owned(),
                    part.offset,
                    part.size,
                    self.throttle.clone(),
                    self.meter.clone(),
                );
                let r = self.api.put_presigned(&part.url, body, part.size).await;
                if r.is_err() && is_missing(path).await {
                    return Ok(None); // no point in retrying
                }
                r.map(Some)
            })
            .await?;
        let Some(etag) = sent else {
            return Err(StepError::FileMissing);
        };
        if etag.is_empty() {
            return Err(StepError::Fail("storage returned no ETag".into()));
        }
        Ok(etag)
    }

    async fn with_retries<T, F, Fut>(&self, what: &str, mut f: F) -> Result<T, StepError>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T, ApiError>>,
    {
        let mut attempt = 0;
        loop {
            match f().await {
                Ok(v) => return Ok(v),
                Err(e) if e.is_expired_url() => return Err(StepError::RefreshUrls),
                Err(e) if e.is_transient() && attempt < self.max_retries => {
                    let d = backoff(attempt);
                    tracing::debug!(%what, attempt, error = %e, delay = ?d, "retrying");
                    tokio::time::sleep(d).await;
                    attempt += 1;
                }
                Err(e) => return Err(StepError::Fail(format!("{what}: {e}"))),
            }
        }
    }

    async fn poll(&self, row: &SegmentRow, rejections: u32) -> anyhow::Result<Outcome> {
        let (id, idx) = (row.session_id, row.index);
        let status = match self.api.segment_status(id, idx).await {
            Ok(s) => s,
            // The whole session is unknown: registered again first.
            Err(e) if e.is_session_missing() => return Err(e.into()),
            Err(e) if e.code() == Some("not_found") => {
                self.j(move |j| j.reset_upload(id, idx, "server has no record of the segment"))
                    .await?;
                return Ok(Outcome::Progress);
            }
            Err(e) => return Err(e.into()),
        };
        match status.state.as_str() {
            "verified" => {
                self.j(move |j| j.mark_verified(id, idx)).await?;
                self.verified.fetch_add(1, Ordering::Relaxed);
                tracing::info!(session = %id, index = idx, "segment verified");
                Ok(Outcome::Progress)
            }
            // Still queued, or the verifier is retrying a transient error.
            "uploaded" => Ok(Outcome::AwaitVerify),
            // `failed` is always a definite verdict about the bytes
            // (`error_code` says which); the server never uses it for its
            // own trouble.
            "failed" => {
                let code = status.error_code.as_deref().unwrap_or("unknown");
                let reason = status.error.unwrap_or_else(|| "verification failed".into());
                if rejections >= self.max_retries {
                    self.lose(
                        row,
                        format!(
                            "server rejected the segment {} times; last: {code}: {reason}",
                            rejections + 1
                        ),
                    )
                    .await
                } else {
                    tracing::warn!(session = %id, index = idx, %code, %reason, "server failed verification; re-uploading");
                    let m = format!("server verification failed: {code}: {reason}");
                    self.j(move |j| j.reset_upload(id, idx, &m)).await?;
                    Ok(Outcome::Rejected)
                }
            }
            "lost" => {
                let reason = status
                    .error
                    .unwrap_or_else(|| "marked lost on the server".into());
                self.j(move |j| j.mark_lost(id, idx, &reason)).await?;
                Ok(Outcome::Progress)
            }
            // `pending`: the server never saw our complete (e.g. restored
            // database). Start over.
            _ => {
                self.j(move |j| j.reset_upload(id, idx, "server lost the completed upload"))
                    .await?;
                Ok(Outcome::Progress)
            }
        }
    }
}

/// What to tell the server about an events file: `ok`, `missing` (input
/// logging was on, yet there is no file), `paused` (logging was off, for
/// the session or when the file ended) or `dropped:<n>` (the recorder
/// marked `n` events as discarded).
fn events_status(file: Option<&JsonlSummary>, session_logs_input: bool) -> String {
    match file {
        None if session_logs_input => "missing".into(),
        None => "paused".into(),
        Some(s) if s.dropped > 0 => format!("dropped:{}", s.dropped),
        Some(s) if s.last_input_logging == Some(false) => "paused".into(),
        Some(_) => "ok".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn absence_is_decided_file_first_directory_last() {
        let root = tempfile::tempdir().unwrap();
        let marker = root.path().join("journal.db");
        std::fs::write(&marker, b"").unwrap();
        let session_dir = root.path().join("session");
        let file = session_dir.join("seg_000000.mp4");
        let ask = |file: &Path| {
            let (file, root, marker) = (file.to_owned(), root.path().to_owned(), marker.clone());
            async move { classify(&file, &root, &marker).await }
        };

        // The session directory was deleted while the recordings root is
        // there: its segments are gone.
        assert_eq!(ask(&file).await, Absence::Gone);

        // Directory there, file not: gone.
        std::fs::create_dir(&session_dir).unwrap();
        assert_eq!(ask(&file).await, Absence::Gone);
        assert!(is_missing(&file).await);

        // The file is (back) there.
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(ask(&file).await, Absence::Unsure);
        assert!(!is_missing(&file).await);

        // The root itself cannot be seen (its volume is away): nothing
        // under it is called gone.
        let away = root.path().join("away");
        let gone_marker = away.join("journal.db");
        assert_eq!(
            classify(&away.join("session/seg_000000.mp4"), &away, &gone_marker).await,
            Absence::Unsure
        );

        // A session directory that is a link to storage that is away is
        // not gone, and neither is anything below such a link.
        #[cfg(unix)]
        {
            let target = tempfile::tempdir().unwrap();
            let link = root.path().join("linked");
            std::os::unix::fs::symlink(target.path().join("recordings"), &link).unwrap();
            assert_eq!(ask(&link.join("seg_000000.mp4")).await, Absence::Unsure);
            assert_eq!(
                ask(&link.join("session/seg_000000.mp4")).await,
                Absence::Unsure
            );
            // The storage is back, without the session directory: deleted.
            std::fs::create_dir(target.path().join("recordings")).unwrap();
            assert_eq!(
                ask(&link.join("session/seg_000000.mp4")).await,
                Absence::Gone
            );
        }
        // Nested below a directory that was deleted as a whole: gone.
        assert_eq!(
            ask(&root.path().join("a/b/seg_000000.mp4")).await,
            Absence::Gone
        );

        // A session directory outside the root says nothing about the
        // root's volume, and the root is not a session directory.
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("session/seg_000000.mp4");
        assert_eq!(ask(&outside).await, Absence::Unsure);
        std::fs::remove_file(&file).unwrap();
        std::fs::remove_dir(&session_dir).unwrap();
        assert_eq!(
            classify(&root.path().join("seg_000000.mp4"), root.path(), &marker).await,
            Absence::Gone,
            "a file directly in a directory that is there"
        );

        // A path with no parent can never be called gone.
        assert_eq!(ask(Path::new("")).await, Absence::Unsure);
    }

    fn row(session: SessionId, index: u32, state: SegmentState) -> SegmentRow {
        SegmentRow {
            session_id: session,
            index,
            state,
            path: PathBuf::new(),
            events_path: PathBuf::new(),
            info: None,
            upload_id: None,
            attempts: 0,
            last_error: None,
        }
    }

    #[test]
    fn lanes_put_the_live_session_first_and_newest_first() {
        // Three sessions in id (time) order; the journal hands rows over
        // in some other order.
        let (old, older_still, live) = {
            let a = SessionId::new();
            std::thread::sleep(Duration::from_millis(2));
            let b = SessionId::new();
            std::thread::sleep(Duration::from_millis(2));
            (b, a, SessionId::new())
        };
        let rows = vec![
            row(old, 1, SegmentState::Sealed),
            row(live, 0, SegmentState::Sealed),
            row(old, 0, SegmentState::Uploading),
            row(live, 2, SegmentState::Sealed),
            row(older_still, 7, SegmentState::Sealed),
            row(live, 1, SegmentState::Uploaded),
        ];
        let (l, b) = lanes(rows.clone(), Some(live));
        let keys = |v: &[SegmentRow]| {
            v.iter()
                .map(|r| (r.session_id, r.index))
                .collect::<Vec<_>>()
        };
        assert_eq!(keys(&l), vec![(live, 2), (live, 1), (live, 0)]);
        assert_eq!(keys(&b), vec![(older_still, 7), (old, 0), (old, 1)]);
        // Nothing recording: one lane, oldest first.
        let (l, b) = lanes(rows, None);
        assert!(l.is_empty());
        assert_eq!(b.len(), 6);
        assert_eq!((b[0].session_id, b[5].session_id), (older_still, live));
    }

    #[test]
    fn a_slot_is_kept_for_the_live_session() {
        // (max, live session?, live busy, backfill busy) -> (live, backfill)
        assert_eq!(lane_caps(2, true, false, true), (1, 1), "slot kept free");
        assert_eq!(lane_caps(2, true, true, true), (1, 1));
        assert_eq!(lane_caps(2, true, true, false), (2, 1));
        assert_eq!(lane_caps(2, false, false, true).1, 2, "no recording");
        assert_eq!(lane_caps(4, true, true, true), (3, 3));
        // One slot: the live lane goes first, backfill only when it idles.
        assert_eq!(lane_caps(1, true, true, true), (1, 0));
        assert_eq!(lane_caps(1, true, false, true), (1, 1));
    }

    #[test]
    fn live_session_is_the_newest_recording_by_id() {
        let mk = |id: SessionId, state, started_at: &str| SessionRow {
            meta: segcap_core::model::SessionMeta {
                session_id: id,
                started_at: started_at.into(),
                device_name: String::new(),
                os_version: String::new(),
                width: 1,
                height: 1,
                fps: 1,
                video_codec: segcap_core::model::VideoCodec::H264,
                encoder_name: String::new(),
                hardware_encoder: false,
                audio: false,
                input_events: false,
                segment_target_hns: 1,
            },
            state,
            dir: PathBuf::new(),
            registered: true,
        };
        let a = SessionId::new();
        std::thread::sleep(Duration::from_millis(2));
        let b = SessionId::new();
        std::thread::sleep(Duration::from_millis(2));
        let c = SessionId::new();
        // The wall clock stamps say the opposite of the ids (the clock was
        // set back): the ids decide.
        let rows = vec![
            mk(a, SessionState::Recording, "2026-12-05T12:00:00Z"),
            mk(b, SessionState::Recording, "2026-12-05T09:00:00Z"),
            mk(c, SessionState::Stopped, "2026-12-05T08:00:00Z"),
        ];
        assert_eq!(live_session(&rows), Some(b));
        assert_eq!(live_session(&rows[2..]), None);
    }

    #[test]
    fn a_segment_the_server_holds_ends_by_the_events_it_holds() {
        let (a, b, c) = ("aa".repeat(32), "bb".repeat(32), "cc".repeat(32));
        let empty = segcap_core::events::digest_bytes(&[]).0.sha256;
        let sealed = Some((a.as_str(), 100));
        let none_offered = (empty.as_str(), 0);
        // The sealed events, whatever was offered and whatever is here.
        for present in [false, true] {
            assert_eq!(
                settle_events(
                    Some((&a.to_uppercase(), 100)),
                    sealed,
                    none_offered,
                    present
                ),
                Settled::Sealed
            );
        }
        assert_eq!(
            settle_events(Some((&a, 100)), sealed, (&b, 50), true),
            Settled::Sealed
        );
        // The same checksum at another size is not the sealed file.
        assert_eq!(
            settle_events(Some((&a, 99)), sealed, none_offered, false),
            Settled::Mismatch
        );
        // An empty file where events were sealed: they are lost, also
        // when the empty file is what was offered.
        assert_eq!(
            settle_events(Some((&empty, 0)), sealed, (&a, 100), true),
            Settled::WithoutEvents
        );
        assert_eq!(
            settle_events(Some((&empty, 0)), sealed, none_offered, false),
            Settled::WithoutEvents
        );
        // What was offered is what is there: a concurrent start, with
        // or without a seal record.
        assert_eq!(
            settle_events(Some((&b, 50)), sealed, (&b, 50), true),
            Settled::AsOffered
        );
        assert_eq!(
            settle_events(Some((&empty, 0)), None, none_offered, false),
            Settled::AsOffered
        );
        assert_eq!(
            settle_events(Some((&empty, 0)), Some((&empty, 0)), none_offered, false),
            Settled::Sealed
        );
        // No seal record and no file here: whatever events the server
        // holds, nothing says they are wrong.
        assert_eq!(
            settle_events(Some((&c, 70)), None, none_offered, false),
            Settled::NothingKnown
        );
        assert_eq!(
            settle_events(None, None, none_offered, false),
            Settled::NothingKnown
        );
        // Known to be wrong: other events than the sealed ones, other
        // events than the file that is here, events where an empty file
        // was sealed, or a server that does not say.
        assert_eq!(
            settle_events(Some((&c, 70)), sealed, none_offered, false),
            Settled::Mismatch
        );
        assert_eq!(
            settle_events(Some((&c, 70)), None, (&b, 50), true),
            Settled::Mismatch
        );
        assert_eq!(
            settle_events(Some((&empty, 0)), None, (&b, 50), true),
            Settled::Mismatch
        );
        assert_eq!(
            settle_events(Some((&c, 70)), Some((&empty, 0)), none_offered, false),
            Settled::Mismatch
        );
        assert_eq!(
            settle_events(None, sealed, none_offered, false),
            Settled::Mismatch
        );
    }

    #[test]
    fn a_returned_file_is_another_file_only_when_its_bytes_say_so() {
        let id = SessionId::new();
        let sealed = segcap_core::model::SegmentInfo {
            session_id: id,
            index: 0,
            start_hns: 0,
            duration_hns: 10,
            size_bytes: 100,
            sha256: "aa".repeat(32),
            recovered: false,
        };
        let never = || -> std::io::Result<(u64, String)> { panic!("read without need") };
        // Shorter: a copy in progress. Decided without reading.
        for stable in [false, true] {
            assert_eq!(
                judge_returned(0, &sealed, stable, never),
                Returned::Undecided
            );
            assert_eq!(
                judge_returned(99, &sealed, stable, never),
                Returned::Undecided
            );
            // Longer: never the sealed file.
            assert_eq!(judge_returned(101, &sealed, stable, never), Returned::Other);
            // The sealed size and the sealed bytes.
            assert_eq!(
                judge_returned(100, &sealed, stable, || Ok((100, "aa".repeat(32)))),
                Returned::Sealed
            );
            // It cannot be read (open elsewhere, a sharing violation),
            // or it changed under the read: not decided, so its
            // tombstone stays held back.
            assert_eq!(
                judge_returned(100, &sealed, stable, || Err(std::io::Error::from(
                    std::io::ErrorKind::PermissionDenied
                ))),
                Returned::Undecided
            );
            assert_eq!(
                judge_returned(100, &sealed, stable, || Ok((60, "cc".repeat(32)))),
                Returned::Undecided
            );
        }
        // The sealed size and other bytes: what a copy into a file that
        // was given its full size first looks like while it runs. It is
        // another file only once it has stopped changing.
        assert_eq!(
            judge_returned(100, &sealed, false, || Ok((100, "bb".repeat(32)))),
            Returned::Undecided
        );
        assert_eq!(
            judge_returned(100, &sealed, true, || Ok((100, "bb".repeat(32)))),
            Returned::Other
        );
    }

    #[test]
    fn events_statuses() {
        let s = |dropped, last| JsonlSummary {
            dropped,
            last_input_logging: last,
            ..Default::default()
        };
        assert_eq!(events_status(None, true), "missing");
        assert_eq!(events_status(None, false), "paused");
        assert_eq!(events_status(Some(&s(0, None)), true), "ok");
        assert_eq!(events_status(Some(&s(0, Some(true))), true), "ok");
        assert_eq!(events_status(Some(&s(0, Some(false))), true), "paused");
        assert_eq!(events_status(Some(&s(4, Some(false))), true), "dropped:4");
    }

    #[test]
    fn only_refused_devices_park_and_limits_refuse_one_segment() {
        let e = |status, code: &str, message: &str| ApiError::Server {
            status,
            code: code.into(),
            message: message.into(),
        };
        assert!(park_reason(&e(403, "forbidden", "not your session")).is_some());
        assert!(park_reason(&e(401, "unauthorized", "")).is_some());
        // A size cap or the index quota is about one segment: it never
        // parks the session, the segment is set aside instead.
        for per_segment in [
            e(
                429,
                "limit_exceeded",
                "a session may have at most 3 segments",
            ),
            e(
                413,
                "limit_exceeded",
                "size_bytes is over the segment limit",
            ),
            e(400, "invalid", "the session ended with 2 segments"),
        ] {
            assert!(park_reason(&per_segment).is_none(), "{per_segment}");
            assert!(refusal_reason(&per_segment).is_some(), "{per_segment}");
        }
        for not_a_refusal in [
            e(403, "forbidden", "not your session"),
            e(429, "rate_limited", ""),
            e(404, "not_found", "session not found"),
            e(409, "conflict", ""),
            e(503, "unavailable", ""),
        ] {
            assert!(refusal_reason(&not_a_refusal).is_none(), "{not_a_refusal}");
        }
        assert!(park_reason(&e(429, "rate_limited", "")).is_none());
        assert!(park_reason(&e(404, "not_found", "session not found")).is_none());
        assert!(park_reason(&e(409, "conflict", "")).is_none());
        assert!(park_reason(&e(500, "internal", "")).is_none());
        assert!(e(404, "not_found", "session not found").is_session_missing());
        assert!(!e(404, "not_found", "segment not found").is_session_missing());
        assert!(e(404, "not_found", "no such route").is_route_missing());
        assert!(e(404, "http", "<html>").is_route_missing());
        assert!(!e(404, "not_found", "session not found").is_route_missing());
    }

    fn test_inner(device_id: Option<&str>) -> (tempfile::TempDir, Arc<Inner>) {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        let mut cfg = UploaderConfig::new("http://127.0.0.1:9", "sct_test", journal);
        cfg.device_id = device_id.map(str::to_owned);
        let inner = Uploader::new(cfg).unwrap().inner;
        (dir, inner)
    }

    /// A watermark task that ends without returning (a panic) must not
    /// leave its session marked as being polled forever.
    #[tokio::test]
    async fn a_watermark_task_that_panics_frees_its_session() {
        let (_dir, inner) = test_inner(None);
        let (panics, cancelled) = (SessionId::new(), SessionId::new());
        let mut marks = Watermarks::default();
        let mut ids = HashMap::new();
        let mut tasks: JoinSet<WatermarkTaskOutput> = JoinSet::new();
        for id in [panics, cancelled] {
            marks.sessions.entry(id).or_default().running = true;
            let task = tasks.spawn(async move {
                if id == panics {
                    panic!("watermark task failure injected by the test");
                }
                (id, None)
            });
            ids.insert(task.id(), id);
        }
        while let Some(res) = tasks.join_next_with_id().await {
            assert!(watermark_task_ended(res, &mut ids, &mut marks, &inner).is_none());
        }
        assert!(ids.is_empty());
        for id in [panics, cancelled] {
            assert!(!marks.sessions[&id].running, "{id} is still marked running");
        }
        // The one that failed is tried again, but not at once.
        assert!(marks.sessions[&panics].gate.not_before.is_some());
        assert!(marks.sessions[&cancelled].gate.not_before.is_none());
    }

    #[test]
    fn answers_are_only_accepted_for_the_session_and_device_asked_about() {
        let (a, b) = (SessionId::new(), SessionId::new());
        let (mine, theirs) = (
            "0193a1b2-0000-7000-8000-00000000000a",
            "0193a1b2-0000-7000-8000-00000000000b",
        );
        // Device id known from enrollment.
        let (_dir, inner) = test_inner(Some(mine));
        assert!(inner.accepts(a, a, mine));
        assert!(inner.accepts(a, a, &mine.to_uppercase()));
        assert!(!inner.accepts(a, b, mine), "another session");
        assert!(!inner.accepts(a, a, theirs), "another device");
        assert!(!inner.accepts(a, a, ""));
        // Not known: whatever device the first answer names, all name.
        let (_dir, inner) = test_inner(None);
        assert!(!inner.accepts(a, b, theirs), "another session pins nothing");
        assert!(inner.accepts(a, a, mine));
        assert!(inner.accepts(b, b, mine));
        assert!(!inner.accepts(b, b, theirs));
        assert!(!inner.accepts(b, a, mine));
    }

    #[test]
    fn a_remote_row_vouches_only_for_the_same_bytes() {
        let id = SessionId::new();
        let mut local = row(id, 4, SegmentState::Verified);
        let remote = |sha: Option<&str>, size: Option<u64>| RemoteSegment {
            index: 4,
            state: "verified".into(),
            sha256: sha.map(str::to_owned),
            size_bytes: size,
            events_sha256: None,
            events_size: None,
            events_status: None,
            events_count: None,
            error: None,
            error_code: None,
        };
        // Nothing recorded locally: nothing to compare, so no.
        assert!(!holds_same_file(&local, &remote(Some("ab"), Some(10))));
        local.info = Some(segcap_core::model::SegmentInfo {
            session_id: id,
            index: 4,
            start_hns: 0,
            duration_hns: 1,
            size_bytes: 10,
            sha256: "ab".into(),
            recovered: false,
        });
        assert!(holds_same_file(&local, &remote(Some("ab"), Some(10))));
        assert!(holds_same_file(&local, &remote(Some("AB"), Some(10))));
        assert!(!holds_same_file(&local, &remote(Some("cd"), Some(10))));
        assert!(!holds_same_file(&local, &remote(Some("ab"), Some(11))));
        assert!(!holds_same_file(&local, &remote(None, Some(10))));
        assert!(!holds_same_file(&local, &remote(Some("ab"), None)));
        let mut other_index = remote(Some("ab"), Some(10));
        other_index.index = 5;
        assert!(!holds_same_file(&local, &other_index));
    }

    #[test]
    fn segments_the_pruner_could_not_prune_wait_longer_each_time() {
        let key = (SessionId::new(), 7);
        let other = (key.0, 8);
        let mut marks = Watermarks::default();
        let t0 = Instant::now();
        assert!(marks.hold(key, HoldKind::Unconfirmed, t0), "news");
        let first = marks.prune_holds[&key].until - t0;
        assert_eq!(first, PRUNE_RELOOK);
        assert!(!marks.hold(key, HoldKind::Unconfirmed, t0), "said before");
        assert_eq!(marks.prune_holds[&key].until - t0, PRUNE_RELOOK * 2);
        for _ in 0..40 {
            marks.hold(key, HoldKind::Unconfirmed, t0);
        }
        assert_eq!(marks.prune_holds[&key].until - t0, PRUNE_HOLD_MAX);
        // Another kind of trouble is news again, and starts over.
        assert!(marks.hold(key, HoldKind::Failed, t0));
        let wait = marks.prune_holds[&key].until - t0;
        assert!(wait >= Duration::from_secs(1) && wait <= MAX_API_BACKOFF);
        for _ in 0..40 {
            assert!(!marks.hold(key, HoldKind::Failed, t0));
        }
        assert!(marks.prune_holds[&key].until - t0 <= MAX_API_BACKOFF);
        // Counted by kind for the stats.
        marks.hold(other, HoldKind::Unconfirmed, t0);
        let (_dir, inner) = test_inner(None);
        marks.publish_holds(&inner);
        assert_eq!(inner.prune_unconfirmed.load(Ordering::Relaxed), 1);
        assert_eq!(inner.prune_failed.load(Ordering::Relaxed), 1);
    }

    /// A server for the two routes the pruner reads: the watermark of
    /// one session, everything below `final_through` final, and its
    /// segment rows. Rows below `first_verified` are `uploaded` (never
    /// confirmable as they are); from there on they are `verified` with
    /// the given facts. Returns the base URL and the `from` of every
    /// segment range read it served.
    async fn rows_server(
        session: SessionId,
        final_through: u32,
        first_verified: u32,
        verified: serde_json::Value,
    ) -> (String, Arc<Mutex<Vec<u32>>>) {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let reads = Arc::new(Mutex::new(Vec::new()));
        let seen = reads.clone();
        tokio::spawn(async move {
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let (seen, verified) = (seen.clone(), verified.clone());
                tokio::spawn(async move {
                    loop {
                        let mut head = Vec::new();
                        let mut byte = [0u8; 1];
                        while !head.ends_with(b"\r\n\r\n") {
                            if sock.read(&mut byte).await.unwrap_or(0) == 0 {
                                return;
                            }
                            head.push(byte[0]);
                        }
                        let head = String::from_utf8_lossy(&head).into_owned();
                        let target = head.split_whitespace().nth(1).unwrap_or("").to_owned();
                        let device = "0193a1b2-0000-7000-8000-00000000000a";
                        let body = if target.ends_with("/watermark") {
                            serde_json::json!({
                                "session_id": session, "device_id": device,
                                "final_through": final_through, "lost_in_prefix": 0,
                            })
                        } else {
                            let arg = |name: &str| -> u32 {
                                target
                                    .split(['?', '&'])
                                    .find_map(|kv| kv.strip_prefix(name))
                                    .and_then(|v| v.parse().ok())
                                    .unwrap()
                            };
                            let (from, limit) = (arg("from="), arg("limit="));
                            seen.lock().unwrap().push(from);
                            let end = (from + limit).min(final_through);
                            let rows: Vec<serde_json::Value> = (from..end)
                                .map(|i| {
                                    if i < first_verified {
                                        serde_json::json!({"index": i, "state": "uploaded"})
                                    } else {
                                        let mut row = verified.clone();
                                        row["index"] = i.into();
                                        row
                                    }
                                })
                                .collect();
                            serde_json::json!({
                                "session_id": session, "device_id": device, "segments": rows,
                                "next_from": (end < final_through).then_some(end),
                            })
                        };
                        let body = body.to_string();
                        let answer = format!(
                            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        if sock.write_all(answer.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (url, reads)
    }

    /// More candidates than one pass's range reads cover, and the
    /// leading ones can never be confirmed: the pruner must still get to
    /// the ones behind them, on a later pass, instead of reading the
    /// same leading window every time.
    #[tokio::test]
    async fn candidates_that_cannot_be_confirmed_do_not_block_the_ones_behind() {
        let window = PRUNE_CONFIRM_PAGES as u32 * MAX_SEGMENTS_PAGE;
        let total = window + 3;
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        let id = SessionId::new();
        let meta = segcap_core::model::SessionMeta {
            session_id: id,
            started_at: "2026-12-05T10:00:00Z".into(),
            device_name: String::new(),
            os_version: String::new(),
            width: 1,
            height: 1,
            fps: 1,
            video_codec: segcap_core::model::VideoCodec::H264,
            encoder_name: String::new(),
            hardware_encoder: false,
            audio: false,
            input_events: true,
            segment_target_hns: 1,
        };
        let sdir = dir.path().join("s");
        std::fs::create_dir(&sdir).unwrap();
        journal.create_session(&meta, &sdir).unwrap();
        let (video, events) = (b"video".as_slice(), b"{\"k\":1}\n".as_slice());
        let info = |index: u32| segcap_core::model::SegmentInfo {
            session_id: id,
            index,
            start_hns: 0,
            duration_hns: 1,
            size_bytes: video.len() as u64,
            sha256: hex::encode(Sha256::digest(video)),
            recovered: false,
        };
        let paths = |i: u32| {
            (
                sdir.join(format!("{i}.mp4")),
                sdir.join(format!("{i}.jsonl")),
            )
        };
        // Only the last three have files: the pruner must never get as
        // far as touching the files of the others.
        for i in 0..total {
            let (v, e) = paths(i);
            journal.begin_segment(id, i, &v, &e).unwrap();
            if i >= window {
                std::fs::write(&v, video).unwrap();
                std::fs::write(&e, events).unwrap();
            }
            journal.seal_segment(&info(i)).unwrap();
            journal.mark_uploaded(id, i).unwrap();
            journal.mark_verified(id, i).unwrap();
        }
        let verified = serde_json::json!({
            "state": "verified",
            "sha256": info(0).sha256, "size_bytes": video.len(),
            "events_sha256": hex::encode(Sha256::digest(events)), "events_size": events.len(),
        });
        let (url, reads) = rows_server(id, total, window + 1, verified).await;
        let mut cfg = UploaderConfig::new(url, "sct_test", journal.clone());
        cfg.local_retention = Some(Duration::ZERO);
        let up = Uploader::new(cfg).unwrap();
        let mut sessions = Sessions::default();
        sessions.registered.insert(id);
        let mut marks = Watermarks::default();

        // First pass: the whole window is looked at, none of it can be
        // confirmed, and nothing behind it was read.
        up.prune(&sessions, &mut marks).await.unwrap();
        assert_eq!(marks.prune_holds.len(), window as usize);
        assert_eq!(up.inner.pruned_segments.load(Ordering::Relaxed), 0);
        assert_eq!(
            up.inner.prune_unconfirmed.load(Ordering::Relaxed),
            u64::from(window)
        );
        assert_eq!(reads.lock().unwrap().first(), Some(&0));
        assert!(
            marks
                .sessions
                .get(&id)
                .is_none_or(|m| m.prune_not_before.is_none()),
            "the session must not be put off while candidates are unread"
        );

        // Second pass: starts behind what was set aside.
        reads.lock().unwrap().clear();
        up.prune(&sessions, &mut marks).await.unwrap();
        assert_eq!(*reads.lock().unwrap(), vec![window]);
        assert_eq!(up.inner.pruned_segments.load(Ordering::Relaxed), 2);
        for i in [window + 1, window + 2] {
            assert!(!paths(i).0.exists() && !paths(i).1.exists(), "{i}");
        }
        // `window` itself is not verified on the server: kept, held.
        assert!(paths(window).0.exists() && paths(window).1.exists());
        assert_eq!(marks.prune_holds.len(), window as usize + 1);

        // Third pass: everything left is held, so the server is not asked.
        reads.lock().unwrap().clear();
        up.prune(&sessions, &mut marks).await.unwrap();
        assert!(reads.lock().unwrap().is_empty());
        // A hold that ran out is looked at again.
        marks.prune_holds.get_mut(&(id, 5)).unwrap().until = Instant::now();
        up.prune(&sessions, &mut marks).await.unwrap();
        assert_eq!(*reads.lock().unwrap(), vec![5]);
        assert_eq!(marks.prune_holds[&(id, 5)].looks, 1);
    }

    /// A segment the journal's check refused to prune is not read and
    /// hashed again on every later look: only when one of its files or
    /// the server's row has changed. Shown with an events file that is
    /// swapped for the one the server holds without its size or
    /// modification time changing: the refusal stands (nothing was
    /// read), and it is lifted as soon as the file's time moves.
    #[tokio::test]
    async fn a_refused_prune_is_not_read_again_until_something_changes() {
        let dir = tempfile::tempdir().unwrap();
        let journal = Journal::open(&dir.path().join("journal.db")).unwrap();
        let id = SessionId::new();
        let meta = segcap_core::model::SessionMeta {
            session_id: id,
            started_at: "2026-12-05T10:00:00Z".into(),
            device_name: String::new(),
            os_version: String::new(),
            width: 1,
            height: 1,
            fps: 1,
            video_codec: segcap_core::model::VideoCodec::H264,
            encoder_name: String::new(),
            hardware_encoder: false,
            audio: false,
            input_events: true,
            segment_target_hns: 1,
        };
        let sdir = dir.path().join("s");
        std::fs::create_dir(&sdir).unwrap();
        journal.create_session(&meta, &sdir).unwrap();
        let video = b"video".as_slice();
        let (here, there) = (b"{\"k\":1}\n".as_slice(), b"{\"k\":2}\n".as_slice());
        let (v, e) = (sdir.join("0.mp4"), sdir.join("0.jsonl"));
        journal.begin_segment(id, 0, &v, &e).unwrap();
        std::fs::write(&v, video).unwrap();
        // Sealed without an events file, so the journal has no record of
        // one: what is on disk at prune time is held against the server.
        journal
            .seal_segment(&segcap_core::model::SegmentInfo {
                session_id: id,
                index: 0,
                start_hns: 0,
                duration_hns: 1,
                size_bytes: video.len() as u64,
                sha256: hex::encode(Sha256::digest(video)),
                recovered: false,
            })
            .unwrap();
        journal.mark_uploaded(id, 0).unwrap();
        journal.mark_verified(id, 0).unwrap();
        std::fs::write(&e, here).unwrap();
        let verified = serde_json::json!({
            "state": "verified",
            "sha256": hex::encode(Sha256::digest(video)), "size_bytes": video.len(),
            "events_sha256": hex::encode(Sha256::digest(there)), "events_size": there.len(),
        });
        let (url, _reads) = rows_server(id, 1, 0, verified).await;
        let mut cfg = UploaderConfig::new(url, "sct_test", journal.clone());
        cfg.local_retention = Some(Duration::ZERO);
        let up = Uploader::new(cfg).unwrap();
        let mut sessions = Sessions::default();
        sessions.registered.insert(id);
        let mut marks = Watermarks::default();
        let key = (id, 0);
        let again = |marks: &mut Watermarks| {
            marks.prune_holds.get_mut(&key).unwrap().until = Instant::now();
            if let Some(m) = marks.sessions.get_mut(&id) {
                m.prune_not_before = None;
            }
        };

        // Refused: the events file here is not the one the server holds.
        up.prune(&sessions, &mut marks).await.unwrap();
        let hold = marks.prune_holds[&key].clone();
        assert_eq!((hold.kind, hold.looks), (HoldKind::Unconfirmed, 0));
        let look = hold.refused.expect("the refusal was not remembered");
        assert!(v.exists() && e.exists());

        // The server's events file is put in its place, same size, same
        // modification time. Nothing the refusal was made of has
        // changed as far as a look can tell, so nothing is read.
        let stamp = std::fs::metadata(&e).unwrap().modified().unwrap();
        std::fs::write(&e, there).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&e)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        again(&mut marks);
        up.prune(&sessions, &mut marks).await.unwrap();
        let hold = marks.prune_holds[&key].clone();
        assert_eq!(hold.looks, 1, "not looked at again");
        assert_eq!(hold.refused.as_ref(), Some(&look));
        assert!(v.exists() && e.exists(), "pruned on a remembered refusal?");
        assert_eq!(up.inner.pruned_segments.load(Ordering::Relaxed), 0);

        // The file's time moves: read again, and now the server holds
        // these very bytes.
        std::fs::File::options()
            .write(true)
            .open(&e)
            .unwrap()
            .set_modified(stamp + Duration::from_secs(5))
            .unwrap();
        again(&mut marks);
        up.prune(&sessions, &mut marks).await.unwrap();
        assert!(!v.exists() && !e.exists());
        assert!(!marks.prune_holds.contains_key(&key));
        assert_eq!(up.inner.pruned_segments.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_row_without_events_facts_vouches_for_no_events_file() {
        let remote = |sha: Option<&str>| RemoteSegment {
            index: 0,
            state: "verified".into(),
            sha256: sha.map(str::to_owned),
            size_bytes: Some(3),
            events_sha256: None,
            events_size: None,
            events_status: None,
            events_count: None,
            error: None,
            error_code: None,
        };
        assert!(server_copy(&remote(None)).is_none());
        let copy = server_copy(&remote(Some("ab"))).unwrap();
        assert_eq!((copy.events_sha256, copy.events_size), (None, None));
    }

    #[test]
    fn the_pruner_takes_up_where_it_left_off() {
        let mut ids: Vec<SessionId> = (0..4)
            .map(|_| {
                std::thread::sleep(Duration::from_millis(2));
                SessionId::new()
            })
            .collect();
        ids.sort();
        let shuffled = vec![ids[2], ids[0], ids[3], ids[1]];
        assert_eq!(rotated(shuffled.clone(), None), ids);
        assert_eq!(
            rotated(shuffled.clone(), Some(ids[1])),
            vec![ids[2], ids[3], ids[0], ids[1]]
        );
        assert_eq!(rotated(shuffled, Some(ids[3])), ids);
        assert!(rotated(Vec::new(), Some(ids[0])).is_empty());
    }

    #[test]
    fn gate_backs_off_and_recovers() {
        let mut g = Gate::default();
        let t0 = Instant::now();
        assert!(g.ready(t0));
        g.fail(t0);
        assert!(!g.ready(t0));
        assert!(g.ready(t0 + MAX_API_BACKOFF));
        for _ in 0..30 {
            g.fail(t0);
        }
        assert!(g.not_before.unwrap() <= t0 + MAX_API_BACKOFF);
        g.ok();
        assert!(g.ready(t0));
    }
}
