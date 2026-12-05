//! Processed watermark: how far each session has been processed, as a
//! stored, queryable fact.
//!
//! `sessions.final_through` is the number of leading segment indexes that
//! are all final (`verified` or `lost`): the prefix the playlist lists
//! from. `watermark_hns` is the end time of the last verified segment in
//! that prefix, `lost_in_prefix` the tombstones among it, and
//! `watermark_at` when it last moved.
//!
//! [`advance`] runs in the same transaction as every change that can make
//! a segment final (the verifier's update, a tombstone, burial of a job
//! that keeps crashing). It locks the session row, then walks the segments
//! by primary key from the stored `final_through` to the first row that is
//! not final. The lock serializes advances of one session, so two
//! verifiers finishing neighbouring segments at once cannot both miss the
//! other's row; final states never change, so the stored value only ever
//! grows; and every row is walked over once, plus a constant per call.
//!
//! Lock order, everywhere: the session row first, then segment rows.
//!
//! `watermark_at` doubles as the cursor of the "latest processed batch"
//! feed (`GET /v1/watermarks`). A feed reader must never be shown a later
//! value while an earlier one is still uncommitted, so the value is
//! assigned under a transaction-scoped advisory lock held until commit,
//! and is forced above every value already stored. Assignment order is
//! then commit order, whatever the wall clock does.
//!
//! Long polling uses `LISTEN/NOTIFY`: [`advance`] sends the session id on
//! [`CHANNEL`] (delivered at commit, to every server process), one listener
//! task per process fans it out on a broadcast channel, and a waiting
//! request holds no database connection and no API request slot while it
//! waits. Waiting requests have their own caps instead ([`LongPolls`]).
//! Every change of a session's watermark view sends a notification: an
//! advance, a segment that starts or finishes uploading, a verdict, a
//! tombstone, a session state change.

use crate::AppState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgExecutor, Postgres, Transaction};
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// `NOTIFY` channel carrying the id of a session whose watermark view
/// changed.
pub const CHANNEL: &str = "segcap_watermark";

/// Advisory lock key ("SEGCAPWM") serializing `watermark_at` assignment.
const FEED_LOCK: i64 = 0x5345_4743_4150_574d;

/// Longest `wait` a long poll may ask for.
pub const MAX_WAIT: Duration = Duration::from_secs(25);

/// A waiting request looks again about this often even without a
/// notification, so a listener that is reconnecting only delays an
/// answer. Each wait is this plus a random part of [`RECHECK_SPREAD`]:
/// requests that started waiting together (a fleet reconnecting after a
/// restart) do not keep coming back for a database connection together.
const RECHECK_EVERY: Duration = Duration::from_secs(5);
const RECHECK_SPREAD: Duration = Duration::from_millis(2500);

/// When the broadcast channel overflows, every waiting request learns at
/// the same instant that it may have missed its notification. Each then
/// looks after a random part of this, not at once, so the waiters come
/// for the connection pool spread out and not as one burst.
const LAG_SPREAD: Duration = Duration::from_secs(2);

/// A random duration in `[0, spread)`.
fn jitter(spread: Duration) -> Duration {
    spread.mul_f64(rand::random::<f64>())
}

/// SQL condition (over `sessions s`) for a recording session nobody has
/// heard from: no heartbeat and no segment activity for `$param` seconds.
pub fn stale_sql(param: &str) -> String {
    format!(
        "(s.state = 'recording'
          AND GREATEST(s.updated_at, COALESCE(s.last_heartbeat_at, s.updated_at))
              < now() - make_interval(secs => {param}))"
    )
}

/// Lock a session row for the rest of the transaction. Call before
/// touching the session's segment rows. `false`: no such session.
pub async fn lock_session(tx: &mut Transaction<'_, Postgres>, session: Uuid) -> sqlx::Result<bool> {
    let found: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM sessions WHERE id = $1 FOR UPDATE")
            .bind(session)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(found.is_some())
}

