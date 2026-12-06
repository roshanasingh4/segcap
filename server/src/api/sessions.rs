use super::{check_owner, parse_index, parse_session_id, Json, Path};
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult};
use crate::remote_config::{self, Action};
use crate::storage::segment_key;
use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use segcap_core::model::{SessionId, SessionMeta, SessionState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Largest accepted `detail` of a client event, serialized.
pub const MAX_EVENT_DETAIL_BYTES: usize = 16 * 1024;

#[derive(Serialize, Deserialize)]
pub struct RegisterResponse {
    pub session_id: Uuid,
    pub created: bool,
}

/// A session may claim to start at most this far in the future.
pub const MAX_START_AHEAD_HOURS: i64 = 24;

pub async fn register(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(meta): Json<SessionMeta>,
) -> ApiResult<Json<RegisterResponse>> {
    let id = parse_session_id(&raw_id)?;
    if meta.session_id.0 != id {
        return Err(ApiError::invalid(
            "path session id does not match body session_id",
        ));
    }
    let started_at = chrono::DateTime::parse_from_rfc3339(&meta.started_at)
        .map_err(|e| ApiError::invalid(format!("started_at is not RFC 3339: {e}")))?
        .with_timezone(&chrono::Utc);
    // The start time is the recorder's word, and the ledger places the
    // session in time by it. A start that has not happened yet is not
    // taken; a day covers any time zone mistake and a clock that is off.
    if started_at > chrono::Utc::now() + chrono::Duration::hours(MAX_START_AHEAD_HOURS) {
        return Err(ApiError::invalid(format!(
            "started_at is more than {MAX_START_AHEAD_HOURS} h in the future; check the clock"
        )));
    }
    if meta.width == 0 || meta.height == 0 || meta.fps == 0 || meta.segment_target_hns <= 0 {
        return Err(ApiError::invalid(
            "width, height, fps and segment_target_hns must be positive",
        ));
    }
    let to_i32 = |v: u32, name: &str| {
        i32::try_from(v).map_err(|_| ApiError::invalid(format!("{name} out of range")))
    };
    let meta_json = serde_json::to_value(&meta).map_err(ApiError::internal)?;
    let codec = serde_json::to_value(meta.video_codec)
        .ok()
        .and_then(|v| v.as_str().map(str::to_owned))
        .unwrap_or_default();

    // A retry of an earlier registration succeeds whatever the quota says.
    let existing: Option<Uuid> = sqlx::query_scalar("SELECT device_id FROM sessions WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?;
    if existing.is_some() {
        check_owner(&state.db, id, auth.device_id).await?;
        return Ok(Json(RegisterResponse {
            session_id: id,
            created: false,
        }));
    }
    // A new session: the kill switch and the device's remote
    // configuration decide first.
    remote_config::enforce(&state, auth.device_id, Action::NewSession).await?;
    let recent: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM sessions
          WHERE device_id = $1 AND created_at > now() - interval '24 hours'",
    )
    .bind(auth.device_id)
    .fetch_one(&state.db)
    .await?;
    let max = state.config.limits.max_sessions_per_day;
    if recent >= i64::from(max) {
        return Err(ApiError::quota(format!(
            "this device registered {max} sessions in the last 24 hours, the limit"
        )));
    }

    let inserted: Option<Uuid> = sqlx::query_scalar(
        "INSERT INTO sessions (id, device_id, meta, started_at, width, height, fps,
                               video_codec, encoder_name, hardware_encoder, segment_target_hns)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
         ON CONFLICT (id) DO NOTHING
         RETURNING id",
    )
    .bind(id)
    .bind(auth.device_id)
    .bind(&meta_json)
    .bind(started_at)
    .bind(to_i32(meta.width, "width")?)
    .bind(to_i32(meta.height, "height")?)
    .bind(to_i32(meta.fps, "fps")?)
    .bind(codec)
    .bind(&meta.encoder_name)
    .bind(meta.hardware_encoder)
    .bind(meta.segment_target_hns)
    .fetch_optional(&state.db)
    .await?;

    let created = inserted.is_some();
    if !created {
        // Lost a race with a concurrent registration of the same id.
        check_owner(&state.db, id, auth.device_id).await?;
    } else {
        tracing::info!(session = %id, device = %auth.device_id, "session registered");
    }
    Ok(Json(RegisterResponse {
        session_id: id,
        created,
    }))
}

#[derive(Deserialize)]
pub struct StateRequest {
    pub state: SessionState,
    /// With a final state: how many segments the session produced. Lets the
    /// playlist end exactly when the last one is in.
    pub segment_count: Option<u32>,
}

