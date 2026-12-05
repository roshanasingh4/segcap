//! Presigned multipart uploads.
//!
//! Start: the server creates (or reuses) a multipart upload for the segment
//! and presigns one `UploadPart` URL per part plus a single `PutObject` URL
//! for the events file. The client uploads directly to storage and reports
//! the part ETags to `complete`, which finishes the multipart upload and
//! queues verification.

use super::{check_owner, parse_session_id, Json, Path};
use crate::auth::DeviceAuth;
use crate::error::{ApiError, ApiResult};
use crate::jobs::{enqueue_verify, VerifyPayload};
use crate::storage::{events_key, segment_key, CompleteError};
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
/// S3 maximum number of parts.
pub const MAX_PARTS: u64 = 10_000;

#[derive(Debug, Serialize, Deserialize)]
pub struct StartRequest {
    pub info: SegmentInfo,
    pub events_size_bytes: u64,
    pub events_sha256: String,
    pub part_size: u64,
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
}

fn validate_start(session: Uuid, index: SegmentIndex, req: &StartRequest) -> ApiResult<()> {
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
    if !(MIN_PART_SIZE..=MAX_PART_SIZE).contains(&req.part_size) {
        return Err(ApiError::invalid(format!(
            "part_size must be between {MIN_PART_SIZE} and {MAX_PART_SIZE} bytes"
        )));
    }
    if info.size_bytes.div_ceil(req.part_size) > MAX_PARTS {
        return Err(ApiError::invalid(format!(
            "segment needs more than {MAX_PARTS} parts; use a larger part_size"
        )));
    }
    if i64::try_from(info.size_bytes).is_err() || i64::try_from(req.events_size_bytes).is_err() {
        return Err(ApiError::invalid("size out of range"));
    }
    Ok(())
}

pub async fn start(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path((raw_id, index)): Path<(String, u32)>,
    Json(mut req): Json<StartRequest>,
) -> ApiResult<Json<StartResponse>> {
    let session = parse_session_id(&raw_id)?;
    validate_start(session, index, &req)?;
    req.info.sha256.make_ascii_lowercase();
    req.events_sha256.make_ascii_lowercase();
    let sid = SessionId(session);
    let key = segment_key(sid, index);
    let ekey = events_key(sid, index);

    let mut tx = state.db.begin().await?;
    // Lock the session row: serializes concurrent starts for its segments,
    // so two retries cannot both create a multipart upload.
    let owner: Option<Uuid> =
        sqlx::query_scalar("SELECT device_id FROM sessions WHERE id = $1 FOR UPDATE")
            .bind(session)
            .fetch_optional(&mut *tx)
            .await?;
    match owner {
        None => return Err(ApiError::not_found("session not found")),
        Some(o) if o != auth.device_id => {
            return Err(ApiError::forbidden("session belongs to another device"))
        }
        Some(_) => {}
    }

    let existing: Option<SegRow> = sqlx::query_as(
        "SELECT state, sha256, size_bytes, upload_id, part_size, events_size
           FROM segments WHERE session_id = $1 AND idx = $2",
    )
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&mut *tx)
    .await?;

    let info_json = serde_json::to_value(&req.info).map_err(ApiError::internal)?;

    if let Some(row) = &existing {
        if row.state == "lost" {
            return Err(ApiError::conflict("segment was reported lost"));
        }
        if row.sha256.as_deref().is_some_and(|s| s != req.info.sha256) {
            return Err(ApiError::conflict(
                "a different file (sha256) is already registered for this index",
            ));
        }
        if row.state == "uploaded" || row.state == "verified" {
            tx.commit().await?;
            return Ok(Json(StartResponse {
                upload_id: row.upload_id.clone().unwrap_or_default(),
                video_parts: vec![],
                events_url: String::new(),
                already_uploaded: true,
            }));
        }
    }

    // Resume a pending upload if storage still has it. The stored layout
    // wins over the request's part_size, so the client's recorded parts
    // stay valid.
    let reusable = match &existing {
        Some(SegRow {
            state,
            upload_id: Some(upload_id),
            part_size: Some(part_size),
            size_bytes: Some(size),
            ..
        }) if state == "pending" => Some((upload_id.clone(), *part_size as u64, *size as u64)),
        _ => None,
    };
    let reusable = match reusable {
        Some((id, ps, sz)) if state.storage.upload_alive(&key, &id).await? => Some((id, ps, sz)),
        Some((id, _, _)) => {
            tracing::info!(%session, index, upload_id = %id, "stored multipart upload is gone; starting a new one");
            None
        }
        None => None,
    };

    let (upload_id, part_size, size) = match reusable {
        Some(found) => {
            sqlx::query(
                "UPDATE segments SET events_size = $3, events_sha256 = $4, updated_at = now()
                  WHERE session_id = $1 AND idx = $2",
            )
            .bind(session)
            .bind(index as i32)
            .bind(req.events_size_bytes as i64)
            .bind(&req.events_sha256)
            .execute(&mut *tx)
            .await?;
            found
        }
        None => {
            // New segment, failed verification, or a dead multipart upload.
            let upload_id = state
                .storage
                .create_multipart(&key, "video/mp4")
                .await
                .map_err(ApiError::from)?;
            sqlx::query(
                "INSERT INTO segments (session_id, idx, state, info, sha256, size_bytes,
                                       start_hns, duration_hns, recovered, upload_id,
                                       part_size, events_size, events_sha256)
                 VALUES ($1, $2, 'pending', $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
                 ON CONFLICT (session_id, idx) DO UPDATE SET
                    state = 'pending', info = EXCLUDED.info, sha256 = EXCLUDED.sha256,
                    size_bytes = EXCLUDED.size_bytes, start_hns = EXCLUDED.start_hns,
                    duration_hns = EXCLUDED.duration_hns, recovered = EXCLUDED.recovered,
                    upload_id = EXCLUDED.upload_id, part_size = EXCLUDED.part_size,
                    events_size = EXCLUDED.events_size, events_sha256 = EXCLUDED.events_sha256,
                    init_len = NULL, fragments = NULL, probe = NULL, error = NULL,
                    uploaded_at = NULL, verified_at = NULL, updated_at = now()",
            )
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
            .execute(&mut *tx)
            .await?;
            tracing::info!(%session, index, %upload_id, "multipart upload created");
            (upload_id, req.part_size, req.info.size_bytes)
        }
    };
    tx.commit().await?;

    let mut video_parts = Vec::new();
    for (part_number, offset, size) in part_layout(size, part_size) {
        let url = state
            .storage
            .presign_upload_part(&key, &upload_id, part_number as i32)
            .await?;
        video_parts.push(PartUrl {
            part_number,
            url,
            offset,
            size,
        });
    }
    let events_url = state.storage.presign_put(&ekey).await?;
    Ok(Json(StartResponse {
        upload_id,
        video_parts,
        events_url,
        already_uploaded: false,
    }))
}

