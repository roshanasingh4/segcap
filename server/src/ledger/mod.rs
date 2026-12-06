//! The accepted-hours ledger: which recorded time counts, which does
//! not and why, as an append-only history. `docs/ledger.md` is the
//! reference; in short:
//!
//! - [`facts`] reduces each verified segment's events file to numbers
//!   (once per upload, stored in `segment_facts`).
//! - [`rules`] turns a session's facts into accepted time, rejected time
//!   by reason, and signals with their evidence. Pure.
//! - This module runs the two for every session that changed
//!   (`ledger_dirty`, filled by a database trigger) and appends a row to
//!   `ledger_entries` whenever the result differs from the one before.
//!
//! Any number of instances may run the worker. A lease keeps two of
//! them off one session most of the time; correctness does not depend
//! on it. An assessment reads the session in a snapshot, without a
//! lock, and writes under the session's lock only if nobody wrote an
//! assessment since that snapshot; otherwise it starts over. Running it
//! twice, or starting over after a crash, adds nothing.
//!
//! Memory: a session may have 100,000 segments and its events files
//! are the device's to write. Facts are bounded per segment
//! ([`facts::MAX_FACTS_BYTES`]; the table refuses more than
//! [`MAX_STORED_FACTS_BYTES`]), they are read [`FACTS_CHUNK`] segments at
//! a time, and the rules keep a bounded state between chunks
//! ([`rules::Assessor`]). What is held for the whole session is one
//! small row per segment ([`Light`]).

pub mod facts;
pub mod intervals;
pub mod rules;

use crate::remote_config::{AppPolicy, ConfigDoc};
use crate::storage::verified_events_key;
use crate::verify::EVENTS_SCAN_BYTES;
use crate::AppState;
use chrono::{DateTime, Utc};
use facts::{Facts, FACTS_VERSION};
use rules::{Assessment, Assessor, Ctx, Earlier, Rules, SegIn, RULE_VERSION};
use segcap_core::model::SessionId;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// Ledger settings (`SEGCAP_LEDGER_*`).
#[derive(Debug, Clone, PartialEq)]
pub struct LedgerConfig {
    /// Run the worker in this process (`SEGCAP_LEDGER_WORKER`).
    pub worker: bool,
    /// A session that is still recording is assessed at most this often
    /// (`SEGCAP_LEDGER_ASSESS_INTERVAL_SECS`).
    pub assess_interval: Duration,
    pub rules: Rules,
}

impl Default for LedgerConfig {
    fn default() -> Self {
        Self {
            worker: true,
            assess_interval: Duration::from_secs(120),
            rules: Rules::default(),
        }
    }
}

/// The advisory lock every append to `ledger_entries` holds until it
/// commits ("SEGCAPLE"; taken by the table's trigger, migration 0008).
pub const ENTRY_LOCK: i64 = 0x5345_4743_4150_4c45;

/// How long a worker may hold a session before another takes it over.
pub const LEASE: Duration = Duration::from_secs(300);
/// How often an idle worker looks for work.
pub const POLL: Duration = Duration::from_secs(2);
/// How often sessions that were never assessed, or were assessed under
/// other rules, are queued.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// Sessions queued per sweep.
pub const SWEEP_BATCH: i64 = 500;
/// Events files read per visit to a session; a session with more
/// waiting is visited again.
pub const FACTS_BATCH: i64 = 200;
/// Segments whose facts are read and held at once during an assessment.
pub const FACTS_CHUNK: usize = 128;
/// The most one row of `segment_facts` holds, as text (the table's
/// check). One chunk is therefore at most `FACTS_CHUNK` times this.
pub const MAX_STORED_FACTS_BYTES: usize = 32 * 1024;
/// The catch-up walk queues nothing while this many sessions wait.
pub const CATCHUP_QUEUE_MAX: i64 = 2000;
/// Appended to the rule key of a session assessed with the device
/// exempt from the injected rule.
pub const EXEMPT_SUFFIX: &str = "+injected_exempt";

/// Queue a session for assessment.
pub async fn mark_dirty<'e>(db: impl sqlx::PgExecutor<'e>, session: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO ledger_dirty (session_id) VALUES ($1)
         ON CONFLICT (session_id) DO UPDATE SET seq = ledger_dirty.seq + 1",
    )
    .bind(session)
    .execute(db)
    .await?;
    Ok(())
}

