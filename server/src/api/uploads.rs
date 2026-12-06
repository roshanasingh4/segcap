//! Presigned multipart uploads.
//!
//! Start: the server creates (or reuses) a multipart upload for the segment
//! and presigns one `UploadPart` URL per part plus a single `PutObject` URL
//! for the events file, each with its exact `Content-Length` signed in. The
//! client uploads directly to storage and reports the part ETags to
//! `complete`, which finishes the multipart upload and queues verification.
//!
//! No transaction or row lock is held across a storage call: both handlers
//! read, talk to storage, then write with a guarded statement that only
//! succeeds if the row is still as it was read.

use super::sessions::check_index_quota;
use super::{check_owner, parse_index, parse_session_id, Json, Path};
use crate::auth::DeviceAuth;
use crate::config::Limits;
use crate::error::{ApiError, ApiResult};
use crate::jobs::{enqueue_verify, VerifyPayload};
use crate::remote_config::{self, Action};
use crate::storage::{events_key, segment_key, CompleteError};
use crate::verify::{MAX_SEGMENT_DURATION_HNS, MAX_START_HNS};
use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use segcap_core::model::{SegmentIndex, SegmentInfo, SessionId};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// S3 minimum for every part except the last.
pub const MIN_PART_SIZE: u64 = 5 * 1024 * 1024;
/// S3 maximum part size.
pub const MAX_PART_SIZE: u64 = 5 * 1024 * 1024 * 1024;
/// Most parts per segment. S3 allows 10 000; at the 2 GiB default size cap
/// and the 5 MiB minimum part size a segment needs at most 410.
pub const MAX_PARTS: u64 = 1_000;

#[derive(Debug, Serialize, Deserialize)]
pub struct StartRequest {
    pub info: SegmentInfo,
    pub events_size_bytes: u64,
    pub events_sha256: String,
    pub part_size: u64,
    /// Events (JSON object lines) in the events file. Optional: clients
    /// that predate it do not send it. The verifier checks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_count: Option<u64>,
    /// What the client knows about the events file: `ok`, `missing` (no
    /// sidecar was found, an empty file is uploaded in its place),
    /// `paused` (input logging was off) or `dropped:<n>` (`n` events
    /// recorded at seal are no longer in the file).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_status: Option<String>,
}

/// Whether `s` is a status a client may declare for its events file.
pub fn is_client_events_status(s: &str) -> bool {
    matches!(s, "ok" | "missing" | "paused")
        || s.strip_prefix("dropped:").is_some_and(|n| {
            !n.is_empty() && n.len() <= 12 && n.bytes().all(|b| b.is_ascii_digit())
        })
}

