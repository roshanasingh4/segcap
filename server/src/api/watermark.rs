//! Watermark routes: how far a session, a device, or the whole fleet has
//! been processed. See [`crate::watermark`] for how the numbers are kept
//! and `docs/api.md` ("Processed watermark") for the contract.

use super::{parse_session_id, Json, Path, Query, RequestSlot};
use crate::auth::{ViewerAuth, ViewerOrDevice};
use crate::error::{ApiError, ApiResult};
use crate::watermark::{self, BlockedOn, Waiter, Watermark, WatermarkRow, MAX_WAIT};
use crate::AppState;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use uuid::Uuid;

#[derive(Deserialize)]
pub struct WatermarkQuery {
    /// The `final_through` the caller already knows.
    pub after: Option<u32>,
    /// Seconds to wait for it to be exceeded, at most 25.
    pub wait: Option<f64>,
}

/// The entity tags an `If-None-Match` header lists, without `W/`.
fn if_none_match(headers: &HeaderMap) -> Vec<String> {
    headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|v| v.trim().trim_start_matches("W/").to_owned())
        .filter(|v| !v.is_empty())
        .collect()
}

/// Whether an `If-None-Match` header names `etag` (or is `*`).
fn none_match(headers: &HeaderMap, etag: &str) -> bool {
    if_none_match(headers).iter().any(|v| v == etag || v == "*")
}

/// `GET /v1/sessions/{id}/watermark`. Viewer, or the device that owns the
/// session.
///
/// With `after` and `wait` it is a long poll. While it waits it holds no
/// request slot; it counts against the long-poll caps instead, and over a
/// cap it is answered at once with the current state.
pub async fn session_watermark(
    auth: ViewerOrDevice,
    State(state): State<AppState>,
    slot: Option<Extension<RequestSlot>>,
    Path(raw_id): Path<String>,
    Query(q): Query<WatermarkQuery>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    let id = parse_session_id(&raw_id)?;
    let who = match auth {
        ViewerOrDevice::Device(device) => {
            super::check_owner(&state.db, id, device).await?;
            Waiter::Device(device)
        }
        ViewerOrDevice::Viewer => Waiter::Viewer,
    };
    let wait = match q.wait {
        None => Duration::ZERO,
        Some(w) if w.is_finite() && (0.0..=MAX_WAIT.as_secs_f64()).contains(&w) => {
            Duration::from_secs_f64(w)
        }
        Some(_) => {
            return Err(ApiError::invalid(format!(
                "wait must be between 0 and {} seconds",
                MAX_WAIT.as_secs()
            )))
        }
    };
    // Answer before the request deadline cuts the connection.
    let wait = wait.min(
        state
            .config
            .limits
            .request_timeout
            .saturating_sub(Duration::from_secs(2)),
    );
    let not_found = || ApiError::not_found("session not found");
    let view = match q.after {
        Some(after) if !wait.is_zero() => {
            let known: Vec<String> = if_none_match(&headers)
                .into_iter()
                .filter(|v| v != "*")
                .collect();
            let release = || {
                if let Some(Extension(slot)) = &slot {
                    slot.release();
                }
            };
            watermark::wait_for_advance_as(&state, id, after, wait, &known, who, release)
                .await?
                .ok_or_else(not_found)?
        }
        _ => watermark::load(&state, id).await?.ok_or_else(not_found)?,
    };
    let etag = view.etag();
    let etag_value = HeaderValue::try_from(etag.as_str()).map_err(ApiError::internal)?;
    let cache = HeaderValue::from_static("no-cache");
    if none_match(&headers, &etag) {
        return Ok((
            StatusCode::NOT_MODIFIED,
            [(header::ETAG, etag_value), (header::CACHE_CONTROL, cache)],
        )
            .into_response());
    }
    Ok((
        [(header::ETAG, etag_value), (header::CACHE_CONTROL, cache)],
        Json(view),
    )
        .into_response())
}

/// Feed cursor: a `watermark_at` (microseconds since the epoch) and the
/// session id that held it. Opaque to clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FeedCursor {
    pub at: DateTime<Utc>,
    pub id: Uuid,
}

impl FeedCursor {
    pub fn encode(&self) -> String {
        format!("{}.{}", self.at.timestamp_micros(), self.id.simple())
    }

    pub fn parse(s: &str) -> Option<Self> {
        let (micros, id) = s.split_once('.')?;
        Some(Self {
            at: DateTime::from_timestamp_micros(micros.parse().ok()?)?,
            id: Uuid::parse_str(id).ok()?,
        })
    }
}

