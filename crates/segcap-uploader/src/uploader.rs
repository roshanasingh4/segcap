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
//!   +-- file missing or changed --> Lost (+ `segment_lost` event)     max_retries
//! ```
//!
//! Each part's ETag is written to the journal the moment storage accepts
//! it, so a crash costs at most the parts in flight.
//!
//! A segment is only given up (tombstoned) for reasons that no retry can
//! fix: its file is gone or changed, the server reports it `lost`, or the
//! server's verifier returned a definite verdict (`failed`) on
//! `max_retries + 1` uploads in a row. Everything else (network trouble,
//! conflicts, rejected or expired uploads) is retried with backoff, forever.
//!
//! "Gone" is decided in one place, the check before a `Sealed` segment's
//! first byte leaves, and only when the session directory is there and the
//! file is not. If the directory itself cannot be seen (an unplugged or
//! not yet mounted volume, a network share that is down) the files may
//! well come back, so that is retried like any other transient trouble. A
//! file that disappears in the middle of an upload sends the segment back
//! to `Sealed`, where the same check decides. A session directory that is
//! missing while the recordings root (the journal's directory) is there
//! was deleted, not unplugged: its segments are gone too.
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
//! A session the server refuses (401, 403, a quota) is parked: nothing is
//! sent for it until the park runs out, and the reason is shown in the
//! stats and the heartbeat. A session the server does not know (404) is
//! registered again.

use crate::client::{
    ApiClient, ApiError, ApiResult, EventsDecl, Heartbeat, ParkedSession, PartUrl,
    SessionWatermark, StartUpload,
};
use crate::throttle::{RateMeter, Throttle};
use bytes::Bytes;
use futures_util::FutureExt;
use segcap_core::events::JsonlSummary;
use segcap_core::journal::{Journal, PartRow, SegmentRow, SessionRow};
use segcap_core::model::{SegmentIndex, SegmentState, SessionId, SessionState};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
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
/// How often the pruner asks again for a session's watermark.
const PRUNE_RELOOK: Duration = Duration::from_secs(600);
/// Watermark lookups per prune pass for sessions not otherwise followed.
const PRUNE_LOOKUPS: usize = 8;
/// Default for [`UploaderConfig::local_retention`].
pub const DEFAULT_LOCAL_RETENTION: Duration = Duration::from_secs(24 * 3600);
/// Default for [`UploaderConfig::park_retry`].
pub const DEFAULT_PARK_RETRY: Duration = Duration::from_secs(3600);
/// Parked sessions listed in a heartbeat, and the length of each reason.
const HEARTBEAT_PARKED: usize = 16;
const HEARTBEAT_REASON_CHARS: usize = 300;

pub struct UploaderConfig {
    pub server_url: String,
    pub device_token: String,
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
    /// An upload that makes no progress for this long is abandoned and
    /// retried.
    pub stall_timeout: Duration,
    /// Delete the local files of a segment once the server's processed
    /// watermark has passed it (so it is verified there and nothing
    /// before it is outstanding) and it was verified at least this long
    /// ago. `None`: never delete anything.
    pub local_retention: Option<Duration>,
    /// How often expired local files are looked for.
    pub prune_interval: Duration,
    /// How long a session the server refuses stays parked before it is
    /// tried again.
    pub park_retry: Duration,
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
            journal,
            part_size: DEFAULT_PART_SIZE,
            max_concurrent_segments: 2,
            max_retries: 5,
            bandwidth_limit_bytes_per_sec: None,
            stall_timeout: crate::client::DEFAULT_STALL_TIMEOUT,
            local_retention: Some(DEFAULT_LOCAL_RETENTION),
            prune_interval: DEFAULT_PRUNE_INTERVAL,
            park_retry: DEFAULT_PARK_RETRY,
        }
    }
}

// Hand-written so the device token never ends up in logs.
impl std::fmt::Debug for UploaderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UploaderConfig")
            .field("server_url", &self.server_url)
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
    /// Segments verified by this process.
    pub verified_segments: u64,
    pub last_error: Option<String>,
    /// Sessions the server refuses, with the reason. Nothing is sent for
    /// them until the park runs out or the app restarts.
    pub parked_sessions: Vec<ParkedSession>,
    /// Local files deleted by this process after the server verified
    /// them (see [`UploaderConfig::local_retention`]).
    pub pruned_segments: u64,
    pub pruned_bytes: u64,
}