/// Tell waiting requests (in every server process) to look at `session`
/// again. Delivered when the surrounding transaction commits.
pub async fn notify<'e>(db: impl PgExecutor<'e>, session: Uuid) -> sqlx::Result<()> {
    sqlx::query("SELECT pg_notify($1, $2)")
        .bind(CHANNEL)
        .bind(session.to_string())
        .execute(db)
        .await?;
    Ok(())
}

/// Move the session's watermark over every leading final segment. Returns
/// the new `final_through` if it moved.
pub async fn advance(
    tx: &mut Transaction<'_, Postgres>,
    session: Uuid,
) -> sqlx::Result<Option<u32>> {
    let row: Option<(i32, i64, i32)> = sqlx::query_as(
        "SELECT final_through, watermark_hns, lost_in_prefix
           FROM sessions WHERE id = $1 FOR UPDATE",
    )
    .bind(session)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((start, mut hns, mut lost)) = row else {
        return Ok(None);
    };
    let mut next = start;
    // A small first read: most calls advance by one segment or none.
    let mut limit: i64 = 8;
    'walk: loop {
        let rows: Vec<(i32, String, Option<i64>, Option<i64>)> = sqlx::query_as(
            "SELECT idx, state, start_hns, duration_hns FROM segments
              WHERE session_id = $1 AND idx >= $2 ORDER BY idx LIMIT $3",
        )
        .bind(session)
        .bind(next)
        .bind(limit)
        .fetch_all(&mut **tx)
        .await?;
        let full = rows.len() as i64 == limit;
        for (idx, state, seg_start, seg_duration) in rows {
            if idx != next {
                break 'walk; // an index nobody registered yet
            }
            match state.as_str() {
                "verified" => {
                    if let (Some(s), Some(d)) = (seg_start, seg_duration) {
                        hns = hns.max(s.saturating_add(d));
                    }
                }
                "lost" => lost += 1,
                _ => break 'walk,
            }
            next += 1;
        }
        if !full {
            break;
        }
        limit = 256;
    }
    if next == start {
        return Ok(None);
    }
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(FEED_LOCK)
        .execute(&mut **tx)
        .await?;
    sqlx::query(
        "UPDATE sessions
            SET final_through = $2, watermark_hns = $3, lost_in_prefix = $4,
                updated_at = now(),
                watermark_at = GREATEST(
                    clock_timestamp(),
                    COALESCE((SELECT max(watermark_at) FROM sessions),
                             '-infinity'::timestamptz) + interval '1 microsecond')
          WHERE id = $1",
    )
    .bind(session)
    .bind(next)
    .bind(hns)
    .bind(lost)
    .execute(&mut **tx)
    .await?;
    // From this moment the segments are offered to consumers of the feed
    // and a recorder may prune its copies of them. Retention counts its
    // windows from here (`lifecycle.rs`), never from the verdict: a
    // segment can wait behind a hole long after it was verified.
    sqlx::query(
        "UPDATE segments
            SET offered_at = (SELECT watermark_at FROM sessions WHERE id = $1)
          WHERE session_id = $1 AND idx >= $2 AND idx < $3",
    )
    .bind(session)
    .bind(start)
    .bind(next)
    .execute(&mut **tx)
    .await?;
    notify(&mut **tx, session).await?;
    Ok(Some(next as u32))
}

/// The first index that is not final yet, and why.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BlockedOn {
    pub index: u32,
    /// `pending`, `uploaded`, `failed`, or `absent` when the server has no
    /// row for the index (the client has not started uploading it).
    pub state: String,
    /// Since when it has been in that state (`null` for `absent`).
    pub since: Option<DateTime<Utc>>,
    /// For `failed`.
    pub error_code: Option<String>,
}

/// `GET /v1/sessions/{id}/watermark`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Watermark {
    pub session_id: Uuid,
    pub device_id: Uuid,
    pub state: String,
    /// Segments the session produced, once it ended and the client said.
    pub segment_count: Option<u32>,
    /// Leading indexes that are all final: `0..final_through`.
    pub final_through: u32,
    pub lost_in_prefix: u32,
    /// End of the last verified segment in the prefix, session clock.
    pub watermark_hns: i64,
    /// When the watermark last advanced; `null` if it never has.
    pub advanced_at: Option<DateTime<Utc>>,
    /// The session ended, declared its count, and all of it is final.
    pub complete: bool,
    /// Recording, but no heartbeat or segment activity for the configured
    /// time. Informational: nothing is closed automatically.
    pub stale: bool,
    pub blocked_on: Option<BlockedOn>,
}