#[derive(Deserialize)]
pub struct FeedQuery {
    pub advanced_after: Option<String>,
    pub limit: Option<i64>,
    pub device_id: Option<Uuid>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Feed {
    pub watermarks: Vec<Watermark>,
    /// Pass as `advanced_after` to continue. Equal to the request's cursor
    /// when nothing newer exists; `null` only if no session has ever
    /// advanced and none was given.
    pub next_cursor: Option<String>,
    /// More entries were available than `limit`.
    pub has_more: bool,
}

/// `GET /v1/watermarks`: sessions in the order their watermark last
/// advanced, oldest first. Viewer only.
pub async fn feed(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<FeedQuery>,
) -> ApiResult<Json<Feed>> {
    let limit = q.limit.unwrap_or(100);
    if !(1..=1000).contains(&limit) {
        return Err(ApiError::invalid("limit must be between 1 and 1000"));
    }
    let cursor =
        match q.advanced_after.as_deref().filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => Some(FeedCursor::parse(raw).ok_or_else(|| {
                ApiError::invalid("advanced_after is not a cursor from this feed")
            })?),
        };
    let rows: Vec<WatermarkRow> = sqlx::query_as(&format!(
        "{} WHERE s.watermark_at IS NOT NULL
            AND ($1::TIMESTAMPTZ IS NULL
                 OR (s.watermark_at, s.id) > ($1::TIMESTAMPTZ, $2::UUID))
            AND ($3::UUID IS NULL OR s.device_id = $3)
          ORDER BY s.watermark_at, s.id
          LIMIT $4",
        watermark::select_sql("$5")
    ))
    .bind(cursor.map(|c| c.at))
    .bind(cursor.map(|c| c.id).unwrap_or_default())
    .bind(q.device_id)
    .bind(limit + 1)
    .bind(state.config.stale_after.as_secs_f64())
    .fetch_all(&state.db)
    .await?;
    let has_more = rows.len() as i64 > limit;
    let watermarks: Vec<Watermark> = rows
        .into_iter()
        .take(limit as usize)
        .map(Into::into)
        .collect();
    let next_cursor = watermarks
        .last()
        .and_then(|w| {
            Some(FeedCursor {
                at: w.advanced_at?,
                id: w.session_id,
            })
        })
        .or(cursor)
        .map(|c| c.encode());
    Ok(Json(Feed {
        watermarks,
        next_cursor,
        has_more,
    }))
}

/// How far the recorder has got, from the device's last heartbeat.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecordedHead {
    pub session_id: Uuid,
    /// Highest sealed segment index of that session.
    pub last_sealed_index: Option<u32>,
    /// Session time the last sealed segment ends at.
    pub sealed_hns: Option<i64>,
    pub reported_at: Option<DateTime<Utc>>,
}

/// The oldest session of a device that is not complete yet.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OldestIncomplete {
    pub session_id: Uuid,
    pub state: String,
    pub segment_count: Option<u32>,
    pub final_through: u32,
    pub watermark_hns: i64,
}

/// Processing position of one device, as embedded in `GET /v1/devices`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct DeviceWatermark {
    pub oldest_incomplete: Option<OldestIncomplete>,
    /// Sessions of this device that are not complete.
    pub sessions_behind: i64,
    pub recorded_head: Option<RecordedHead>,
    /// Recorded (sealed) media of the session being recorded that is not
    /// processed yet, in seconds. 0 when nothing is being recorded and no
    /// session is behind; `null` when it cannot be told (older recorders
    /// do not report a head, or only ended sessions are behind).
    pub lag_seconds: Option<f64>,
}

/// Columns [`device_watermark_sql`] adds to a device row.
#[derive(sqlx::FromRow)]
pub(crate) struct DeviceWatermarkRow {
    o_session: Option<Uuid>,
    o_state: Option<String>,
    o_count: Option<i32>,
    o_final_through: Option<i32>,
    o_hns: Option<i64>,
    sessions_behind: i64,
    head_watermark_hns: Option<i64>,
}

/// SQL condition (over `sessions s`): the session is not complete.
const INCOMPLETE: &str = "NOT (s.state <> 'recording' AND s.segment_count IS NOT NULL
          AND s.final_through >= s.segment_count)";

