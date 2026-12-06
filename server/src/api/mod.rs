//! HTTP routes. The contract is `docs/api.md`.

pub mod config;
pub mod deletion;
mod devices;
pub mod ledger;
pub mod read;
mod sessions;
pub mod storage;
mod uploads;
pub mod watermark;

use crate::config::MAX_SEGMENT_INDEX;
use crate::error::{ApiError, ApiResult};
use crate::AppState;
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Request, State};
use axum::http::{header, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::Router;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::OwnedSemaphorePermit;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};
use tower_http::trace::TraceLayer;
use uuid::Uuid;

/// `axum::Json` with errors in the API's error shape.
#[derive(FromRequest)]
#[from_request(via(axum::Json), rejection(ApiError))]
pub struct Json<T>(pub T);

impl<T: serde::Serialize> IntoResponse for Json<T> {
    fn into_response(self) -> axum::response::Response {
        axum::Json(self.0).into_response()
    }
}

/// `axum::extract::Path` with errors in the API's error shape.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Path), rejection(ApiError))]
pub struct Path<T>(pub T);

/// `axum::extract::Query` with errors in the API's error shape.
#[derive(FromRequestParts)]
#[from_request(via(axum::extract::Query), rejection(ApiError))]
pub struct Query<T>(pub T);

/// Parse a session id from the path. Ids are used in object keys, so they
/// are always re-formatted from the parsed value (canonical lowercase,
/// hyphenated), never echoed from the request.
pub fn parse_session_id(raw: &str) -> ApiResult<Uuid> {
    Uuid::parse_str(raw).map_err(|_| ApiError::invalid(format!("invalid session id {raw:?}")))
}

/// Validate a segment index from a path or body before it is used for
/// anything (it becomes an `INTEGER` and part of an object key).
pub fn parse_index(raw: u64) -> ApiResult<u32> {
    u32::try_from(raw)
        .ok()
        .filter(|&i| i <= MAX_SEGMENT_INDEX)
        .ok_or_else(|| {
            ApiError::invalid(format!(
                "segment index must be between 0 and {MAX_SEGMENT_INDEX}"
            ))
        })
}

/// Ensure `device` owns `session`: 404 if it does not exist, 403 if another
/// device created it, 403 `session_deleted` if it was deleted.
pub async fn check_owner<'e, E>(db: E, session: Uuid, device: Uuid) -> ApiResult<()>
where
    E: sqlx::PgExecutor<'e>,
{
    let (owner, deleted_for): (Option<Uuid>, Option<Uuid>) = sqlx::query_as(
        "SELECT (SELECT device_id FROM sessions WHERE id = $1),
                (SELECT device_id FROM deleted_sessions WHERE session_id = $1)",
    )
    .bind(session)
    .fetch_one(db)
    .await?;
    match owner {
        None if deleted_for == Some(device) => Err(ApiError::session_deleted()),
        None => Err(ApiError::not_found("session not found")),
        Some(o) if o != device => Err(ApiError::forbidden("session belongs to another device")),
        Some(_) => Ok(()),
    }
}

/// A request's place under the global concurrency cap. Handlers that are
/// about to wait for a long time without doing work (the watermark long
/// poll) take it from the request extensions and give it back early.
#[derive(Clone)]
pub struct RequestSlot(Arc<Mutex<Option<OwnedSemaphorePermit>>>);

impl RequestSlot {
    /// Give the place back now instead of when the request ends.
    pub fn release(&self) {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).take();
    }
}

/// Global concurrency cap and per-request deadline for the API. Excess
/// load is refused at once with 503 rather than queued. A waiting long
/// poll gives its slot back while it waits (see [`RequestSlot`]); the
/// deadline still applies to it.
async fn admission(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    let Ok(permit) = state.request_slots.clone().try_acquire_owned() else {
        tracing::warn!("request refused: concurrency limit reached");
        return ApiError::unavailable("server is busy; retry later").into_response();
    };
    let slot = RequestSlot(Arc::new(Mutex::new(Some(permit))));
    req.extensions_mut().insert(slot.clone());
    let res = tokio::time::timeout(state.config.limits.request_timeout, next.run(req)).await;
    slot.release();
    match res {
        Ok(res) => res,
        Err(_) => ApiError::unavailable("request timed out").into_response(),
    }
}

/// Per-request counter for `/metrics`. It runs before authentication and
/// for paths that match nothing, so every label comes from a closed set:
/// the route template (never the raw path), a fixed list of methods and a
/// fixed list of statuses (see [`crate::metrics`]).
async fn count_requests(State(state): State<AppState>, req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|p| p.as_str().to_owned());
    let res = next.run(req).await;
    state
        .metrics
        .request(&method, route.as_deref(), res.status().as_u16());
    res
}