pub async fn complete(
    auth: DeviceAuth,
    State(state): State<AppState>,
    Path((raw_id, index)): Path<(String, u32)>,
    Json(req): Json<CompleteRequest>,
) -> ApiResult<(StatusCode, Json<CompleteResponse>)> {
    let session = parse_session_id(&raw_id)?;
    let sid = SessionId(session);
    let key = segment_key(sid, index);

    let mut tx = state.db.begin().await?;
    check_owner(&mut *tx, session, auth.device_id).await?;
    let row: Option<SegRow> = sqlx::query_as(
        "SELECT state, sha256, size_bytes, upload_id, part_size, events_size
           FROM segments WHERE session_id = $1 AND idx = $2 FOR UPDATE",
    )
    .bind(session)
    .bind(index as i32)
    .fetch_optional(&mut *tx)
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
        (row.upload_id.as_deref(), row.size_bytes, row.part_size)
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
            .all(|(i, (n, etag))| *n == i as i32 + 1 && !etag.is_empty());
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
        .complete_multipart(&key, stored_id, &parts)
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
                      WHERE session_id = $1 AND idx = $2",
                )
                .bind(session)
                .bind(index as i32)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                return Err(ApiError::upload_expired(
                    "multipart upload expired; start over",
                ));
            }
        }
        Err(CompleteError::InvalidParts(msg)) => return Err(ApiError::invalid(msg)),
        Err(CompleteError::Other(e)) => return Err(ApiError::from(e)),
    }

    sqlx::query(
        "UPDATE segments SET state = 'uploaded', uploaded_at = now(), updated_at = now()
          WHERE session_id = $1 AND idx = $2",
    )
    .bind(session)
    .bind(index as i32)
    .execute(&mut *tx)
    .await?;
    enqueue_verify(
        &mut tx,
        &VerifyPayload {
            session_id: session,
            index,
        },
    )
    .await?;
    sqlx::query("UPDATE sessions SET updated_at = now() WHERE id = $1")
        .bind(session)
        .execute(&mut *tx)
        .await?;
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
}