/// `SELECT` list (after the caller's own device columns) and joins that
/// produce a [`DeviceWatermarkRow`] for each row of `devices`: the table
/// `devices d`, or a subquery aliased `d` that cuts a page of it first.
pub(crate) fn device_watermark_sql(devices: &str) -> String {
    format!(
        "o.id AS o_session, o.state AS o_state, o.segment_count AS o_count,
                o.final_through AS o_final_through, o.watermark_hns AS o_hns,
                COALESCE(b.n, 0) AS sessions_behind,
                hs.watermark_hns AS head_watermark_hns
           FROM {devices}
           LEFT JOIN LATERAL (
                SELECT s.id, s.state, s.segment_count, s.final_through, s.watermark_hns
                  FROM sessions s WHERE s.device_id = d.id AND {INCOMPLETE}
                 ORDER BY s.id LIMIT 1) o ON true
           LEFT JOIN LATERAL (
                SELECT count(*) AS n FROM sessions s
                 WHERE s.device_id = d.id AND {INCOMPLETE}) b ON true
           LEFT JOIN sessions hs
             ON hs.device_id = d.id
            AND hs.id = CASE WHEN (d.last_heartbeat->>'session_id')
                                  ~* '^[0-9a-f]{{8}}-([0-9a-f]{{4}}-){{3}}[0-9a-f]{{12}}$'
                             THEN (d.last_heartbeat->>'session_id')::UUID END"
    )
}

impl DeviceWatermarkRow {
    pub(crate) fn into_view(self, heartbeat: Option<&serde_json::Value>) -> DeviceWatermark {
        let hb = |k: &str| heartbeat.and_then(|h| h.get(k));
        let recorded_head = hb("session_id")
            .and_then(|v| v.as_str())
            .and_then(|s| Uuid::parse_str(s).ok())
            .map(|session_id| RecordedHead {
                session_id,
                last_sealed_index: hb("last_sealed_index")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok()),
                sealed_hns: hb("sealed_hns").and_then(|v| v.as_i64()),
                reported_at: hb("received_at")
                    .and_then(|v| v.as_str())
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|t| t.with_timezone(&Utc)),
            });
        let lag_seconds = match (&recorded_head, self.head_watermark_hns) {
            (Some(head), Some(processed)) => head.sealed_hns.map(|sealed| {
                sealed.saturating_sub(processed).max(0) as f64
                    / segcap_core::model::HNS_PER_SEC as f64
            }),
            (None, _) if self.sessions_behind == 0 => Some(0.0),
            _ => None,
        };
        let oldest_incomplete = self.o_session.map(|session_id| OldestIncomplete {
            session_id,
            state: self.o_state.unwrap_or_default(),
            segment_count: self.o_count.map(|n| n.max(0) as u32),
            final_through: self.o_final_through.unwrap_or(0).max(0) as u32,
            watermark_hns: self.o_hns.unwrap_or(0),
        });
        DeviceWatermark {
            oldest_incomplete,
            sessions_behind: self.sessions_behind,
            recorded_head,
            lag_seconds,
        }
    }
}

/// `GET /v1/devices/{id}/watermark`.
#[derive(Debug, Serialize, Deserialize)]
pub struct DeviceWatermarkResponse {
    pub device_id: Uuid,
    /// Full watermark of the oldest session that is not complete.
    pub oldest_incomplete: Option<Watermark>,
    pub sessions_behind: i64,
    pub recorded_head: Option<RecordedHead>,
    pub lag_seconds: Option<f64>,
    /// What the oldest incomplete session waits on.
    pub blocked_on: Option<BlockedOn>,
}

