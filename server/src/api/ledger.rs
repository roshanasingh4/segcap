//! Ledger routes: reading is for the viewer token, adjusting for the
//! admin token. See `docs/ledger.md` and `docs/api.md`.

use super::{Json, Path, Query};
use crate::auth::{AdminAuth, ViewerAuth};
use crate::error::{ApiError, ApiResult};
use crate::ledger::rules::Signal;
use crate::ledger::{self, AdjustError, Adjustment};
use crate::AppState;
use axum::extract::State;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Most rows per page.
pub const MAX_PAGE: i64 = 200;
/// The longest range `GET /v1/ledger/totals` adds up.
pub const MAX_TOTALS_DAYS: i64 = 366;
/// The largest single adjustment, in seconds (31 days).
pub const MAX_ADJUSTMENT_SECS: f64 = 31.0 * 86_400.0;

fn page_limit(limit: Option<i64>) -> ApiResult<i64> {
    match limit {
        None => Ok(50),
        Some(n) if (1..=MAX_PAGE).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::invalid(format!(
            "limit must be between 1 and {MAX_PAGE}"
        ))),
    }
}

fn secs(hns: i64) -> f64 {
    (hns as f64 / 1e4).round() / 1e3
}

fn secs_map(v: &serde_json::Value) -> BTreeMap<String, f64> {
    serde_json::from_value::<BTreeMap<String, i64>>(v.clone())
        .unwrap_or_default()
        .into_iter()
        .map(|(k, hns)| (k, secs(hns)))
        .collect()
}

/// A signal as served: seconds instead of clock units.
#[derive(Debug, Serialize, Deserialize)]
pub struct SignalView {
    pub kind: String,
    /// Whether time was rejected for it; otherwise it is evidence only.
    pub rejects: bool,
    pub seconds: f64,
    /// `[start, end]` in seconds of session time.
    pub spans: Vec<[f64; 2]>,
    pub spans_truncated: bool,
    pub evidence: serde_json::Value,
}

fn signal_views(v: serde_json::Value) -> Vec<SignalView> {
    serde_json::from_value::<Vec<Signal>>(v)
        .unwrap_or_default()
        .into_iter()
        .map(|s| SignalView {
            kind: s.kind,
            rejects: s.rejects,
            seconds: secs(s.hns),
            spans: s.spans.iter().map(|p| [secs(p[0]), secs(p[1])]).collect(),
            spans_truncated: s.spans_truncated,
            evidence: s.evidence,
        })
        .collect()
}

/// Where one session's ledger stands.
#[derive(Debug, Serialize, Deserialize)]
pub struct SessionLedger {
    pub session_id: Uuid,
    pub device_id: Uuid,
    pub started_at: DateTime<Utc>,
    /// Accepted by the rules.
    pub accepted_seconds: f64,
    /// The sum of manual adjustments.
    pub adjusted_seconds: f64,
    /// `accepted_seconds + adjusted_seconds`: what the session counts for.
    pub payable_seconds: f64,
    pub rejected_seconds: f64,
    pub rejected_by_reason: BTreeMap<String, f64>,
    /// Uploaded or declared, not final yet, as of `assessed_at`.
    pub pending_seconds: f64,
    pub rule_key: String,
    pub assessed_through: i32,
    pub assessed_at: Option<DateTime<Utc>>,
    pub entries: i32,
    pub deleted_at: Option<DateTime<Utc>>,
    pub signals: Vec<SignalView>,
}

#[derive(sqlx::FromRow)]
struct HeadRow {
    session_id: Uuid,
    device_id: Uuid,
    started_at: DateTime<Utc>,
    accepted_hns: i64,
    rejected: serde_json::Value,
    rejected_hns: i64,
    pending_hns: i64,
    adjusted_hns: i64,
    assessed_through: i32,
    rule_key: String,
    signals: serde_json::Value,
    entries: i32,
    assessed_at: Option<DateTime<Utc>>,
    deleted_at: Option<DateTime<Utc>>,
}

const HEAD_COLUMNS: &str = "session_id, device_id, started_at, accepted_hns, rejected, \
    rejected_hns, pending_hns, adjusted_hns, assessed_through, rule_key, signals, entries, \
    assessed_at, deleted_at";