/// The catch-up walk: look at the next [`SWEEP_BATCH`] sessions by id
/// and queue those that have no ledger row yet or whose row was written
/// under other rules or thresholds. The place is kept in
/// `ledger_catchup`, shared by all instances; a change of rules starts
/// the walk over. One pass reads a bounded number of rows by primary
/// key, and nothing is queued while the queue is long. Returns how many
/// sessions were queued.
pub async fn sweep(state: &AppState) -> sqlx::Result<u64> {
    let key = state.config.ledger.rules.key();
    let mut tx = state.db.begin().await?;
    let row: Option<(String, Option<Uuid>, bool)> =
        sqlx::query_as("SELECT rule_key, cursor, done FROM ledger_catchup FOR UPDATE SKIP LOCKED")
            .fetch_optional(&mut *tx)
            .await?;
    // Another instance is at it.
    let Some((had_key, cursor, done)) = row else {
        return Ok(0);
    };
    let (cursor, done) = if had_key == key {
        (cursor, done)
    } else {
        (None, false)
    };
    if done {
        return Ok(0);
    }
    let waiting: i64 =
        sqlx::query_scalar("SELECT count(*) FROM (SELECT 1 FROM ledger_dirty LIMIT $1) q")
            .bind(CATCHUP_QUEUE_MAX)
            .fetch_one(&mut *tx)
            .await?;
    if waiting >= CATCHUP_QUEUE_MAX {
        return Ok(0);
    }
    let ids: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM sessions WHERE ($1::UUID IS NULL OR id > $1) ORDER BY id LIMIT $2",
    )
    .bind(cursor)
    .bind(SWEEP_BATCH)
    .fetch_all(&mut *tx)
    .await?;
    let queued = sqlx::query(
        "INSERT INTO ledger_dirty (session_id)
         SELECT s.id FROM unnest($1::UUID[]) s(id)
           LEFT JOIN ledger_sessions l ON l.session_id = s.id
          WHERE l.session_id IS NULL
             OR (l.rule_key NOT IN ($2, $2 || $3) AND l.deleted_at IS NULL)
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(&ids)
    .bind(&key)
    .bind(EXEMPT_SUFFIX)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    sqlx::query(
        "UPDATE ledger_catchup SET rule_key = $1, cursor = $2, done = $3, updated_at = now()",
    )
    .bind(&key)
    .bind(ids.last().copied().or(cursor))
    .bind((ids.len() as i64) < SWEEP_BATCH)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(queued)
}

/// Run the catch-up walk to its end (tests, and tools that want every
/// session queued now).
pub async fn sweep_all(state: &AppState) -> sqlx::Result<u64> {
    let mut n = 0;
    loop {
        n += sweep(state).await?;
        let (key, done): (String, bool) =
            sqlx::query_as("SELECT rule_key, done FROM ledger_catchup")
                .fetch_one(&state.db)
                .await?;
        if done && key == state.config.ledger.rules.key() {
            return Ok(n);
        }
        let waiting: i64 = sqlx::query_scalar("SELECT count(*) FROM ledger_dirty")
            .fetch_one(&state.db)
            .await?;
        if waiting >= CATCHUP_QUEUE_MAX {
            return Ok(n);
        }
    }
}

struct Claim {
    session: Uuid,
    seq: i64,
    token: Uuid,
}

async fn claim(db: &sqlx::PgPool) -> sqlx::Result<Option<Claim>> {
    let token = Uuid::new_v4();
    let row: Option<(Uuid, i64)> = sqlx::query_as(
        "UPDATE ledger_dirty
            SET lease_until = now() + make_interval(secs => $2), lease_token = $1
          WHERE session_id = (
                SELECT session_id FROM ledger_dirty
                 WHERE not_before <= now() AND (lease_until IS NULL OR lease_until < now())
                 ORDER BY not_before LIMIT 1 FOR UPDATE SKIP LOCKED)
      RETURNING session_id, seq",
    )
    .bind(token)
    .bind(LEASE.as_secs_f64())
    .fetch_optional(db)
    .await?;
    Ok(row.map(|(session, seq)| Claim {
        session,
        seq,
        token,
    }))
}

/// What a visit to a session did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Assessed; the ledger gained an entry.
    Entry,
    /// Assessed; nothing changed.
    Unchanged,
    /// More events files to read, or too soon after the last assessment
    /// of a recording session: come back after this long.
    Later(Duration),
    /// The session does not exist (any more), or its ledger is closed.
    Gone,
}

