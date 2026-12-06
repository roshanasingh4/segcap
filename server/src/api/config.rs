//! Remote configuration routes: what a device fetches, and what an
//! administrator sets. See `crate::remote_config` and `docs/api.md`.

use super::{Json, Path, Query};
use crate::auth::{AdminAuth, DeviceAuth};
use crate::error::{ApiError, ApiResult};
use crate::remote_config::{
    self, stored, Change, EffectiveConfig, Stored, StoredRow, STORED_COLUMNS,
};
use crate::AppState;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// What a device is served: the configuration that applies to it and
/// the tag to send back next time.
#[derive(Debug, Serialize, Deserialize)]
pub struct ConfigResponse {
    pub config_etag: String,
    /// `null` in a heartbeat answer when the client's tag is current.
    pub config: Option<EffectiveConfig>,
}

/// Whether an `If-None-Match` value names `etag`.
fn matches(if_none_match: &str, etag: &str) -> bool {
    if_none_match
        .split(',')
        .map(|t| t.trim().trim_start_matches("W/"))
        .any(|t| t == etag || t == "*")
}

/// `GET /v1/config`: the calling device's configuration. `304` when
/// `If-None-Match` names the current tag.
pub async fn device_config(
    auth: DeviceAuth,
    State(state): State<AppState>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let cfg = remote_config::effective(&state.db, auth.device_id).await?;
    let etag = cfg.etag();
    let tag = HeaderValue::from_str(&etag).map_err(ApiError::internal)?;
    let current = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| matches(v, &etag));
    let cache = HeaderValue::from_static("no-cache");
    if current {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, tag), (header::CACHE_CONTROL, cache)],
        )
            .into_response());
    }
    Ok((
        [(header::ETAG, tag), (header::CACHE_CONTROL, cache)],
        Json(ConfigResponse {
            config_etag: etag,
            config: Some(cfg),
        }),
    )
        .into_response())
}

/// The heartbeat's answer for a client that sent `config_etag`: the
/// current tag, and the configuration unless the client already has it.
pub async fn for_heartbeat(
    state: &AppState,
    device: Uuid,
    client_etag: &str,
) -> ApiResult<ConfigResponse> {
    let cfg = remote_config::effective(&state.db, device).await?;
    let etag = cfg.etag();
    Ok(ConfigResponse {
        config: (client_etag != etag).then_some(cfg),
        config_etag: etag,
    })
}

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    pub limit: Option<i64>,
    /// `next_after` of the previous page.
    pub after: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ConfigList {
    /// `null` until a default document is stored: the built-in values
    /// apply.
    pub default: Option<Stored>,
    /// What a device without a document of its own gets.
    pub default_effective: EffectiveConfig,
    /// Devices with a document of their own, by device id.
    pub devices: Vec<Stored>,
    pub next_after: Option<Uuid>,
}

fn page_limit(limit: Option<i64>) -> ApiResult<i64> {
    match limit {
        None => Ok(100),
        Some(n) if (1..=1000).contains(&n) => Ok(n),
        Some(_) => Err(ApiError::invalid("limit must be between 1 and 1000")),
    }
}

/// `GET /v1/admin/config`: the default document and the per-device
/// documents, paged.
pub async fn list(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<ConfigList>> {
    let limit = page_limit(q.limit)?;
    let default: Option<StoredRow> = sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM remote_config WHERE scope = 'default'"
    ))
    .fetch_optional(&state.db)
    .await?;
    let default = default.map(stored);
    let rows: Vec<StoredRow> = sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM remote_config
          WHERE device_id IS NOT NULL AND ($1::UUID IS NULL OR device_id > $1)
          ORDER BY device_id LIMIT $2"
    ))
    .bind(q.after)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    let mut devices: Vec<Stored> = rows.into_iter().map(stored).collect();
    devices.truncate(limit as usize);
    Ok(Json(ConfigList {
        default_effective: EffectiveConfig::resolve(default.as_ref(), None),
        default,
        next_after: more
            .then(|| devices.last().and_then(|d| d.device_id))
            .flatten(),
        devices,
    }))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceConfigView {
    pub device_id: Uuid,
    /// The device's own document; `null` if it has none.
    pub stored: Option<Stored>,
    /// What applies to the device, and the tag it is served with.
    pub effective: EffectiveConfig,
    pub config_etag: String,
}

/// `GET /v1/admin/config/devices/{device_id}`.
pub async fn get_device(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(device): Path<Uuid>,
) -> ApiResult<Json<DeviceConfigView>> {
    let (default, own) = remote_config::load_stored(&state.db, device).await?;
    let effective = EffectiveConfig::resolve(default.as_ref(), own.as_ref());
    Ok(Json(DeviceConfigView {
        device_id: device,
        stored: own,
        config_etag: effective.etag(),
        effective,
    }))
}

/// `PUT /v1/admin/config/default`.
pub async fn put_default(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Json(change): Json<Change>,
) -> ApiResult<Json<Stored>> {
    Ok(Json(remote_config::set(&state.db, None, change).await?))
}

/// `PUT /v1/admin/config/devices/{device_id}`.
pub async fn put_device(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Path(device): Path<Uuid>,
    Json(change): Json<Change>,
) -> ApiResult<Json<Stored>> {
    Ok(Json(
        remote_config::set(&state.db, Some(device), change).await?,
    ))
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    pub limit: Option<i64>,
    /// `default` or a device id. Omitted: every scope.
    pub scope: Option<String>,
    /// `next_before` of the previous page.
    pub before: Option<i64>,
}

#[derive(Debug, Serialize, Deserialize, sqlx::FromRow)]
pub struct ConfigAuditEntry {
    pub id: i64,
    pub created_at: DateTime<Utc>,
    pub scope: String,
    pub device_id: Option<Uuid>,
    pub version: i64,
    /// `set` or `clear`.
    pub action: String,
    pub actor: String,
    pub reason: String,
    pub before: Option<serde_json::Value>,
    pub after: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ConfigAuditPage {
    /// Newest first.
    pub entries: Vec<ConfigAuditEntry>,
    pub next_before: Option<i64>,
}

/// `GET /v1/admin/config/audit`: every change, newest first.
pub async fn audit(
    _auth: AdminAuth,
    State(state): State<AppState>,
    Query(q): Query<AuditQuery>,
) -> ApiResult<Json<ConfigAuditPage>> {
    let limit = page_limit(q.limit)?;
    let mut rows: Vec<ConfigAuditEntry> = sqlx::query_as(
        "SELECT id, created_at, scope, device_id, version, action, actor, reason, before, after
           FROM remote_config_audit
          WHERE ($1::TEXT IS NULL OR scope = $1) AND ($2::BIGINT IS NULL OR id < $2)
          ORDER BY id DESC LIMIT $3",
    )
    .bind(q.scope.as_deref().map(str::to_lowercase))
    .bind(q.before)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    Ok(Json(ConfigAuditPage {
        next_before: more.then(|| rows.last().map(|r| r.id)).flatten(),
        entries: rows,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn if_none_match_values() {
        assert!(matches("\"cfg-1-0-ab\"", "\"cfg-1-0-ab\""));
        assert!(matches("\"x\", W/\"cfg-1-0-ab\"", "\"cfg-1-0-ab\""));
        assert!(matches("*", "\"cfg-1-0-ab\""));
        assert!(!matches("\"cfg-1-0-ac\"", "\"cfg-1-0-ab\""));
        assert!(!matches("", "\"cfg-1-0-ab\""));
    }
}