fn head(r: HeadRow) -> SessionLedger {
    SessionLedger {
        session_id: r.session_id,
        device_id: r.device_id,
        started_at: r.started_at,
        accepted_seconds: secs(r.accepted_hns),
        adjusted_seconds: secs(r.adjusted_hns),
        payable_seconds: secs(r.accepted_hns + r.adjusted_hns),
        rejected_seconds: secs(r.rejected_hns),
        rejected_by_reason: secs_map(&r.rejected),
        pending_seconds: secs(r.pending_hns),
        rule_key: r.rule_key,
        assessed_through: r.assessed_through,
        assessed_at: r.assessed_at,
        entries: r.entries,
        deleted_at: r.deleted_at,
        signals: signal_views(r.signals),
    }
}

#[derive(Debug, Deserialize)]
pub struct SessionsQuery {
    pub limit: Option<i64>,
    pub device_id: Option<Uuid>,
    /// Sessions started at or after this.
    pub from: Option<DateTime<Utc>>,
    /// Sessions started before this.
    pub to: Option<DateTime<Utc>>,
    /// Only sessions with a signal of this kind.
    pub signal: Option<String>,
    /// `true`: only sessions whose payable time is below zero.
    pub below_zero: Option<bool>,
    /// `next_cursor` of the previous page.
    pub cursor: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionsPage {
    /// Newest first.
    pub sessions: Vec<SessionLedger>,
    pub next_cursor: Option<String>,
}

fn parse_cursor(c: &str) -> ApiResult<(DateTime<Utc>, Uuid)> {
    let bad = || ApiError::invalid("cursor is not one this server issued");
    let (t, id) = c.split_once('_').ok_or_else(bad)?;
    let micros: i64 = t.parse().map_err(|_| bad())?;
    Ok((
        DateTime::from_timestamp_micros(micros).ok_or_else(bad)?,
        id.parse().map_err(|_| bad())?,
    ))
}

/// `GET /v1/ledger/sessions`: sessions with their ledger, newest first.
pub async fn sessions(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<SessionsQuery>,
) -> ApiResult<Json<SessionsPage>> {
    let limit = page_limit(q.limit)?;
    let cursor = q.cursor.as_deref().map(parse_cursor).transpose()?;
    if let Some(kind) = &q.signal {
        if !ledger::rules::SIGNAL_KINDS.contains(&kind.as_str()) {
            return Err(ApiError::invalid("signal is not a kind this server knows"));
        }
    }
    let rows: Vec<HeadRow> = sqlx::query_as(&format!(
        "SELECT {HEAD_COLUMNS} FROM ledger_sessions
          WHERE ($1::UUID IS NULL OR device_id = $1)
            AND ($2::TIMESTAMPTZ IS NULL OR started_at >= $2)
            AND ($3::TIMESTAMPTZ IS NULL OR started_at < $3)
            AND ($4::TIMESTAMPTZ IS NULL OR (started_at, session_id) < ($4, $5))
            AND ($6::TEXT IS NULL
                 OR signals @> jsonb_build_array(jsonb_build_object('kind', $6::TEXT)))
            AND (NOT $8 OR accepted_hns + adjusted_hns < 0)
          ORDER BY started_at DESC, session_id DESC LIMIT $7"
    ))
    .bind(q.device_id)
    .bind(q.from)
    .bind(q.to)
    .bind(cursor.map(|c| c.0))
    .bind(cursor.map(|c| c.1))
    .bind(&q.signal)
    .bind(limit + 1)
    .bind(q.below_zero.unwrap_or(false))
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    let mut sessions: Vec<SessionLedger> = rows.into_iter().map(head).collect();
    sessions.truncate(limit as usize);
    let next_cursor = more
        .then(|| {
            sessions
                .last()
                .map(|s| format!("{}_{}", s.started_at.timestamp_micros(), s.session_id))
        })
        .flatten();
    Ok(Json(SessionsPage {
        sessions,
        next_cursor,
    }))
}

/// One ledger entry.
#[derive(Debug, Serialize, Deserialize)]
pub struct Entry {
    /// Grows in commit order over the whole ledger: the cursor of
    /// `GET /v1/ledger/entries`.
    pub id: i64,
    pub session_id: Uuid,
    pub device_id: Uuid,
    /// The entry's place in its session's history, from 1.
    pub seq: i32,
    pub created_at: DateTime<Utc>,
    /// `assessment`, `adjustment` or `deletion`.
    pub kind: String,
    pub rule_version: i32,
    pub rule_key: String,
    /// The change this entry makes to the session's payable time.
    pub accepted_delta_seconds: f64,
    pub rejected_delta_by_reason: BTreeMap<String, f64>,
    /// Where the session stands after it.
    pub accepted_seconds: f64,
    pub adjusted_seconds: f64,
    pub rejected_by_reason: BTreeMap<String, f64>,
    pub assessed_through: i32,
    pub actor: Option<String>,
    pub reason: Option<String>,
    /// What else the entry records. A deletion entry says here whether
    /// the final assessment ran and what it could not count.
    pub detail: serde_json::Value,
}

#[derive(sqlx::FromRow)]
struct EntryRow {
    id: i64,
    session_id: Uuid,
    device_id: Uuid,
    seq: i32,
    created_at: DateTime<Utc>,
    kind: String,
    rule_version: i32,
    rule_key: String,
    accepted_delta_hns: i64,
    rejected_delta: serde_json::Value,
    accepted_hns: i64,
    rejected: serde_json::Value,
    adjusted_hns: i64,
    assessed_through: i32,
    actor: Option<String>,
    reason: Option<String>,
    detail: serde_json::Value,
}

const ENTRY_COLUMNS: &str = "id, session_id, device_id, seq, created_at, kind, rule_version, \
    rule_key, accepted_delta_hns, rejected_delta, accepted_hns, rejected, adjusted_hns, \
    assessed_through, actor, reason, detail";

fn entry(r: EntryRow) -> Entry {
    Entry {
        id: r.id,
        session_id: r.session_id,
        device_id: r.device_id,
        seq: r.seq,
        created_at: r.created_at,
        kind: r.kind,
        rule_version: r.rule_version,
        rule_key: r.rule_key,
        accepted_delta_seconds: secs(r.accepted_delta_hns),
        rejected_delta_by_reason: secs_map(&r.rejected_delta),
        accepted_seconds: secs(r.accepted_hns),
        adjusted_seconds: secs(r.adjusted_hns),
        rejected_by_reason: secs_map(&r.rejected),
        assessed_through: r.assessed_through,
        actor: r.actor,
        reason: r.reason,
        detail: r.detail,
    }
}

#[derive(Debug, Deserialize)]
pub struct EntriesQuery {
    pub limit: Option<i64>,
    /// `next_before` of the previous page.
    pub before: Option<i32>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionLedgerDetail {
    #[serde(flatten)]
    pub ledger: SessionLedger,
    /// Newest first.
    pub entry_list: Vec<Entry>,
    pub next_before: Option<i32>,
}

/// `GET /v1/ledger/sessions/{session_id}`: the session's ledger and its
/// entries, newest first.
pub async fn session(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(q): Query<EntriesQuery>,
) -> ApiResult<Json<SessionLedgerDetail>> {
    let limit = page_limit(q.limit)?;
    let row: Option<HeadRow> = sqlx::query_as(&format!(
        "SELECT {HEAD_COLUMNS} FROM ledger_sessions WHERE session_id = $1"
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::not_found(
            "no ledger for this session (not assessed yet, or no such session)",
        ));
    };
    let mut rows: Vec<EntryRow> = sqlx::query_as(&format!(
        "SELECT {ENTRY_COLUMNS} FROM ledger_entries
          WHERE session_id = $1 AND ($2::INT IS NULL OR seq < $2)
          ORDER BY seq DESC LIMIT $3"
    ))
    .bind(id)
    .bind(q.before)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok(Json(SessionLedgerDetail {
        ledger: head(row),
        next_before: more.then(|| rows.last().map(|r| r.seq)).flatten(),
        entry_list: rows.into_iter().map(entry).collect(),
    }))
}

/// One device's sums over its sessions.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceLedger {
    pub device_id: Uuid,
    /// `null` when the device no longer exists.
    pub name: Option<String>,
    pub sessions: i64,
    pub accepted_seconds: f64,
    pub adjusted_seconds: f64,
    pub payable_seconds: f64,
    pub rejected_seconds: f64,
    pub pending_seconds: f64,
    /// Sessions showing at least one signal that rejects time.
    pub sessions_with_rejections: i64,
    /// Sessions whose payable time is below zero.
    pub sessions_below_zero: i64,
}

#[derive(Debug, Deserialize)]
pub struct DevicesQuery {
    pub limit: Option<i64>,
    /// Count sessions started at or after this.
    pub from: Option<DateTime<Utc>>,
    /// Count sessions started before this.
    pub to: Option<DateTime<Utc>>,
    /// `next_after` of the previous page.
    pub after: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DevicesPage {
    /// By device id.
    pub devices: Vec<DeviceLedger>,
    pub next_after: Option<Uuid>,
}

type DeviceRow = (Uuid, Option<String>, i64, i64, i64, i64, i64, i64, i64);

fn device(r: DeviceRow) -> DeviceLedger {
    let (device_id, name, sessions, accepted, adjusted, rejected, pending, flagged, below) = r;
    DeviceLedger {
        device_id,
        name,
        sessions,
        accepted_seconds: secs(accepted),
        adjusted_seconds: secs(adjusted),
        payable_seconds: secs(accepted + adjusted),
        rejected_seconds: secs(rejected),
        pending_seconds: secs(pending),
        sessions_with_rejections: flagged,
        sessions_below_zero: below,
    }
}

const DEVICE_SUMS: &str = "l.device_id, max(d.name), count(*),
    COALESCE(sum(l.accepted_hns), 0)::bigint, COALESCE(sum(l.adjusted_hns), 0)::bigint,
    COALESCE(sum(l.rejected_hns), 0)::bigint,
    COALESCE(sum(l.pending_hns) FILTER (WHERE l.deleted_at IS NULL), 0)::bigint,
    count(*) FILTER (WHERE l.rejected_hns > 0),
    count(*) FILTER (WHERE l.accepted_hns + l.adjusted_hns < 0)";

/// `GET /v1/ledger/devices`: every device with a ledger, summed over
/// its sessions (optionally those started in a range).
pub async fn devices(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<DevicesQuery>,
) -> ApiResult<Json<DevicesPage>> {
    let limit = page_limit(q.limit)?;
    let rows: Vec<DeviceRow> = sqlx::query_as(&format!(
        "SELECT {DEVICE_SUMS}
           FROM ledger_sessions l LEFT JOIN devices d ON d.id = l.device_id
          WHERE ($1::UUID IS NULL OR l.device_id > $1)
            AND ($2::TIMESTAMPTZ IS NULL OR l.started_at >= $2)
            AND ($3::TIMESTAMPTZ IS NULL OR l.started_at < $3)
          GROUP BY l.device_id ORDER BY l.device_id LIMIT $4"
    ))
    .bind(q.after)
    .bind(q.from)
    .bind(q.to)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    let mut devices: Vec<DeviceLedger> = rows.into_iter().map(device).collect();
    devices.truncate(limit as usize);
    Ok(Json(DevicesPage {
        next_after: more.then(|| devices.last().map(|d| d.device_id)).flatten(),
        devices,
    }))
}

/// A signal summed over a device's sessions.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceSignal {
    pub kind: String,
    pub rejects: bool,
    pub sessions: i64,
    pub seconds: f64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceLedgerDetail {
    #[serde(flatten)]
    pub ledger: DeviceLedger,
    pub rejected_by_reason: BTreeMap<String, f64>,
    pub signals: Vec<DeviceSignal>,
    /// Evidence only: sessions whose start time is before the device
    /// enrolled. `null` when the device no longer exists.
    pub sessions_started_before_enrollment: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct RangeQuery {
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
}

/// `GET /v1/ledger/devices/{device_id}`: one device's sums and signals.
pub async fn device_detail(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Query(q): Query<RangeQuery>,
) -> ApiResult<Json<DeviceLedgerDetail>> {
    const RANGE: &str = "l.device_id = $1
        AND ($2::TIMESTAMPTZ IS NULL OR l.started_at >= $2)
        AND ($3::TIMESTAMPTZ IS NULL OR l.started_at < $3)";
    let row: Option<DeviceRow> = sqlx::query_as(&format!(
        "SELECT {DEVICE_SUMS}
           FROM ledger_sessions l LEFT JOIN devices d ON d.id = l.device_id
          WHERE {RANGE} GROUP BY l.device_id"
    ))
    .bind(id)
    .bind(q.from)
    .bind(q.to)
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::not_found("no ledger for this device"));
    };
    let by_reason: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT r.key, sum(r.value::bigint)::bigint
           FROM ledger_sessions l, jsonb_each_text(l.rejected) r
          WHERE {RANGE} GROUP BY r.key ORDER BY r.key"
    ))
    .bind(id)
    .bind(q.from)
    .bind(q.to)
    .fetch_all(&state.db)
    .await?;
    let signals: Vec<(String, bool, i64, i64)> = sqlx::query_as(&format!(
        "SELECT g->>'kind', bool_or((g->>'rejects')::boolean), count(*),
                COALESCE(sum((g->>'hns')::bigint), 0)::bigint
           FROM ledger_sessions l, jsonb_array_elements(l.signals) g
          WHERE {RANGE} GROUP BY 1 ORDER BY 1"
    ))
    .bind(id)
    .bind(q.from)
    .bind(q.to)
    .fetch_all(&state.db)
    .await?;
    let early: Option<i64> = sqlx::query_scalar(&format!(
        "SELECT count(*) FILTER (WHERE l.started_at < d.created_at - interval '5 minutes')
           FROM devices d LEFT JOIN ledger_sessions l ON {RANGE}
          WHERE d.id = $1 GROUP BY d.id"
    ))
    .bind(id)
    .bind(q.from)
    .bind(q.to)
    .fetch_optional(&state.db)
    .await?;
    Ok(Json(DeviceLedgerDetail {
        ledger: device(row),
        rejected_by_reason: by_reason.into_iter().map(|(k, v)| (k, secs(v))).collect(),
        signals: signals
            .into_iter()
            .map(|(kind, rejects, sessions, hns)| DeviceSignal {
                kind,
                rejects,
                sessions,
                seconds: secs(hns),
            })
            .collect(),
        sessions_started_before_enrollment: early,
    }))
}