/// `recording` may become `stopped` or `interrupted`; a final state is
/// final. Repeating the current state is a no-op.
fn transition_allowed(from: SessionState, to: SessionState) -> bool {
    from == to || from == SessionState::Recording
}

pub async fn set_state(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<StateRequest>,
) -> ApiResult<StatusCode> {
    let id = parse_session_id(&raw_id)?;
    if let Some(n) = req.segment_count {
        if req.state == SessionState::Recording {
            return Err(ApiError::invalid(
                "segment_count is only accepted with a final state",
            ));
        }
        if n > state.config.limits.max_segments_per_session {
            return Err(ApiError::invalid(
                "segment_count is above the per-session segment limit",
            ));
        }
    }
    let mut tx = state.db.begin().await?;
    let row: Option<(Uuid, String, Option<i32>)> = sqlx::query_as(
        "SELECT device_id, state, segment_count FROM sessions WHERE id = $1 FOR UPDATE",
    )
    .bind(id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some((owner, current, count)) = row else {
        // Not found, or deleted: the same answer every device route gives.
        check_owner(&mut *tx, id, auth.device_id).await?;
        return Err(ApiError::not_found("session not found"));
    };
    if owner != auth.device_id {
        return Err(ApiError::forbidden("session belongs to another device"));
    }
    let current = SessionState::parse(&current).unwrap_or(SessionState::Recording);
    if !transition_allowed(current, req.state) {
        return Err(ApiError::conflict(format!(
            "session is {}; it cannot become {}",
            current.as_str(),
            req.state.as_str()
        )));
    }
    let new_count = match (count, req.segment_count) {
        (Some(have), Some(want)) if have as u32 != want => {
            return Err(ApiError::conflict(format!(
                "segment_count is already {have}"
            )))
        }
        (Some(have), _) => Some(have),
        (None, Some(want)) => {
            let beyond: Option<i32> = sqlx::query_scalar(
                "SELECT idx FROM segments WHERE session_id = $1 AND idx >= $2 LIMIT 1",
            )
            .bind(id)
            .bind(want as i32)
            .fetch_optional(&mut *tx)
            .await?;
            if let Some(idx) = beyond {
                return Err(ApiError::invalid(format!(
                    "segment {idx} exists, so segment_count cannot be {want}"
                )));
            }
            Some(want as i32)
        }
        (None, None) => None,
    };
    sqlx::query(
        "UPDATE sessions SET state = $2, segment_count = $3, updated_at = now() WHERE id = $1",
    )
    .bind(id)
    .bind(req.state.as_str())
    .bind(new_count)
    .execute(&mut *tx)
    .await?;
    // Ending the session, or declaring its count, can complete its
    // watermark: let waiting readers look again.
    crate::watermark::notify(&mut *tx, id).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Reject indexes outside the session's allowed range: the per-session
/// quota and, once known, the session's segment count.
pub(super) async fn check_index_quota<'e, E>(
    db: E,
    state: &AppState,
    session: Uuid,
    index: u32,
) -> ApiResult<()>
where
    E: sqlx::PgExecutor<'e>,
{
    let max = state.config.limits.max_segments_per_session;
    if index >= max {
        return Err(ApiError::quota(format!(
            "a session may have at most {max} segments"
        )));
    }
    let count: Option<i32> = sqlx::query_scalar("SELECT segment_count FROM sessions WHERE id = $1")
        .bind(session)
        .fetch_optional(db)
        .await?
        .flatten();
    if let Some(n) = count {
        if index as i64 >= i64::from(n) {
            return Err(ApiError::invalid(format!(
                "the session ended with {n} segments"
            )));
        }
    }
    Ok(())
}

#[derive(Deserialize)]
pub struct EventRequest {
    pub kind: String,
    #[serde(default = "empty_object")]
    pub detail: serde_json::Value,
    pub client_event_id: i64,
}

fn empty_object() -> serde_json::Value {
    serde_json::json!({})
}

pub const KIND_SEGMENT_LOST: &str = "segment_lost";

pub async fn post_event(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<EventRequest>,
) -> ApiResult<StatusCode> {
    let id = parse_session_id(&raw_id)?;
    let kind = req.kind.trim();
    if kind.is_empty() || kind.len() > 64 {
        return Err(ApiError::invalid("kind must be 1 to 64 characters"));
    }
    let detail_len = serde_json::to_vec(&req.detail)
        .map_err(ApiError::internal)?
        .len();
    if detail_len > MAX_EVENT_DETAIL_BYTES {
        return Err(ApiError::too_large(format!(
            "detail is {detail_len} bytes; the limit is {MAX_EVENT_DETAIL_BYTES}"
        )));
    }
    // A segment_lost tombstone must name the segment.
    let lost = if kind == KIND_SEGMENT_LOST {
        let raw = req
            .detail
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .ok_or_else(|| ApiError::invalid("segment_lost needs detail.index"))?;
        let index = parse_index(raw)?;
        let reason = req
            .detail
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("reported lost by client")
            .chars()
            .take(1000)
            .collect::<String>();
        Some((index, reason))
    } else {
        None
    };

    check_owner(&state.db, id, auth.device_id).await?;
    if let Some((index, _)) = &lost {
        check_index_quota(&state.db, &state, id, *index).await?;
    }

    let mut tx = state.db.begin().await?;
    let inserted = sqlx::query(
        "INSERT INTO session_events (session_id, client_event_id, kind, detail)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (session_id, client_event_id) DO NOTHING",
    )
    .bind(id)
    .bind(req.client_event_id)
    .bind(kind)
    .bind(&req.detail)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if inserted == 0 {
        // A retry of an event we already have: nothing to do.
        return Ok(StatusCode::NO_CONTENT);
    }
    // Also locks the session row, before any segment row is touched.
    let counted = sqlx::query(
        "UPDATE sessions SET event_count = event_count + 1, updated_at = now()
          WHERE id = $1 AND event_count < $2",
    )
    .bind(id)
    .bind(i64::from(state.config.limits.max_events_per_session))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if counted == 0 {
        if lost.is_none() {
            return Err(ApiError::quota(format!(
                "a session may have at most {} events",
                state.config.limits.max_events_per_session
            )));
        }
        // A tombstone is never refused: it is the only way the server
        // learns that a segment will not come. Over the quota the event
        // row itself is not kept (so the log stays bounded), but the
        // segment is still recorded as lost. A retry then finds no row
        // and applies the tombstone again, which changes nothing.
        sqlx::query("DELETE FROM session_events WHERE session_id = $1 AND client_event_id = $2")
            .bind(id)
            .bind(req.client_event_id)
            .execute(&mut *tx)
            .await?;
        crate::watermark::lock_session(&mut tx, id).await?;
    }

    let mut abort_upload = None;
    if let Some((index, reason)) = lost {
        let prev: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT state, upload_id FROM segments
              WHERE session_id = $1 AND idx = $2 FOR UPDATE",
        )
        .bind(id)
        .bind(index as i32)
        .fetch_optional(&mut *tx)
        .await?;
        // If the server already holds the bytes (`uploaded` or `verified`),
        // its own verification decides and the tombstone is ignored.
        let applies = !matches!(
            prev.as_ref().map(|p| p.0.as_str()),
            Some("uploaded" | "verified")
        );
        if applies {
            // An upload the row held may have left verified copies behind
            // (a failed verification whose cleanup did not finish): the
            // sweep deletes them.
            sqlx::query(
                "INSERT INTO segments (session_id, idx, state, error)
                 VALUES ($1, $2, 'lost', $3)
                 ON CONFLICT (session_id, idx) DO UPDATE
                    SET state = 'lost', error = EXCLUDED.error, error_code = NULL,
                        stale_uploads = CASE WHEN segments.upload_id IS NULL
                                             THEN segments.stale_uploads
                                             ELSE array_append(segments.stale_uploads,
                                                               segments.upload_id) END,
                        upload_id = NULL, updated_at = now()",
            )
            .bind(id)
            .bind(index as i32)
            .bind(&reason)
            .execute(&mut *tx)
            .await?;
            // `lost` is final: the watermark may move over this index and
            // over verified segments that were waiting behind it.
            if crate::watermark::advance(&mut tx, id).await?.is_some() {
                state.metrics.watermark_advanced();
            }
            abort_upload = prev.and_then(|p| p.1).map(|u| (index, u));
            tracing::warn!(session = %id, index, %reason, "segment reported lost");
        }
    }
    tx.commit().await?;
    if let Some((index, upload_id)) = abort_upload {
        // Free the storage held by the abandoned multipart upload.
        let key = segment_key(SessionId(id), index);
        state.storage.abort_multipart(&key, &upload_id).await;
    }
    Ok(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transitions() {
        use SessionState::*;
        assert!(transition_allowed(Recording, Stopped));
        assert!(transition_allowed(Recording, Interrupted));
        assert!(transition_allowed(Stopped, Stopped));
        assert!(!transition_allowed(Stopped, Recording));
        assert!(!transition_allowed(Interrupted, Stopped));
        assert!(!transition_allowed(Stopped, Interrupted));
    }
}