/// Read the events files of final segments that have no facts yet, or
/// facts of another version. Returns whether more are waiting.
///
/// Facts of an older version are replaced only by facts read from the
/// events file. Where the file is gone (retention removed it, or it is
/// missing from storage) the old facts stay and are marked as looked
/// at: something measured once is not turned into "not measured".
async fn compute_facts(state: &AppState, session: Uuid) -> anyhow::Result<bool> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i32, String, i64, i64, Option<i64>, bool, bool)> = sqlx::query_as(
        "SELECT g.idx, g.upload_id, g.start_hns, g.duration_hns, g.events_size,
                g.events_expired_at IS NOT NULL,
                COALESCE(f.upload_id = g.upload_id, false)
           FROM segments g
           JOIN sessions s ON s.id = g.session_id
           LEFT JOIN segment_facts f ON f.session_id = g.session_id AND f.idx = g.idx
          WHERE g.session_id = $1 AND g.state = 'verified' AND g.idx < s.final_through
            AND g.upload_id IS NOT NULL AND g.start_hns IS NOT NULL
            AND g.duration_hns IS NOT NULL
            AND (f.idx IS NULL OR f.upload_id <> g.upload_id OR f.checked_version <> $2)
          ORDER BY g.idx LIMIT $3",
    )
    .bind(session)
    .bind(FACTS_VERSION)
    .bind(FACTS_BATCH + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > FACTS_BATCH;
    let mut done: Vec<i32> = Vec::new();
    for (idx, upload_id, start, dur, events_size, expired, has_old) in
        rows.into_iter().take(FACTS_BATCH as usize)
    {
        let size = events_size.unwrap_or(0).max(0) as u64;
        // `None`: the file is gone.
        let f = if expired {
            None
        } else if size == 0 {
            Some(facts::from_events(b"", start, dur))
        } else if size > EVENTS_SCAN_BYTES {
            Some(Facts::not_measured("too_large"))
        } else {
            let key = verified_events_key(SessionId(session), idx as u32, &upload_id);
            match state.storage.get_bytes(&key).await? {
                Some(data) => Some(
                    tokio::task::spawn_blocking(move || facts::from_events(&data, start, dur))
                        .await?,
                ),
                None => None,
            }
        };
        if f.is_none() && has_old {
            sqlx::query(
                "UPDATE segment_facts SET checked_version = $4
                  WHERE session_id = $1 AND idx = $2 AND upload_id = $3",
            )
            .bind(session)
            .bind(idx)
            .bind(&upload_id)
            .bind(FACTS_VERSION)
            .execute(&state.db)
            .await?;
            continue;
        }
        let f =
            f.unwrap_or_else(|| Facts::not_measured(if expired { "expired" } else { "missing" }));
        // Only for the upload that was read: a segment uploaded again in
        // the meantime gets its facts on the next visit. A session
        // deleted in the meantime has no row to select from.
        sqlx::query(
            "INSERT INTO segment_facts
                    (session_id, idx, upload_id, facts_version, checked_version, facts)
             SELECT g.session_id, g.idx, g.upload_id, $4, $4, $5 FROM segments g
              WHERE g.session_id = $1 AND g.idx = $2 AND g.upload_id = $3
             ON CONFLICT (session_id, idx) DO UPDATE
                SET upload_id = EXCLUDED.upload_id, facts_version = EXCLUDED.facts_version,
                    checked_version = EXCLUDED.checked_version,
                    facts = EXCLUDED.facts, created_at = now()",
        )
        .bind(session)
        .bind(idx)
        .bind(&upload_id)
        .bind(FACTS_VERSION)
        .bind(sqlx::types::Json(&f))
        .execute(&state.db)
        .await?;
        done.push(idx);
    }
    if !done.is_empty() {
        // Whoever holds the same bytes may now be holding a replay.
        sqlx::query(
            "INSERT INTO ledger_dirty (session_id)
             SELECT DISTINCT o.session_id
               FROM segments m
               JOIN segments o ON o.sha256 = m.sha256 AND o.state = 'verified'
                              AND o.session_id <> m.session_id
              WHERE m.session_id = $1 AND m.idx = ANY($2)
             ON CONFLICT (session_id) DO UPDATE SET seq = ledger_dirty.seq + 1",
        )
        .bind(session)
        .bind(&done)
        .execute(&state.db)
        .await?;
    }
    Ok(more)
}

/// The application policy that was in force for `device` at `at`, from
/// the configuration's audit trail.
async fn policy_at(
    tx: &mut sqlx::PgConnection,
    device: Uuid,
    at: DateTime<Utc>,
) -> sqlx::Result<AppPolicy> {
    let rows: Vec<(String, serde_json::Value)> = sqlx::query_as(
        "SELECT DISTINCT ON (scope) scope, after FROM remote_config_audit
          WHERE scope IN ('default', $1) AND created_at <= $2
          ORDER BY scope, id DESC",
    )
    .bind(device.to_string())
    .bind(at)
    .fetch_all(&mut *tx)
    .await?;
    // A document that cannot be read holds the assessment up (it is
    // tried again) rather than count as "no policy": the same stance
    // the upload path takes (`remote_config::refusal`).
    let mut policy = None;
    for scope in [device.to_string(), "default".to_owned()] {
        if let Some((_, doc)) = rows.iter().find(|(s, _)| *s == scope) {
            let doc = ConfigDoc::read(doc).map_err(|e| {
                sqlx::Error::Protocol(format!(
                    "the configuration document of scope {scope} in force at {at} cannot be read: {e}"
                ))
            })?;
            if policy.is_none() {
                policy = doc.apps;
            }
        }
    }
    Ok(policy.unwrap_or_default())
}

fn rejected_json(m: &BTreeMap<String, i64>) -> serde_json::Value {
    serde_json::to_value(m).expect("map serializes")
}

fn rejected_map(v: &serde_json::Value) -> BTreeMap<String, i64> {
    serde_json::from_value(v.clone()).unwrap_or_default()
}

