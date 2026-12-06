use super::Json;
use crate::auth::{generate_token, hash_token, DeviceAuth, EnrollAuth};
use crate::error::{ApiError, ApiResult};
use crate::ratelimit::client_ip;
use crate::AppState;
use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct EnrollRequest {
    pub name: String,
    pub os_version: String,
    /// A secret the installation made for itself and keeps (32 to 256
    /// printable ASCII characters). Enrolling again with the same secret
    /// keeps the device id and replaces the token. Optional.
    #[serde(default)]
    pub installation_secret: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub struct EnrollResponse {
    pub device_id: Uuid,
    pub token: String,
    /// `true`: the installation was enrolled before; this is its device
    /// with a new token, and the old token no longer works.
    #[serde(default)]
    pub reenrolled: bool,
}

/// Shortest and longest installation secret.
pub const MIN_INSTALLATION_SECRET: usize = 32;
pub const MAX_INSTALLATION_SECRET: usize = 256;

fn installation_secret(v: &str) -> ApiResult<&str> {
    let ok = (MIN_INSTALLATION_SECRET..=MAX_INSTALLATION_SECRET).contains(&v.len())
        && v.bytes().all(|b| b.is_ascii_graphic());
    if ok {
        Ok(v)
    } else {
        Err(ApiError::invalid(format!(
            "installation_secret must be {MIN_INSTALLATION_SECRET} to \
             {MAX_INSTALLATION_SECRET} printable ASCII characters without spaces"
        )))
    }
}

/// Rate limit by client address before the enrollment key is even looked
/// at, so failed guesses are throttled too.
pub struct EnrollRateLimit;

impl FromRequestParts<AppState> for EnrollRateLimit {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let peer = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|c| c.0.ip());
        let forwarded = parts
            .headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok());
        let ip = client_ip(peer, forwarded, state.config.trusted_proxy);
        if state.enroll_limiter.check(ip) {
            Ok(Self)
        } else {
            tracing::warn!(%ip, "enrollment rate limited");
            Err(ApiError::too_many_requests())
        }
    }
}

fn clean(field: &str, v: &str) -> ApiResult<String> {
    let v = v.trim();
    if v.is_empty() || v.len() > 256 || v.chars().any(char::is_control) {
        return Err(ApiError::invalid(format!(
            "{field} must be 1 to 256 printable characters"
        )));
    }
    Ok(v.to_owned())
}

pub async fn enroll(
    _limit: EnrollRateLimit,
    _auth: EnrollAuth,
    State(state): State<AppState>,
    Json(req): Json<EnrollRequest>,
) -> ApiResult<(StatusCode, Json<EnrollResponse>)> {
    let name = clean("name", &req.name)?;
    let os_version = clean("os_version", &req.os_version)?;
    let secret = req
        .installation_secret
        .as_deref()
        .map(installation_secret)
        .transpose()?;
    let token = generate_token();
    let Some(secret) = secret else {
        let device_id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO devices (id, name, os_version, token_hash) VALUES ($1, $2, $3, $4)",
        )
        .bind(device_id)
        .bind(&name)
        .bind(&os_version)
        .bind(hash_token(&token).as_slice())
        .execute(&state.db)
        .await?;
        tracing::info!(%device_id, %name, "device enrolled");
        return Ok((
            StatusCode::CREATED,
            Json(EnrollResponse {
                device_id,
                token,
                reenrolled: false,
            }),
        ));
    };
    let (device_id, reenrolled) = enroll_installation(
        &state.db,
        &name,
        &os_version,
        &hash_token(&token),
        &hash_token(secret),
    )
    .await?
    .ok_or_else(|| {
        ApiError::conflict(
            "this installation's device is being deleted; enrol again once the deletion is done",
        )
    })?;
    if reenrolled {
        tracing::info!(%device_id, %name, "device enrolled again; its old token no longer works");
    } else {
        tracing::info!(%device_id, %name, "device enrolled");
    }
    let status = if reenrolled {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((
        status,
        Json(EnrollResponse {
            device_id,
            token,
            reenrolled,
        }),
    ))
}

/// Enrol the installation whose secret hashes to `secret_hash`: its
/// device again with a new token (`(id, true)`), or a new device
/// (`(id, false)`). `None`: its device is being deleted.
///
/// The device's row is locked first (`FOR UPDATE`), and whether it is
/// being deleted is read afterwards, in a statement of its own. A
/// deletion's lock-out writes the same row, so it either waits for this
/// enrolment and then scrambles the token it gave, or commits first, and
/// then the check here sees it. (A check inside the upsert's own
/// statement would read the snapshot taken before it waited, and miss a
/// lock-out that committed in the meantime.) Two enrolments with one
/// secret at once make one row: the second insert finds the first's
/// row once that commits, and goes round again to lock it.
async fn enroll_installation(
    db: &sqlx::PgPool,
    name: &str,
    os_version: &str,
    token_hash: &[u8],
    secret_hash: &[u8],
) -> sqlx::Result<Option<(Uuid, bool)>> {
    let mut tx = db.begin().await?;
    for _ in 0..8 {
        let found: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM devices WHERE installation_hash = $1 FOR UPDATE")
                .bind(secret_hash)
                .fetch_optional(&mut *tx)
                .await?;
        if let Some(id) = found {
            let deleting: bool = sqlx::query_scalar(
                "SELECT EXISTS (SELECT 1 FROM deleted_devices WHERE device_id = $1)
                     OR EXISTS (SELECT 1 FROM deletions
                                 WHERE device_id = $1 AND scope = 'device'
                                   AND state IN ('pending', 'sweeping'))",
            )
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
            if deleting {
                return Ok(None);
            }
            sqlx::query(
                "UPDATE devices SET name = $2, os_version = $3, token_hash = $4,
                        reenrolled_at = now()
                  WHERE id = $1",
            )
            .bind(id)
            .bind(name)
            .bind(os_version)
            .bind(token_hash)
            .execute(&mut *tx)
            .await?;
            tx.commit().await?;
            return Ok(Some((id, true)));
        }
        let inserted: Option<Uuid> = sqlx::query_scalar(
            "INSERT INTO devices (id, name, os_version, token_hash, installation_hash)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (installation_hash) WHERE installation_hash IS NOT NULL DO NOTHING
             RETURNING id",
        )
        .bind(Uuid::now_v7())
        .bind(name)
        .bind(os_version)
        .bind(token_hash)
        .bind(secret_hash)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(id) = inserted {
            tx.commit().await?;
            return Ok(Some((id, false)));
        }
        // Another enrolment with this secret inserted its row and
        // committed meanwhile: lock that one.
    }
    Err(sqlx::Error::Protocol(
        "an enrolment with this installation secret did not settle".into(),
    ))
}