impl Watermark {
    /// Changes whenever anything in the view changes.
    pub fn etag(&self) -> String {
        let b = self.blocked_on.as_ref();
        let text = format!(
            "{}|{}|{}|{:?}|{}|{}|{}|{}|{}",
            self.final_through,
            self.lost_in_prefix,
            self.state,
            self.segment_count,
            self.watermark_hns,
            self.stale,
            b.map_or("", |b| b.state.as_str()),
            b.and_then(|b| b.error_code.as_deref()).unwrap_or(""),
            b.and_then(|b| b.since).map_or(0, |t| t.timestamp_micros()),
        );
        format!(
            "\"wm-{}\"",
            hex::encode(&Sha256::digest(text.as_bytes())[..8])
        )
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct WatermarkRow {
    id: Uuid,
    device_id: Uuid,
    state: String,
    segment_count: Option<i32>,
    final_through: i32,
    lost_in_prefix: i32,
    watermark_hns: i64,
    watermark_at: Option<DateTime<Utc>>,
    stale: bool,
    b_state: Option<String>,
    b_error_code: Option<String>,
    b_since: Option<DateTime<Utc>>,
}

/// `SELECT` list and joins for a [`WatermarkRow`]; `$stale` is the
/// placeholder of the stale threshold in seconds. Add a `WHERE`.
pub(crate) fn select_sql(stale_param: &str) -> String {
    format!(
        "SELECT s.id, s.device_id, s.state, s.segment_count, s.final_through,
                s.lost_in_prefix, s.watermark_hns, s.watermark_at,
                {stale} AS stale,
                g.state AS b_state, g.error_code AS b_error_code,
                CASE WHEN g.state = 'uploaded' THEN COALESCE(g.uploaded_at, g.updated_at)
                     ELSE g.updated_at END AS b_since
           FROM sessions s
           LEFT JOIN segments g ON g.session_id = s.id AND g.idx = s.final_through",
        stale = stale_sql(stale_param)
    )
}

impl From<WatermarkRow> for Watermark {
    fn from(r: WatermarkRow) -> Self {
        let final_through = r.final_through.max(0) as u32;
        let segment_count = r.segment_count.map(|n| n.max(0) as u32);
        let complete = r.state != "recording" && segment_count.is_some_and(|n| final_through >= n);
        let blocked_on = (!complete).then(|| BlockedOn {
            index: final_through,
            state: r.b_state.clone().unwrap_or_else(|| "absent".into()),
            since: r.b_state.as_ref().and(r.b_since),
            error_code: r.b_error_code,
        });
        Self {
            session_id: r.id,
            device_id: r.device_id,
            state: r.state,
            segment_count,
            final_through,
            lost_in_prefix: r.lost_in_prefix.max(0) as u32,
            watermark_hns: r.watermark_hns,
            advanced_at: r.watermark_at,
            complete,
            stale: r.stale,
            blocked_on,
        }
    }
}

pub async fn load(state: &AppState, session: Uuid) -> sqlx::Result<Option<Watermark>> {
    let row: Option<WatermarkRow> =
        sqlx::query_as(&format!("{} WHERE s.id = $1", select_sql("$2")))
            .bind(session)
            .bind(state.config.stale_after.as_secs_f64())
            .fetch_optional(&state.db)
            .await?;
    Ok(row.map(Into::into))
}

/// Who holds a long poll, for the per-caller caps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Waiter {
    Device(Uuid),
    /// The viewer token (there is one).
    Viewer,
    /// Server-internal callers; only the process-wide cap applies.
    Internal,
}

#[derive(Default)]
struct LongPollCounts {
    total: usize,
    viewer: usize,
    devices: std::collections::HashMap<Uuid, usize>,
}

/// Admission for waiting long polls. A waiting long poll holds no API
/// request slot (it would starve heartbeats and uploads for up to
/// [`MAX_WAIT`]); it is counted here instead: per device, for the viewer
/// token, and in total. The map holds an entry only for devices that are
/// waiting right now, so it is bounded by the total cap.
#[derive(Default)]
pub struct LongPolls {
    counts: std::sync::Mutex<LongPollCounts>,
}

/// One waiting long poll; gives its place back when dropped.
pub struct LongPollPermit {
    polls: std::sync::Arc<LongPolls>,
    who: Waiter,
}

impl LongPolls {
    /// Take a place for `who`, or `None` if a cap is reached.
    pub fn try_enter(
        self: &std::sync::Arc<Self>,
        who: Waiter,
        limits: &crate::config::Limits,
    ) -> Option<LongPollPermit> {
        let mut c = self.counts.lock().unwrap_or_else(|p| p.into_inner());
        if c.total >= limits.max_long_polls {
            return None;
        }
        match who {
            Waiter::Device(id) => {
                let n = c.devices.get(&id).copied().unwrap_or(0);
                if n >= limits.max_long_polls_per_device {
                    return None;
                }
                c.devices.insert(id, n + 1);
            }
            Waiter::Viewer => {
                if c.viewer >= limits.max_long_polls_per_viewer {
                    return None;
                }
                c.viewer += 1;
            }
            Waiter::Internal => {}
        }
        c.total += 1;
        Some(LongPollPermit {
            polls: self.clone(),
            who,
        })
    }