/// `after - before`, reason by reason; zero differences left out.
pub fn rejected_delta(
    before: &BTreeMap<String, i64>,
    after: &BTreeMap<String, i64>,
) -> BTreeMap<String, i64> {
    let mut out = BTreeMap::new();
    for k in before.keys().chain(after.keys()) {
        let d = after.get(k).copied().unwrap_or(0) - before.get(k).copied().unwrap_or(0);
        if d != 0 {
            out.insert(k.clone(), d);
        }
    }
    out
}

/// What is held of each segment for the whole assessment.
#[derive(Debug, Clone)]
struct Light {
    idx: i32,
    start: i64,
    dur: i64,
    uploaded_at: Option<DateTime<Utc>>,
    status: &'static str,
    replay_of: Option<(Uuid, i32)>,
}

/// What an assessment read, for the write that follows.
struct Read {
    device: Uuid,
    started_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    final_through: i32,
    /// `ledger_sessions.assessments` in the snapshot (0: no row).
    seen: i64,
    pending_hns: i64,
    segments: usize,
    injected_exempt: bool,
    assessment: Assessment,
}

enum ReadOutcome {
    Read(Box<Read>),
    Later,
    Gone,
}

fn status_of(s: Option<&str>) -> &'static str {
    match s {
        Some("missing") => "missing",
        Some("paused") => "paused",
        _ => "ok",
    }
}

