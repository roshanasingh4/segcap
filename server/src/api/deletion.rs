//! Deletion routes: an administrator asks, anyone with the viewer token
//! can see what was asked and what was removed. See `crate::deletion`.

use super::{Json, Path, Query};
use crate::auth::{AdminAuth, ViewerAuth};
use crate::deletion::{self, Found, Removed, Request, Scope};
use crate::error::{ApiError, ApiResult};
use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeleteRequest {
    pub scope: Scope,
    /// With scope `session`.
    pub session_id: Option<Uuid>,
    /// With scope `device`.
    pub device_id: Option<Uuid>,
    pub actor: String,
    pub reason: String,
    /// Required, so that leaving it out can never delete: `true` counts
    /// and records the request, `false` deletes.
    pub dry_run: bool,
}

/// A deletion as recorded.
#[derive(Debug, Serialize, Deserialize)]
pub struct Deletion {
    pub id: i64,
    pub created_at: DateTime<Utc>,
    pub scope: String,
    pub session_id: Option<Uuid>,
    pub device_id: Uuid,
    pub actor: String,
    pub reason: String,
    pub dry_run: bool,
    /// `preview` (a dry run), `pending`, `sweeping` or `completed`.
    pub state: String,
    pub found: Found,
    pub removed: Removed,
    pub rows_deleted_at: Option<DateTime<Utc>>,
    /// While `sweeping`: when the last sweep is due.
    pub last_sweep_due_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub last_error: Option<String>,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: i64,
    created_at: DateTime<Utc>,
    scope: String,
    session_id: Option<Uuid>,
    device_id: Uuid,
    actor: String,
    reason: String,
    dry_run: bool,
    state: String,
    found: sqlx::types::Json<Found>,
    removed: sqlx::types::Json<Removed>,
    rows_deleted_at: Option<DateTime<Utc>>,
    not_before: DateTime<Utc>,
    completed_at: Option<DateTime<Utc>>,
    last_error: Option<String>,
}

const COLUMNS: &str = "id, created_at, scope, session_id, device_id, actor, reason, dry_run, \
    state, found, removed, rows_deleted_at, not_before, completed_at, last_error";

fn view(r: Row) -> Deletion {
    Deletion {
        id: r.id,
        created_at: r.created_at,
        scope: r.scope,
        session_id: r.session_id,
        device_id: r.device_id,
        actor: r.actor,
        reason: r.reason,
        dry_run: r.dry_run,
        last_sweep_due_at: (r.state == "sweeping").then_some(r.not_before),
        state: r.state,
        found: r.found.0,
        removed: r.removed.0,
        rows_deleted_at: r.rows_deleted_at,
        completed_at: r.completed_at,
        last_error: r.last_error,
    }
}

async fn load(state: &AppState, id: i64) -> ApiResult<Deletion> {
    let row: Option<Row> =
        sqlx::query_as(&format!("SELECT {COLUMNS} FROM deletions WHERE id = $1"))
            .bind(id)
            .fetch_optional(&state.db)
            .await?;
    row.map(view)
        .ok_or_else(|| ApiError::not_found("deletion not found"))
}