    /// Long polls waiting right now.
    pub fn waiting(&self) -> usize {
        self.counts.lock().unwrap_or_else(|p| p.into_inner()).total
    }
}

impl Drop for LongPollPermit {
    fn drop(&mut self) {
        let mut c = self.polls.counts.lock().unwrap_or_else(|p| p.into_inner());
        c.total = c.total.saturating_sub(1);
        match self.who {
            Waiter::Device(id) => {
                if let Some(n) = c.devices.get_mut(&id) {
                    *n = n.saturating_sub(1);
                    if *n == 0 {
                        c.devices.remove(&id);
                    }
                }
            }
            Waiter::Viewer => c.viewer = c.viewer.saturating_sub(1),
            Waiter::Internal => {}
        }
    }
}

/// [`wait_for_advance_as`] for a server-internal caller.
pub async fn wait_for_advance(
    state: &AppState,
    session: Uuid,
    after: u32,
    wait: Duration,
    known: &[String],
) -> sqlx::Result<Option<Watermark>> {
    wait_for_advance_as(state, session, after, wait, known, Waiter::Internal, || {}).await
}

/// Long poll: return the session's watermark as soon as `final_through`
/// is above `after`, the view changes in any other way (the blocking
/// segment failed, the session ended, ...), or `wait` runs out, whichever
/// is first. `None`: no such session. No database connection is held
/// between looks.
///
/// Once the request waits, it always has an answer: the view of its last
/// look. If a later look cannot get a database connection in time (the
/// pool is exhausted), that view is returned, as if `wait` had run out,
/// and the caller asks again. Only the first look can fail that way,
/// with [`sqlx::Error::PoolTimedOut`], which the API answers with `503`
/// and `Retry-After`.
///
/// Waiting is capped per caller and in total ([`LongPolls`]): over a cap
/// the current view is returned at once, as if `wait` had run out, never
/// an error. `about_to_wait` is called once, just before the first wait:
/// the HTTP handler gives back its request slot there, so idle long polls
/// do not count against the API's concurrency limit.
pub async fn wait_for_advance_as(
    state: &AppState,
    session: Uuid,
    after: u32,
    wait: Duration,
    known: &[String],
    who: Waiter,
    about_to_wait: impl FnOnce(),
) -> sqlx::Result<Option<Watermark>> {
    // Subscribe before the first look, so nothing is missed in between.
    let mut rx = state.watermark_tx.subscribe();
    let Some(mut view) = load(state, session).await? else {
        return Ok(None);
    };
    // What "changed" is measured against: the versions the caller says it
    // has (so a change it missed between two requests answers at once),
    // or else the view as it is now.
    let first = view.etag();
    let changed = |v: &Watermark| {
        let etag = v.etag();
        if known.is_empty() {
            etag != first
        } else {
            !known.contains(&etag)
        }
    };
    let done = |v: &Watermark| v.final_through > after || v.complete || changed(v);
    if done(&view) {
        return Ok(Some(view));
    }
    let Some(_permit) = state.long_polls.try_enter(who, &state.config.limits) else {
        state.metrics.long_poll_over_cap();
        return Ok(Some(view));
    };
    about_to_wait();
    let deadline = tokio::time::Instant::now() + wait.min(MAX_WAIT);
    state.metrics.long_poll_started();
    let _guard = LongPollGuard(state);
    loop {
        let recheck = tokio::time::sleep(RECHECK_EVERY + jitter(RECHECK_SPREAD));
        tokio::pin!(recheck);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(deadline) => return Ok(Some(view)),
                // Shutting down: answer as if the wait had run out.
                _ = state.closing.cancelled() => return Ok(Some(view)),
                _ = &mut recheck => break,
                msg = rx.recv() => match msg {
                    Ok(id) if id == session => break,
                    Ok(_) => {}
                    // Fell behind (or the channel is gone): this session's
                    // notification may be among those missed, so look,
                    // but not at the same instant as every other waiter.
                    Err(_) => {
                        rx = state.watermark_tx.subscribe();
                        let at = tokio::time::Instant::now() + jitter(LAG_SPREAD);
                        if at >= deadline {
                            tokio::time::sleep_until(deadline).await;
                            return Ok(Some(view));
                        }
                        tokio::time::sleep_until(at).await;
                        break;
                    }
                },
            }
        }
        match load(state, session).await {
            Ok(Some(v)) => view = v,
            Ok(None) => return Ok(None),
            // No connection in time: the pool is exhausted. The caller
            // gets what was last seen and comes back later; that takes
            // load off the pool, where an error would invite a retry.
            Err(sqlx::Error::PoolTimedOut) => {
                state.metrics.long_poll_pool_timeout();
                tracing::warn!(%session, "long poll could not get a database connection; answering with the last known state");
                return Ok(Some(view));
            }
            Err(e) => return Err(e),
        }
        if done(&view) {
            return Ok(Some(view));
        }
    }
}

