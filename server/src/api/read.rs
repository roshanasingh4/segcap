//! Read routes. Viewer token only, except segment status, which the
//! owning device may poll. Response shapes are documented in `docs/api.md`
//! ("Response shapes"). The watermark routes are in [`super::watermark`].
//!
//! Every response here is bounded: the device list is paged
//! ([`MAX_DEVICES_PAGE`]), the session detail carries at most
//! [`DETAIL_SEGMENTS`] segment rows (the rest through the paged segments
//! route) and at most [`DETAIL_EVENTS`] client events (the rest through
//! the paged events route), and one playlist response lists at most
//! [`MAX_PLAYLIST_FRAGMENTS`] fragments (the rest through `?from=`).

use super::watermark::{device_watermark_sql, DeviceWatermark, DeviceWatermarkRow};
use super::{parse_index, parse_session_id, Json, Path, Query};
use crate::auth::{ViewerAuth, ViewerOrDevice};
use crate::error::{ApiError, ApiResult};
use crate::playlist::{self, PlaylistInput, PlaylistSegment, SegState};
use crate::storage::{verified_events_key, verified_segment_key};
use crate::AppState;
use axum::body::Body;
use axum::extract::State;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use segcap_core::fmp4::FragmentInfo;
use segcap_core::model::{SessionId, SessionMeta};
use serde::{Deserialize, Serialize};
use sqlx::types::Json as SqlJson;
use uuid::Uuid;

#[derive(Serialize, Deserialize)]
pub struct DeviceView {
    pub device_id: Uuid,
    pub name: String,
    pub os_version: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub last_heartbeat: Option<serde_json::Value>,
    /// How far this device's recordings have been processed.
    pub watermark: DeviceWatermark,
}

#[derive(Serialize, Deserialize)]
pub struct DeviceList {
    pub devices: Vec<DeviceView>,
    /// Pass as `after` for the next page; `null` on the last one.
    pub next_after: Option<String>,
}

/// Devices in one `GET /v1/devices` response: the default and the most.
pub const DEFAULT_DEVICES_PAGE: i64 = 100;
pub const MAX_DEVICES_PAGE: i64 = 500;

#[derive(Deserialize)]
pub struct DevicesQuery {
    pub limit: Option<i64>,
    /// `next_after` of the previous page.
    pub after: Option<String>,
}

/// Position in the device list: the paging key of the last row of a
/// page (`created_at`, id). Both are set when the device enrolls and
/// never change, so a walk through the pages neither repeats nor skips a
/// device, whatever heartbeats arrive meanwhile. Opaque to clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeviceCursor {
    pub created_at: DateTime<Utc>,
    pub id: Uuid,
}

impl DeviceCursor {
    pub fn encode(&self) -> String {
        format!(
            "{}.{}",
            self.created_at.timestamp_micros(),
            self.id.simple()
        )
    }

    pub fn parse(s: &str) -> Option<Self> {
        let (created, id) = s.split_once('.')?;
        if id.contains('.') {
            return None;
        }
        Some(Self {
            created_at: DateTime::from_timestamp_micros(created.parse().ok()?)?,
            id: Uuid::parse_str(id).ok()?,
        })
    }
}

/// The order of the device list: its paging key, newest first. The index
/// `devices_created` is on exactly this.
const DEVICES_ORDER: &str = "d.created_at DESC, d.id DESC";

/// The statement that cuts one page of devices. With a cursor its
/// parameters are the cursor's `created_at` and `id` and then the row
/// limit; without one, the row limit alone.
///
/// These are two statements on purpose. The cursor is a row comparison
/// on the columns of `devices_created` with nothing else around it, so
/// the planner turns it into the index condition and the scan starts at
/// the cursor: a page costs the same wherever in the fleet it is. Folded
/// into one statement behind a flag (`NOT $1 OR (...) < (...)`) it is
/// only a filter, and every page reads the index from its start. The
/// plan is checked in `tests/bounded_reads_and_verification.rs`.
pub fn devices_page_sql(with_cursor: bool) -> String {
    if with_cursor {
        format!(
            "SELECT * FROM devices d WHERE (d.created_at, d.id) < ($1, $2)
              ORDER BY {DEVICES_ORDER} LIMIT $3"
        )
    } else {
        format!("SELECT * FROM devices d ORDER BY {DEVICES_ORDER} LIMIT $1")
    }
}