/// A time range for totals must end at least this long ago.
pub const TOTALS_MARGIN_SECS: i64 = 5;

#[derive(Debug, Deserialize)]
pub struct TotalsQuery {
    /// Entries created at or after this, with `to`.
    pub from: Option<DateTime<Utc>>,
    /// Entries created before this. At least [`TOTALS_MARGIN_SECS`] in
    /// the past.
    pub to: Option<DateTime<Utc>>,
    /// Instead of a time range: entries with an id above this.
    pub after_entry: Option<i64>,
    /// And at most this (default: the newest entry there is).
    pub through_entry: Option<i64>,
    pub device_id: Option<Uuid>,
}

/// What the ledger gained in a range of its entries: the sum of their
/// deltas.
#[derive(Debug, Serialize, Deserialize)]
pub struct Totals {
    /// The time range asked for, if one was.
    pub from: Option<DateTime<Utc>>,
    pub to: Option<DateTime<Utc>>,
    /// The entries summed are those with an id above `after_entry` and
    /// up to `through_entry`. Pass `through_entry` as the next call's
    /// `after_entry` to continue without a gap or an overlap.
    pub after_entry: i64,
    pub through_entry: i64,
    pub device_id: Option<Uuid>,
    /// Assessments and adjustments together.
    pub payable_seconds: f64,
    pub assessed_seconds: f64,
    pub adjusted_seconds: f64,
    pub rejected_seconds: f64,
    pub rejected_by_reason: BTreeMap<String, f64>,
    pub entries: i64,
    pub sessions: i64,
    pub devices: i64,
}

