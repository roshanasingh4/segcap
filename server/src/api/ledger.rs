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
          ORDER BY started_at DESC, session_id DESC LIMIT $7"
    ))
    .bind(q.device_id)
    .bind(q.from)
    .bind(q.to)
    .bind(cursor.map(|c| c.0))
    .bind(cursor.map(|c| c.1))
    .bind(&q.signal)
    .bind(limit + 1)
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
    pub id: i64,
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
}

#[derive(sqlx::FromRow)]
struct EntryRow {
    id: i64,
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
}

fn entry(r: EntryRow) -> Entry {
    Entry {
        id: r.id,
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
    let mut rows: Vec<EntryRow> = sqlx::query_as(
        "SELECT id, seq, created_at, kind, rule_version, rule_key, accepted_delta_hns,
                rejected_delta, accepted_hns, rejected, adjusted_hns, assessed_through,
                actor, reason
           FROM ledger_entries
          WHERE session_id = $1 AND ($2::INT IS NULL OR seq < $2)
          ORDER BY seq DESC LIMIT $3",
    )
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

type DeviceRow = (Uuid, Option<String>, i64, i64, i64, i64, i64, i64);

fn device(r: DeviceRow) -> DeviceLedger {
    let (device_id, name, sessions, accepted, adjusted, rejected, pending, flagged) = r;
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
    }
}

const DEVICE_SUMS: &str = "l.device_id, max(d.name), count(*),
    COALESCE(sum(l.accepted_hns), 0)::bigint, COALESCE(sum(l.adjusted_hns), 0)::bigint,
    COALESCE(sum(l.rejected_hns), 0)::bigint,
    COALESCE(sum(l.pending_hns) FILTER (WHERE l.deleted_at IS NULL), 0)::bigint,
    count(*) FILTER (WHERE l.rejected_hns > 0)";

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

#[derive(Debug, Deserialize)]
pub struct TotalsQuery {
    /// Entries made at or after this.
    pub from: DateTime<Utc>,
    /// Entries made before this.
    pub to: DateTime<Utc>,
    pub device_id: Option<Uuid>,
}

/// What the ledger gained in a period: the sum of the entries made in
/// it. A correction counts in the period it was made, not the one the
/// session was recorded in, so a period that is over never changes.
#[derive(Debug, Serialize, Deserialize)]
pub struct Totals {
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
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

/// `GET /v1/ledger/totals?from=&to=`.
pub async fn totals(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<TotalsQuery>,
) -> ApiResult<Json<Totals>> {
    if q.to <= q.from {
        return Err(ApiError::invalid("to must be after from"));
    }
    if q.to - q.from > chrono::Duration::days(MAX_TOTALS_DAYS) {
        return Err(ApiError::invalid(format!(
            "the range may span at most {MAX_TOTALS_DAYS} days"
        )));
    }
    const RANGE: &str =
        "e.created_at >= $1 AND e.created_at < $2 AND ($3::UUID IS NULL OR e.device_id = $3)";
    let (assessed, adjusted, entries, sessions, devices): (i64, i64, i64, i64, i64) =
        sqlx::query_as(&format!(
            "SELECT COALESCE(sum(accepted_delta_hns) FILTER (WHERE kind = 'assessment'), 0)::bigint,
                    COALESCE(sum(accepted_delta_hns) FILTER (WHERE kind <> 'assessment'), 0)::bigint,
                    count(*), count(DISTINCT session_id), count(DISTINCT device_id)
               FROM ledger_entries e WHERE {RANGE}"
        ))
        .bind(q.from)
        .bind(q.to)
        .bind(q.device_id)
        .fetch_one(&state.db)
        .await?;
    let by_reason: Vec<(String, i64)> = sqlx::query_as(&format!(
        "SELECT r.key, sum(r.value::bigint)::bigint
           FROM ledger_entries e, jsonb_each_text(e.rejected_delta) r
          WHERE {RANGE} GROUP BY r.key ORDER BY r.key"
    ))
    .bind(q.from)
    .bind(q.to)
    .bind(q.device_id)
    .fetch_all(&state.db)
    .await?;
    Ok(Json(Totals {
        from: q.from,
        to: q.to,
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

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdjustRequest {
    /// Seconds to add (or, negative, to take away).
    pub delta_seconds: f64,
    pub actor: String,
    pub reason: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AdjustResponse {
    pub entry_id: i64,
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
    };
    let entry_id = match ledger::adjust(&state.db, id, &adj).await {
        Ok(id) => id,
        Err(AdjustError::NoLedger) => {
            return Err(ApiError::not_found(
                "no ledger for this session (not assessed yet, or no such session)",
            ))
        }
        Err(AdjustError::Deleted) => {
            return Err(ApiError::conflict(
                "the session was deleted; its ledger is closed",
            ))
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
        ledger: head(row),
    }))
}