/// `GET /v1/devices`: most recently enrolled first, paged.
///
/// The list is ordered and paged on `(created_at, id)`, which never
/// changes for a device. (It used to be ordered on `last_seen_at`, which
/// every heartbeat moves: a device seen between two page requests jumped
/// ahead of the cursor and was missing from the walk, or showed twice.)
/// A device that enrolls during a walk sorts before the first page and
/// is in the next walk. Clients that want another order for display,
/// such as most recently seen first, sort the rows they fetched.
///
/// The page of devices is cut first, by an index on the paging key, and
/// the per-device watermark is computed only for the rows of that page,
/// so the cost of a request does not grow with the fleet.
pub async fn list_devices(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<DevicesQuery>,
) -> ApiResult<Json<DeviceList>> {
    let limit = q.limit.unwrap_or(DEFAULT_DEVICES_PAGE);
    if !(1..=MAX_DEVICES_PAGE).contains(&limit) {
        return Err(ApiError::invalid(format!(
            "limit must be between 1 and {MAX_DEVICES_PAGE}"
        )));
    }
    let cursor = match q.after.as_deref().filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => Some(
            DeviceCursor::parse(raw)
                .ok_or_else(|| ApiError::invalid("after is not a cursor from this list"))?,
        ),
    };
    #[derive(sqlx::FromRow)]
    struct Row {
        device_id: Uuid,
        name: String,
        os_version: String,
        created_at: DateTime<Utc>,
        last_seen_at: Option<DateTime<Utc>>,
        last_heartbeat: Option<serde_json::Value>,
        #[sqlx(flatten)]
        wm: DeviceWatermarkRow,
    }
    let sql = format!(
        "SELECT d.id AS device_id, d.name, d.os_version, d.created_at, d.last_seen_at,
                d.last_heartbeat, {}
          ORDER BY {DEVICES_ORDER}",
        device_watermark_sql(&format!("({}) d", devices_page_sql(cursor.is_some())))
    );
    let mut query = sqlx::query_as(sqlx::AssertSqlSafe(sql));
    if let Some(c) = &cursor {
        query = query.bind(c.created_at).bind(c.id);
    }
    let mut rows: Vec<Row> = query.bind(limit + 1).fetch_all(&state.db).await?;
    let more = rows.len() as i64 > limit;
    rows.truncate(limit as usize);
    let next_after = rows.last().filter(|_| more).map(|r| {
        DeviceCursor {
            created_at: r.created_at,
            id: r.device_id,
        }
        .encode()
    });
    let devices = rows
        .into_iter()
        .map(|r| DeviceView {
            device_id: r.device_id,
            name: r.name,
            os_version: r.os_version,
            created_at: r.created_at,
            last_seen_at: r.last_seen_at,
            watermark: r.wm.into_view(r.last_heartbeat.as_ref()),
            last_heartbeat: r.last_heartbeat,
        })
        .collect();
    Ok(Json(DeviceList {
        devices,
        next_after,
    }))
}

#[derive(Serialize, Deserialize, Default, Debug, PartialEq, Eq)]
pub struct SegmentCounts {
    pub total: i64,
    pub pending: i64,
    pub uploaded: i64,
    pub verified: i64,
    pub failed: i64,
    pub lost: i64,
}

#[derive(Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: Uuid,
    pub device_id: Uuid,
    pub device_name: String,
    pub state: String,
    pub started_at: DateTime<Utc>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub width: i32,
    pub height: i32,
    pub fps: i32,
    pub video_codec: String,
    pub encoder_name: String,
    pub hardware_encoder: bool,
    /// Segments the session produced, once it ended and the client said.
    pub segment_count: Option<i32>,
    pub segment_counts: SegmentCounts,
    /// Sum of verified segment durations, HNS.
    pub verified_duration_hns: i64,
    /// Sum of verified segment sizes.
    pub verified_bytes: i64,
    /// Processed watermark: leading indexes that are all final.
    pub final_through: i32,
    /// `lost` segments among them.
    pub lost_in_prefix: i32,
    /// End of the last verified segment in that prefix, session clock.
    pub watermark_hns: i64,
    /// When the watermark last advanced.
    pub watermark_at: Option<DateTime<Utc>>,
    /// Recording, but silent for longer than the configured window.
    pub stale: bool,
}

#[derive(sqlx::FromRow)]
struct SummaryRow {
    id: Uuid,
    device_id: Uuid,
    device_name: String,
    state: String,
    started_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    width: i32,
    height: i32,
    fps: i32,
    video_codec: String,
    encoder_name: String,
    hardware_encoder: bool,
    segment_count: Option<i32>,
    total: i64,
    pending: i64,
    uploaded: i64,
    verified: i64,
    failed: i64,
    lost: i64,
    verified_duration_hns: i64,
    verified_bytes: i64,
    final_through: i32,
    lost_in_prefix: i32,
    watermark_hns: i64,
    watermark_at: Option<DateTime<Utc>>,
    stale: bool,
}