/// The longest a totals read waits for an append that is being committed
/// before it answers `503`. Appends hold the lock for one small insert
/// and a commit, so this is reached only when something is wrong.
pub const TOTALS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);
/// The longest one statement of the short transaction that turns a time
/// range into entry ids may run. It holds the append lock (shared), so
/// it must be short whatever the size of the ledger: it is two backward
/// probes of the index `ledger_entries_created (created_at, id)`, each
/// reading one entry ([`PERIOD_IDS_SQL`]).
pub const TOTALS_SNAPSHOT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);
/// The longest the sums over a range of entry ids may run. They hold no
/// lock that an append waits for.
pub const TOTALS_SUM_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// `SET LOCAL` a timeout for the rest of the transaction.
async fn set_local(
    tx: &mut sqlx::PgConnection,
    name: &str,
    d: std::time::Duration,
) -> sqlx::Result<()> {
    // `SET` takes no bind parameters; `set_config` does.
    sqlx::query("SELECT set_config($1, $2, true)")
        .bind(name)
        .bind(format!("{}ms", d.as_millis()))
        .execute(tx)
        .await?;
    Ok(())
}

/// A statement that ran out of time (`57014`) or a lock that was not
/// granted in time (`55P03`): the database is busy, not broken.
fn busy(e: sqlx::Error) -> ApiError {
    match &e {
        sqlx::Error::Database(d) if matches!(d.code().as_deref(), Some("57014" | "55P03")) => {
            tracing::warn!(error = %e, "ledger totals ran out of time; answering 503");
            ApiError {
                retry_after: Some(crate::error::POOL_RETRY_AFTER_SECS),
                ..ApiError::unavailable("the ledger is busy; retry later")
            }
        }
        _ => e.into(),
    }
}

