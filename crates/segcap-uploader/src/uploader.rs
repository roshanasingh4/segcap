//! The upload loop.
//!
//! Every decision is driven by the journal, so the uploader can be killed
//! at any instant and picks up where it left off:
//!
//! ```text
//! Sealed ----start----> Uploading --parts, events, complete--> Uploaded --poll--> Verified
//!   |  ^                   |  ^                                   |
//!   |  +---reset_upload----+  +-- same upload id: resume          +-- server `failed`:
//!   |      (upload gone)         skipping journaled parts             reset and re-upload,
//!   |                                                                 then Lost after
//!   +-- file missing or changed --> Lost (+ `segment_lost` event)     max_retries
//! ```
//!
//! Each part's ETag is written to the journal the moment storage accepts
//! it, so a crash costs at most the parts in flight.

use crate::client::{ApiClient, ApiError, Heartbeat, PartUrl, StartUpload};
use crate::throttle::{RateMeter, Throttle};
use bytes::Bytes;
use futures_util::FutureExt;
use segcap_core::journal::{Journal, PartRow, SegmentRow};
use segcap_core::model::{SegmentIndex, SegmentState, SessionId, SessionState};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

pub const DEFAULT_PART_SIZE: u64 = 8 * 1024 * 1024;
/// The server rejects smaller parts (S3 minimum).
pub const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
const HEARTBEAT_EVERY: Duration = Duration::from_secs(15);
const IDLE_WAKE: Duration = Duration::from_secs(10);
const STREAM_CHUNK: usize = 64 * 1024;
const MAX_URL_REFRESHES: u32 = 3;

pub struct UploaderConfig {
    pub server_url: String,
    pub device_token: String,
    pub journal: Journal,
    /// Multipart part size; at least 5 MiB.
    pub part_size: u64,
    pub max_concurrent_segments: usize,
    /// Retries per request (parts, API calls) and re-uploads per segment
    /// after the server fails verification.
    pub max_retries: u32,
    pub bandwidth_limit_bytes_per_sec: Option<u64>,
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
        }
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
    /// Server rejected the upload after verification; re-upload scheduled.
    Rejected,
    /// Something transient went wrong; back off.
    Retry(String),
    Cancelled,
}

#[derive(Default)]
struct Sched {
    not_before: Option<Instant>,
    failures: u32,
    polls: u32,
    rejections: u32,
}

fn backoff(attempt: u32) -> Duration {
    let base = 0.5 * 2f64.powi(attempt.min(10) as i32);
    let capped = base.min(300.0);
    // Full jitter in [capped/2, capped].
    Duration::from_secs_f64(capped * (0.5 + fastrand::f64() * 0.5))
}

fn poll_delay(polls: u32) -> Duration {
    Duration::from_millis((250u64 << polls.min(7)).min(30_000))
}