/// `POST /v1/admin/deletions`. A dry run answers `200` with what would
/// go; a deletion answers `202` and a worker does the rest.
pub async fn request(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(req): Json<DeleteRequest>,
) -> ApiResult<(StatusCode, Json<Deletion>)> {
    let (actor, reason) = crate::remote_config::check_actor_reason(&req.actor, &req.reason)?;
    let db = &state.db;
    let (session, device) = match (req.scope, req.session_id, req.device_id) {
        (Scope::Session, Some(session), None) => {
            let owner: Option<Uuid> =
                sqlx::query_scalar("SELECT device_id FROM sessions WHERE id = $1")
                    .bind(session)
                    .fetch_optional(db)
                    .await?;
            let Some(device) = owner else {
                let gone: Option<i64> = sqlx::query_scalar(
                    "SELECT deletion_id FROM deleted_sessions WHERE session_id = $1",
                )
                .bind(session)
                .fetch_optional(db)
                .await?;
                return Err(match gone {
                    Some(id) => {
                        ApiError::conflict(format!("the session was deleted by deletion {id}"))
                    }
                    None => ApiError::not_found("session not found"),
                });
            };
            (Some(session), device)
        }
        (Scope::Device, None, Some(device)) => {
            let (exists, gone): (bool, Option<i64>) = sqlx::query_as(
                "SELECT EXISTS (SELECT 1 FROM devices WHERE id = $1),
                        (SELECT deletion_id FROM deleted_devices WHERE device_id = $1)",
            )
            .bind(device)
            .fetch_one(db)
            .await?;
            if let Some(id) = gone {
                return Err(ApiError::conflict(format!(
                    "the device is being deleted or was deleted by deletion {id}"
                )));
            }
            if !exists {
                return Err(ApiError::not_found("device not found"));
            }
            (None, device)
        }
        _ => {
            return Err(ApiError::invalid(
                "give session_id with scope session, device_id with scope device, and not both",
            ))
        }
    };
    // Already covered? Answer that before any expensive work. This read
    // takes no lock; the locked check below is the one that decides.
    if !req.dry_run {
        if let Some(id) = open_deletion(db, session, device).await? {
            return Err(already_covered(id));
        }
    }
    // What would go is counted before the lock is taken, on a pool
    // connection, and a request waiting for the lock holds a pool
    // connection: counting on the pool under the lock let a burst of
    // requests for one device hold every connection while the one holding
    // the lock waited for a connection to count with, until the request
    // timed out. (`find` runs on the executor it is given, so a count
    // that ever has to be under the lock goes through `&mut *tx`.)
    let found = deletion::find(db, session, device).await?;
    // One open deletion per target, however many ask at once: requests
    // about one device go one after the other from here to the commit,
    // and nothing slow happens in between. (The table's unique indexes
    // say the same for whatever else may insert.)
    let mut tx = db.begin().await?;
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('segcap-deletion-request:' || $1, 0))",
    )
    .bind(device.to_string())
    .execute(&mut *tx)
    .await?;
    if !req.dry_run {
        if let Some(id) = open_deletion(&mut *tx, session, device).await? {
            return Err(already_covered(id));
        }
    }
    let id = deletion::record(
        &mut *tx,
        &Request {
            scope: req.scope,
            session,
            device,
            actor,
            reason,
            dry_run: req.dry_run,
            found,
        },
    )
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(d) if d.is_unique_violation() => {
            ApiError::conflict("a deletion already covers this and is still at work")
        }
        _ => e.into(),
    })?;
    tx.commit().await?;
    let status = if req.dry_run {
        StatusCode::OK
    } else {
        StatusCode::ACCEPTED
    };
    Ok((status, Json(load(&state, id).await?)))
}

/// An open (not dry run, not finished) deletion that already covers
/// this session or device.
async fn open_deletion<'e, E>(
    exec: E,
    session: Option<Uuid>,
    device: Uuid,
) -> Result<Option<i64>, sqlx::Error>
where
    E: sqlx::PgExecutor<'e>,
{
    sqlx::query_scalar(
        "SELECT id FROM deletions
          WHERE state IN ('pending', 'sweeping') AND device_id = $2
            AND (scope = 'device' OR session_id = $1) LIMIT 1",
    )
    .bind(session)
    .bind(device)
    .fetch_optional(exec)
    .await
}

fn already_covered(id: i64) -> ApiError {
    ApiError::conflict(format!(
        "deletion {id} already covers this and is still at work"
    ))
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<i64>,
    /// `next_before` of the previous page.
    pub before: Option<i64>,
    pub device_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeletionsPage {
    /// Newest first.
    pub deletions: Vec<Deletion>,
    pub next_before: Option<i64>,
}

/// `GET /v1/deletions`: every request, dry runs included, newest first.
pub async fn list(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<DeletionsPage>> {
    let limit = match q.limit {
        None => 50,
        Some(n) if (1..=200).contains(&n) => n,
        Some(_) => return Err(ApiError::invalid("limit must be between 1 and 200")),
    };
    let mut rows: Vec<Row> = sqlx::query_as(&format!(
        "SELECT {COLUMNS} FROM deletions
          WHERE ($1::BIGINT IS NULL OR id < $1) AND ($2::UUID IS NULL OR device_id = $2)
          ORDER BY id DESC LIMIT $3"
    ))
    .bind(q.before)
    .bind(q.device_id)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok(Json(DeletionsPage {
        next_before: more.then(|| rows.last().map(|r| r.id)).flatten(),
        deletions: rows.into_iter().map(view).collect(),
    }))
}

/// `GET /v1/deletions/{id}`.
pub async fn get(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(id): Path<i64>,
) -> ApiResult<Json<Deletion>> {
    Ok(Json(load(&state, id).await?))
}