impl From<SummaryRow> for SessionSummary {
    fn from(r: SummaryRow) -> Self {
        Self {
            session_id: r.id,
            device_id: r.device_id,
            device_name: r.device_name,
            state: r.state,
            started_at: r.started_at,
            created_at: r.created_at,
            updated_at: r.updated_at,
            width: r.width,
            height: r.height,
            fps: r.fps,
            video_codec: r.video_codec,
            encoder_name: r.encoder_name,
            hardware_encoder: r.hardware_encoder,
            segment_count: r.segment_count,
            segment_counts: SegmentCounts {
                total: r.total,
                pending: r.pending,
                uploaded: r.uploaded,
                verified: r.verified,
                failed: r.failed,
                lost: r.lost,
            },
            verified_duration_hns: r.verified_duration_hns,
            verified_bytes: r.verified_bytes,
            final_through: r.final_through,
            lost_in_prefix: r.lost_in_prefix,
            watermark_hns: r.watermark_hns,
            watermark_at: r.watermark_at,
            stale: r.stale,
        }
    }
}

/// Summary query without its `WHERE`. `stale_param` is the placeholder of
/// the stale window in seconds.
fn summary_sql(stale_param: &'static str) -> String {
    format!(
        "SELECT s.id, s.device_id, d.name AS device_name, s.state, s.started_at, s.created_at,
       s.updated_at, s.width, s.height, s.fps, s.video_codec, s.encoder_name,
       s.hardware_encoder, s.segment_count,
       s.final_through, s.lost_in_prefix, s.watermark_hns, s.watermark_at,
       {stale} AS stale,
       COALESCE(c.total, 0) AS total, COALESCE(c.pending, 0) AS pending,
       COALESCE(c.uploaded, 0) AS uploaded, COALESCE(c.verified, 0) AS verified,
       COALESCE(c.failed, 0) AS failed, COALESCE(c.lost, 0) AS lost,
       COALESCE(c.verified_duration_hns, 0) AS verified_duration_hns,
       COALESCE(c.verified_bytes, 0) AS verified_bytes
  FROM sessions s
  JOIN devices d ON d.id = s.device_id
  LEFT JOIN LATERAL (
       SELECT count(*) AS total,
              count(*) FILTER (WHERE state = 'pending') AS pending,
              count(*) FILTER (WHERE state = 'uploaded') AS uploaded,
              count(*) FILTER (WHERE state = 'verified') AS verified,
              count(*) FILTER (WHERE state = 'failed') AS failed,
              count(*) FILTER (WHERE state = 'lost') AS lost,
              COALESCE(sum(duration_hns) FILTER (WHERE state = 'verified'), 0)::BIGINT
                  AS verified_duration_hns,
              COALESCE(sum(size_bytes) FILTER (WHERE state = 'verified'), 0)::BIGINT
                  AS verified_bytes
         FROM segments g WHERE g.session_id = s.id) c ON true",
        stale = crate::watermark::stale_sql(stale_param)
    )
}

#[derive(Deserialize)]
pub struct ListQuery {
    pub limit: Option<i64>,
    pub device_id: Option<Uuid>,
}

#[derive(Serialize, Deserialize)]
pub struct SessionList {
    pub sessions: Vec<SessionSummary>,
}

pub async fn list_sessions(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Query(q): Query<ListQuery>,
) -> ApiResult<Json<SessionList>> {
    let limit = q.limit.unwrap_or(50);
    if !(1..=500).contains(&limit) {
        return Err(ApiError::invalid("limit must be between 1 and 500"));
    }
    let rows: Vec<SummaryRow> = sqlx::query_as(sql!(
        "{}
          WHERE ($1::UUID IS NULL OR s.device_id = $1)
          ORDER BY s.started_at DESC, s.id DESC
          LIMIT $2",
        summary_sql("$3")
    ))
    .bind(q.device_id)
    .bind(limit)
    .bind(state.config.stale_after.as_secs_f64())
    .fetch_all(&state.db)
    .await?;
    Ok(Json(SessionList {
        sessions: rows.into_iter().map(Into::into).collect(),
    }))
}

#[derive(Serialize, Deserialize)]
pub struct SegmentView {
    pub index: u32,
    pub state: String,
    pub start_hns: Option<i64>,
    pub duration_hns: Option<i64>,
    pub size_bytes: Option<i64>,
    pub sha256: Option<String>,
    pub recovered: bool,
    pub error: Option<String>,
    pub error_code: Option<String>,
    pub fragment_count: Option<usize>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub has_audio: Option<bool>,
    pub uploaded_at: Option<DateTime<Utc>>,
    pub verified_at: Option<DateTime<Utc>>,
    /// Events in the events file: the verifier's count once verified, the
    /// client's declared one before (`null` from clients that send none).
    pub events_count: Option<i64>,
    /// `ok`, `missing`, `paused`, `dropped:<n>`, `invalid:<n>` or
    /// `count_mismatch`; `null` when the client said nothing and the
    /// segment is not verified yet.
    pub events_status: Option<String>,
    /// SHA-256 (lowercase hex) and size in bytes of the events file the
    /// row is about: as registered by the client, and, once the segment
    /// is `verified`, checked by the verifier against the stored bytes.
    /// A device compares them with its local events file before it
    /// deletes that file.
    pub events_sha256: Option<String>,
    pub events_size: Option<i64>,
    /// When retention deleted the verified segment file: the media route
    /// answers 410 from then on. `null` while the file is stored.
    #[serde(default)]
    pub video_expired_at: Option<DateTime<Utc>>,
    /// The same for the verified events file.
    #[serde(default)]
    pub events_expired_at: Option<DateTime<Utc>>,
}