impl Uploader {
    pub fn new(cfg: UploaderConfig) -> anyhow::Result<Self> {
        anyhow::ensure!(
            cfg.part_size >= MIN_PART_SIZE,
            "part_size must be at least {MIN_PART_SIZE} bytes"
        );
        anyhow::ensure!(!cfg.device_token.is_empty(), "device token is empty");
        let (stats_tx, stats_rx) = watch::channel(UploaderStats::default());
        let (metrics_tx, _) = watch::channel(HostMetrics::default());
        Ok(Self {
            inner: Arc::new(Inner {
                api: ApiClient::new(&cfg.server_url, &cfg.device_token),
                journal: cfg.journal,
                part_size: cfg.part_size,
                max_retries: cfg.max_retries,
                throttle: cfg
                    .bandwidth_limit_bytes_per_sec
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
        let mut sent_states: HashMap<SessionId, SessionState> = HashMap::new();
        let mut last_heartbeat: Option<Instant> = None;
        let mut backlog = (0u64, 0u64);

        let stats_task = tokio::spawn(publish_stats(
            inner.clone(),
            self.stats_tx.clone(),
            shutdown.clone(),
        ));
        let metrics_rx = self.metrics_tx.subscribe();

        while !shutdown.is_cancelled() {
            let registered = match self.sync_sessions(&mut sent_states).await {
                Ok(r) => r,
                Err(e) => {
                    inner.note_error(format!("session sync: {e:#}"));
                    HashMap::new()
                }
            };
            if let Err(e) = self.sync_events(&registered).await {
                inner.note_error(format!("event sync: {e:#}"));
            }

            // Schedule segment work.
            let mut next_wake = Instant::now() + IDLE_WAKE;
            match inner.j(|j| j.pending_uploads()).await {
                Ok(rows) => {
                    backlog = (
                        rows.len() as u64,
                        rows.iter()
                            .filter_map(|r| r.info.as_ref().map(|i| i.size_bytes))
                            .sum(),
                    );
                    let now = Instant::now();
                    for row in rows {
                        let key = (row.session_id, row.index);
                        if inflight.contains(&key)
                            || !registered.get(&row.session_id).copied().unwrap_or(false)
                        {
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

            // Heartbeat.
            let hb_due = last_heartbeat.is_none_or(|t| t.elapsed() >= HEARTBEAT_EVERY);
            if hb_due {
                last_heartbeat = Some(Instant::now());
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
                if let Err(e) = inner.api.heartbeat(&hb).await {
                    inner.note_error(format!("heartbeat: {e}"));
                }
            }
            if let Some(t) = last_heartbeat {
                next_wake = next_wake.min(t + HEARTBEAT_EVERY);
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

    /// Register new sessions and forward state changes. Returns
    /// session id -> registered.
    async fn sync_sessions(
        &self,
        sent: &mut HashMap<SessionId, SessionState>,
    ) -> anyhow::Result<HashMap<SessionId, bool>> {
        let inner = &self.inner;
        let sessions = inner.j(|j| j.sessions()).await?;
        let mut registered = HashMap::new();
        for s in sessions {
            let id = s.meta.session_id;
            let mut ok = s.registered;
            if !ok {
                match inner.api.register_session(&s.meta).await {
                    Ok(_) => {
                        inner.j(move |j| j.mark_session_registered(id)).await?;
                        tracing::info!(session = %id, "session registered");
                        ok = true;
                    }
                    Err(e) => inner.note_error(format!("register session {id}: {e}")),
                }
            }
            if ok && sent.get(&id) != Some(&s.state) {
                match inner.api.set_session_state(id, s.state).await {
                    Ok(()) => {
                        sent.insert(id, s.state);
                    }
                    Err(e) => inner.note_error(format!("session {id} state: {e}")),
                }
            }
            registered.insert(id, ok);
        }
        Ok(registered)
    }

    async fn sync_events(&self, registered: &HashMap<SessionId, bool>) -> anyhow::Result<()> {
        let inner = &self.inner;
        let events = inner.j(|j| j.unsent_events()).await?;
        for (event_id, session, kind, detail) in events {
            if !registered.get(&session).copied().unwrap_or(false) {
                continue;
            }
            match inner
                .api
                .post_event(session, &kind, &detail, event_id)
                .await
            {
                Ok(()) => inner.j(move |j| j.mark_event_sent(event_id)).await?,
                Err(e) => {
                    inner.note_error(format!("event {event_id}: {e}"));
                    if e.is_transient() {
                        break; // server unreachable; try the rest later
                    }
                }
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
            .map(|s| s.meta.session_id)
            .max()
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

fn read_range(path: &Path, offset: u64, len: u64) -> std::io::Result<Vec<u8>> {
    let mut f = std::fs::File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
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
    Fail(String),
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
                    return self.lose(row, "segment file is missing".into()).await;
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
        let events = read_events(&row.events_path).await?;
        let events_sha = hex::encode(Sha256::digest(&events));

        let mut refreshes = 0;
        loop {
            let start = match self
                .api
                .start_upload(&info, events.len() as u64, &events_sha, self.part_size)
                .await
            {
                Ok(s) => s,
                Err(e) if e.code() == Some("conflict") => {
                    // Lost on the server, or the server holds a different
                    // file for this index: nothing we can upload fixes it.
                    return self.lose(row, format!("server refused upload: {e}")).await;
                }
                Err(e) => return Err(e.into()),
            };
            let (id, idx) = (row.session_id, row.index);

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

            match self.send_all(row, &start).await {
                Ok(()) => {}
                Err(StepError::RefreshUrls) if refreshes < MAX_URL_REFRESHES => {
                    refreshes += 1;
                    tracing::info!(session = %id, index = idx, "presigned URLs refused; refreshing");
                    continue;
                }
                Err(StepError::RefreshUrls) => anyhow::bail!("storage keeps refusing fresh URLs"),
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
                    let m = format!("complete rejected: {e}");
                    self.j(move |j| j.reset_upload(id, idx, &m)).await?;
                    Ok(Outcome::Progress)
                }
                Err(e) if e.code() == Some("conflict") => {
                    // Server state moved on (failed or lost); let poll decide.
                    self.j(move |j| j.mark_uploaded(id, idx)).await?;
                    Ok(Outcome::Progress)
                }
                Err(e) => Err(e.into()),
            };
        }
    }

    /// Upload missing parts and the events file.
    async fn send_all(&self, row: &SegmentRow, start: &StartUpload) -> Result<(), StepError> {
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
        let events = read_events(&row.events_path)
            .await
            .map_err(|e| StepError::Fail(format!("read events: {e}")))?;
        let len = events.len() as u64;
        let data = Bytes::from(events);
        self.with_retries("events PUT", || {
            self.api
                .put_presigned(&start.events_url, reqwest::Body::from(data.clone()), len)
        })
        .await?;
        Ok(())
    }

    async fn put_part(&self, path: &Path, part: &PartUrl) -> Result<String, StepError> {
        let p: PathBuf = path.to_owned();
        let (offset, size) = (part.offset, part.size);
        let data = tokio::task::spawn_blocking(move || read_range(&p, offset, size))
            .await
            .map_err(|e| StepError::Fail(e.to_string()))?
            .map_err(|e| StepError::Fail(format!("read part {}: {e}", part.part_number)))?;
        let data = Bytes::from(data);
        let etag = self
            .with_retries("part PUT", || {
                self.api
                    .put_presigned(&part.url, self.metered_body(data.clone()), size)
            })
            .await?;
        if etag.is_empty() {
            return Err(StepError::Fail("storage returned no ETag".into()));
        }
        Ok(etag)
    }

    /// Stream `data` in chunks through the bandwidth limiter and rate meter.
    fn metered_body(&self, data: Bytes) -> reqwest::Body {
        let throttle = self.throttle.clone();
        let meter = self.meter.clone();
        let stream = futures_util::stream::unfold((data, 0usize), move |(data, off)| {
            let throttle = throttle.clone();
            let meter = meter.clone();
            async move {
                if off >= data.len() {
                    return None;
                }
                let end = (off + STREAM_CHUNK).min(data.len());
                let n = (end - off) as u64;
                if let Some(t) = &throttle {
                    t.acquire(n).await;
                }
                meter.add(n);
                Some((
                    Ok::<Bytes, std::io::Error>(data.slice(off..end)),
                    (data, end),
                ))
            }
        });
        reqwest::Body::wrap_stream(stream)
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
            "uploaded" => Ok(Outcome::AwaitVerify),
            "failed" => {
                let reason = status.error.unwrap_or_else(|| "verification failed".into());
                // Counted in memory: the journal's `attempts` also counts
                // transient network errors, which must not use up the
                // re-upload budget.
                let tries = rejections;
                if tries >= self.max_retries {
                    self.lose(
                        row,
                        format!(
                            "server rejected the segment {} times; last: {reason}",
                            tries + 1
                        ),
                    )
                    .await
                } else {
                    tracing::warn!(session = %id, index = idx, %reason, "server failed verification; re-uploading");
                    let m = format!("server verification failed: {reason}");
                    self.j(move |j| j.reset_upload(id, idx, &m)).await?;
                    Ok(Outcome::Rejected)
                }
            }
            "lost" => {
                let reason = status
                    .error
                    .unwrap_or_else(|| "marked lost on the server".into());
                let (id, idx) = (row.session_id, row.index);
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