/// Host facts reported in heartbeats; set by the app.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HostMetrics {
    pub cpu_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub encoder: Option<String>,
}

/// Cheap handle for the recorder and UI.
#[derive(Clone)]
pub struct UploaderHandle {
    notify: Arc<Notify>,
    stats: watch::Receiver<UploaderStats>,
    metrics: Arc<watch::Sender<HostMetrics>>,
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
    last_error: Mutex<Option<String>>,
    parked: Mutex<Vec<ParkedSession>>,
    pruned_segments: AtomicU64,
    pruned_bytes: AtomicU64,
}

pub struct Uploader {
    inner: Arc<Inner>,
    max_concurrent: usize,
    local_retention: Option<Duration>,
    prune_interval: Duration,
    park_retry: Duration,
    notify: Arc<Notify>,
    stats_tx: Arc<watch::Sender<UploaderStats>>,
    stats_rx: watch::Receiver<UploaderStats>,
    metrics_tx: Arc<watch::Sender<HostMetrics>>,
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
    /// The server does not know the session: register it again.
    SessionMissing(String),
    /// The server refuses the session: park it.
    Park(String),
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

/// Why the server's answer means the session should be parked, if it does:
/// the device is refused (401, 403) or a quota is used up.
fn park_reason(e: &ApiError) -> Option<String> {
    (e.is_refused() || e.code() == Some("limit_exceeded")).then(|| e.to_string())
}

/// What is known about one session's processed watermark.
#[derive(Default)]
struct Mark {
    /// The server's `final_through`, once asked.
    final_through: Option<u32>,
    /// Names the view this was taken from; sent with the next long poll.
    etag: Option<String>,
    complete: bool,
    running: bool,
    gate: Gate,
    not_before: Option<Instant>,
    /// When the pruner last asked for it outside the long polls.
    looked_at: Option<Instant>,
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
}

impl Default for Watermarks {
    fn default() -> Self {
        Self {
            supported: true,
            sessions: HashMap::new(),
        }
    }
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
        Ok(Self {
            inner: Arc::new(Inner {
                api: ApiClient::new(&cfg.server_url, &cfg.device_token)
                    .with_stall_timeout(cfg.stall_timeout),
                journal,
                part_size: cfg.part_size,
                max_retries: cfg.max_retries,
                throttle: cfg
                    .bandwidth_limit_bytes_per_sec
                    .filter(|&b| b > 0)
                    .map(|b| Arc::new(Throttle::new(b))),
                meter: Arc::new(RateMeter::default()),
                verified: AtomicU64::new(0),
                in_flight: AtomicU64::new(0),
                last_error: Mutex::new(None),
                parked: Mutex::new(Vec::new()),
                pruned_segments: AtomicU64::new(0),
                pruned_bytes: AtomicU64::new(0),
            }),
            max_concurrent: cfg.max_concurrent_segments.max(1),
            local_retention: cfg.local_retention,
            prune_interval: cfg.prune_interval.max(Duration::from_millis(100)),
            park_retry: cfg.park_retry,
            notify: Arc::new(Notify::new()),
            stats_tx: Arc::new(stats_tx),
            stats_rx,
            metrics_tx: Arc::new(metrics_tx),
        })
    }

    pub fn handle(&self) -> UploaderHandle {
        UploaderHandle {
            notify: self.notify.clone(),
            stats: self.stats_rx.clone(),
            metrics: self.metrics_tx.clone(),
        }
    }