/// A segment as the detail view needs it. The fragment list is only
/// counted, in the database, never loaded.
#[derive(sqlx::FromRow)]
struct SegmentDbRow {
    idx: i32,
    state: String,
    start_hns: Option<i64>,
    duration_hns: Option<i64>,
    size_bytes: Option<i64>,
    sha256: Option<String>,
    recovered: bool,
    error: Option<String>,
    error_code: Option<String>,
    fragment_count: Option<i32>,
    probe: Option<serde_json::Value>,
    uploaded_at: Option<DateTime<Utc>>,
    verified_at: Option<DateTime<Utc>>,
    events_count: Option<i64>,
    events_status: Option<String>,
    events_sha256: Option<String>,
    events_size: Option<i64>,
    video_expired_at: Option<DateTime<Utc>>,
    events_expired_at: Option<DateTime<Utc>>,
}

/// One page of a session's segment rows, by index: `$2` is the first
/// index, `$3` the row limit. Walks the primary key.
const SEGMENTS_SQL: &str = "SELECT idx, state, start_hns, duration_hns, size_bytes, sha256,
        recovered, error, error_code,
        CASE WHEN jsonb_typeof(fragments) = 'array'
             THEN jsonb_array_length(fragments) END AS fragment_count,
        probe, uploaded_at, verified_at, events_count, events_status,
        events_sha256, events_size, video_expired_at, events_expired_at
   FROM segments WHERE session_id = $1 AND idx >= $2 ORDER BY idx LIMIT $3";

/// Segment rows embedded in the session detail: the first ones.
pub const DETAIL_SEGMENTS: i64 = 500;
/// Segment rows in one `GET /v1/sessions/{id}/segments` response: the
/// default and the most.
pub const DEFAULT_SEGMENTS_PAGE: i64 = 200;
pub const MAX_SEGMENTS_PAGE: i64 = 1000;

/// Read up to `limit` segment rows from index `from`, and the index the
/// next page starts at if there are more.
async fn segments_page(
    state: &AppState,
    session: Uuid,
    from: u32,
    limit: i64,
) -> ApiResult<(Vec<SegmentView>, Option<u32>)> {
    let mut rows: Vec<SegmentDbRow> = sqlx::query_as(SEGMENTS_SQL)
        .bind(session)
        .bind(from as i32)
        .bind(limit + 1)
        .fetch_all(&state.db)
        .await?;
    let next_from = (rows.len() as i64 > limit).then(|| rows[limit as usize].idx as u32);
    rows.truncate(limit as usize);
    Ok((rows.iter().map(SegmentView::from).collect(), next_from))
}

/// A segment as the playlist needs it.
#[derive(sqlx::FromRow)]
struct PlaylistDbRow {
    idx: i32,
    state: String,
    duration_hns: Option<i64>,
    gap_hns: Option<i64>,
    init_len: Option<i64>,
    fragments: Option<SqlJson<Vec<FragmentInfo>>>,
    video_expired: bool,
}

/// Most fragments one playlist response lists. At the recorder's default
/// of one fragment per second that is almost 14 hours; a longer session
/// continues at `?from=<index>` (see [`playlist`](fn@playlist)).
pub const MAX_PLAYLIST_FRAGMENTS: usize = 50_000;

/// Segment rows read per round trip while assembling a playlist.
const PLAYLIST_CHUNK: i64 = 512;

/// Client events embedded in the session detail: the newest ones.
pub const DETAIL_EVENTS: i64 = 1000;