/// Viewer, or the device itself.
pub async fn device_watermark(
    auth: ViewerOrDevice,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> ApiResult<Json<DeviceWatermarkResponse>> {
    let id = Uuid::parse_str(&raw_id)
        .map_err(|_| ApiError::invalid(format!("invalid device id {raw_id:?}")))?;
    if let ViewerOrDevice::Device(me) = auth {
        if me != id {
            return Err(ApiError::forbidden("a device reads only its own watermark"));
        }
    }
    #[derive(sqlx::FromRow)]
    struct Row {
        last_heartbeat: Option<serde_json::Value>,
        #[sqlx(flatten)]
        wm: DeviceWatermarkRow,
    }
    let row: Option<Row> = sqlx::query_as(&format!(
        "SELECT d.last_heartbeat, {} WHERE d.id = $1",
        device_watermark_sql("devices d")
    ))
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let row = row.ok_or_else(|| ApiError::not_found("device not found"))?;
    let view = row.wm.into_view(row.last_heartbeat.as_ref());
    let oldest = match &view.oldest_incomplete {
        Some(o) => watermark::load(&state, o.session_id).await?,
        None => None,
    };
    Ok(Json(DeviceWatermarkResponse {
        device_id: id,
        blocked_on: oldest.as_ref().and_then(|w| w.blocked_on.clone()),
        oldest_incomplete: oldest,
        sessions_behind: view.sessions_behind,
        recorded_head: view.recorded_head,
        lag_seconds: view.lag_seconds,
    }))
}

/// How long a `/readyz` result is reused.
pub const READY_TTL: Duration = Duration::from_secs(1);

/// The last readiness result. `/readyz` needs no token, and each probe
/// costs a database round trip and a storage request, so the result is
/// kept for [`READY_TTL`] and concurrent requests share one probe: however
/// often the route is called, the dependencies see about one probe a
/// second.
#[derive(Default)]
pub struct ReadinessCache {
    last: tokio::sync::Mutex<Option<(std::time::Instant, bool, bool)>>,
    probes: std::sync::atomic::AtomicU64,
}

impl ReadinessCache {
    /// Probes run so far (as opposed to answers served from the cache).
    pub fn probes(&self) -> u64 {
        self.probes.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// `GET /readyz`: can this process do its job right now? Checks Postgres
/// and the bucket, each with a short timeout. No auth, no detail beyond
/// which dependency failed. Cached for [`READY_TTL`].
pub async fn readyz(State(state): State<AppState>) -> Response {
    const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
    // Held across the probe: requests arriving meanwhile wait for its
    // result instead of starting their own.
    let mut last = state.readiness.last.lock().await;
    let (db, bucket) = match *last {
        Some((at, db, bucket)) if at.elapsed() < READY_TTL => (db, bucket),
        _ => {
            state
                .readiness
                .probes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let db = async {
                matches!(
                    tokio::time::timeout(
                        PROBE_TIMEOUT,
                        sqlx::query_scalar::<_, i32>("SELECT 1").fetch_one(&state.db)
                    )
                    .await,
                    Ok(Ok(1))
                )
            };
            let bucket = async {
                match tokio::time::timeout(PROBE_TIMEOUT, state.storage.reachable()).await {
                    Ok(Ok(())) => true,
                    Ok(Err(e)) => {
                        tracing::warn!(error = %format!("{e:#}"), "readiness: bucket check failed");
                        false
                    }
                    Err(_) => false,
                }
            };
            let (db, bucket) = tokio::join!(db, bucket);
            *last = Some((std::time::Instant::now(), db, bucket));
            (db, bucket)
        }
    };
    drop(last);
    let status = if db && bucket {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let word = |ok: bool| if ok { "ok" } else { "unavailable" };
    (
        status,
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::json!({
            "ready": db && bucket,
            "postgres": word(db),
            "bucket": word(bucket),
        })),
    )
        .into_response()
}

/// `GET /metrics`: Prometheus text. Bearer viewer token, or the metrics
/// token if one is configured.
pub async fn metrics(State(state): State<AppState>, headers: HeaderMap) -> ApiResult<Response> {
    let token = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, t)| t.trim());
    let allowed = token.is_some_and(|t| {
        crate::auth::secret_eq(t, &state.config.viewer_token)
            || state
                .config
                .metrics_token
                .as_deref()
                .is_some_and(|m| crate::auth::secret_eq(t, m))
    });
    if !allowed {
        return Err(ApiError::unauthorized());
    }
    let text = crate::metrics::render(&state).await?;
    Ok((
        [
            (
                header::CONTENT_TYPE,
                "text/plain; version=0.0.4; charset=utf-8",
            ),
            (header::CACHE_CONTROL, "no-store"),
        ],
        text,
    )
        .into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_round_trips_to_the_microsecond() {
        let c = FeedCursor {
            at: DateTime::from_timestamp_micros(1_796_464_800_123_456).unwrap(),
            id: Uuid::now_v7(),
        };
        assert_eq!(FeedCursor::parse(&c.encode()), Some(c));
        for bad in ["", "abc", "1.2", "x.00000000000000000000000000000000"] {
            assert!(FeedCursor::parse(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn if_none_match_forms() {
        let mut h = HeaderMap::new();
        assert!(!none_match(&h, "\"wm-1\""));
        h.insert(header::IF_NONE_MATCH, "\"x\", W/\"wm-1\"".parse().unwrap());
        assert!(none_match(&h, "\"wm-1\""));
        assert!(!none_match(&h, "\"wm-2\""));
        h.insert(header::IF_NONE_MATCH, "*".parse().unwrap());
        assert!(none_match(&h, "\"wm-2\""));
    }
}