/// The newest entry before `$1` and the newest before `$2` (0: none).
///
/// Not `max(id) ... WHERE created_at < $1`: Postgres plans that as a
/// backward walk of the primary key that filters on the time, which reads
/// every entry after the bound (seconds on a large ledger, while the
/// append lock is held). Ordered by `(created_at, id)` it is one probe of
/// `ledger_entries_created`, and the entry it finds has the highest id
/// before the bound, because `created_at` grows strictly with `id`
/// (both are assigned under the append lock, migration 0008). The plan is
/// checked in `server/tests/ledger.rs`.
pub const PERIOD_IDS_SQL: &str = "
SELECT COALESCE((SELECT id FROM ledger_entries WHERE created_at < $1
                  ORDER BY created_at DESC, id DESC LIMIT 1), 0),
       COALESCE((SELECT id FROM ledger_entries WHERE created_at < $2
                  ORDER BY created_at DESC, id DESC LIMIT 1), 0)";

/// The entry ids a time range covers: `(last id before from, last id
/// before to)`.
///
/// An append stamped before `to` may not have committed yet, so this
/// waits for the append lock, shared, and appends that start later are
/// stamped later. The lock is held only for this short transaction: two
/// index probes under [`TOTALS_SNAPSHOT_TIMEOUT`], after a wait of at
/// most [`TOTALS_LOCK_WAIT`]. The sums run afterwards, without it: the
/// entries up to an id that was committed never change (migration 0008).
async fn ids_for_period(
    db: &sqlx::PgPool,
    from: DateTime<Utc>,
    to: DateTime<Utc>,
) -> sqlx::Result<(i64, i64)> {
    let mut tx = db.begin().await?;
    set_local(&mut tx, "lock_timeout", TOTALS_LOCK_WAIT).await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(ledger::ENTRY_LOCK)
        .execute(&mut *tx)
        .await?;
    // Only now: a statement timeout counts the wait for a lock as well.
    set_local(&mut tx, "statement_timeout", TOTALS_SNAPSHOT_TIMEOUT).await?;
    let ids = sqlx::query_as::<_, (i64, i64)>(PERIOD_IDS_SQL)
        .bind(from)
        .bind(to)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(ids)
}

