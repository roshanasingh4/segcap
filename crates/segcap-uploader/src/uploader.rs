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
//! to `Sealed`, where the same check decides.

use crate::client::{ApiClient, ApiError, Heartbeat, PartUrl, StartUpload};
use crate::throttle::{RateMeter, Throttle};
use bytes::Bytes;
use futures_util::FutureExt;
use segcap_core::journal::{Journal, PartRow, SegmentRow, SessionRow};
use segcap_core::model::{SegmentIndex, SegmentState, SessionId, SessionState};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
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
}

pub struct Uploader {
    inner: Arc<Inner>,
    max_concurrent: usize,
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
    Cancelled,
}

#[derive(Default)]
struct Sched {
    not_before: Option<Instant>,
    failures: u32,
    polls: u32,
    /// Definite verifier verdicts in a row. In memory on purpose: the
    /// journal's `attempts` also counts transient errors.
    rejections: u32,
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
            }),
            max_concurrent: cfg.max_concurrent_segments.max(1),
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
        let mut inflight: HashSet<Key> = HashSet::new();
        let mut sched: HashMap<Key, Sched> = HashMap::new();
        let mut acked: Acked = HashMap::new();
        let mut registered: HashSet<SessionId> = HashSet::new();
        let mut api_gate = Gate::default();
        let mut hb_gate = Gate::default();
        let mut last_heartbeat: Option<Instant> = None;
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

            // Sessions and events. Backs off as a whole while the server
            // is unreachable, and gives way to shutdown at any point.
            if api_gate.ready(now) {
                let sync = async {
                    self.sync_sessions(&mut acked, &mut registered).await?;
                    self.sync_events(&registered).await
                };
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    r = sync => match r {
                        Ok(()) => api_gate.ok(),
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

            // Schedule segment work.
            match inner.j(|j| j.pending_uploads()).await {
                Ok(rows) => {
                    backlog = (
                        rows.len() as u64,
                        rows.iter()
                            .filter_map(|r| r.info.as_ref().map(|i| i.size_bytes))
                            .sum(),
                    );
                    // Forget segments that are done (verified or lost).
                    let live: HashSet<Key> = rows.iter().map(|r| (r.session_id, r.index)).collect();
                    sched.retain(|k, _| live.contains(k) || inflight.contains(k));

                    let now = Instant::now();
                    for row in rows {
                        let key = (row.session_id, row.index);
                        if inflight.contains(&key) || !registered.contains(&row.session_id) {
                            continue;
                        }
                        let s = sched.entry(key).or_default();
                        if let Some(t) = s.not_before {
                            if t > now {
                                next_wake = next_wake.min(t);
                                continue;
                            }
                        }
                        if inflight.len() >= self.max_concurrent {
                            break;
                        }
                        inflight.insert(key);
                        inner
                            .in_flight
                            .store(inflight.len() as u64, Ordering::Relaxed);
                        let rejections = s.rejections;
                        let inner = inner.clone();
                        let cancel = tasks_cancel.clone();
                        tasks.spawn(async move {
                            // A panic becomes a retryable failure, so the
                            // segment is never stuck as "in flight".
                            let work = std::panic::AssertUnwindSafe(inner.drive(row, rejections))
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
                Err(e) => inner.note_error(format!("journal: {e:#}")),
            }

            // Heartbeat: every HEARTBEAT_EVERY, backing off on failure.
            let now = Instant::now();
            let hb_due = last_heartbeat.is_none_or(|t| t.elapsed() >= HEARTBEAT_EVERY);
            if hb_due && hb_gate.ready(now) {
                last_heartbeat = Some(now);
                let m = metrics_rx.borrow().clone();
                let current = self.current_session().await;
                let hb = Heartbeat {
                    session_id: current,
                    backlog_segments: backlog.0,
                    backlog_bytes: backlog.1,
                    cpu_percent: m.cpu_percent,
                    gpu_percent: m.gpu_percent,
                    encoder: m.encoder,
                    app_version: Some(env!("CARGO_PKG_VERSION").to_owned()),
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
                    handle_done(res, &mut inflight, &mut sched, &inner);
                    // Drain whatever else finished without blocking.
                    while let Some(res) = tasks.try_join_next() {
                        handle_done(res, &mut inflight, &mut sched, &inner);
                    }
                }
            }
        }

        tasks_cancel.cancel();
        while let Some(res) = tasks.join_next().await {
            handle_done(res, &mut inflight, &mut sched, &inner);
        }
        let _ = stats_task.await;
        inner.publish_backlog(&self.stats_tx, backlog);
        tracing::info!("uploader stopped");
        Ok(())
    }

    /// Register new sessions and forward state changes, at most
    /// [`SESSION_SYNC_BATCH`] requests per call, newest sessions first.
    /// `Err` only for trouble worth backing off for (journal errors, or
    /// the server being unreachable).
    async fn sync_sessions(
        &self,
        acked: &mut Acked,
        registered: &mut HashSet<SessionId>,
    ) -> anyhow::Result<()> {
        let inner = &self.inner;
        let mut sessions = inner.j(|j| j.sessions()).await?;
        sessions.sort_by(|a, b| b.meta.started_at.cmp(&a.meta.started_at));
        let mut budget = SESSION_SYNC_BATCH;
        for s in sessions {
            let id = s.meta.session_id;
            if s.registered {
                registered.insert(id);
            }
            if registered.contains(&id) {
                // Settled: the acknowledged state is current, and a final
                // one already carried the segment count.
                let settled = acked.get(&id).is_some_and(|(st, count)| {
                    *st == s.state && (s.state == SessionState::Recording || count.is_some())
                });
                if settled {
                    continue;
                }
            }
            let want = (s.state, self.final_segment_count(&s).await?);
            if registered.contains(&id) && acked.get(&id) == Some(&want) {
                continue;
            }
            if budget == 0 {
                continue; // next pass
            }
            budget -= 1;
            if !registered.contains(&id) {
                match inner.api.register_session(&s.meta).await {
                    Ok(_) => {
                        inner.j(move |j| j.mark_session_registered(id)).await?;
                        tracing::info!(session = %id, "session registered");
                        registered.insert(id);
                    }
                    Err(e) if e.is_transient() => return Err(e.into()),
                    Err(e) => {
                        inner.note_error(format!("register session {id}: {e}"));
                        continue;
                    }
                }
            }
            match inner.api.set_session_state(id, want.0, want.1).await {
                Ok(()) => {
                    acked.insert(id, want);
                }
                Err(e) if e.is_transient() => return Err(e.into()),
                Err(e) => {
                    // Not retried until the journal state changes: the
                    // server's answer would not either.
                    inner.note_error(format!("session {id} state: {e}"));
                    acked.insert(id, want);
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

    async fn sync_events(&self, registered: &HashSet<SessionId>) -> anyhow::Result<()> {
        let inner = &self.inner;
        let events = inner.j(|j| j.unsent_events()).await?;
        for (event_id, session, kind, detail) in events {
            if !registered.contains(&session) {
                continue;
            }
            match inner
                .api
                .post_event(session, &kind, &detail, event_id)
                .await
            {
                Ok(()) => inner.j(move |j| j.mark_event_sent(event_id)).await?,
                Err(e) if e.is_permanent() => {
                    // The server will never take it (too large, over the
                    // quota, ...): drop it rather than retry forever.
                    tracing::error!(event_id, %kind, error = %e, "event rejected by the server; dropped");
                    inner.note_error(format!("event {event_id} dropped: {e}"));
                    inner.j(move |j| j.mark_event_sent(event_id)).await?;
                }
                Err(e) if e.is_transient() => return Err(e.into()),
                Err(e) => inner.note_error(format!("event {event_id}: {e}")),
            }
        }
        Ok(())
    }

    /// The most recent session still recording, for heartbeats.
    async fn current_session(&self) -> Option<SessionId> {
        let sessions = self.inner.j(|j| j.sessions()).await.ok()?;
        sessions
            .into_iter()
            .filter(|s| s.state == SessionState::Recording)
            .max_by(|a, b| a.meta.started_at.cmp(&b.meta.started_at))
            .map(|s| s.meta.session_id)
    }
}

fn handle_done(
    res: Result<(Key, Outcome), tokio::task::JoinError>,
    inflight: &mut HashSet<Key>,
    sched: &mut HashMap<Key, Sched>,
    inner: &Inner,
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
        }
        Outcome::AwaitVerify => {
            s.failures = 0;
            s.not_before = Some(now + poll_delay(s.polls));
            s.polls += 1;
        }
        Outcome::Rejected => {
            s.rejections += 1;
            s.polls = 0;
            s.not_before = None;
        }
        Outcome::Retry(err) => {
            tracing::warn!(session = %key.0, index = key.1, attempt = s.failures, %err, "segment upload failed; backing off");
            inner.note_error(err);
            s.not_before = Some(now + backoff(s.failures));
            s.failures += 1;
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
    /// The session directory is there and the file is not: it is gone.
    Gone,
    /// The directory cannot be seen either, or the file is back: the
    /// storage may only be away for now.
    Unsure,
}

async fn classify_absence(path: &Path) -> Absence {
    let dir_present = match path.parent() {
        Some(dir) => matches!(tokio::fs::try_exists(dir).await, Ok(true)),
        None => false,
    };
    if dir_present && is_missing(path).await {
        Absence::Gone
    } else {
        Absence::Unsure
    }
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
                    return match classify_absence(&row.path).await {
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
        let events = Bytes::from(read_events(&row.events_path).await?);
        let events_sha = hex::encode(Sha256::digest(&events));
        let (id, idx) = (row.session_id, row.index);

        let mut refreshes = 0;
        loop {
            let start = match self
                .api
                .start_upload(&info, events.len() as u64, &events_sha, self.part_size)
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

async fn read_events(path: &Path) -> std::io::Result<Vec<u8>> {
    match tokio::fs::read(path).await {
        Ok(d) => Ok(d),
        // Input logging off or nothing captured: an empty events file.
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn absence_is_only_definite_inside_an_existing_directory() {
        let dir = tempfile::tempdir().unwrap();
        let session_dir = dir.path().join("session");
        let file = session_dir.join("seg_000000.mp4");

        // Directory missing (volume away): not a verdict.
        assert_eq!(classify_absence(&file).await, Absence::Unsure);
        assert!(!is_missing(dir.path()).await);

        // Directory there, file not: gone.
        std::fs::create_dir(&session_dir).unwrap();
        assert_eq!(classify_absence(&file).await, Absence::Gone);
        assert!(is_missing(&file).await);

        // The file is (back) there.
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(classify_absence(&file).await, Absence::Unsure);
        assert!(!is_missing(&file).await);

        // A path with no parent can never be called gone.
        assert_eq!(classify_absence(Path::new("")).await, Absence::Unsure);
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