struct LongPollGuard<'a>(&'a AppState);

impl Drop for LongPollGuard<'_> {
    fn drop(&mut self) {
        self.0.metrics.long_poll_finished();
    }
}

/// One per server process: forwards [`CHANNEL`] notifications to the
/// process's waiting requests. Holds one pool connection. Reconnects by
/// itself; while it is down, waiters fall back to [`RECHECK_EVERY`].
pub fn spawn_listener(state: &AppState, shutdown: CancellationToken) -> JoinHandle<()> {
    let state = state.clone();
    tokio::spawn(async move {
        let mut delay = Duration::from_millis(250);
        while !shutdown.is_cancelled() {
            let listener = async {
                let mut l = sqlx::postgres::PgListener::connect_with(&state.db).await?;
                l.listen(CHANNEL).await?;
                Ok::<_, sqlx::Error>(l)
            };
            let mut l = tokio::select! {
                _ = shutdown.cancelled() => break,
                r = listener => match r {
                    Ok(l) => l,
                    Err(e) => {
                        tracing::warn!(error = %e, "watermark listener could not connect; retrying");
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                        delay = (delay * 2).min(Duration::from_secs(10));
                        continue;
                    }
                },
            };
            delay = Duration::from_millis(250);
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => return,
                    n = l.recv() => match n {
                        Ok(n) => {
                            if let Ok(id) = Uuid::parse_str(n.payload()) {
                                // No receivers is fine: nobody is waiting.
                                let _ = state.watermark_tx.send(id);
                            }
                        }
                        Err(e) => {
                            tracing::warn!(error = %e, "watermark listener lost its connection");
                            break;
                        }
                    },
                }
            }
        }
    })
}