    /// Run until `shutdown` is cancelled. In-flight part uploads are
    /// abandoned on shutdown; they are resumed (from the last journaled
    /// part) on the next run.
    pub async fn run(self, shutdown: CancellationToken) -> anyhow::Result<()> {
        let inner = self.inner.clone();
        let tasks_cancel = shutdown.child_token();
        let mut tasks: JoinSet<(Key, Outcome)> = JoinSet::new();
        let mut wm_tasks: JoinSet<(SessionId, Option<ApiResult<Option<SessionWatermark>>>)> =
            JoinSet::new();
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
            if api_gate.ready(now) {
                let sync = async {
                    self.sync_sessions(&mut sessions).await?;
                    self.sync_events(&mut sessions, &mut marks, &mut event_gates)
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

            // Local files the server has long since verified.
            if self.local_retention.is_some()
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

                    let now = Instant::now();
                    // One watermark long poll per session that has
                    // uploaded segments waiting for the server's verdict.
                    if marks.supported {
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
                            wm_tasks.spawn(async move {
                                let wait = after.map(|_| WATERMARK_WAIT);
                                tokio::select! {
                                    _ = cancel.cancelled() => (id, None),
                                    r = api.session_watermark(id, after, wait, known.as_deref()) => {
                                        (id, Some(r))
                                    }
                                }
                            });
                        }
                    }

                    // Rows that may start now, per lane.
                    let (live_rows, backfill_rows) = lanes(rows, live);
                    let mut ready: [Vec<SegmentRow>; 2] = [Vec::new(), Vec::new()];
                    for (lane, lane_rows) in [live_rows, backfill_rows].into_iter().enumerate() {
                        for row in lane_rows {
                            let key = (row.session_id, row.index);
                            if inflight.contains(&key) || !sessions.usable(row.session_id) {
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
            let hb_due = last_heartbeat.is_none_or(|t| t.elapsed() >= HEARTBEAT_EVERY);
            if hb_due && hb_gate.ready(now) {
                last_heartbeat = Some(now);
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
            if let Some(t) = last_heartbeat {
                let due = (t + HEARTBEAT_EVERY).max(hb_gate.not_before.unwrap_or(t));
                next_wake = next_wake.min(due);
            }
            inner.publish_backlog(&self.stats_tx, backlog);

            // Wait for something to happen.
            tokio::select! {
                _ = shutdown.cancelled() => break,
                _ = self.notify.notified() => {}
                _ = tokio::time::sleep_until(next_wake.into()) => {}
                Some(res) = tasks.join_next(), if !tasks.is_empty() => {
                    handle_done(res, &mut inflight, &mut sched, &inner, &mut signals);
                    // Drain whatever else finished without blocking.
                    while let Some(res) = tasks.try_join_next() {
                        handle_done(res, &mut inflight, &mut sched, &inner, &mut signals);
                    }
                }
                Some(res) = wm_tasks.join_next(), if !wm_tasks.is_empty() => {
                    if let Ok((id, Some(res))) = res {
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
            handle_done(res, &mut inflight, &mut sched, &inner, &mut signals);
        }
        while wm_tasks.join_next().await.is_some() {}
        let _ = stats_task.await;
        inner.publish_backlog(&self.stats_tx, backlog);
        tracing::info!("uploader stopped");
        Ok(())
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
            Ok(Some(w)) => {
                m.gate.ok();
                // An answer that is no news (a complete session never
                // waits) must not turn into a busy loop.
                let news = m.etag.is_none() || m.etag != w.etag;
                m.not_before = (!news).then_some(now + WATERMARK_MIN_GAP);
                marks.record(id, &w);
                match self.apply_watermark(id, &w, sched, retombstoned).await {
                    Ok(gapped) => marks.sessions.entry(id).or_default().gapped = gapped,
                    Err(e) => self.inner.note_error(format!("watermark {id}: {e:#}")),
                }
            }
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
    /// session: everything below `final_through` is final there. Returns
    /// whether the server waits for a segment this journal has not
    /// uploaded yet (see [`Mark::gapped`]).
    async fn apply_watermark(
        &self,
        id: SessionId,
        w: &SessionWatermark,
        sched: &mut HashMap<Key, Sched>,
        retombstoned: &mut HashSet<Key>,
    ) -> anyhow::Result<bool> {
        let inner = &self.inner;
        let segs = inner.j(move |j| j.segments(id)).await?;
        let below = |r: &&SegmentRow| r.index < w.final_through;
        let lost_here = segs
            .iter()
            .filter(below)
            .filter(|r| r.state == SegmentState::Lost)
            .count();
        let uploaded: Vec<SegmentIndex> = segs
            .iter()
            .filter(below)
            .filter(|r| r.state == SegmentState::Uploaded)
            .map(|r| r.index)
            .collect();
        if w.lost_in_prefix as usize <= lost_here {
            // Every segment the server counts as lost is one this journal
            // gave up itself, so what it holds as uploaded was verified.
            // (The server may count fewer: a tombstone that arrived after
            // the bytes were verified is ignored there.)
            for idx in uploaded {
                inner.j(move |j| j.mark_verified(id, idx)).await?;
                inner.verified.fetch_add(1, Ordering::Relaxed);
                tracing::info!(session = %id, index = idx, "segment verified");
            }
        } else {
            // The server lost something this journal still counts on:
            // let each segment's own status decide.
            for idx in uploaded {
                sched.entry((id, idx)).or_default().ask_now();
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

    /// The server's `final_through` for a session that is not being
    /// long-polled, asked at most once per [`PRUNE_RELOOK`]. `None`: not
    /// known (and not to be asked right now).
    async fn looked_up_watermark(
        &self,
        id: SessionId,
        marks: &mut Watermarks,
        lookups: &mut usize,
    ) -> anyhow::Result<Option<u32>> {
        let m = marks.sessions.entry(id).or_default();
        let recently = m.looked_at.is_some_and(|t| t.elapsed() < PRUNE_RELOOK);
        if m.running || recently || *lookups >= PRUNE_LOOKUPS {
            return Ok(m.final_through);
        }
        *lookups += 1;
        m.looked_at = Some(Instant::now());
        match self.inner.api.session_watermark(id, None, None, None).await {
            Ok(Some(w)) => {
                marks.record(id, &w);
                Ok(Some(w.final_through))
            }
            Ok(None) => Ok(m.final_through),
            Err(e) if e.is_route_missing() => {
                marks.supported = false;
                Ok(None)
            }
            Err(e) if e.is_transient() => Err(e.into()),
            Err(e) => {
                // Not found, refused: the server does not vouch for these
                // files, so they stay.
                tracing::debug!(session = %id, error = %e, "no watermark; nothing pruned");
                Ok(None)
            }
        }
    }

    /// Delete local files the server has verified and whose retention has
    /// run out, then the journal rows of sessions that are complete on
    /// the server and have no local files left.
    async fn prune(&self, sessions: &Sessions, marks: &mut Watermarks) -> anyhow::Result<()> {
        let Some(retention) = self.local_retention else {
            return Ok(());
        };
        let inner = &self.inner;
        let rows = inner.j(move |j| j.verified_with_files(retention)).await?;
        let mut by_session: BTreeMap<SessionId, Vec<SegmentIndex>> = BTreeMap::new();
        for r in rows {
            by_session.entry(r.session_id).or_default().push(r.index);
        }
        let mut lookups = 0;
        for (id, indexes) in by_session {
            // Without the server's watermark nothing proves that a
            // session's earlier segments are safe there: keep everything.
            if !marks.supported {
                return Ok(());
            }
            if !sessions.usable(id) {
                continue;
            }
            let known = marks.sessions.get(&id).and_then(|m| m.final_through);
            let highest = indexes.iter().copied().max().unwrap_or(0);
            let final_through = if known.is_some_and(|ft| highest < ft) {
                known
            } else {
                self.looked_up_watermark(id, marks, &mut lookups).await?
            };
            let Some(final_through) = final_through else {
                continue;
            };
            for idx in indexes.into_iter().filter(|i| *i < final_through) {
                let freed = inner.j(move |j| j.prune_segment_files(id, idx)).await?;
                inner.pruned_segments.fetch_add(1, Ordering::Relaxed);
                inner.pruned_bytes.fetch_add(freed, Ordering::Relaxed);
                tracing::debug!(session = %id, index = idx, freed, "pruned verified segment files");
            }
        }

        // Finished sessions with nothing left on disk: their rows go once
        // the server confirms it holds the complete session.
        let complete: HashSet<SessionId> = marks
            .sessions
            .iter()
            .filter(|(_, m)| m.complete)
            .map(|(id, _)| *id)
            .collect();
        let (pruned, unconfirmed) = inner
            .j(move |j| {
                let files = j.clone();
                let unconfirmed = Mutex::new(Vec::new());
                let pruned = j.prune_verified_where(0, true, |s| {
                    let id = s.meta.session_id;
                    let emptied = files.segments(id).is_ok_and(|segs| {
                        segs.iter()
                            .filter(|r| r.state == SegmentState::Verified)
                            .all(|r| !r.path.exists() && !r.events_path.exists())
                    });
                    if emptied && !complete.contains(&id) {
                        unconfirmed.lock().unwrap().push(id);
                    }
                    emptied && complete.contains(&id)
                })?;
                Ok((pruned, unconfirmed.into_inner().unwrap()))
            })
            .await?;
        for id in pruned {
            tracing::info!(session = %id, "pruned a finished session from the journal");
            marks.sessions.remove(&id);
        }
        for id in unconfirmed {
            if marks.supported && sessions.usable(id) {
                // Pruned on a later pass, if the answer is "complete".
                self.looked_up_watermark(id, marks, &mut lookups).await?;
            }
        }
        Ok(())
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
    ) -> anyhow::Result<Option<Instant>> {
        let inner = &self.inner;
        let events = inner.j(|j| j.unsent_events()).await?;
        let unsent: HashSet<i64> = events.iter().map(|e| e.0).collect();
        gates.retain(|id, _| unsent.contains(id));
        let mut wake: Option<Instant> = None;
        for (event_id, session, kind, detail) in events {
            if !sessions.usable(session) {
                continue;
            }
            let now = Instant::now();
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

fn handle_done(
    res: Result<(Key, Outcome), tokio::task::JoinError>,
    inflight: &mut HashSet<Key>,
    sched: &mut HashMap<Key, Sched>,
    inner: &Inner,
    signals: &mut Vec<(SessionId, Signal)>,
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
        }
        Outcome::AwaitVerify => {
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
                verified_segments: inner.verified.load(Ordering::Relaxed),
                last_error: inner.last_error.lock().unwrap().clone(),
                parked_sessions: inner
                    .parked
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone(),
                pruned_segments: inner.pruned_segments.load(Ordering::Relaxed),
                pruned_bytes: inner.pruned_bytes.load(Ordering::Relaxed),
                ..s.clone()
            };
            let changed = *s != next;
            *s = next;
            changed
        });
    }
}

/// SHA-256 and size of a file, streaming.
fn digest_file(path: &Path) -> std::io::Result<(u64, String)> {
    let mut f = std::fs::File::open(path)?;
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

/// What a `NotFound` on a sealed segment's file means.
#[derive(Debug, PartialEq, Eq)]
enum Absence {
    /// The file is gone for good: its directory is there without it, or
    /// the directory itself was deleted from a recordings root that is
    /// there.
    Gone,
    /// The storage may only be away for now, or the file is back.
    Unsure,
}

/// `Some(true)`: there. `Some(false)`: certainly not. `None`: cannot tell.
async fn present(path: &Path) -> Option<bool> {
    tokio::fs::try_exists(path).await.ok()
}

/// Decide what a missing segment file means. `root` is the recordings
/// root (every recorded path is below it) and `marker` a file known to
/// live in it (the journal): while the marker can be seen, the root's
/// volume is there.
///
/// The order matters, because a volume can go away or come back between
/// two looks: the file is looked at first and the directory last, and
/// each is looked at again after the other, so no single change in
/// between can produce `Gone`.
async fn classify(path: &Path, root: &Path, marker: &Path) -> Absence {
    if present(path).await != Some(false) {
        return Absence::Unsure; // back, or cannot tell
    }
    let Some(dir) = path.parent() else {
        return Absence::Unsure;
    };
    match present(dir).await {
        Some(true) => {
            if present(path).await == Some(false) && present(dir).await == Some(true) {
                Absence::Gone
            } else {
                Absence::Unsure
            }
        }
        // The session directory is not there. That is a verdict only if
        // it was deleted from a recordings root that is there, as
        // opposed to being on storage that is away.
        Some(false) => {
            if dir == root || !dir.starts_with(root) || present(marker).await != Some(true) {
                return Absence::Unsure;
            }
            // Walk up to the nearest path that still has a directory
            // entry. If that entry resolves, everything below it was
            // deleted. If it does not (a link, junction or mount point
            // whose target cannot be reached), the storage is away.
            let mut at = dir;
            loop {
                match tokio::fs::symlink_metadata(at).await {
                    Ok(_) if present(at).await == Some(true) => break,
                    Ok(_) => return Absence::Unsure,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(_) => return Absence::Unsure,
                }
                match at.parent() {
                    Some(up) if at != root && up.starts_with(root) => at = up,
                    _ => return Absence::Unsure,
                }
            }
            if present(dir).await == Some(false) && present(marker).await == Some(true) {
                Absence::Gone
            } else {
                Absence::Unsure
            }
        }
        None => Absence::Unsure,
    }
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
            let mut f = tokio::fs::File::open(&st.path).await?;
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
                }
                let msg = format!("segment {}/{}: {e:#}", row.session_id, row.index);
                let (id, idx, m) = (row.session_id, row.index, msg.clone());
                let _ = self.j(move |j| j.record_attempt_error(id, idx, &m)).await;
                Outcome::Retry(msg)
            }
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
        Ok(Outcome::Retry(format!(
            "segment {id}/{idx}: server conflict while {}: {e}",
            status.state
        )))
    }

    /// SHA-256 of the events bytes about to be sent, and what the server
    /// is told to expect in them. The count is the one journaled when the
    /// segment was sealed, if there is one, so the server's verifier
    /// notices a file that lost or gained lines since.
    async fn describe_events(
        &self,
        id: SessionId,
        idx: SegmentIndex,
        events: Option<&[u8]>,
    ) -> anyhow::Result<(String, EventsDecl)> {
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
        // A file that is not there (any more) is sent as an empty one and
        // declared as such; the sealed count cannot describe it.
        let count = match (events, sealed) {
            (Some(_), Some(sealed)) => sealed.count,
            _ => digest.count,
        };
        let decl = EventsDecl {
            count: Some(count),
            status: Some(events_status(events.map(|_| &summary), logs_input)),
        };
        Ok((digest.sha256, decl))
    }

    async fn upload(&self, row: &SegmentRow) -> anyhow::Result<Outcome> {
        let Some(info) = row.info.clone() else {
            anyhow::bail!("sealed segment has no info in the journal");
        };

        // Before the first byte leaves, make sure the file is still what we
        // sealed. (On resume the check already passed earlier.)
        if row.state == SegmentState::Sealed {
            let path = row.path.clone();
            match tokio::task::spawn_blocking(move || digest_file(&path)).await? {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    return match classify_absence(&row.path, &self.journal).await {
                        Absence::Gone => self.lose(row, "segment file is missing".into()).await,
                        // Transient: retried with backoff until the
                        // directory is back, then decided again.
                        Absence::Unsure => Err(anyhow::anyhow!(
                            "segment file and its session directory {} are not reachable",
                            row.path.parent().unwrap_or(&row.path).display()
                        )),
                    };
                }
                Err(e) => return Err(e.into()),
                Ok((size, sha)) if size != info.size_bytes || sha != info.sha256 => {
                    return self
                        .lose(
                            row,
                            format!(
                                "segment file changed after sealing (size {size}, sha256 {sha})"
                            ),
                        )
                        .await;
                }
                Ok(_) => {}
            }
        }
        let (id, idx) = (row.session_id, row.index);
        let events = read_events(&row.events_path).await?;
        let (events_sha, decl) = self.describe_events(id, idx, events.as_deref()).await?;
        let events = Bytes::from(events.unwrap_or_default());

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
                    return self.after_conflict(row, &e).await;
                }
                Err(e) => return Err(e.into()),
            };

            if start.already_uploaded {
                self.j(move |j| j.mark_uploaded(id, idx)).await?;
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
                    tracing::warn!(session = %id, index = idx, "{m}");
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
                    self.j(move |j| j.mark_uploaded(id, idx)).await?;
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

/// The events file, or `None` if there is none. An absent file is
/// uploaded as an empty one, with a status that says so.
async fn read_events(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    match tokio::fs::read(path).await {
        Ok(d) => Ok(Some(d)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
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
    fn only_refusals_and_quotas_park() {
        let e = |status, code: &str, message: &str| ApiError::Server {
            status,
            code: code.into(),
            message: message.into(),
        };
        assert!(park_reason(&e(403, "forbidden", "not your session")).is_some());
        assert!(park_reason(&e(401, "unauthorized", "")).is_some());
        assert!(park_reason(&e(429, "limit_exceeded", "too many segments")).is_some());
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
