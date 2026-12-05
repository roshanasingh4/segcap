use super::{check_owner, parse_session_id, Json, Path};
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult};
use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use segcap_core::model::{SessionMeta, SessionState};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub struct RegisterResponse {
    pub session_id: Uuid,
    pub created: bool,
}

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
        // Already registered: fine if by this device (client retry).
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
}

pub async fn set_state(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Json(req): Json<StateRequest>,
) -> ApiResult<StatusCode> {
    let id = parse_session_id(&raw_id)?;
    check_owner(&state.db, id, auth.device_id).await?;
    sqlx::query("UPDATE sessions SET state = $2, updated_at = now() WHERE id = $1")
        .bind(id)
        .bind(req.state.as_str())
        .execute(&state.db)
        .await?;
    Ok(StatusCode::NO_CONTENT)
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
    // A segment_lost tombstone must name the segment.
    let lost = if kind == KIND_SEGMENT_LOST {
        let index = req
            .detail
            .get("index")
            .and_then(serde_json::Value::as_u64)
            .and_then(|i| i32::try_from(i).ok())
            .ok_or_else(|| ApiError::invalid("segment_lost needs detail.index"))?;
        let reason = req
            .detail
            .get("reason")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("reported lost by client")
            .to_owned();
        Some((index, reason))
    } else {
        None
    };

    let mut tx = state.db.begin().await?;
    check_owner(&mut *tx, id, auth.device_id).await?;
    sqlx::query(
        "INSERT INTO session_events (session_id, client_event_id, kind, detail)
         VALUES ($1, $2, $3, $4)
         ON CONFLICT (session_id, client_event_id) DO NOTHING",
    )
    .bind(id)
    .bind(req.client_event_id)
    .bind(kind)
    .bind(&req.detail)
    .execute(&mut *tx)
    .await?;
    if let Some((index, reason)) = lost {
        // Upsert the tombstone. If the server already holds the bytes
        // (`uploaded` or `verified`), its own verification decides and the
        // tombstone is ignored.
        sqlx::query(
            "INSERT INTO segments (session_id, idx, state, error)
             VALUES ($1, $2, 'lost', $3)
             ON CONFLICT (session_id, idx) DO UPDATE
                SET state = 'lost', error = EXCLUDED.error, upload_id = NULL,
                    updated_at = now()
              WHERE segments.state NOT IN ('uploaded', 'verified')",
        )
        .bind(id)
        .bind(index)
        .bind(&reason)
        .execute(&mut *tx)
        .await?;
        tracing::warn!(session = %id, index, %reason, "segment reported lost");
    }
    sqlx::query("UPDATE sessions SET updated_at = now() WHERE id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
