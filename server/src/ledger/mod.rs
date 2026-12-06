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
//! on it: an assessment locks the session row, compares with the stored
//! result and appends only a difference, so running it twice, or
//! starting over after a crash, adds nothing.

pub mod facts;
pub mod intervals;
pub mod rules;

use crate::remote_config::{AppPolicy, ConfigDoc};
use crate::storage::verified_events_key;
use crate::verify::EVENTS_SCAN_BYTES;
use crate::AppState;
use chrono::{DateTime, Utc};
use facts::{Facts, FACTS_VERSION};
use rules::{Assessment, Earlier, Rules, SegIn, SessionIn, RULE_VERSION};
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

/// Queue sessions that have no ledger row yet or whose row was written
/// under other rules or thresholds. Returns how many.
pub async fn sweep(state: &AppState) -> sqlx::Result<u64> {
    let key = state.config.ledger.rules.key();
    let done = sqlx::query(
        "INSERT INTO ledger_dirty (session_id)
         SELECT s.id FROM sessions s
           LEFT JOIN ledger_sessions l ON l.session_id = s.id
          WHERE (l.session_id IS NULL OR (l.rule_key <> $1 AND l.deleted_at IS NULL))
            AND NOT EXISTS (SELECT 1 FROM ledger_dirty d WHERE d.session_id = s.id)
          LIMIT $2
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(key)
    .bind(SWEEP_BATCH)
    .execute(&state.db)
    .await?;
    Ok(done.rows_affected())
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

/// Read the events files of final segments that have no facts yet.
/// Returns whether more are waiting.
async fn compute_facts(state: &AppState, session: Uuid) -> anyhow::Result<bool> {
    #[allow(clippy::type_complexity)]
    let rows: Vec<(i32, String, i64, i64, Option<i64>, bool)> = sqlx::query_as(
        "SELECT g.idx, g.upload_id, g.start_hns, g.duration_hns, g.events_size,
                g.events_expired_at IS NOT NULL
           FROM segments g
           JOIN sessions s ON s.id = g.session_id
           LEFT JOIN segment_facts f ON f.session_id = g.session_id AND f.idx = g.idx
          WHERE g.session_id = $1 AND g.state = 'verified' AND g.idx < s.final_through
            AND g.upload_id IS NOT NULL AND g.start_hns IS NOT NULL
            AND g.duration_hns IS NOT NULL
            AND (f.idx IS NULL OR f.upload_id <> g.upload_id OR f.facts_version <> $2)
          ORDER BY g.idx LIMIT $3",
    )
    .bind(session)
    .bind(FACTS_VERSION)
    .bind(FACTS_BATCH + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > FACTS_BATCH;
    let mut done: Vec<i32> = Vec::new();
    for (idx, upload_id, start, dur, events_size, expired) in
        rows.into_iter().take(FACTS_BATCH as usize)
    {
        let size = events_size.unwrap_or(0).max(0) as u64;
        let f = if expired {
            Facts::not_measured("expired")
        } else if size == 0 {
            facts::from_events(b"", start, dur)
        } else if size > EVENTS_SCAN_BYTES {
            Facts::not_measured("too_large")
        } else {
            let key = verified_events_key(SessionId(session), idx as u32, &upload_id);
            match state.storage.get_bytes(&key).await? {
                Some(data) => {
                    tokio::task::spawn_blocking(move || facts::from_events(&data, start, dur))
                        .await?
                }
                None => Facts::not_measured("missing"),
            }
        };
        // Only for the upload that was read: a segment uploaded again in
        // the meantime gets its facts on the next visit. A session
        // deleted in the meantime has no row to select from.
        sqlx::query(
            "INSERT INTO segment_facts (session_id, idx, upload_id, facts_version, facts)
             SELECT g.session_id, g.idx, g.upload_id, $4, $5 FROM segments g
              WHERE g.session_id = $1 AND g.idx = $2 AND g.upload_id = $3
             ON CONFLICT (session_id, idx) DO UPDATE
                SET upload_id = EXCLUDED.upload_id, facts_version = EXCLUDED.facts_version,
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
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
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
    .fetch_all(&mut **tx)
    .await?;
    let apps = |scope: &str| {
        rows.iter()
            .find(|(s, _)| s == scope)
            .and_then(|(_, doc)| serde_json::from_value::<ConfigDoc>(doc.clone()).ok())
            .and_then(|doc| doc.apps)
    };
    Ok(apps(&device.to_string())
        .or_else(|| apps("default"))
        .unwrap_or_default())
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

/// Assess one session now: read what is missing, apply the rules, and
/// append an entry if the result changed.
pub async fn assess_session(state: &AppState, session: Uuid) -> anyhow::Result<Outcome> {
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
        if s == "recording" && wait > 0.0 {
            return Ok(Outcome::Later(Duration::from_secs_f64(wait)));
        }
    }
    if recent.is_some() && compute_facts(state, session).await? {
        return Ok(Outcome::Later(Duration::ZERO));
    }

    let mut tx = state.db.begin().await?;
    if !crate::watermark::lock_session(&mut tx, session).await? {
        return Ok(Outcome::Gone);
    }
    #[allow(clippy::type_complexity)]
    let (device, started_at, created_at, final_through, logs_input): (
        Uuid,
        DateTime<Utc>,
        DateTime<Utc>,
        i32,
        Option<bool>,
    ) = sqlx::query_as(
        "SELECT device_id, started_at, created_at, final_through,
                (meta->>'input_events')::boolean
           FROM sessions WHERE id = $1",
    )
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;

    #[allow(clippy::type_complexity)]
    let rows: Vec<(
        i32,
        i64,
        i64,
        Option<DateTime<Utc>>,
        Option<String>,
        Option<sqlx::types::Json<Facts>>,
        Option<Uuid>,
        Option<i32>,
    )> = sqlx::query_as(
        "SELECT g.idx, g.start_hns, g.duration_hns, g.uploaded_at, g.events_status, f.facts,
                r.session_id, r.idx
           FROM segments g
           LEFT JOIN segment_facts f
                  ON f.session_id = g.session_id AND f.idx = g.idx
                 AND f.upload_id = g.upload_id AND f.facts_version = $3
           LEFT JOIN LATERAL (
                SELECT o.session_id, o.idx FROM segments o
                 WHERE o.sha256 = g.sha256 AND o.state = 'verified'
                   AND (o.uploaded_at, o.session_id, o.idx) < (g.uploaded_at, g.session_id, g.idx)
                 ORDER BY o.uploaded_at, o.session_id, o.idx LIMIT 1) r ON true
          WHERE g.session_id = $1 AND g.state = 'verified' AND g.idx < $2
            AND g.start_hns IS NOT NULL AND g.duration_hns IS NOT NULL
          ORDER BY g.idx",
    )
    .bind(session)
    .bind(final_through)
    .bind(FACTS_VERSION)
    .fetch_all(&mut *tx)
    .await?;
    let mut segs = Vec::with_capacity(rows.len());
    for (idx, start, dur, uploaded_at, events_status, f, r_session, r_idx) in rows {
        let Some(f) = f else {
            // A segment became final after the facts pass: next visit.
            return Ok(Outcome::Later(Duration::ZERO));
        };
        segs.push(SegIn {
            idx,
            start,
            dur,
            uploaded_at,
            events_status,
            facts: f.0,
            replay_of: r_session.zip(r_idx),
        });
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

    let mut input = SessionIn {
        started_at,
        logs_input: logs_input.unwrap_or(true),
        segs,
        earlier: Vec::new(),
        apps: policy_at(&mut tx, device, created_at).await?,
    };
    // The session's own wall-clock span decides which other sessions of
    // the device can overlap it.
    if let Some((a, b)) = rules::wall_span(started_at, &input.segs) {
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
        .bind(a)
        .bind(b)
        .fetch_all(&mut *tx)
        .await?;
        input.earlier = rows
            .into_iter()
            .map(|(session, wall_start, wall_end)| Earlier {
                session,
                wall_start,
                wall_end,
            })
            .collect();
    }
    let a: Assessment = rules::assess(&input, &cfg.rules);
    let key = cfg.rules.key();

    sqlx::query(
        "INSERT INTO ledger_sessions (session_id, device_id, started_at) VALUES ($1, $2, $3)
         ON CONFLICT (session_id) DO NOTHING",
    )
    .bind(session)
    .bind(device)
    .bind(started_at)
    .execute(&mut *tx)
    .await?;
    #[allow(clippy::type_complexity)]
    let (h_accepted, h_rejected, h_adjusted, h_entries, h_deleted, h_wall): (
        i64,
        serde_json::Value,
        i64,
        i32,
        bool,
        Option<DateTime<Utc>>,
    ) = sqlx::query_as(
        "SELECT accepted_hns, rejected, adjusted_hns, entries, deleted_at IS NOT NULL, wall_end
           FROM ledger_sessions WHERE session_id = $1 FOR UPDATE",
    )
    .bind(session)
    .fetch_one(&mut *tx)
    .await?;
    if h_deleted {
        return Ok(Outcome::Gone);
    }
    let before = rejected_map(&h_rejected);
    let changed = h_accepted != a.accepted_hns || before != a.rejected;
    if changed {
        sqlx::query(
            "INSERT INTO ledger_entries
                    (session_id, device_id, seq, kind, rule_version, rule_key,
                     accepted_delta_hns, rejected_delta, accepted_hns, rejected,
                     adjusted_hns, assessed_through, detail)
             VALUES ($1, $2, $3, 'assessment', $4, $5, $6, $7, $8, $9, $10, $11, $12)",
        )
        .bind(session)
        .bind(device)
        .bind(h_entries + 1)
        .bind(RULE_VERSION)
        .bind(&key)
        .bind(a.accepted_hns - h_accepted)
        .bind(rejected_json(&rejected_delta(&before, &a.rejected)))
        .bind(a.accepted_hns)
        .bind(rejected_json(&a.rejected))
        .bind(h_adjusted)
        .bind(final_through)
        .bind(serde_json::json!({"rules": cfg.rules, "segments": input.segs.len()}))
        .execute(&mut *tx)
        .await?;
    }
    sqlx::query(
        "UPDATE ledger_sessions
            SET accepted_hns = $2, rejected = $3, rejected_hns = $4, pending_hns = $5,
                assessed_through = $6, rule_key = $7, signals = $8,
                wall_start = $9, wall_end = $10, entries = entries + $11,
                started_at = $12, assessed_at = now(), updated_at = now()
          WHERE session_id = $1",
    )
    .bind(session)
    .bind(a.accepted_hns)
    .bind(rejected_json(&a.rejected))
    .bind(a.rejected_hns())
    .bind(pending_hns)
    .bind(final_through)
    .bind(&key)
    .bind(sqlx::types::Json(&a.signals))
    .bind(a.wall_start)
    .bind(a.wall_end)
    .bind(i32::from(changed))
    .bind(started_at)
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
            .bind(device)
            .bind(created_at)
            .bind(session)
            .bind(from)
            .bind(to)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    state.metrics.ledger_assessed(changed);
    Ok(if changed {
        Outcome::Entry
    } else {
        Outcome::Unchanged
    })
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
    Some(tokio::spawn(async move {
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
    }))
}

/// A manual adjustment, already checked by the API layer.
pub struct Adjustment {
    pub delta_hns: i64,
    pub actor: String,
    pub reason: String,
}

/// Why an adjustment was not made.
#[derive(Debug)]
pub enum AdjustError {
    NoLedger,
    Deleted,
    /// The session would end up with less than no accepted time.
    BelowZero {
        payable_hns: i64,
    },
    Db(sqlx::Error),
}

impl From<sqlx::Error> for AdjustError {
    fn from(e: sqlx::Error) -> Self {
        Self::Db(e)
    }
}

/// Append an adjustment entry. Returns the entry's id.
pub async fn adjust(
    db: &sqlx::PgPool,
    session: Uuid,
    adj: &Adjustment,
) -> Result<i64, AdjustError> {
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
    if deleted {
        return Err(AdjustError::Deleted);
    }
    if accepted + adjusted + adj.delta_hns < 0 {
        return Err(AdjustError::BelowZero {
            payable_hns: accepted + adjusted,
        });
    }
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO ledger_entries
                (session_id, device_id, seq, kind, rule_version, rule_key,
                 accepted_delta_hns, accepted_hns, rejected, adjusted_hns,
                 assessed_through, actor, reason)
         VALUES ($1, $2, $3, 'adjustment', $4, $5, $6, $7, $8, $9, $10, $11, $12)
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
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE ledger_sessions
            SET adjusted_hns = adjusted_hns + $2, entries = entries + 1, updated_at = now()
          WHERE session_id = $1",
    )
    .bind(session)
    .bind(adj.delta_hns)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}