/// Read a session and apply the rules, in one snapshot and without a
/// lock. Memory is bounded as the module docs say.
async fn read_session(state: &AppState, session: Uuid) -> anyhow::Result<ReadOutcome> {
    use futures_util::TryStreamExt;
    let cfg = &state.config.ledger;
    let mut tx = state.db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    #[allow(clippy::type_complexity)]
    let row: Option<(
        Uuid,
        DateTime<Utc>,
        DateTime<Utc>,
        i32,
        Option<bool>,
        Option<DateTime<Utc>>,
    )> = sqlx::query_as(
        "SELECT s.device_id, s.started_at, s.created_at, s.final_through,
                    (s.meta->>'input_events')::boolean, d.created_at
               FROM sessions s LEFT JOIN devices d ON d.id = s.device_id
              WHERE s.id = $1",
    )
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((device, started_at, created_at, final_through, logs_input, enrolled_at)) = row else {
        return Ok(ReadOutcome::Gone);
    };
    let head: Option<(i64, bool)> = sqlx::query_as(
        "SELECT assessments, deleted_at IS NOT NULL FROM ledger_sessions WHERE session_id = $1",
    )
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    if head.is_some_and(|h| h.1) {
        return Ok(ReadOutcome::Gone);
    }
    let seen = head.map_or(0, |h| h.0);

    // One small row per segment, streamed.
    let mut light: Vec<Light> = Vec::new();
    {
        #[allow(clippy::type_complexity)]
        let mut rows = sqlx::query_as::<
            _,
            (
                i32,
                i64,
                i64,
                Option<DateTime<Utc>>,
                Option<String>,
                bool,
                Option<Uuid>,
                Option<i32>,
            ),
        >(
            "SELECT g.idx, g.start_hns, g.duration_hns, g.uploaded_at, g.events_status,
                    f.idx IS NOT NULL, r.session_id, r.idx
               FROM segments g
               LEFT JOIN segment_facts f
                      ON f.session_id = g.session_id AND f.idx = g.idx
                     AND f.upload_id = g.upload_id
               LEFT JOIN LATERAL (
                    SELECT o.session_id, o.idx FROM segments o
                     WHERE o.sha256 = g.sha256 AND o.state = 'verified'
                       AND (o.uploaded_at, o.session_id, o.idx)
                         < (g.uploaded_at, g.session_id, g.idx)
                     ORDER BY o.uploaded_at, o.session_id, o.idx LIMIT 1) r ON true
              WHERE g.session_id = $1 AND g.state = 'verified' AND g.idx < $2
                AND g.start_hns IS NOT NULL AND g.duration_hns IS NOT NULL
              ORDER BY g.idx",
        )
        .bind(session)
        .bind(final_through)
        .fetch(&mut *tx);
        while let Some((idx, start, dur, uploaded_at, status, has_facts, r_session, r_idx)) =
            rows.try_next().await?
        {
            if !has_facts {
                // A segment became final after the facts pass: next visit.
                return Ok(ReadOutcome::Later);
            }
            light.push(Light {
                idx,
                start,
                dur,
                uploaded_at,
                status: status_of(status.as_deref()),
                replay_of: r_session.zip(r_idx),
            });
        }
    }
    let pending_hns: i64 = sqlx::query_scalar(
        "SELECT COALESCE(sum(COALESCE(duration_hns, (info->>'duration_hns')::bigint, 0)), 0)::bigint
           FROM segments
          WHERE session_id = $1
            AND (state IN ('pending', 'uploaded') OR (state = 'verified' AND idx >= $2))",
    )
    .bind(session)
    .bind(final_through)
    .fetch_one(&mut *tx)
    .await?;

    // The same stance as the upload path: a stored document that cannot
    // be read holds the assessment up, it does not count as "nothing
    // set". The session stays queued and is tried again.
    let (default, own) = crate::remote_config::load_stored(&mut *tx, device).await?;
    anyhow::ensure!(
        !default.as_ref().is_some_and(|d| d.unreadable)
            && !own.as_ref().is_some_and(|o| o.unreadable),
        "a configuration document stored for device {device} cannot be read; \
         session {session} is not assessed until it is stored again"
    );
    let injected_exempt = own.is_some_and(|o| o.config.injected_input_exempt == Some(true));
    let mut ctx = Ctx {
        started_at,
        logs_input: logs_input.unwrap_or(true),
        earlier: Vec::new(),
        apps: policy_at(&mut tx, device, created_at).await?,
        enrolled_at,
        injected_exempt,
    };
    // The session's own wall-clock span decides which other sessions of
    // the device can overlap it.
    let from = light.iter().map(|g| g.start).min();
    let to = light
        .iter()
        .map(|g| g.start.saturating_add(g.dur.max(0)))
        .max();
    if let (Some(from), Some(to)) = (from, to) {
        let micros = |hns: i64| started_at + chrono::Duration::microseconds(hns / 10);
        let rows: Vec<(Uuid, DateTime<Utc>, DateTime<Utc>)> = sqlx::query_as(
            "SELECT l.session_id, l.wall_start, l.wall_end
               FROM ledger_sessions l JOIN sessions o ON o.id = l.session_id
              WHERE l.device_id = $1 AND l.session_id <> $2 AND l.deleted_at IS NULL
                AND l.wall_start IS NOT NULL AND l.wall_end IS NOT NULL
                AND (o.created_at, o.id) < ($3, $2)
                AND l.wall_end > $4 AND l.wall_start < $5
              ORDER BY l.wall_start LIMIT 1000",
        )
        .bind(device)
        .bind(session)
        .bind(created_at)
        .bind(micros(from))
        .bind(micros(to))
        .fetch_all(&mut *tx)
        .await?;
        ctx.earlier = rows
            .into_iter()
            .map(|(session, wall_start, wall_end)| Earlier {
                session,
                wall_start,
                wall_end,
            })
            .collect();
    }

    // The rules take the segments in order of start. Facts are read a
    // chunk at a time and dropped once the rules have seen them.
    light.sort_by_key(|g| (g.start, g.idx));
    let segments = light.len();
    let mut assessor = Assessor::new(ctx, &cfg.rules);
    for chunk in light.chunks(FACTS_CHUNK) {
        let ids: Vec<i32> = chunk.iter().map(|g| g.idx).collect();
        let rows: Vec<(i32, String)> = sqlx::query_as(
            "SELECT idx, facts::text FROM segment_facts
              WHERE session_id = $1 AND idx = ANY($2)",
        )
        .bind(session)
        .bind(&ids)
        .fetch_all(&mut *tx)
        .await?;
        let bytes: usize = rows.iter().map(|r| r.1.len()).sum();
        state.metrics.ledger_chunk(bytes);
        let chunk = chunk.to_vec();
        // Parsing and the rules are plain computation: off the runtime.
        assessor = tokio::task::spawn_blocking(move || {
            let mut by_idx: std::collections::HashMap<i32, String> = rows.into_iter().collect();
            for g in chunk {
                let facts = by_idx
                    .remove(&g.idx)
                    .and_then(|text| serde_json::from_str::<Facts>(&text).ok())
                    .unwrap_or_else(|| Facts::not_measured("unreadable_facts"));
                assessor.push(&SegIn {
                    idx: g.idx,
                    start: g.start,
                    dur: g.dur,
                    uploaded_at: g.uploaded_at,
                    events_status: Some(g.status.to_owned()),
                    facts,
                    replay_of: g.replay_of,
                });
            }
            assessor
        })
        .await?;
        state.metrics.ledger_spans_held(assessor.spans_held());
    }
    drop(light);
    let assessment = tokio::task::spawn_blocking(move || assessor.finish()).await?;
    tx.commit().await?;
    Ok(ReadOutcome::Read(Box::new(Read {
        device,
        started_at,
        created_at,
        final_through,
        seen,
        pending_hns,
        segments,
        injected_exempt,
        assessment,
    })))
}

/// Assess one session now: read what is missing, apply the rules, and
/// append an entry if the result changed.
pub async fn assess_session(state: &AppState, session: Uuid) -> anyhow::Result<Outcome> {
    assess(state, session, false).await
}

/// The last assessment of a session that is about to be deleted:
/// whatever is final is read and assessed now, however recently the
/// session was looked at. Returns when there is nothing left to do.
/// How many rounds [`assess_finally`] takes before it gives up. A round
/// ends early when a batch of facts was computed or when the session
/// changed under the read, so a long session takes many; a session that
/// never settles must still not hold its caller for ever.
const FINAL_ROUNDS: usize = 4096;

pub async fn assess_finally(state: &AppState, session: Uuid) -> anyhow::Result<Outcome> {
    for _ in 0..FINAL_ROUNDS {
        match assess(state, session, true).await? {
            Outcome::Later(_) => continue,
            done => return Ok(done),
        }
    }
    anyhow::bail!("the assessment of session {session} did not settle in {FINAL_ROUNDS} rounds")
}