#[derive(Deserialize, Serialize)]
pub struct Heartbeat {
    pub session_id: Option<Uuid>,
    #[serde(default)]
    pub backlog_segments: u64,
    #[serde(default)]
    pub backlog_bytes: u64,
    pub cpu_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub encoder: Option<String>,
    pub app_version: Option<String>,
    /// Highest sealed segment index of `session_id`: how far the recorder
    /// has got. With `sealed_hns` it is the device's recorded head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sealed_index: Option<u32>,
    /// Session time the last sealed segment ends at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_hns: Option<i64>,
    /// Sessions the uploader stopped retrying, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedSession>,
    /// Segments the server refused as they are (too large, over the
    /// index limit, invalid), with the reason. The uploader keeps their
    /// files and carries on with the rest of the session.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<RefusedSegment>,
    /// Segments the uploader sent without the events its journal had
    /// sealed with them, because the events file was gone for good.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events_lost: Vec<EventsLostSegment>,
    /// Lost segments whose video file reappeared on the device after
    /// the loss was recorded here. The device keeps the file.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_files_kept: Vec<KeptLostFile>,
    /// Sealed segments on the device with a file that is not there,
    /// still within the grace period before they are given up.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waiting_for_files: u64,
    /// The tag of the remote configuration the client holds (`""` if
    /// it holds none). A heartbeat that carries it is answered `200`
    /// with the current tag and, if the tag differs, the configuration.
    /// Not stored.
    #[serde(default, skip_serializing)]
    pub config_etag: Option<String>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Deserialize, Serialize)]
pub struct EventsLostSegment {
    pub session_id: Uuid,
    pub index: u32,
    #[serde(default)]
    pub sealed_count: u64,
    #[serde(default)]
    pub sealed_size: u64,
    #[serde(default)]
    pub file_returned: bool,
}

#[derive(Deserialize, Serialize)]
pub struct KeptLostFile {
    pub session_id: Uuid,
    pub index: u32,
}

#[derive(Deserialize, Serialize)]
pub struct ParkedSession {
    pub session_id: Uuid,
    pub reason: String,
}

#[derive(Deserialize, Serialize)]
pub struct RefusedSegment {
    pub session_id: Uuid,
    pub index: u32,
    pub reason: String,
}

/// Most parked sessions and refused segments kept from one heartbeat
/// (the lists of segments without events and of kept files are cut to
/// the same length), and the longest reason.
const MAX_PARKED: usize = 16;
const MAX_REFUSED: usize = 16;
const MAX_PARKED_REASON: usize = 300;

pub async fn heartbeat(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Json(mut hb): Json<Heartbeat>,
) -> ApiResult<Response> {
    hb.parked.truncate(MAX_PARKED);
    hb.refused.truncate(MAX_REFUSED);
    hb.events_lost.truncate(MAX_REFUSED);
    hb.lost_files_kept.truncate(MAX_REFUSED);
    let reasons = hb
        .parked
        .iter_mut()
        .map(|p| &mut p.reason)
        .chain(hb.refused.iter_mut().map(|r| &mut r.reason));
    for reason in reasons {
        if reason.len() > MAX_PARKED_REASON {
            *reason = reason.chars().take(MAX_PARKED_REASON).collect();
        }
    }
    if hb.sealed_hns.is_some_and(|h| h < 0) {
        return Err(ApiError::invalid("sealed_hns must be >= 0"));
    }
    let mut value = serde_json::to_value(&hb).map_err(ApiError::internal)?;
    value["received_at"] = serde_json::Value::String(chrono::Utc::now().to_rfc3339());
    let mut tx = state.db.begin().await?;
    sqlx::query("UPDATE devices SET last_heartbeat = $2, last_seen_at = now() WHERE id = $1")
        .bind(auth.device_id)
        .bind(&value)
        .execute(&mut *tx)
        .await?;
    if let Some(sid) = hb.session_id {
        // Only the owning device's heartbeat is attached to a session; a
        // stale or foreign id is ignored rather than rejected, so a
        // heartbeat never fails because of it.
        sqlx::query(
            "UPDATE sessions SET last_heartbeat = $3, last_heartbeat_at = now()
              WHERE id = $1 AND device_id = $2",
        )
        .bind(sid)
        .bind(auth.device_id)
        .bind(&value)
        .execute(&mut *tx)
        .await?;
    }
    tx.commit().await?;
    // A client that knows about remote configuration says which one it
    // holds and gets the answer here, without a second request. Clients
    // that send no tag get the `204` they always got.
    match &hb.config_etag {
        Some(etag) => {
            let answer = super::config::for_heartbeat(&state, auth.device_id, etag).await?;
            Ok(Json(answer).into_response())
        }
        None => Ok(StatusCode::NO_CONTENT.into_response()),
    }
}