async fn healthz() -> &'static str {
    "ok"
}

async fn api_not_found() -> ApiError {
    ApiError::not_found("no such route")
}

pub fn router(state: AppState) -> Router {
    let v1 = Router::new()
        .route("/devices", post(devices::enroll).get(read::list_devices))
        .route("/heartbeat", post(devices::heartbeat))
        .route("/config", get(config::device_config))
        .route("/admin/config", get(config::list))
        .route("/admin/config/default", put(config::put_default))
        .route(
            "/admin/config/devices/{device_id}",
            get(config::get_device).put(config::put_device),
        )
        .route("/admin/config/audit", get(config::audit))
        .route("/sessions", get(read::list_sessions))
        .route(
            "/sessions/{session_id}",
            put(sessions::register).get(read::session_detail),
        )
        .route("/sessions/{session_id}/state", post(sessions::set_state))
        .route(
            "/sessions/{session_id}/events",
            post(sessions::post_event).get(read::session_events),
        )
        .route(
            "/sessions/{session_id}/watermark",
            get(watermark::session_watermark),
        )
        .route("/watermarks", get(watermark::feed))
        .route("/admin/deletions", post(deletion::request))
        .route("/deletions", get(deletion::list))
        .route("/deletions/{id}", get(deletion::get))
        .route("/ledger/sessions", get(ledger::sessions))
        .route("/ledger/sessions/{session_id}", get(ledger::session))
        .route("/ledger/devices", get(ledger::devices))
        .route("/ledger/devices/{device_id}", get(ledger::device_detail))
        .route("/ledger/totals", get(ledger::totals))
        .route("/ledger/entries", get(ledger::entries))
        .route(
            "/admin/ledger/sessions/{session_id}/adjustments",
            post(ledger::adjust),
        )
        .route("/storage", get(storage::summary))
        .route("/storage/devices", get(storage::devices))
        .route("/storage/sessions", get(storage::sessions))
        .route("/storage/audit", get(storage::audit))
        .route(
            "/devices/{device_id}/watermark",
            get(watermark::device_watermark),
        )
        .route("/sessions/{session_id}/playlist.m3u8", get(read::playlist))
        .route(
            "/sessions/{session_id}/segments",
            get(read::session_segments),
        )
        .route(
            "/sessions/{session_id}/segments/{index}",
            get(read::segment_status),
        )
        .route(
            "/sessions/{session_id}/segments/{index}/uploads",
            post(uploads::start),
        )
        .route(
            "/sessions/{session_id}/segments/{index}/complete",
            post(uploads::complete),
        )
        .route(
            "/sessions/{session_id}/segments/{index}/events",
            get(read::segment_events),
        )
        .route(
            "/sessions/{session_id}/segments/{index}/media",
            get(read::segment_media),
        )
        .fallback(api_not_found)
        // Upload-start bodies are the largest: a SegmentInfo and a few numbers.
        .layer(DefaultBodyLimit::max(256 * 1024))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            admission,
        ))
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            count_requests,
        ));

    // The dashboard may be hosted elsewhere; it authenticates with a bearer
    // token (no cookies), so a permissive origin policy is safe. POST and
    // PUT are for its admin actions, which carry the admin token.
    let cors = CorsLayer::new()
        .allow_origin(AllowOrigin::any())
        .allow_methods([Method::GET, Method::POST, Method::PUT, Method::OPTIONS])
        // Range: players fetch fragments of the media route by byte range.
        .allow_headers([
            header::AUTHORIZATION,
            header::CONTENT_TYPE,
            header::RANGE,
            header::IF_NONE_MATCH,
        ])
        .expose_headers([
            header::ETAG,
            axum::http::HeaderName::from_static("x-segcap-next-from"),
        ])
        .max_age(Duration::from_secs(3600));

    let mut app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(watermark::readyz))
        .route("/metrics", get(watermark::metrics))
        .nest("/v1", v1)
        .layer(cors)
        .layer(TraceLayer::new_for_http());

    if let Some(dir) = state.config.dashboard_dir.clone() {
        let index = dir.join("index.html");
        app = app.fallback_service(
            ServeDir::new(&dir)
                .append_index_html_on_directories(true)
                .fallback(ServeFile::new(index)),
        );
    }

    app.layer(axum::middleware::map_response(security_headers))
        .with_state(state)
}

async fn security_headers(mut res: axum::response::Response) -> axum::response::Response {
    let h = res.headers_mut();
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    res
}