/// `GET /v1/ledger/totals`: by entry ids (`after_entry`, optionally
/// `through_entry`), or by time (`from` and `to`).
///
/// Entry ids and times are assigned in commit order (migration 0008),
/// so a range of ids that ends at an entry that exists is complete for
/// good. A time range is turned into a range of ids once no append
/// that began before `to` can still be in flight: `to` must lie a
/// margin in the past, and [`ids_for_period`] waits for the append lock
/// in a transaction of its own. The sums then run without any lock an
/// append waits for, under [`TOTALS_SUM_TIMEOUT`]: a slow read never
/// holds up the ledger.
pub async fn totals(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<TotalsQuery>,
) -> ApiResult<Json<Totals>> {
    let (after, through) = match (q.from, q.to, q.after_entry, q.through_entry) {
        (Some(from), Some(to), None, None) => {
            if to <= from {
                return Err(ApiError::invalid("to must be after from"));
            }
            if to - from > chrono::Duration::days(MAX_TOTALS_DAYS) {
                return Err(ApiError::invalid(format!(
                    "the range may span at most {MAX_TOTALS_DAYS} days"
                )));
            }
            let settled: bool =
                sqlx::query_scalar("SELECT $1 <= clock_timestamp() - make_interval(secs => $2)")
                    .bind(to)
                    .bind(TOTALS_MARGIN_SECS as f64)
                    .fetch_one(&state.db)
                    .await?;
            if !settled {
                return Err(ApiError::invalid(format!(
                    "to must be at least {TOTALS_MARGIN_SECS} s in the past; for totals up to \
                     now, ask by entry (after_entry)"
                )));
            }
            ids_for_period(&state.db, from, to).await.map_err(busy)?
        }
        (None, None, Some(after), through) => {
            // No lock: an id that is visible was committed, and every
            // lower id was committed (or rolled back) before it.
            let newest: i64 =
                sqlx::query_scalar("SELECT COALESCE(max(id), 0) FROM ledger_entries")
                    .fetch_one(&state.db)
                    .await?;
            // Nothing beyond the newest entry: an id that does not
            // exist yet would make the range grow later.
            let through = through.map_or(newest, |t| t.min(newest));
            if after < 0 || through < after {
                return Err(ApiError::invalid(
                    "after_entry must be 0 or more and not beyond through_entry or the newest entry",
                ));
            }
            (after, through)
        }
        _ => {
            return Err(ApiError::invalid(
                "give from and to, or after_entry (and optionally through_entry), not both and not neither",
            ))
        }
    };
    const RANGE: &str = "e.id > $1 AND e.id <= $2 AND ($3::UUID IS NULL OR e.device_id = $3)";
    // One snapshot for both sums; no lock, a bound on time.
    let mut tx = state.db.begin().await?;
    sqlx::query("SET TRANSACTION ISOLATION LEVEL REPEATABLE READ, READ ONLY")
        .execute(&mut *tx)
        .await?;
    set_local(&mut tx, "statement_timeout", TOTALS_SUM_TIMEOUT).await?;
    let sums = sum_range(&mut tx, after, through, q.device_id, RANGE).await;
    let (assessed, adjusted, entries, sessions, devices, by_reason) = sums.map_err(busy)?;
    tx.commit().await?;
    Ok(Json(Totals {
        from: q.from,
        to: q.to,
        after_entry: after,
        through_entry: through,
        device_id: q.device_id,
        payable_seconds: secs(assessed + adjusted),
        assessed_seconds: secs(assessed),
        adjusted_seconds: secs(adjusted),
        rejected_seconds: secs(by_reason.iter().map(|r| r.1).sum()),
        rejected_by_reason: by_reason.into_iter().map(|(k, v)| (k, secs(v))).collect(),
        entries,
        sessions,
        devices,
    }))
}

