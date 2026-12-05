//! Read routes. Viewer token only, except segment status, which the
//! owning device may poll. Response shapes are documented in `docs/api.md`
//! ("Response shapes").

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

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct DeviceView {
    pub device_id: Uuid,
    pub name: String,
    pub os_version: String,
    pub created_at: DateTime<Utc>,
    pub last_seen_at: Option<DateTime<Utc>>,
    pub last_heartbeat: Option<serde_json::Value>,
}

#[derive(Serialize, Deserialize)]
pub struct DeviceList {
    pub devices: Vec<DeviceView>,
}

pub async fn list_devices(
    _auth: ViewerAuth,
    State(state): State<AppState>,
) -> ApiResult<Json<DeviceList>> {
    let devices = sqlx::query_as(
        "SELECT id AS device_id, name, os_version, created_at, last_seen_at, last_heartbeat
           FROM devices ORDER BY last_seen_at DESC NULLS LAST, created_at DESC",
    )
    .fetch_all(&state.db)
    .await?;
    Ok(Json(DeviceList { devices }))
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
        }
    }
}

const SUMMARY_SQL: &str = "
SELECT s.id, s.device_id, d.name AS device_name, s.state, s.started_at, s.created_at,
       s.updated_at, s.width, s.height, s.fps, s.video_codec, s.encoder_name,
       s.hardware_encoder, s.segment_count,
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
         FROM segments g WHERE g.session_id = s.id) c ON true";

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
    let rows: Vec<SummaryRow> = sqlx::query_as(&format!(
        "{SUMMARY_SQL}
          WHERE ($1::UUID IS NULL OR s.device_id = $1)
          ORDER BY s.started_at DESC, s.id DESC
          LIMIT $2"
    ))
    .bind(q.device_id)
    .bind(limit)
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
}

const SEGMENTS_SQL: &str = "SELECT idx, state, start_hns, duration_hns, size_bytes, sha256,
        recovered, error, error_code,
        CASE WHEN jsonb_typeof(fragments) = 'array'
             THEN jsonb_array_length(fragments) END AS fragment_count,
        probe, uploaded_at, verified_at
   FROM segments WHERE session_id = $1 ORDER BY idx";

/// A segment as the playlist needs it.
#[derive(sqlx::FromRow)]
struct PlaylistDbRow {
    idx: i32,
    state: String,
    duration_hns: Option<i64>,
    gap_hns: Option<i64>,
    init_len: Option<i64>,
    fragments: Option<SqlJson<Vec<FragmentInfo>>>,
}

const PLAYLIST_SQL: &str = "SELECT idx, state, duration_hns, gap_hns, init_len, fragments
   FROM segments WHERE session_id = $1 ORDER BY idx";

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
        }
    }
}

#[derive(Serialize, Deserialize, sqlx::FromRow)]
pub struct EventView {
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
    pub segments: Vec<SegmentView>,
    pub events: Vec<EventView>,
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
    let row: Option<SummaryRow> = sqlx::query_as(&format!("{SUMMARY_SQL} WHERE s.id = $1"))
        .bind(id)
        .fetch_optional(&state.db)
        .await?;
    let row = row.ok_or_else(|| ApiError::not_found("session not found"))?;
    let (meta, last_heartbeat): (SqlJson<SessionMeta>, Option<serde_json::Value>) =
        sqlx::query_as("SELECT meta, last_heartbeat FROM sessions WHERE id = $1")
            .bind(id)
            .fetch_one(&state.db)
            .await?;
    let segs: Vec<SegmentDbRow> = sqlx::query_as(SEGMENTS_SQL)
        .bind(id)
        .fetch_all(&state.db)
        .await?;
    let events = sqlx::query_as(
        "SELECT client_event_id, kind, detail, created_at FROM session_events
          WHERE session_id = $1 ORDER BY created_at, id",
    )
    .bind(id)
    .fetch_all(&state.db)
    .await?;
    let path = format!("/v1/sessions/{id}/playlist.m3u8");
    let playlist_url = match &state.config.public_url {
        Some(base) => format!("{base}{path}"),
        None => path,
    };
    Ok(Json(SessionDetail {
        summary: row.into(),
        meta: meta.0,
        segments: segs.iter().map(SegmentView::from).collect(),
        events,
        last_heartbeat,
        playlist_url,
    }))
}

pub async fn playlist(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path(raw_id): Path<String>,
) -> ApiResult<impl IntoResponse> {
    let id = parse_session_id(&raw_id)?;
    let sess: Option<(String, i64, Option<i32>)> = sqlx::query_as(
        "SELECT state, segment_target_hns, segment_count FROM sessions WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(&state.db)
    .await?;
    let (sess_state, target, segment_count) =
        sess.ok_or_else(|| ApiError::not_found("session not found"))?;
    let rows: Vec<PlaylistDbRow> = sqlx::query_as(PLAYLIST_SQL)
        .bind(id)
        .fetch_all(&state.db)
        .await?;
    let segments: Vec<PlaylistSegment> = rows
        .into_iter()
        .map(|r| PlaylistSegment {
            index: r.idx as u32,
            state: SegState::parse(&r.state).unwrap_or(SegState::Pending),
            init_len: r.init_len.map(|v| v.max(0) as u64),
            fragments: r.fragments.map(|f| f.0).unwrap_or_default(),
            gap_hns: r.gap_hns,
            client_duration_hns: r.duration_hns,
        })
        .collect();
    let rendered = playlist::render(
        &PlaylistInput {
            segments: &segments,
            ended: sess_state != "recording",
            segment_count: segment_count.map(|n| n as u32),
            segment_target_hns: target,
        },
        |i| format!("segments/{i}/media"),
    );
    // Fix newly published gaps so every later rendering repeats them.
    // Concurrent renderings compute the same values from the same final
    // rows, and the guard keeps the first one stored.
    for (index, gap) in &rendered.new_gaps {
        sqlx::query(
            "UPDATE segments SET gap_hns = $3
              WHERE session_id = $1 AND idx = $2 AND state = 'lost' AND gap_hns IS NULL",
        )
        .bind(id)
        .bind(*index as i32)
        .bind(*gap)
        .execute(&state.db)
        .await?;
    }
    Ok((
        [
            (header::CONTENT_TYPE, "application/vnd.apple.mpegurl"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        rendered.text,
    ))
}

/// `GET .../segments/{index}/media`: the stable URI the playlist lists.
/// Redirects to a fresh presigned URL of the verified copy, so the playlist
/// itself never changes and links never expire.
pub async fn segment_media(
    _auth: ViewerAuth,
    State(state): State<AppState>,
    Path((raw_id, raw_index)): Path<(String, u64)>,
) -> ApiResult<Response> {
    let id = parse_session_id(&raw_id)?;
    let index = parse_index(raw_index)?;
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT state, upload_id FROM segments WHERE session_id = $1 AND idx = $2")
            .bind(id)
            .bind(index as i32)
            .fetch_optional(&state.db)
            .await?;
    let upload_id = match row {
        Some((s, Some(upload_id))) if s == "verified" => upload_id,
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
    let row: Option<(String, Option<i64>, Option<String>)> = sqlx::query_as(
        "SELECT state, events_size, upload_id FROM segments WHERE session_id = $1 AND idx = $2",
    )
    .bind(id)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;
    let (size, upload_id) = match row {
        Some((s, size, Some(upload_id))) if s == "verified" => {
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
