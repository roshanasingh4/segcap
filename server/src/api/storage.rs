//! Storage accounting routes (viewer token). The numbers are explained
//! in `docs/storage.md`.

use super::{Json, Query};
use crate::auth::ViewerAuth;
use crate::error::{ApiError, ApiResult};
use crate::usage::{self, LastRun, Stored, BYTES_PER_GB};
use crate::AppState;
use axum::extract::State;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const DEFAULT_PAGE: i64 = 100;
pub const MAX_PAGE: i64 = 1000;

fn page_limit(limit: Option<i64>) -> ApiResult<i64> {
    match limit {
        None => Ok(DEFAULT_PAGE),
        Some(n) if (1..=MAX_PAGE).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::invalid(format!(
            "limit must be between 1 and {MAX_PAGE}"
        ))),
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StoredView {
    pub video_bytes: i64,
    pub events_bytes: i64,
    /// Always 0: playlists are rendered on request, nothing derived is
    /// stored.
    pub derived_bytes: i64,
    pub total_bytes: i64,
    pub segments: i64,
}

impl From<Stored> for StoredView {
    fn from(s: Stored) -> Self {
        Self {
            video_bytes: s.video_bytes,
            events_bytes: s.events_bytes,
            derived_bytes: s.derived_bytes,
            total_bytes: s.total_bytes(),
            segments: s.segments,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CostView {
    /// The configured price (`SEGCAP_STORAGE_PRICE_PER_GB_MONTH`), or
    /// `null` if none is set. The server knows no price of its own.
    pub price_per_gb_month: Option<f64>,
    /// `total_bytes / bytes_per_gb * price_per_gb_month`: storage only,
    /// at the current size. `null` without a price.
    pub estimated_monthly: Option<f64>,
    pub bytes_per_gb: f64,
}

fn cost(total_bytes: i64, price: Option<f64>) -> CostView {
    CostView {
        price_per_gb_month: price,
        estimated_monthly: price.map(|p| usage::monthly_cost(total_bytes.max(0) as u64, p)),
        bytes_per_gb: BYTES_PER_GB,
    }
}

/// The storage job's settings, as this instance runs with them.
#[derive(Debug, Serialize, Deserialize)]
pub struct JobView {
    /// `off`, `dry_run` or `enforce`.
    pub mode: String,
    pub interval_secs: u64,
    pub orphan_min_age_secs: u64,
    /// The longer threshold for objects under `verified/` no row explains.
    pub orphan_copy_min_age_secs: u64,
    /// Circuit breaker: most such objects before a run refuses to delete
    /// any row-less object.
    pub max_orphan_copies: u64,
    pub max_orphan_copy_percent: u64,
    pub multipart_max_age_secs: u64,
    pub failed_grace_secs: u64,
    /// `null`: verified segment files are kept forever.
    pub retention_video_days: Option<u64>,
    /// `null`: verified events files are kept forever.
    pub retention_events_days: Option<u64>,
    pub max_deletes_per_run: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StorageSummary {
    pub stored: StoredView,
    pub cost: CostView,
    pub job: JobView,
    /// Which database this is, for the bucket's deployment marker
    /// (`segcap-deployment.json`). `last_run.stats.binding` says whether
    /// the marker agrees.
    pub deployment_id: Uuid,
    /// The newest finished run of the storage job by any instance, with
    /// what it listed in the bucket. `null` before the first run.
    pub last_run: Option<LastRun>,
}

/// `GET /v1/storage`: totals, the cost estimate, the job's settings and
/// its last run.
pub async fn summary(
    _auth: ViewerAuth,
    State(state): State<AppState>,
) -> ApiResult<Json<StorageSummary>> {
    let stored = usage::stored_total(&state.db).await?;
    let last_run = usage::last_run(&state.db).await?;
    let c = &state.config.storage;
    let days = |d: Option<std::time::Duration>| d.map(|d| d.as_secs() / 86_400);
    Ok(Json(StorageSummary {
        cost: cost(stored.total_bytes(), c.price_per_gb_month),
        stored: stored.into(),
        job: JobView {
            mode: c.mode.as_str().to_owned(),
            interval_secs: c.interval.as_secs(),
            orphan_min_age_secs: c.orphan_min_age.as_secs(),
            orphan_copy_min_age_secs: c.orphan_copy_min_age.as_secs(),
            max_orphan_copies: c.max_orphan_copies,
            max_orphan_copy_percent: c.max_orphan_copy_percent,
            multipart_max_age_secs: c.multipart_max_age.as_secs(),
            failed_grace_secs: c.failed_grace.as_secs(),
            retention_video_days: days(c.retention_video),
            retention_events_days: days(c.retention_events),
            max_deletes_per_run: c.max_deletes_per_run,
        },
        deployment_id: crate::lifecycle::deployment(&state.db).await?.id,
        last_run,
    }))
}

#[derive(Debug, Deserialize)]
pub struct DevicesQuery {
    pub limit: Option<i64>,
    /// `next_after` of the previous page.
    pub after: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct DeviceUsage {
    pub device_id: Uuid,
    pub name: String,
    /// Sessions of the device, with or without stored bytes.
    pub sessions: i64,
    pub segments: i64,
    pub video_bytes: i64,
    pub events_bytes: i64,
    pub derived_bytes: i64,
    pub total_bytes: i64,
    #[sqlx(skip)]
    pub estimated_monthly: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceUsagePage {
    /// By device id.
    pub devices: Vec<DeviceUsage>,
    pub next_after: Option<Uuid>,
}

/// `GET /v1/storage/devices`: stored bytes per device, paged by id.
pub async fn devices(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<DevicesQuery>,
) -> ApiResult<Json<DeviceUsagePage>> {
    let limit = page_limit(q.limit)?;
    // One probe of the devices key per page, then one walk of each
    // listed device's sessions.
    let mut rows: Vec<DeviceUsage> = sqlx::query_as(
        "SELECT d.id AS device_id, d.name, u.sessions, u.segments, u.video_bytes,
                u.events_bytes, 0::BIGINT AS derived_bytes,
                u.video_bytes + u.events_bytes AS total_bytes
           FROM devices d
          CROSS JOIN LATERAL (
                SELECT count(*) AS sessions,
                       COALESCE(sum(s.stored_segments), 0)::BIGINT AS segments,
                       COALESCE(sum(s.stored_video_bytes), 0)::BIGINT AS video_bytes,
                       COALESCE(sum(s.stored_events_bytes), 0)::BIGINT AS events_bytes
                  FROM sessions s WHERE s.device_id = d.id) u
          WHERE ($1::UUID IS NULL OR d.id > $1)
          ORDER BY d.id LIMIT $2",
    )
    .bind(q.after)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let price = state.config.storage.price_per_gb_month;
    for r in &mut rows {
        r.estimated_monthly = price.map(|p| usage::monthly_cost(r.total_bytes.max(0) as u64, p));
    }
    Ok(Json(DeviceUsagePage {
        next_after: more.then(|| rows.last().map(|r| r.device_id)).flatten(),
        devices: rows,
    }))
}

#[derive(Debug, Deserialize)]
pub struct SessionsQuery {
    pub limit: Option<i64>,
    /// Only this device's sessions.
    pub device_id: Option<Uuid>,
    /// `next_after` of the previous page.
    pub after: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct SessionUsage {
    pub session_id: Uuid,
    pub device_id: Uuid,
    pub state: String,
    pub started_at: DateTime<Utc>,
    pub segments: i64,
    pub video_bytes: i64,
    pub events_bytes: i64,
    pub derived_bytes: i64,
    pub total_bytes: i64,
    #[sqlx(skip)]
    pub estimated_monthly: Option<f64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct SessionUsagePage {
    /// By session id.
    pub sessions: Vec<SessionUsage>,
    pub next_after: Option<Uuid>,
}

/// `GET /v1/storage/sessions`: stored bytes per session, paged by id.
pub async fn sessions(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<SessionsQuery>,
) -> ApiResult<Json<SessionUsagePage>> {
    let limit = page_limit(q.limit)?;
    let mut rows: Vec<SessionUsage> = sqlx::query_as(
        "SELECT id AS session_id, device_id, state, started_at,
                stored_segments::BIGINT AS segments,
                stored_video_bytes AS video_bytes, stored_events_bytes AS events_bytes,
                0::BIGINT AS derived_bytes,
                stored_video_bytes + stored_events_bytes AS total_bytes
           FROM sessions
          WHERE ($1::UUID IS NULL OR device_id = $1) AND ($2::UUID IS NULL OR id > $2)
          ORDER BY id LIMIT $3",
    )
    .bind(q.device_id)
    .bind(q.after)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let price = state.config.storage.price_per_gb_month;
    for r in &mut rows {
        r.estimated_monthly = price.map(|p| usage::monthly_cost(r.total_bytes.max(0) as u64, p));
    }
    Ok(Json(SessionUsagePage {
        next_after: more.then(|| rows.last().map(|r| r.session_id)).flatten(),
        sessions: rows,
    }))
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub limit: Option<i64>,
    /// Only rows about this session.
    pub session_id: Option<Uuid>,
    /// `next_before` of the previous page.
    pub before: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct AuditEntry {
    pub id: i64,
    pub run_id: i64,
    pub created_at: DateTime<Utc>,
    /// `delete`, `abort`, `missing` or `refused`.
    pub action: String,
    pub reason: String,
    pub object_key: String,
    pub upload_id: Option<String>,
    pub bytes: Option<i64>,
    pub session_id: Option<Uuid>,
    pub index: Option<i32>,
    pub device_id: Option<Uuid>,
    /// The job ran in dry-run mode: nothing was removed.
    pub dry_run: bool,
    /// When storage confirmed the removal. `null` on a dry-run row, on a
    /// `missing` or `refused` row, and on a removal that failed.
    pub completed_at: Option<DateTime<Utc>>,
    pub detail: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct AuditPage {
    /// Newest first.
    pub entries: Vec<AuditEntry>,
    pub next_before: Option<i64>,
}

/// `GET /v1/storage/audit`: what the storage job removed (or, in a dry
/// run, would have removed), newest first.
pub async fn audit(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<AuditPage>> {
    let limit = page_limit(q.limit)?;
    let mut rows: Vec<AuditEntry> = sqlx::query_as(
        "SELECT id, run_id, created_at, action, reason, object_key, upload_id, bytes,
                session_id, idx AS index, device_id, dry_run, completed_at, detail
           FROM storage_audit
          WHERE ($1::UUID IS NULL OR session_id = $1) AND ($2::BIGINT IS NULL OR id < $2)
          ORDER BY id DESC LIMIT $3",
    )
    .bind(q.session_id)
    .bind(q.before)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok(Json(AuditPage {
        next_before: more.then(|| rows.last().map(|r| r.id)).flatten(),
        entries: rows,
    }))
}