#[derive(Debug, Serialize, Deserialize)]
pub struct PartUrl {
    pub part_number: u32,
    pub url: String,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct StartResponse {
    pub upload_id: String,
    pub video_parts: Vec<PartUrl>,
    pub events_url: String,
    pub already_uploaded: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CompletedPartReq {
    pub part_number: u32,
    pub etag: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CompleteRequest {
    pub upload_id: String,
    pub parts: Vec<CompletedPartReq>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CompleteResponse {
    pub state: String,
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// (part_number, offset, size) for a file of `size` bytes.
pub fn part_layout(size: u64, part_size: u64) -> Vec<(u32, u64, u64)> {
    let n = size.div_ceil(part_size).max(1);
    (0..n)
        .map(|i| {
            let offset = i * part_size;
            (i as u32 + 1, offset, part_size.min(size - offset))
        })
        .collect()
}

#[derive(sqlx::FromRow)]
struct SegRow {
    state: String,
    sha256: Option<String>,
    size_bytes: Option<i64>,
    upload_id: Option<String>,
    part_size: Option<i64>,
    events_size: Option<i64>,
    events_sha256: Option<String>,
}

fn validate_start(
    session: Uuid,
    index: SegmentIndex,
    req: &StartRequest,
    limits: &Limits,
) -> ApiResult<()> {
    let info = &req.info;
    if info.session_id.0 != session || info.index != index {
        return Err(ApiError::invalid(
            "info.session_id and info.index must match the path",
        ));
    }
    if !is_sha256_hex(&info.sha256) || !is_sha256_hex(&req.events_sha256) {
        return Err(ApiError::invalid(
            "sha256 values must be 64 lowercase hex characters",
        ));
    }
    if info.size_bytes == 0 {
        return Err(ApiError::invalid("size_bytes must be positive"));
    }
    if info.duration_hns < 0 || info.start_hns < 0 {
        return Err(ApiError::invalid("start_hns and duration_hns must be >= 0"));
    }
    if info.duration_hns > MAX_SEGMENT_DURATION_HNS {
        return Err(ApiError::invalid(format!(
            "duration_hns must be at most {MAX_SEGMENT_DURATION_HNS} (1 hour)"
        )));
    }
    if info.start_hns > MAX_START_HNS {
        return Err(ApiError::invalid(format!(
            "start_hns must be at most {MAX_START_HNS} (10 years)"
        )));
    }
    if info.size_bytes > limits.max_segment_bytes {
        return Err(ApiError::too_large(format!(
            "size_bytes {} is over the {} byte segment limit",
            info.size_bytes, limits.max_segment_bytes
        )));
    }
    if req.events_size_bytes > limits.max_events_bytes {
        return Err(ApiError::too_large(format!(
            "events_size_bytes {} is over the {} byte events limit",
            req.events_size_bytes, limits.max_events_bytes
        )));
    }
    if req.events_count.is_some_and(|n| n > req.events_size_bytes) {
        return Err(ApiError::invalid(
            "events_count cannot exceed events_size_bytes",
        ));
    }
    if let Some(status) = &req.events_status {
        if !is_client_events_status(status) {
            return Err(ApiError::invalid(
                "events_status must be ok, missing, paused or dropped:<n>",
            ));
        }
    }
    if !(MIN_PART_SIZE..=MAX_PART_SIZE).contains(&req.part_size) {
        return Err(ApiError::invalid(format!(
            "part_size must be between {MIN_PART_SIZE} and {MAX_PART_SIZE} bytes"
        )));
    }
    if info.size_bytes.div_ceil(req.part_size) > MAX_PARTS {
        return Err(ApiError::too_large(format!(
            "segment needs more than {MAX_PARTS} parts; use a larger part_size"
        )));
    }
    Ok(())
}

/// What `start` will do, decided from the row as read without locks and
/// re-checked under a row lock before anything is written.
enum Plan {
    /// The bytes are already in; nothing to upload.
    Already { upload_id: String },
    /// Keep the live multipart upload (the client's journaled parts stay
    /// valid); only the events registration may change.
    Resume {
        upload_id: String,
        part_size: u64,
        size: u64,
    },
    /// Create a new multipart upload, replacing `old_upload` if any.
    Fresh { old_upload: Option<String> },
}

pub async fn start(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path((raw_id, raw_index)): Path<(String, u64)>,
    Json(mut req): Json<StartRequest>,
) -> ApiResult<Json<StartResponse>> {
    let session = parse_session_id(&raw_id)?;
    let index = parse_index(raw_index)?;
    validate_start(session, index, &req, &state.config.limits)?;
    req.info.sha256.make_ascii_lowercase();
    req.events_sha256.make_ascii_lowercase();
    check_owner(&state.db, session, auth.device_id).await?;
    // The kill switch and `upload_allowed`: no upload starts or resumes.
    // `complete` is not refused: its bytes are already in storage.
    remote_config::enforce(&state, auth.device_id, Action::NewUpload).await?;
    check_index_quota(&state.db, &state, session, index).await?;

    // Optimistic: a concurrent start for the same segment makes one of the
    // two re-read and decide again.
    for _ in 0..3 {
        if let Some(resp) = try_start(&state, session, index, &req).await? {
            return Ok(Json(resp));
        }
    }
    Err(ApiError::conflict(
        "concurrent upload starts for this segment; retry",
    ))
}

const SEG_COLUMNS: &str =
    "state, sha256, size_bytes, upload_id, part_size, events_size, events_sha256";

async fn try_start(
    state: &AppState,
    session: Uuid,
    index: SegmentIndex,
    req: &StartRequest,
) -> ApiResult<Option<StartResponse>> {
    let sid = SessionId(session);
    let key = segment_key(sid, index);
    let existing: Option<SegRow> = sqlx::query_as(&format!(
        "SELECT {SEG_COLUMNS} FROM segments WHERE session_id = $1 AND idx = $2"
    ))
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;

    let same_video = |r: &SegRow| {
        r.sha256.as_deref() == Some(req.info.sha256.as_str())
            && r.size_bytes == Some(req.info.size_bytes as i64)
    };
    let same_events = |r: &SegRow| {
        r.events_sha256.as_deref() == Some(req.events_sha256.as_str())
            && r.events_size == Some(req.events_size_bytes as i64)
    };
    let plan = match &existing {
        None => Plan::Fresh { old_upload: None },
        Some(r) => match r.state.as_str() {
            "lost" => return Err(ApiError::conflict("segment was reported lost")),
            "uploaded" | "verified" if same_video(r) && same_events(r) => Plan::Already {
                upload_id: r.upload_id.clone().unwrap_or_default(),
            },
            "uploaded" | "verified" => {
                return Err(ApiError::conflict(
                    "a different file is already uploaded for this index",
                ))
            }
            // Nothing accepted yet: the request replaces the registration.
            // Resume only if the video is the same and storage still has it.
            "pending" if same_video(r) => match (&r.upload_id, r.part_size) {
                (Some(id), Some(ps)) if state.storage.upload_alive(&key, id).await? => {
                    Plan::Resume {
                        upload_id: id.clone(),
                        part_size: ps as u64,
                        size: req.info.size_bytes,
                    }
                }
                _ => Plan::Fresh {
                    old_upload: r.upload_id.clone(),
                },
            },
            _ => Plan::Fresh {
                old_upload: r.upload_id.clone(),
            },
        },
    };
    if let Plan::Already { upload_id } = plan {
        return Ok(Some(StartResponse {
            upload_id,
            video_parts: vec![],
            events_url: String::new(),
            already_uploaded: true,
        }));
    }

    // Storage calls happen outside any transaction.
    let new_upload = match &plan {
        Plan::Fresh { .. } => Some(
            state
                .storage
                .create_multipart(&key, "video/mp4")
                .await
                .map_err(ApiError::from)?,
        ),
        _ => None,
    };
    let abandon = |upload: Option<String>| {
        let key = key.clone();
        async move {
            if let Some(u) = upload {
                state.storage.abort_multipart(&key, &u).await;
            }
        }
    };

    let info_json = serde_json::to_value(&req.info).map_err(ApiError::internal)?;
    let mut tx = state.db.begin().await?;
    let locked: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT state, upload_id FROM segments WHERE session_id = $1 AND idx = $2 FOR UPDATE",
    )
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&mut *tx)
    .await?;
    let observed = existing
        .as_ref()
        .map(|r| (r.state.clone(), r.upload_id.clone()));
    if locked != observed {
        drop(tx);
        abandon(new_upload).await;
        return Ok(None);
    }

    let (upload_id, part_size, size, replaced) = match plan {
        Plan::Already { .. } => unreachable!("handled above"),
        Plan::Resume {
            upload_id,
            part_size,
            size,
        } => {
            sqlx::query(
                "UPDATE segments
                    SET info = $3, start_hns = $4, duration_hns = $5, recovered = $6,
                        events_size = $7, events_sha256 = $8, events_count = $9,
                        events_status = $10, updated_at = now()
                  WHERE session_id = $1 AND idx = $2 AND state = 'pending'",
            )
            .bind(session)
            .bind(index as i32)
            .bind(&info_json)
            .bind(req.info.start_hns)
            .bind(req.info.duration_hns)
            .bind(req.info.recovered)
            .bind(req.events_size_bytes as i64)
            .bind(&req.events_sha256)
            .bind(req.events_count.map(|n| n as i64))
            .bind(&req.events_status)
            .execute(&mut *tx)
            .await?;
            (upload_id, part_size, size, None)
        }
        Plan::Fresh { old_upload } => {
            let upload_id = new_upload.clone().expect("created above");
            // With no row seen, only an insert may succeed (a concurrent
            // start that inserted first wins). Otherwise the row is locked
            // and as observed; the guard still refuses to overwrite a
            // segment whose bytes are in.
            let on_conflict = if existing.is_none() {
                "ON CONFLICT (session_id, idx) DO NOTHING"
            } else {
                "ON CONFLICT (session_id, idx) DO UPDATE SET
                    state = 'pending', info = EXCLUDED.info, sha256 = EXCLUDED.sha256,
                    size_bytes = EXCLUDED.size_bytes, start_hns = EXCLUDED.start_hns,
                    duration_hns = EXCLUDED.duration_hns, recovered = EXCLUDED.recovered,
                    stale_uploads = CASE WHEN segments.upload_id IS NULL
                                         THEN segments.stale_uploads
                                         ELSE array_append(segments.stale_uploads,
                                                           segments.upload_id) END,
                    upload_id = EXCLUDED.upload_id, part_size = EXCLUDED.part_size,
                    events_size = EXCLUDED.events_size, events_sha256 = EXCLUDED.events_sha256,
                    events_count = EXCLUDED.events_count,
                    events_status = EXCLUDED.events_status,
                    init_len = NULL, fragments = NULL, probe = NULL, error = NULL,
                    error_code = NULL, uploaded_at = NULL, verified_at = NULL,
                    updated_at = now()
                  WHERE segments.state IN ('pending', 'failed')"
            };
            let written = sqlx::query(&format!(
                "INSERT INTO segments (session_id, idx, state, info, sha256, size_bytes,
                                       start_hns, duration_hns, recovered, upload_id,
                                       part_size, events_size, events_sha256,
                                       events_count, events_status)
                 VALUES ($1, $2, 'pending', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12,
                         $13, $14)
                 {on_conflict}"
            ))
            .bind(session)
            .bind(index as i32)
            .bind(&info_json)
            .bind(&req.info.sha256)
            .bind(req.info.size_bytes as i64)
            .bind(req.info.start_hns)
            .bind(req.info.duration_hns)
            .bind(req.info.recovered)
            .bind(&upload_id)
            .bind(req.part_size as i64)
            .bind(req.events_size_bytes as i64)
            .bind(&req.events_sha256)
            .bind(req.events_count.map(|n| n as i64))
            .bind(&req.events_status)
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if written != 1 {
                drop(tx);
                abandon(new_upload).await;
                return Ok(None);
            }
            tracing::info!(%session, index, %upload_id, "multipart upload created");
            (upload_id, req.part_size, req.info.size_bytes, old_upload)
        }
    };
    // The index may be what the session's watermark waits on: its state
    // there just became `pending` (from absent or failed).
    crate::watermark::notify(&mut *tx, session).await?;
    tx.commit().await?;
    abandon(replaced).await;

    let mut video_parts = Vec::new();
    for (part_number, offset, size) in part_layout(size, part_size) {
        let url = state
            .storage
            .presign_upload_part(&key, &upload_id, part_number as i32, size)
            .await?;
        video_parts.push(PartUrl {
            part_number,
            url,
            offset,
            size,
        });
    }
    let events_url = state
        .storage
        .presign_put(&events_key(sid, index), req.events_size_bytes)
        .await?;
    Ok(Some(StartResponse {
        upload_id,
        video_parts,
        events_url,
        already_uploaded: false,
    }))
}

pub async fn complete(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path((raw_id, raw_index)): Path<(String, u64)>,
    Json(req): Json<CompleteRequest>,
) -> ApiResult<(StatusCode, Json<CompleteResponse>)> {
    let session = parse_session_id(&raw_id)?;
    let index = parse_index(raw_index)?;
    let sid = SessionId(session);
    let key = segment_key(sid, index);

    check_owner(&state.db, session, auth.device_id).await?;
    let row: Option<SegRow> = sqlx::query_as(&format!(
        "SELECT {SEG_COLUMNS} FROM segments WHERE session_id = $1 AND idx = $2"
    ))
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&state.db)
    .await?;
    let Some(row) = row else {
        return Err(ApiError::not_found(
            "no upload was started for this segment",
        ));
    };
    match row.state.as_str() {
        // Idempotent: a retry after a lost response, whatever the upload id.
        "uploaded" | "verified" => {
            return Ok((
                StatusCode::ACCEPTED,
                Json(CompleteResponse { state: row.state }),
            ))
        }
        "lost" => return Err(ApiError::conflict("segment was reported lost")),
        "failed" => {
            return Err(ApiError::conflict(
                "verification failed; start a new upload",
            ))
        }
        _ => {}
    }
    let (Some(stored_id), Some(size), Some(part_size)) =
        (row.upload_id.clone(), row.size_bytes, row.part_size)
    else {
        return Err(ApiError::upload_expired("no active upload; start over"));
    };
    if stored_id != req.upload_id {
        return Err(ApiError::upload_expired(
            "upload id is not the active upload; start over",
        ));
    }

    // The part list must be exactly 1..=n, once each.
    let expected = part_layout(size as u64, part_size as u64).len();
    let mut parts: Vec<(i32, String)> = req
        .parts
        .iter()
        .map(|p| (p.part_number as i32, p.etag.trim().to_owned()))
        .collect();
    parts.sort_by_key(|p| p.0);
    let numbers_ok = parts.len() == expected
        && parts
            .iter()
            .enumerate()
            .all(|(i, (n, etag))| *n == i as i32 + 1 && !etag.is_empty() && etag.len() <= 256);
    if !numbers_ok {
        return Err(ApiError::invalid(format!(
            "expected parts 1..={expected}, each exactly once with an etag"
        )));
    }

    let events_expected = row.events_size.unwrap_or(0) as u64;
    match state.storage.head_size(&events_key(sid, index)).await? {
        Some(n) if n == events_expected => {}
        Some(n) => {
            return Err(ApiError::invalid(format!(
                "events file is {n} bytes, expected {events_expected}; upload it again"
            )))
        }
        None => {
            return Err(ApiError::invalid(
                "events file has not been uploaded; PUT it before complete",
            ))
        }
    }

    match state
        .storage
        .complete_multipart(&key, &stored_id, &parts)
        .await
    {
        Ok(()) => {}
        Err(CompleteError::Expired) => {
            // The upload is gone. If the object exists with the right size,
            // an earlier complete went through and only our bookkeeping was
            // lost; verification will judge the bytes.
            let stored = state.storage.head_size(&key).await?;
            if stored != Some(size as u64) {
                sqlx::query(
                    "UPDATE segments SET upload_id = NULL, updated_at = now()
                      WHERE session_id = $1 AND idx = $2 AND state = 'pending'
                        AND upload_id = $3",
                )
                .bind(session)
                .bind(index as i32)
                .bind(&stored_id)
                .execute(&state.db)
                .await?;
                return Err(ApiError::upload_expired(
                    "multipart upload expired; start over",
                ));
            }
        }
        Err(CompleteError::InvalidParts(msg)) => return Err(ApiError::invalid(msg)),
        Err(CompleteError::Other(e)) => return Err(ApiError::from(e)),
    }

    let mut tx = state.db.begin().await?;
    // Session row first, then the segment row: the lock order everywhere.
    sqlx::query("UPDATE sessions SET updated_at = now() WHERE id = $1")
        .bind(session)
        .execute(&mut *tx)
        .await?;
    let marked = sqlx::query(
        "UPDATE segments SET state = 'uploaded', uploaded_at = now(), updated_at = now()
          WHERE session_id = $1 AND idx = $2 AND state = 'pending' AND upload_id = $3",
    )
    .bind(session)
    .bind(index as i32)
    .bind(&stored_id)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if marked != 1 {
        // Raced with another complete, a tombstone or a restart.
        drop(tx);
        let now: Option<String> =
            sqlx::query_scalar("SELECT state FROM segments WHERE session_id = $1 AND idx = $2")
                .bind(session)
                .bind(index as i32)
                .fetch_optional(&state.db)
                .await?;
        return match now.as_deref() {
            Some(s @ ("uploaded" | "verified")) => Ok((
                StatusCode::ACCEPTED,
                Json(CompleteResponse { state: s.into() }),
            )),
            _ => Err(ApiError::conflict(
                "the segment changed while completing; check its state",
            )),
        };
    }
    enqueue_verify(
        &mut tx,
        &VerifyPayload {
            session_id: session,
            index,
        },
    )
    .await?;
    // `pending` -> `uploaded` changes what a watermark blocked on this
    // index reports: wake its long polls.
    crate::watermark::notify(&mut *tx, session).await?;
    tx.commit().await?;
    state.jobs_notify.notify_one();
    tracing::info!(%session, index, "segment uploaded, verification queued");
    Ok((
        StatusCode::ACCEPTED,
        Json(CompleteResponse {
            state: "uploaded".into(),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout() {
        let mib = 1024 * 1024;
        assert_eq!(part_layout(10, 5 * mib), vec![(1, 0, 10)]);
        assert_eq!(part_layout(5 * mib, 5 * mib), vec![(1, 0, 5 * mib)]);
        assert_eq!(
            part_layout(12 * mib, 5 * mib),
            vec![
                (1, 0, 5 * mib),
                (2, 5 * mib, 5 * mib),
                (3, 10 * mib, 2 * mib)
            ]
        );
    }

    #[test]
    fn sha_format() {
        assert!(is_sha256_hex(&"a".repeat(64)));
        assert!(!is_sha256_hex(&"a".repeat(63)));
        assert!(!is_sha256_hex(&"g".repeat(64)));
    }

    #[test]
    fn client_events_statuses() {
        for ok in ["ok", "missing", "paused", "dropped:0", "dropped:17"] {
            assert!(is_client_events_status(ok), "{ok}");
        }
        for bad in [
            "",
            "invalid:3",
            "count_mismatch",
            "dropped:",
            "dropped:-1",
            "dropped:1x",
            "OK",
        ] {
            assert!(!is_client_events_status(bad), "{bad}");
        }
    }
}