type Sums = (i64, i64, i64, i64, i64, Vec<(String, i64)>);

async fn sum_range(
    tx: &mut sqlx::PgConnection,
    after: i64,
    through: i64,
    device: Option<Uuid>,
    range: &str,
) -> sqlx::Result<Sums> {
    let (assessed, adjusted, entries, sessions, devices): (i64, i64, i64, i64, i64) =
        sqlx::query_as(&format!(
            "SELECT COALESCE(sum(accepted_delta_hns) FILTER (WHERE kind = 'assessment'), 0)::bigint,
                    COALESCE(sum(accepted_delta_hns) FILTER (WHERE kind <> 'assessment'), 0)::bigint,
                    count(*), count(DISTINCT session_id), count(DISTINCT device_id)
               FROM ledger_entries e WHERE {range}"
        ))
        .bind(after)
        .bind(through)
        .bind(device)
        .fetch_one(&mut *tx)
        .await?;
    let by_reason: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT r.key, sum(r.value::bigint)::bigint
           FROM ledger_entries e, jsonb_each_text(e.rejected_delta) r
          WHERE {range} GROUP BY r.key ORDER BY r.key"
    ))
    .bind(after)
    .bind(through)
    .bind(device)
    .fetch_all(&mut *tx)
    .await?;
    Ok((assessed, adjusted, entries, sessions, devices, by_reason))
}