impl From<&SegmentDbRow> for SegmentView {
    fn from(r: &SegmentDbRow) -> Self {
        let p = |k: &str| r.probe.as_ref().and_then(|p| p.get(k).cloned());
        Self {
            index: r.idx as u32,
            state: r.state.clone(),
            start_hns: r.start_hns,
            duration_hns: r.duration_hns,
            size_bytes: r.size_bytes,
            sha256: r.sha256.clone(),
            recovered: r.recovered,
            error: r.error.clone(),
            error_code: r.error_code.clone(),
            fragment_count: r.fragment_count.map(|n| n.max(0) as usize),
            width: p("width").and_then(|v| v.as_u64()).map(|v| v as u32),
            height: p("height").and_then(|v| v.as_u64()).map(|v| v as u32),
            has_audio: p("has_audio").and_then(|v| v.as_bool()),
            uploaded_at: r.uploaded_at,
            verified_at: r.verified_at,
            events_count: r.events_count,
            events_status: r.events_status.clone(),
            events_sha256: r.events_sha256.clone(),
            events_size: r.events_size,
            video_expired_at: r.video_expired_at,
            events_expired_at: r.events_expired_at,
        }
    }
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct EventView {
    /// Server-side id: the cursor of the paged events route.
    pub id: i64,
    pub client_event_id: i64,
    pub kind: String,
    pub detail: serde_json::Value,
    pub created_at: DateTime<Utc>,
}

#[derive(Serialize, Deserialize)]
pub struct SessionDetail {
    #[serde(flatten)]
    pub summary: SessionSummary,
    pub meta: SessionMeta,
    /// The first [`DETAIL_SEGMENTS`] segment rows, by index. The rest are
    /// read from `GET /v1/sessions/{id}/segments`.
    pub segments: Vec<SegmentView>,
    /// Where the next page of segment rows starts (`from` of the paged
    /// route); `null` when `segments` holds them all.
    pub segments_next_from: Option<u32>,
    /// The newest [`DETAIL_EVENTS`] client events, oldest first. Older
    /// ones are read from `GET /v1/sessions/{id}/events`.
    pub events: Vec<EventView>,
    /// Client events the session has in total.
    pub events_total: i64,
    pub last_heartbeat: Option<serde_json::Value>,
    /// Path of the HLS playlist, absolute if `SEGCAP_PUBLIC_URL` is set.
    pub playlist_url: String,
}

pub async fn session_detail(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> ApiResult<Json<SessionDetail>> {
    let id = parse_session_id(&raw_id)?;
    let row: Option<SummaryRow> = sqlx::query_as(sql!("{} WHERE s.id = $1", summary_sql("$2")))
        .bind(id)
        .bind(state.config.stale_after.as_secs_f64())
        .fetch_optional(&state.db)
        .await?;
    let row = row.ok_or_else(|| ApiError::not_found("session not found"))?;
    let (meta, last_heartbeat, events_total): (
        SqlJson<SessionMeta>,
        Option<serde_json::Value>,
        i32,
    ) = sqlx::query_as("SELECT meta, last_heartbeat, event_count FROM sessions WHERE id = $1")
        .bind(id)
        .fetch_one(&state.db)
        .await?;
    let (segments, segments_next_from) = segments_page(&state, id, 0, DETAIL_SEGMENTS).await?;
    // Newest first from the index, then turned around: never the whole log.
    let mut events: Vec<EventView> = sqlx::query_as(
        "SELECT id, client_event_id, kind, detail, created_at FROM session_events
          WHERE session_id = $1 ORDER BY id DESC LIMIT $2",
    )
    .bind(id)
    .bind(DETAIL_EVENTS)
    .fetch_all(&state.db)
    .await?;
    events.reverse();
    let path = format!("/v1/sessions/{id}/playlist.m3u8");
    let playlist_url = match &state.config.public_url {
        Some(base) => format!("{base}{path}"),
        None => path,
    };
    Ok(Json(SessionDetail {
        summary: row.into(),
        meta: meta.0,
        segments,
        segments_next_from,
        events_total: i64::from(events_total).max(events.len() as i64),
        events,
        last_heartbeat,
        playlist_url,
    }))
}

#[derive(Deserialize)]
pub struct SegmentsQuery {
    /// First segment index of the page (default 0).
    pub from: Option<u64>,
    pub limit: Option<i64>,
}

#[derive(Serialize, Deserialize)]
pub struct SegmentPage {
    pub session_id: Uuid,
    /// The device that owns the session.
    pub device_id: Uuid,
    /// Segment rows with index >= `from`, by index.
    pub segments: Vec<SegmentView>,
    /// Pass as `from` for the next page; `null` at the end.
    pub next_from: Option<u32>,
}

/// `GET /v1/sessions/{id}/segments`: a range of a session's segment rows
/// (state, sha256, size, verdict), keyset-paged on the index. Viewer, or
/// the device that owns the session: the uploader reads it to confirm,
/// segment by segment, what the server holds before it deletes anything
/// locally.
pub async fn session_segments(
    auth: ViewerOrDevice,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Query(q): Query<SegmentsQuery>,
) -> ApiResult<Json<SegmentPage>> {
    let id = parse_session_id(&raw_id)?;
    let from = match q.from {
        Some(raw) => parse_index(raw)?,
        None => 0,
    };
    let limit = q.limit.unwrap_or(DEFAULT_SEGMENTS_PAGE);
    if !(1..=MAX_SEGMENTS_PAGE).contains(&limit) {
        return Err(ApiError::invalid(format!(
            "limit must be between 1 and {MAX_SEGMENTS_PAGE}"
        )));
    }
    let owner: Option<Uuid> = sqlx::query_scalar("SELECT device_id FROM sessions WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?;
    let Some(owner) = owner else {
        if let ViewerOrDevice::Device(device) = auth {
            super::check_owner(&state.db, id, device).await?;
        }
        return Err(ApiError::not_found("session not found"));
    };
    if let ViewerOrDevice::Device(device) = auth {
        if device != owner {
            return Err(ApiError::forbidden("session belongs to another device"));
        }
    }
    let (segments, next_from) = segments_page(&state, id, from, limit).await?;
    Ok(Json(SegmentPage {
        session_id: id,
        device_id: owner,
        segments,
        next_from,
    }))
}

#[derive(Deserialize)]
pub struct EventsQuery {
    /// Return events older than this event id (from `next_before`).
    pub before: Option<i64>,
    pub limit: Option<i64>,
}

#[derive(Serialize, Deserialize)]
pub struct EventPage {
    /// Newest first.
    pub events: Vec<EventView>,
    /// Pass as `before` for the next (older) page; `null` at the end.
    pub next_before: Option<i64>,
}

/// `GET /v1/sessions/{id}/events`: a session's client events, newest
/// first, keyset-paged on the server's event id.
pub async fn session_events(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Query(q): Query<EventsQuery>,
) -> ApiResult<Json<EventPage>> {
    let id = parse_session_id(&raw_id)?;
    let limit = q.limit.unwrap_or(200);
    if !(1..=1000).contains(&limit) {
        return Err(ApiError::invalid("limit must be between 1 and 1000"));
    }
    let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM sessions WHERE id = $1")
        .bind(id)
        .fetch_optional(&state.db)
        .await?;
    if exists.is_none() {
        return Err(ApiError::not_found("session not found"));
    }
    let mut events: Vec<EventView> = sqlx::query_as(
        "SELECT id, client_event_id, kind, detail, created_at FROM session_events
          WHERE session_id = $1 AND ($2::BIGINT IS NULL OR id < $2)
          ORDER BY id DESC LIMIT $3",
    )
    .bind(id)
    .bind(q.before)
    .bind(limit + 1)
    .fetch_all(&state.db)
    .await?;
    let more = events.len() as i64 > limit;
    events.truncate(limit as usize);
    let next_before = if more {
        events.last().map(|e| e.id)
    } else {
        None
    };
    Ok(Json(EventPage {
        events,
        next_before,
    }))
}

#[derive(Deserialize)]
pub struct PlaylistQuery {
    /// Start the playlist at this segment index instead of 0. Must name a
    /// verified segment; the `X-Segcap-Next-From` header of a capped
    /// response always does.
    pub from: Option<u64>,
}

/// `GET .../playlist.m3u8`.
///
/// Everything the playlist lists lies below the session's stored
/// watermark (`final_through`), so only those rows are read, in chunks,
/// and reading stops once [`MAX_PLAYLIST_FRAGMENTS`] fragments are
/// collected: neither the query nor the response grows with the session.
/// A capped response has no `#EXT-X-ENDLIST` and names where the next
/// page starts in `X-Segcap-Next-From`; `?from=<that index>` is a
/// separate append-only playlist beginning there. The cut is always made
/// just before a verified segment, and is a function of final rows only,
/// so every page keeps the append-only guarantee.
pub async fn playlist(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
    Query(q): Query<PlaylistQuery>,
) -> ApiResult<Response> {
    let id = parse_session_id(&raw_id)?;
    let from = match q.from {
        Some(raw) => parse_index(raw)?,
        None => 0,
    };
    let sess: Option<(String, i64, Option<i32>, i32)> = sqlx::query_as(
        "SELECT state, segment_target_hns, segment_count, final_through
           FROM sessions WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let (sess_state, target, segment_count, final_through) =
        sess.ok_or_else(|| ApiError::not_found("session not found"))?;

    let mut segments: Vec<PlaylistSegment> = Vec::new();
    let mut fragments = 0usize;
    let mut next_from: Option<u32> = None;
    let mut cursor = from as i32;
    'read: while cursor < final_through {
        let rows: Vec<PlaylistDbRow> = sqlx::query_as(
            "SELECT idx, state, duration_hns, gap_hns, init_len, fragments,
                    video_expired_at IS NOT NULL AS video_expired
               FROM segments
              WHERE session_id = $1 AND idx >= $2 AND idx < $3
              ORDER BY idx LIMIT $4",
        )
        .bind(id)
        .bind(cursor)
        .bind(final_through)
        .bind(PLAYLIST_CHUNK)
        .fetch_all(&state.db)
        .await?;
        if rows.is_empty() {
            break;
        }
        for r in rows {
            let seg = PlaylistSegment {
                index: r.idx as u32,
                state: SegState::parse(&r.state).unwrap_or(SegState::Pending),
                init_len: r.init_len.map(|v| v.max(0) as u64),
                fragments: r.fragments.map(|f| f.0).unwrap_or_default(),
                gap_hns: r.gap_hns,
                client_duration_hns: r.duration_hns,
                video_expired: r.video_expired,
            };
            if seg.state == SegState::Verified {
                if segments.is_empty() && from > 0 && seg.index != from {
                    break 'read; // handled below: `from` is not verified
                }
                if fragments >= MAX_PLAYLIST_FRAGMENTS {
                    next_from = Some(seg.index);
                    break 'read;
                }
            }
            fragments += seg.fragments.len().max(1);
            cursor = r.idx + 1;
            segments.push(seg);
        }
    }
    if from > 0
        && segments
            .first()
            .is_none_or(|s| s.index != from || s.state != SegState::Verified)
    {
        return Err(ApiError::invalid(
            "from must be the index of a verified segment below the watermark",
        ));
    }
    let rendered = playlist::render(
        &PlaylistInput {
            segments: &segments,
            first_index: from,
            ended: sess_state != "recording",
            segment_count: segment_count.map(|n| n as u32),
            segment_target_hns: target,
        },
        |i| format!("segments/{i}/media"),
    );
    // Fix newly published gaps so every later rendering repeats them.
    // Concurrent renderings compute the same values from the same final
    // rows, and the guard keeps the first one stored. One statement,
    // however many gaps there are.
    if !rendered.new_gaps.is_empty() {
        let (indexes, gaps): (Vec<i32>, Vec<i64>) = rendered
            .new_gaps
            .iter()
            .map(|(index, gap)| (*index as i32, *gap))
            .unzip();
        sqlx::query(
            "UPDATE segments g SET gap_hns = n.gap
               FROM unnest($2::INTEGER[], $3::BIGINT[]) AS n(idx, gap)
              WHERE g.session_id = $1 AND g.idx = n.idx
                AND g.state = 'lost' AND g.gap_hns IS NULL",
        )
        .bind(id)
        .bind(&indexes)
        .bind(&gaps)
        .execute(&state.db)
        .await?;
    }
    let mut res = (
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        rendered.text,
    )
        .into_response();
    if let Some(next) = next_from {
        res.headers_mut()
            .insert("x-segcap-next-from", HeaderValue::from(next));
    }
    Ok(res)
}

/// `GET .../segments/{index}/media`: the stable URI the playlist lists.
/// Redirects to a fresh presigned URL of the verified copy, so the playlist
/// itself never changes and links never expire. 410 once retention has
/// deleted the file (see `docs/storage.md`).
pub async fn segment_media(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path((raw_id, raw_index)): Path<(String, u64)>,
) -> ApiResult<Response> {
    let id = parse_session_id(&raw_id)?;
    let index = parse_index(raw_index)?;
    let row: Option<(String, Option<String>, bool)> = sqlx::query_as(
        "SELECT state, upload_id, video_expired_at IS NOT NULL FROM segments
          WHERE session_id = $1 AND idx = $2",
    )
    .bind(id)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;
    let upload_id = match row {
        Some((s, Some(_), true)) if s == "verified" => {
            return Err(ApiError::gone(
                "the segment file was deleted after its retention window",
            ))
        }
        Some((s, Some(upload_id), false)) if s == "verified" => upload_id,
        _ => return Err(ApiError::not_found("no verified segment with this index")),
    };
    let url = state
        .storage
        .presign_get(&verified_segment_key(SessionId(id), index, &upload_id))
        .await?;
    let location = HeaderValue::try_from(url).map_err(ApiError::internal)?;
    Ok((
        StatusCode::FOUND,
        [
            (header::LOCATION, location),
            (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
        ],
    )
        .into_response())
}

#[derive(Serialize, Deserialize, Debug)]
pub struct SegmentStatus {
    pub index: u32,
    pub state: String,
    pub error: Option<String>,
    /// Set for `failed`: checksum_mismatch, size_mismatch, malformed or
    /// limit_exceeded.
    pub error_code: Option<String>,
}

pub async fn segment_status(
    auth: ViewerOrDevice,
    State(state): State<AppState>,
    Path((raw_id, raw_index)): Path<(String, u64)>,
) -> ApiResult<Json<SegmentStatus>> {
    let id = parse_session_id(&raw_id)?;
    let index = parse_index(raw_index)?;
    if let ViewerOrDevice::Device(device) = auth {
        super::check_owner(&state.db, id, device).await?;
    }
    let row: Option<(String, Option<String>, Option<String>)> = sqlx::query_as(
        "SELECT state, error, error_code FROM segments WHERE session_id = $1 AND idx = $2",
    )
    .bind(id)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;
    let (seg_state, error, error_code) =
        row.ok_or_else(|| ApiError::not_found("segment not found"))?;
    Ok(Json(SegmentStatus {
        index,
        state: seg_state,
        error,
        error_code,
    }))
}

/// Longest events line passed through; longer lines are skipped.
const MAX_EVENT_LINE: usize = 1024 * 1024;

/// `GET .../segments/{index}/events`: the verified events file (JSON Lines)
/// as a JSON array, streamed. Lines that are not valid JSON (a recovered
/// segment's torn last line) are skipped.
pub async fn segment_events(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path((raw_id, raw_index)): Path<(String, u64)>,
) -> ApiResult<Response> {
    let id = parse_session_id(&raw_id)?;
    let index = parse_index(raw_index)?;
    let row: Option<(String, Option<i64>, Option<String>, bool)> = sqlx::query_as(
        "SELECT state, events_size, upload_id, events_expired_at IS NOT NULL FROM segments
          WHERE session_id = $1 AND idx = $2",
    )
    .bind(id)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;
    let (size, upload_id) = match row {
        Some((s, _, Some(_), true)) if s == "verified" => {
            return Err(ApiError::gone(
                "the events file was deleted after its retention window",
            ))
        }
        Some((s, size, Some(upload_id), false)) if s == "verified" => {
            (size.unwrap_or(0).max(0) as u64, upload_id)
        }
        _ => return Err(ApiError::not_found("no verified events for this segment")),
    };
    let body = state
        .storage
        .get_stream(&verified_events_key(SessionId(id), index, &upload_id))
        .await?
        .ok_or_else(|| ApiError::internal("verified events object is missing"))?;
    let stream = JsonLinesToArray::new(body, size, id, index).into_stream();
    Ok((
        [(header::CONTENT_TYPE, "application/json")],
        Body::from_stream(stream),
    )
        .into_response())
}

/// Turns a JSON Lines byte stream into a JSON array, one line at a time.
/// Never reads past `cap` bytes, and holds at most one line in memory.
struct JsonLinesToArray {
    body: aws_sdk_s3::primitives::ByteStream,
    buf: Vec<u8>,
    read: u64,
    cap: u64,
    first: bool,
    started: bool,
    done: bool,
    skipping: bool,
    session: Uuid,
    index: u32,
}

impl JsonLinesToArray {
    fn new(body: aws_sdk_s3::primitives::ByteStream, cap: u64, session: Uuid, index: u32) -> Self {
        Self {
            body,
            buf: Vec::new(),
            read: 0,
            cap,
            first: true,
            started: false,
            done: false,
            skipping: false,
            session,
            index,
        }
    }

    /// Append `line` to `out` if it is valid JSON.
    fn push_line(&mut self, line: &[u8], out: &mut Vec<u8>) {
        let line = line.trim_ascii();
        if line.is_empty() {
            return;
        }
        if serde_json::from_slice::<serde::de::IgnoredAny>(line).is_err() {
            tracing::warn!(session = %self.session, index = self.index, "skipping bad event line");
            return;
        }
        out.push(if self.first { b'\n' } else { b',' });
        self.first = false;
        out.extend_from_slice(line);
    }

    /// Next piece of output, or `None` at the end.
    async fn next_piece(&mut self) -> Option<Result<Vec<u8>, std::io::Error>> {
        if !self.started {
            self.started = true;
            return Some(Ok(b"[".to_vec()));
        }
        if self.done {
            return None;
        }
        loop {
            let chunk = match self.body.try_next().await {
                Ok(c) => c,
                Err(e) => return Some(Err(std::io::Error::other(e))),
            };
            let mut out = Vec::new();
            let Some(chunk) = chunk else {
                let rest = std::mem::take(&mut self.buf);
                if !self.skipping {
                    self.push_line(&rest, &mut out);
                }
                out.extend_from_slice(b"\n]\n");
                self.done = true;
                return Some(Ok(out));
            };
            self.read += chunk.len() as u64;
            if self.read > self.cap {
                return Some(Err(std::io::Error::other("events object over its size")));
            }
            for piece in chunk.split_inclusive(|&b| b == b'\n') {
                let complete = piece.ends_with(b"\n");
                if !self.skipping {
                    self.buf.extend_from_slice(piece);
                }
                if complete {
                    let line = std::mem::take(&mut self.buf);
                    if !self.skipping {
                        self.push_line(&line, &mut out);
                    }
                    self.skipping = false;
                } else if self.buf.len() > MAX_EVENT_LINE {
                    tracing::warn!(session = %self.session, index = self.index, "skipping overlong event line");
                    self.buf.clear();
                    self.skipping = true;
                }
            }
            if !out.is_empty() {
                return Some(Ok(out));
            }
        }
    }

    fn into_stream(self) -> impl futures_util::Stream<Item = Result<Vec<u8>, std::io::Error>> {
        futures_util::stream::unfold(self, |mut s| async move {
            s.next_piece().await.map(|item| (item, s))
        })
    }
}