enum Step {
    Done(Outcome),
    /// Another assessment of the session committed between this one's
    /// read and its write.
    Raced,
}

/// How often an assessment that lost a race reads again at once. Each
/// loss means another assessment of the same session committed, so this
/// is reached only when several keep at one session; the queue then
/// brings it back.
const RACE_ROUNDS: usize = 8;

async fn assess(state: &AppState, session: Uuid, now: bool) -> anyhow::Result<Outcome> {
    for _ in 0..RACE_ROUNDS {
        if let Step::Done(o) = assess_once(state, session, now).await? {
            return Ok(o);
        }
    }
    Ok(Outcome::Later(Duration::ZERO))
}

async fn assess_once(state: &AppState, session: Uuid, now: bool) -> anyhow::Result<Step> {
    let cfg = &state.config.ledger;
    // Too soon after the last look at a session that is still growing?
    let recent: Option<(String, Option<f64>)> = sqlx::query_as(
        "SELECT s.state, EXTRACT(EPOCH FROM now() - l.assessed_at)::float8
           FROM sessions s LEFT JOIN ledger_sessions l ON l.session_id = s.id
          WHERE s.id = $1",
    )
    .bind(session)
    .fetch_optional(&state.db)
    .await?;
    if let Some((s, Some(age))) = &recent {
        let wait = cfg.assess_interval.as_secs_f64() - age;
        if s == "recording" && wait > 0.0 && !now {
            return Ok(Step::Done(Outcome::Later(Duration::from_secs_f64(wait))));
        }
    }
    if recent.is_some() && compute_facts(state, session).await? {
        return Ok(Step::Done(Outcome::Later(Duration::ZERO)));
    }
    let r = match read_session(state, session).await? {
        ReadOutcome::Read(r) => *r,
        ReadOutcome::Later => return Ok(Step::Raced),
        ReadOutcome::Gone => return Ok(Step::Done(Outcome::Gone)),
    };
    let a = &r.assessment;
    let base_key = cfg.rules.key();
    let key = if r.injected_exempt {
        format!("{base_key}{EXEMPT_SUFFIX}")
    } else {
        base_key
    };

    // The write: short, under the session's lock.
    let mut tx = state.db.begin().await?;
    if !crate::watermark::lock_session(&mut tx, session).await? {
        return Ok(Step::Done(Outcome::Gone));
    }
    sqlx::query(
        "INSERT INTO ledger_sessions (session_id, device_id, started_at) VALUES ($1, $2, $3)
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(session)
    .bind(r.device)
    .bind(r.started_at)
    .execute(&mut *tx)
    .await?;
    #[allow(clippy::type_complexity)]
    let (h_accepted, h_rejected, h_adjusted, h_entries, h_deleted, h_wall, h_assessments): (
        i64,
        serde_json::Value,
        i64,
        i32,
        bool,
        Option<DateTime<Utc>>,
        i64,
    ) = sqlx::query_as(
        "SELECT accepted_hns, rejected, adjusted_hns, entries, deleted_at IS NOT NULL, wall_end,
                assessments
           FROM ledger_sessions WHERE session_id = $1 FOR UPDATE",
    )
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;
    if h_deleted {
        return Ok(Step::Done(Outcome::Gone));
    }
    if h_assessments != r.seen {
        // Someone assessed the session after this one read it. What was
        // read may be older than what they wrote: read again.
        return Ok(Step::Raced);
    }
    let before = rejected_map(&h_rejected);
    let changed = h_accepted != a.accepted_hns || before != a.rejected;
    sqlx::query(
        "UPDATE ledger_sessions
            SET accepted_hns = $2, rejected = $3, rejected_hns = $4, pending_hns = $5,
                assessed_through = $6, rule_key = $7, signals = $8,
                wall_start = $9, wall_end = $10, entries = entries + $11,
                started_at = $12, assessments = assessments + 1,
                assessed_at = now(), updated_at = now()
          WHERE session_id = $1",
    )
    .bind(session)
    .bind(a.accepted_hns)
    .bind(rejected_json(&a.rejected))
    .bind(a.rejected_hns())
    .bind(r.pending_hns)
    .bind(r.final_through)
    .bind(&key)
    .bind(sqlx::types::Json(&a.signals))
    .bind(a.wall_start)
    .bind(a.wall_end)
    .bind(i32::from(changed))
    .bind(r.started_at)
    .execute(&mut *tx)
    .await?;
    if a.wall_end != h_wall {
        // Sessions of the device registered later may overlap what this
        // one covers now.
        if let (Some(from), Some(to)) = (a.wall_start, a.wall_end) {
            sqlx::query(
                "INSERT INTO ledger_dirty (session_id)
                 SELECT o.id FROM sessions o
                  WHERE o.device_id = $1 AND (o.created_at, o.id) > ($2, $3)
                    AND o.started_at < $5 AND o.started_at > $4 - interval '7 days'
                  ORDER BY o.id LIMIT 500
                 ON CONFLICT (session_id) DO UPDATE SET seq = ledger_dirty.seq + 1",
            )
            .bind(r.device)
            .bind(r.created_at)
            .bind(session)
            .bind(from)
            .bind(to)
            .execute(&mut *tx)
            .await?;
        }
    }
    if changed {
        // Last before the commit: the entry is stamped under a lock that
        // every other append waits for (migration 0008).
        sqlx::query(
            "INSERT INTO ledger_entries
                    (session_id, device_id, seq, kind, rule_version, rule_key,
                     accepted_delta_hns, rejected_delta, accepted_hns, rejected,
                     adjusted_hns, assessed_through, detail)
             VALUES ($1, $2, $3, 'assessment', $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(session)
        .bind(r.device)
        .bind(h_entries + 1)
        .bind(RULE_VERSION)
        .bind(&key)
        .bind(a.accepted_hns - h_accepted)
        .bind(rejected_json(&rejected_delta(&before, &a.rejected)))
        .bind(a.accepted_hns)
        .bind(rejected_json(&a.rejected))
        .bind(h_adjusted)
        .bind(r.final_through)
        .bind(
            serde_json::json!({"rules": cfg.rules, "segments": r.segments,
                                 "injected_exempt": r.injected_exempt}),
        )
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    state.metrics.ledger_assessed(changed);
    Ok(Step::Done(if changed {
        Outcome::Entry
    } else {
        Outcome::Unchanged
    }))
}

async fn release(db: &sqlx::PgPool, c: &Claim, outcome: Option<Outcome>) -> sqlx::Result<()> {
    let later = match outcome {
        Some(Outcome::Later(d)) => Some(d),
        // A failed visit is tried again after a while.
        None => Some(Duration::from_secs(30)),
        _ => None,
    };
    if later.is_none() {
        let gone = sqlx::query(
            "DELETE FROM ledger_dirty WHERE session_id = $1 AND lease_token = $2 AND seq = $3",
        )
        .bind(c.session)
        .bind(c.token)
        .bind(c.seq)
        .execute(db)
        .await?;
        if gone.rows_affected() == 1 {
            return Ok(());
        }
    }
    // Marked again while it was being assessed, or to be visited later.
    sqlx::query(
        "UPDATE ledger_dirty
            SET lease_until = NULL, lease_token = NULL,
                not_before = now() + make_interval(secs => $3)
          WHERE session_id = $1 AND lease_token = $2",
    )
    .bind(c.session)
    .bind(c.token)
    .bind(later.unwrap_or(Duration::ZERO).as_secs_f64())
    .execute(db)
    .await?;
    Ok(())
}

/// Take one due session from the queue and assess it. `false`: nothing
/// was due.
pub async fn run_one(state: &AppState) -> anyhow::Result<bool> {
    let Some(c) = claim(&state.db).await? else {
        return Ok(false);
    };
    let result = assess_session(state, c.session).await;
    release(&state.db, &c, result.as_ref().ok().copied()).await?;
    if let Err(e) = result {
        tracing::warn!(session = %c.session, error = %format!("{e:#}"), "ledger assessment failed; it is tried again");
    }
    Ok(true)
}

/// Assess until nothing is due. Returns how many visits it took.
pub async fn run_until_idle(state: &AppState) -> anyhow::Result<u64> {
    let mut n = 0;
    while run_one(state).await? {
        n += 1;
    }
    Ok(n)
}

/// The worker: assess whatever is due, look again every [`POLL`], and
/// queue unassessed sessions every [`SWEEP_EVERY`].
pub fn spawn(state: &AppState, shutdown: CancellationToken) -> Option<JoinHandle<()>> {
    if !state.config.ledger.worker {
        return None;
    }
    let state = state.clone();
    Some(crate::supervised(
        "ledger worker",
        shutdown,
        POLL,
        move |shutdown| work_loop(state.clone(), shutdown),
    ))
}

async fn work_loop(state: AppState, shutdown: CancellationToken) {
    let mut swept: Option<tokio::time::Instant> = None;
    loop {
        if shutdown.is_cancelled() {
            return;
        }
        if swept.is_none_or(|t| t.elapsed() >= SWEEP_EVERY) {
            if let Err(e) = sweep(&state).await {
                tracing::warn!(error = %e, "ledger sweep failed");
            }
            swept = Some(tokio::time::Instant::now());
        }
        match run_one(&state).await {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => tracing::warn!(error = %format!("{e:#}"), "ledger worker"),
        }
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = tokio::time::sleep(POLL) => {}
        }
    }
}

/// A manual adjustment, already checked by the API layer.
pub struct Adjustment {
    pub delta_hns: i64,
    pub actor: String,
    pub reason: String,
    pub idempotency_key: String,
}

/// Why an adjustment was not made.
#[derive(Debug)]
pub enum AdjustError {
    NoLedger,
    /// The session was deleted and its final assessment counted
    /// everything that was final: the ledger is closed.
    Closed,
    /// The session would end up with less than no accepted time.
    BelowZero {
        payable_hns: i64,
    },
    /// The key names an earlier adjustment of this session that is not
    /// this one.
    KeyReused {
        entry_id: i64,
    },
    Db(sqlx::Error),
}

impl From<sqlx::Error> for AdjustError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// Append an adjustment entry. Returns the entry's id and whether it
/// was already there: the same key with the same change, sent again,
/// is the adjustment made the first time.
///
/// The bound (a session is not adjusted below zero) is checked against
/// what the session counts for now. A later assessment that accepts
/// less can still leave the session below zero; such sessions are
/// listed (`below_zero`) and counted in the metrics rather than hidden.
///
/// A deleted session's ledger is closed, with one exception: when its
/// final assessment did not count everything that was final (it failed,
/// it could not catch up with a device that kept uploading, or it was
/// not run), the time it missed can only be put right by hand. Such a
/// session takes adjustments, and each says so in its `detail`.
pub async fn adjust(
    db: &sqlx::PgPool,
    session: Uuid,
    adj: &Adjustment,
) -> Result<(i64, bool), AdjustError> {
    let mut tx = db.begin().await?;
    #[allow(clippy::type_complexity)]
    let head: Option<(Uuid, i64, serde_json::Value, i64, i32, i32, String, bool)> = sqlx::query_as(
        "SELECT device_id, accepted_hns, rejected, adjusted_hns, entries, assessed_through,
                rule_key, deleted_at IS NOT NULL
           FROM ledger_sessions WHERE session_id = $1 FOR UPDATE",
    )
    .bind(session)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((device, accepted, rejected, adjusted, entries, through, key, deleted)) = head else {
        return Err(AdjustError::NoLedger);
    };
    // Under the row lock: two requests with one key are one after the
    // other, and the second finds the first.
    #[allow(clippy::type_complexity)]
    let earlier: Option<(i64, i64, String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT id, accepted_delta_hns, kind, actor, reason FROM ledger_entries
          WHERE session_id = $1 AND idempotency_key = $2",
    )
    .bind(session)
    .bind(&adj.idempotency_key)
    .fetch_optional(&mut *tx)
    .await?;
    if let Some((entry_id, delta, kind, actor, reason)) = earlier {
        // The same adjustment: the same amount, by the same name, for the
        // same reason. Anything else under the key is another one.
        let same = kind == "adjustment"
            && delta == adj.delta_hns
            && actor.as_deref() == Some(adj.actor.as_str())
            && reason.as_deref() == Some(adj.reason.as_str());
        return if same {
            Ok((entry_id, true))
        } else {
            Err(AdjustError::KeyReused { entry_id })
        };
    }
    let mut detail = serde_json::json!({});
    if deleted {
        let missed: Option<(Option<String>, Option<i64>)> = sqlx::query_as(
            "SELECT detail->>'final_assessment', (detail->>'final_segments_not_assessed')::bigint
               FROM ledger_entries
              WHERE session_id = $1 AND kind = 'deletion'
              ORDER BY seq DESC LIMIT 1",
        )
        .bind(session)
        .fetch_optional(&mut *tx)
        .await?;
        // No deletion entry at all (every deletion writes one, so this
        // is not expected): nothing says how the ledger was closed, and
        // it stays closed.
        let Some((final_assessment, not_assessed)) = missed else {
            return Err(AdjustError::Closed);
        };
        // An entry that names no outcome was written before deletions
        // assessed what was final first: none was run.
        let final_assessment = final_assessment.unwrap_or_else(|| "not_run".into());
        if final_assessment == "done" && not_assessed.unwrap_or(0) <= 0 {
            return Err(AdjustError::Closed);
        }
        detail = serde_json::json!({
            "after_deletion": true,
            "final_assessment": final_assessment,
            "final_segments_not_assessed": not_assessed,
        });
    }
    if accepted + adjusted + adj.delta_hns < 0 {
        return Err(AdjustError::BelowZero {
            payable_hns: accepted + adjusted,
        });
    }
    sqlx::query(
        "UPDATE ledger_sessions
            SET adjusted_hns = adjusted_hns + $2, entries = entries + 1, updated_at = now()
          WHERE session_id = $1",
    )
    .bind(session)
    .bind(adj.delta_hns)
    .execute(&mut *tx)
    .await?;
    // Last before the commit (see `assess`).
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO ledger_entries
                (session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, rejected, adjusted_hns,
                 assessed_through, actor, reason, idempotency_key, detail)
         VALUES ($1, $2, $3, 'adjustment', $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
         RETURNING id",
    )
    .bind(session)
    .bind(device)
    .bind(entries + 1)
    .bind(RULE_VERSION)
    .bind(key)
    .bind(adj.delta_hns)
    .bind(accepted)
    .bind(rejected)
    .bind(adjusted + adj.delta_hns)
    .bind(through)
    .bind(&adj.actor)
    .bind(&adj.reason)
    .bind(&adj.idempotency_key)
    .bind(detail)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok((id, false))
}