#[derive(Debug, Deserialize)]
pub struct FeedQuery {
    /// Entries with an id above this (default 0: from the first).
    pub after: Option<i64>,
    /// 1 to 1000, default 200.
    pub limit: Option<i64>,
    pub device_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Feed {
    /// In id order, which is commit order.
    pub entries: Vec<Entry>,
    /// Pass as `after` to continue: the last id returned, or the `after`
    /// that was given when nothing came after it.
    pub next_after: i64,
}

/// `GET /v1/ledger/entries`: the ledger as a feed, in commit order. A
/// reader that keeps passing `next_after` sees every entry exactly once,
/// however long an append took to commit.
pub async fn entries(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<FeedQuery>,
) -> ApiResult<Json<Feed>> {
    let limit = match q.limit {
        None => 200,
        Some(n) if (1..=1000).contains(&n) => n,
        Some(_) => return Err(ApiError::invalid("limit must be between 1 and 1000")),
    };
    let after = q.after.unwrap_or(0);
    let rows: Vec<EntryRow> = sqlx::query_as(&format!(
        "SELECT {ENTRY_COLUMNS} FROM ledger_entries
          WHERE id > $1 AND ($2::UUID IS NULL OR device_id = $2)
          ORDER BY id LIMIT $3"
    ))
    .bind(after)
    .bind(q.device_id)
    .bind(limit)
    .fetch_all(&state.db)
    .await?;
    let entries: Vec<Entry> = rows.into_iter().map(entry).collect();
    Ok(Json(Feed {
        next_after: entries.last().map_or(after, |e| e.id),
        entries,
    }))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdjustRequest {
    /// Seconds to add (or, negative, to take away).
    pub delta_seconds: f64,
    pub actor: String,
    pub reason: String,
    /// The caller's name for this adjustment, 1 to 128 printable
    /// characters, unique per session. Sending the same request again
    /// with the same key adds nothing and answers with the first entry.
    pub idempotency_key: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AdjustResponse {
    pub entry_id: i64,
    /// `true`: this key was used before with the same adjustment; the
    /// entry is the one made then.
    pub replayed: bool,
    pub ledger: SessionLedger,
}

/// `POST /v1/admin/ledger/sessions/{session_id}/adjustments`.
pub async fn adjust(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(req): Json<AdjustRequest>,
) -> ApiResult<Json<AdjustResponse>> {
    let (actor, reason) = crate::remote_config::check_actor_reason(&req.actor, &req.reason)?;
    let key = req.idempotency_key.trim();
    if key.is_empty() || key.chars().count() > 128 || key.chars().any(char::is_control) {
        return Err(ApiError::invalid(
            "idempotency_key must be 1 to 128 printable characters",
        ));
    }
    let d = req.delta_seconds;
    if !d.is_finite() || d == 0.0 || d.abs() > MAX_ADJUSTMENT_SECS {
        return Err(ApiError::invalid(format!(
            "delta_seconds must be a number other than 0, at most {MAX_ADJUSTMENT_SECS} either way"
        )));
    }
    let adj = Adjustment {
        delta_hns: (d * 1e7).round() as i64,
        actor,
        reason,
        idempotency_key: key.to_owned(),
    };
    let (entry_id, replayed) =
        match ledger::adjust(&state.db, id, &adj).await {
            Ok(done) => done,
            Err(AdjustError::NoLedger) => {
                return Err(ApiError::not_found(
                    "no ledger for this session (not assessed yet, or no such session)",
                ))
            }
            Err(AdjustError::Closed) => return Err(ApiError::conflict(
                "the session was deleted after its final assessment counted everything that was \
                 final; its ledger is closed. Only a session whose final assessment missed time \
                 (failed, incomplete or not run) takes adjustments after deletion",
            )),
            Err(AdjustError::KeyReused { entry_id }) => {
                return Err(ApiError::conflict(format!(
                    "idempotency_key was used for entry {entry_id}, which is another adjustment"
                )))
            }
            Err(AdjustError::BelowZero { payable_hns }) => {
                return Err(ApiError::invalid(format!(
                    "the session counts for {} s; an adjustment cannot take it below 0",
                    secs(payable_hns)
                )))
            }
            Err(AdjustError::Db(e)) => return Err(e.into()),
        };
    let row: HeadRow = sqlx::query_as(&format!(
        "SELECT {HEAD_COLUMNS} FROM ledger_sessions WHERE session_id = $1"
    ))
    .bind(id)
    .fetch_one(&state.db)
    .await?;
    Ok(Json(AdjustResponse {
        entry_id,
        replayed,
        ledger: head(row),
    }))
}
