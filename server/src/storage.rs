//! Object storage (S3 or any S3-compatible service such as Cloudflare R2).
//!
//! The server never proxies segment bytes from clients: it hands out
//! presigned URLs and only reads objects back for verification and for the
//! events route.
//!
//! Two key spaces:
//! - `uploads/{session}/...`: where clients write, through presigned URLs
//!   with the exact `Content-Length` signed in. A client holding an old URL
//!   can still overwrite these, so nothing is ever served from here.
//! - `verified/{session}/{upload tag}/...`: server-side copies made by the
//!   verifier before it checks the bytes. Nobody else can write there, so
//!   what was verified is what is served. The upload tag (a digest of the
//!   multipart upload id) gives every upload attempt its own copies: a
//!   verifier cleaning up after a rejected upload can only ever delete that
//!   upload's copies, never those of a re-upload that was verified in the
//!   meantime, however the two interleave.

use crate::config::S3Config;
use anyhow::Context;
use aws_sdk_s3::config::http::HttpResponse;
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::presigning::PresigningConfig;
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::types::{CompletedMultipartUpload, CompletedPart};
use segcap_core::model::{events_file_name, segment_file_name, SegmentIndex, SessionId};
use sha2::{Digest, Sha256};
use std::time::Duration;

/// Upload target of a segment file.
pub fn segment_key(session: SessionId, index: SegmentIndex) -> String {
    format!("uploads/{session}/{}", segment_file_name(index))
}

/// Upload target of a segment's events file.
pub fn events_key(session: SessionId, index: SegmentIndex) -> String {
    format!("uploads/{session}/{}", events_file_name(index))
}

/// Prefix of every key clients write to.
pub const UPLOADS_PREFIX: &str = "uploads/";
/// Prefix of every verified copy.
pub const VERIFIED_PREFIX: &str = "verified/";

/// Which of a segment's two files an object is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileKind {
    Video,
    Events,
}

/// What an object key names, for keys of the two key spaces.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedKey {
    pub session: SessionId,
    pub index: SegmentIndex,
    pub kind: FileKind,
    /// `verified/` keys only: the upload tag (see [`upload_tag`]).
    pub tag: Option<String>,
}

/// `seg_000012.mp4` or `seg_000012.events.jsonl`, exactly as
/// [`segment_file_name`] and [`events_file_name`] write them.
fn parse_file_name(name: &str) -> Option<(SegmentIndex, FileKind)> {
    let rest = name.strip_prefix("seg_")?;
    let (digits, kind) = if let Some(d) = rest.strip_suffix(".events.jsonl") {
        (d, FileKind::Events)
    } else {
        (rest.strip_suffix(".mp4")?, FileKind::Video)
    };
    if digits.len() < 6 || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let index: SegmentIndex = digits.parse().ok()?;
    let canonical = match kind {
        FileKind::Video => segment_file_name(index),
        FileKind::Events => events_file_name(index),
    };
    (canonical == name).then_some((index, kind))
}

/// Parse a key of either key space. `None` for anything this server would
/// not have written itself: such keys are never touched by the storage
/// job. A key parses only if formatting the parsed value gives the same
/// key back.
pub fn parse_key(key: &str) -> Option<ParsedKey> {
    let (rest, verified) = match key.strip_prefix(UPLOADS_PREFIX) {
        Some(r) => (r, false),
        None => (key.strip_prefix(VERIFIED_PREFIX)?, true),
    };
    let mut parts = rest.split('/');
    let session = SessionId(uuid::Uuid::parse_str(parts.next()?).ok()?);
    let tag = if verified {
        let t = parts.next()?;
        if t.len() != 16 || !t.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        Some(t.to_owned())
    } else {
        None
    };
    let (index, kind) = parse_file_name(parts.next()?)?;
    if parts.next().is_some() {
        return None;
    }
    let parsed = ParsedKey {
        session,
        index,
        kind,
        tag,
    };
    (parsed.format() == key).then_some(parsed)
}

impl ParsedKey {
    fn format(&self) -> String {
        let file = match self.kind {
            FileKind::Video => segment_file_name(self.index),
            FileKind::Events => events_file_name(self.index),
        };
        match &self.tag {
            Some(tag) => format!("{VERIFIED_PREFIX}{}/{tag}/{file}", self.session),
            None => format!("{UPLOADS_PREFIX}{}/{file}", self.session),
        }
    }
}

/// One object of a listing.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedObject {
    pub key: String,
    pub size: u64,
    /// `None` if storage did not say; such an object is never old enough
    /// to delete.
    pub last_modified: Option<chrono::DateTime<chrono::Utc>>,
}

/// One multipart upload that has not been completed or aborted.
#[derive(Debug, Clone, PartialEq)]
pub struct ListedUpload {
    pub key: String,
    pub upload_id: String,
    /// `None` if storage did not say; such an upload is never old enough
    /// to abort.
    pub initiated: Option<chrono::DateTime<chrono::Utc>>,
}

fn to_chrono(t: &aws_sdk_s3::primitives::DateTime) -> Option<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp(t.secs(), t.subsec_nanos())
}

/// Key component naming one upload attempt. Upload ids are chosen by the
/// storage service and may hold any characters, so a digest is used.
pub fn upload_tag(upload_id: &str) -> String {
    hex::encode(&Sha256::digest(upload_id.as_bytes())[..8])
}

/// Immutable, verified copy of the segment file sent as `upload_id`.
pub fn verified_segment_key(session: SessionId, index: SegmentIndex, upload_id: &str) -> String {
    format!(
        "verified/{session}/{}/{}",
        upload_tag(upload_id),
        segment_file_name(index)
    )
}

/// Immutable, verified copy of the events file that came with `upload_id`.
pub fn verified_events_key(session: SessionId, index: SegmentIndex, upload_id: &str) -> String {
    format!(
        "verified/{session}/{}/{}",
        upload_tag(upload_id),
        events_file_name(index)
    )
}

#[derive(Debug, thiserror::Error)]
pub enum CompleteError {
    /// The multipart upload no longer exists (aborted or expired).
    #[error("multipart upload no longer exists")]
    Expired,
    /// The storage service rejected the part list (bad ETag, too small, ...).
    #[error("storage rejected the part list: {0}")]
    InvalidParts(String),
    #[error(transparent)]
    Other(#[from] anyhow::Error),
}

/// Marks an error of a storage call that failed because the service could
/// not be reached or said it is unavailable, as opposed to one that
/// refused the request. Found with `anyhow::Error::downcast_ref`, it turns
/// the answer of a request into `503 unavailable` with `Retry-After`
/// instead of `500 internal`.
#[derive(Debug, thiserror::Error)]
#[error("object storage is unavailable")]
pub struct StorageUnavailable;

/// Whether a failed storage call may well succeed if repeated later: no
/// connection, no answer in time, a broken answer, or a `5xx`/`SlowDown`
/// from the service. `501 Not Implemented` is left out: the service does
/// not support the call, and asking again changes nothing.
///
/// A connection that cannot be made counts as transient whatever the
/// reason, so a misconfigured endpoint (a host name that does not
/// resolve, a wrong port) is answered `503` too, never `500`. The log
/// line of each such answer and `GET /readyz` show the cause.
fn transient<E: ProvideErrorMetadata>(e: &SdkError<E, HttpResponse>) -> bool {
    match e {
        SdkError::TimeoutError(_) | SdkError::DispatchFailure(_) | SdkError::ResponseError(_) => {
            true
        }
        SdkError::ServiceError(s) => {
            let status = s.raw().status();
            (status.is_server_error() && status.as_u16() != 501)
                || matches!(
                    s.err().code(),
                    Some("SlowDown" | "ServiceUnavailable" | "InternalError")
                )
        }
        _ => false,
    }
}

/// An error of a storage call, with `what` as context, marked with
/// [`StorageUnavailable`] when [`transient`].
fn sdk_error<E>(e: SdkError<E, HttpResponse>, what: String) -> anyhow::Error
where
    E: std::error::Error + ProvideErrorMetadata + Send + Sync + 'static,
{
    let unavailable = transient(&e);
    let err = anyhow::Error::new(e).context(what);
    if unavailable {
        err.context(StorageUnavailable)
    } else {
        err
    }
}

#[derive(Clone)]
pub struct Storage {
    client: aws_sdk_s3::Client,
    bucket: String,
    presign_ttl: Duration,
}

impl Storage {
    pub fn new(cfg: &S3Config, presign_ttl: Duration) -> Self {
        let creds = Credentials::new(
            &cfg.access_key_id,
            &cfg.secret_access_key,
            None,
            None,
            "segcap-config",
        );
        let mut b = aws_sdk_s3::Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(cfg.region.clone()))
            .credentials_provider(creds)
            .force_path_style(cfg.force_path_style)
            // Flexible checksums are not universally supported by
            // S3-compatible services and would leak into presigned URLs
            // as extra required headers. Integrity is checked end to end
            // with SHA-256 by the verifier instead.
            .request_checksum_calculation(RequestChecksumCalculation::WhenRequired)
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired);
        if let Some(ep) = &cfg.endpoint {
            b = b.endpoint_url(ep);
        }
        Self {
            client: aws_sdk_s3::Client::from_conf(b.build()),
            bucket: cfg.bucket.clone(),
            presign_ttl,
        }
    }

    pub fn client(&self) -> &aws_sdk_s3::Client {
        &self.client
    }

    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    fn presigning(&self) -> anyhow::Result<PresigningConfig> {
        PresigningConfig::expires_in(self.presign_ttl).context("presigning config")
    }

    pub async fn create_multipart(&self, key: &str, content_type: &str) -> anyhow::Result<String> {
        let out = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("CreateMultipartUpload {key}")))?;
        out.upload_id
            .context("CreateMultipartUpload returned no upload id")
    }

    /// Whether a multipart upload can still accept parts.
    pub async fn upload_alive(&self, key: &str, upload_id: &str) -> anyhow::Result<bool> {
        match self
            .client
            .list_parts()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .max_parts(1)
            .send()
            .await
        {
            Ok(_) => Ok(true),
            Err(e) if e.code() == Some("NoSuchUpload") => Ok(false),
            Err(e) => Err(sdk_error(e, format!("ListParts {key}"))),
        }
    }

    pub async fn abort_multipart(&self, key: &str, upload_id: &str) {
        if let Err(e) = self
            .client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
        {
            tracing::warn!(key, error = %e, "AbortMultipartUpload failed (ignored)");
        }
    }

    pub async fn presign_upload_part(
        &self,
        key: &str,
        upload_id: &str,
        part_number: i32,
        content_length: u64,
    ) -> anyhow::Result<String> {
        // Content-Length is signed: storage refuses any other body size.
        let req = self
            .client
            .upload_part()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .part_number(part_number)
            .content_length(content_length as i64)
            .presigned(self.presigning()?)
            .await
            .context("presign UploadPart")?;
        Ok(req.uri().to_owned())
    }

    pub async fn presign_put(&self, key: &str, content_length: u64) -> anyhow::Result<String> {
        let req = self
            .client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_length(content_length as i64)
            .presigned(self.presigning()?)
            .await
            .context("presign PutObject")?;
        Ok(req.uri().to_owned())
    }

    pub async fn presign_get(&self, key: &str) -> anyhow::Result<String> {
        let req = self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .presigned(self.presigning()?)
            .await
            .context("presign GetObject")?;
        Ok(req.uri().to_owned())
    }

    /// Abort a multipart upload and report failure. Aborting an upload
    /// that no longer exists is an error (`NoSuchUpload`), which is what
    /// the storage job wants: it then knows it freed nothing.
    pub async fn try_abort_multipart(&self, key: &str, upload_id: &str) -> anyhow::Result<()> {
        self.client
            .abort_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("AbortMultipartUpload {key}")))?;
        Ok(())
    }

    /// Bytes held by the parts of a multipart upload (first page of the
    /// part list: up to 1000 parts, which is every part this server ever
    /// hands out). `None` if the upload does not exist.
    pub async fn multipart_bytes(&self, key: &str, upload_id: &str) -> anyhow::Result<Option<u64>> {
        match self
            .client
            .list_parts()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .send()
            .await
        {
            Ok(out) => Ok(Some(
                out.parts()
                    .iter()
                    .map(|p| p.size().unwrap_or(0).max(0) as u64)
                    .sum(),
            )),
            Err(e) if e.code() == Some("NoSuchUpload") => Ok(None),
            Err(e) => Err(sdk_error(e, format!("ListParts {key}"))),
        }
    }

    /// One page of the objects under `prefix`, in key order. `token` is
    /// the continuation token of the previous page. Returns the page and
    /// the token of the next one, if there is one.
    pub async fn list_objects(
        &self,
        prefix: &str,
        token: Option<String>,
    ) -> anyhow::Result<(Vec<ListedObject>, Option<String>)> {
        let out = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .set_continuation_token(token)
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("ListObjectsV2 {prefix}")))?;
        let objects = out
            .contents()
            .iter()
            .filter_map(|o| {
                Some(ListedObject {
                    key: o.key()?.to_owned(),
                    size: o.size().unwrap_or(0).max(0) as u64,
                    last_modified: o.last_modified().and_then(to_chrono),
                })
            })
            .collect();
        let next = match (out.is_truncated(), out.next_continuation_token()) {
            (Some(true), Some(t)) => Some(t.to_owned()),
            // More to come and no way to ask for it: the caller must not
            // take this page for the end of the listing.
            (Some(true), None) => {
                anyhow::bail!("ListObjectsV2 {prefix}: truncated page without a continuation token")
            }
            _ => None,
        };
        Ok((objects, next))
    }

    /// One page of the multipart uploads in progress under `prefix`.
    /// `marker` is what the previous page returned.
    pub async fn list_multipart_uploads(
        &self,
        prefix: &str,
        marker: Option<(String, String)>,
    ) -> anyhow::Result<(Vec<ListedUpload>, Option<(String, String)>)> {
        let (key_marker, id_marker) = marker.unzip();
        let out = self
            .client
            .list_multipart_uploads()
            .bucket(&self.bucket)
            .prefix(prefix)
            .set_key_marker(key_marker)
            .set_upload_id_marker(id_marker)
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("ListMultipartUploads {prefix}")))?;
        let uploads = out
            .uploads()
            .iter()
            .filter_map(|u| {
                Some(ListedUpload {
                    key: u.key()?.to_owned(),
                    upload_id: u.upload_id()?.to_owned(),
                    initiated: u.initiated().and_then(to_chrono),
                })
            })
            .collect();
        let next = match (
            out.is_truncated(),
            out.next_key_marker(),
            out.next_upload_id_marker(),
        ) {
            (Some(true), Some(k), Some(u)) => Some((k.to_owned(), u.to_owned())),
            (Some(true), _, _) => {
                anyhow::bail!("ListMultipartUploads {prefix}: truncated page without next markers")
            }
            _ => None,
        };
        Ok((uploads, next))
    }

    /// Size and modification time of an object, or `None` if it does not
    /// exist.
    pub async fn head(&self, key: &str) -> anyhow::Result<Option<ListedObject>> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(out) => Ok(Some(ListedObject {
                key: key.to_owned(),
                size: out.content_length.unwrap_or(0).max(0) as u64,
                last_modified: out.last_modified().and_then(to_chrono),
            })),
            Err(e) => {
                let not_found = e
                    .as_service_error()
                    .map(|s| s.is_not_found())
                    .unwrap_or(false)
                    || e.raw_response().map(|r| r.status().as_u16()) == Some(404);
                if not_found {
                    Ok(None)
                } else {
                    Err(sdk_error(e, format!("HeadObject {key}")))
                }
            }
        }
    }

    /// `parts` must already be sorted by part number.
    pub async fn complete_multipart(
        &self,
        key: &str,
        upload_id: &str,
        parts: &[(i32, String)],
    ) -> Result<(), CompleteError> {
        let completed = CompletedMultipartUpload::builder()
            .set_parts(Some(
                parts
                    .iter()
                    .map(|(n, etag)| CompletedPart::builder().part_number(*n).e_tag(etag).build())
                    .collect(),
            ))
            .build();
        match self
            .client
            .complete_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .upload_id(upload_id)
            .multipart_upload(completed)
            .send()
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => match e.code() {
                Some("NoSuchUpload") => Err(CompleteError::Expired),
                Some(code @ ("InvalidPart" | "InvalidPartOrder" | "EntityTooSmall")) => Err(
                    CompleteError::InvalidParts(format!("{code}: {}", e.message().unwrap_or(""))),
                ),
                _ => Err(CompleteError::Other(sdk_error(
                    e,
                    format!("CompleteMultipartUpload {key}"),
                ))),
            },
        }
    }

    /// Object size, or `None` if it does not exist.
    pub async fn head_size(&self, key: &str) -> anyhow::Result<Option<u64>> {
        match self
            .client
            .head_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(out) => Ok(Some(out.content_length.unwrap_or(0).max(0) as u64)),
            Err(e) => {
                let not_found = e
                    .as_service_error()
                    .map(|s| s.is_not_found())
                    .unwrap_or(false)
                    || e.raw_response().map(|r| r.status().as_u16()) == Some(404);
                if not_found {
                    Ok(None)
                } else {
                    Err(sdk_error(e, format!("HeadObject {key}")))
                }
            }
        }
    }

    /// Server-side copy within the bucket (single call: up to 5 GiB).
    pub async fn copy(&self, src: &str, dst: &str) -> anyhow::Result<()> {
        self.client
            .copy_object()
            .bucket(&self.bucket)
            .key(dst)
            // Keys are built from UUIDs and digits only: no escaping needed.
            .copy_source(format!("{}/{src}", self.bucket))
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("CopyObject {src} -> {dst}")))?;
        Ok(())
    }

    pub async fn delete(&self, key: &str) {
        if let Err(e) = self
            .client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            tracing::warn!(key, error = %e, "DeleteObject failed (ignored)");
        }
    }

    /// Delete an object and report failure. Deleting a key that does not
    /// exist succeeds.
    pub async fn try_delete(&self, key: &str) -> anyhow::Result<()> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("DeleteObject {key}")))?;
        Ok(())
    }

    /// Whether the bucket answers. For the readiness probe.
    pub async fn reachable(&self) -> anyhow::Result<()> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .map_err(|e| sdk_error(e, "HeadBucket".to_owned()))?;
        Ok(())
    }

    /// Whether any object exists under `prefix`.
    pub async fn any_under(&self, prefix: &str) -> anyhow::Result<bool> {
        let out = self
            .client
            .list_objects_v2()
            .bucket(&self.bucket)
            .prefix(prefix)
            .max_keys(1)
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("ListObjectsV2 {prefix}")))?;
        Ok(!out.contents().is_empty())
    }

    /// A small object, whole, or `None` if it does not exist.
    pub async fn get_bytes(&self, key: &str) -> anyhow::Result<Option<Vec<u8>>> {
        let Some(body) = self.get_stream(key).await? else {
            return Ok(None);
        };
        let bytes = body
            .collect()
            .await
            .with_context(|| format!("GetObject {key}: body"))?;
        Ok(Some(bytes.into_bytes().to_vec()))
    }

    /// Write a small object.
    pub async fn put_bytes(
        &self,
        key: &str,
        content_type: &str,
        bytes: Vec<u8>,
    ) -> anyhow::Result<()> {
        self.client
            .put_object()
            .bucket(&self.bucket)
            .key(key)
            .content_type(content_type)
            .body(ByteStream::from(bytes))
            .send()
            .await
            .map_err(|e| sdk_error(e, format!("PutObject {key}")))?;
        Ok(())
    }

    /// Object body as a stream, or `None` if it does not exist.
    pub async fn get_stream(&self, key: &str) -> anyhow::Result<Option<ByteStream>> {
        match self
            .client
            .get_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await
        {
            Ok(out) => Ok(Some(out.body)),
            Err(e) if e.code() == Some("NoSuchKey") => Ok(None),
            Err(e) => Err(sdk_error(e, format!("GetObject {key}"))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_round_trip_through_the_parser() {
        let sid = SessionId(uuid::Uuid::new_v4());
        for index in [0, 7, 999_999] {
            let p = parse_key(&segment_key(sid, index)).unwrap();
            assert_eq!((p.session, p.index, p.kind), (sid, index, FileKind::Video));
            assert_eq!(p.tag, None);
            let p = parse_key(&events_key(sid, index)).unwrap();
            assert_eq!((p.index, p.kind), (index, FileKind::Events));
            let p = parse_key(&verified_segment_key(sid, index, "upload-1")).unwrap();
            assert_eq!((p.index, p.kind), (index, FileKind::Video));
            assert_eq!(p.tag.as_deref(), Some(upload_tag("upload-1").as_str()));
            let p = parse_key(&verified_events_key(sid, index, "upload-1")).unwrap();
            assert_eq!((p.index, p.kind), (index, FileKind::Events));
        }
    }

    #[test]
    fn foreign_keys_do_not_parse() {
        let sid = uuid::Uuid::new_v4();
        let upper = sid.to_string().to_uppercase();
        for key in [
            String::new(),
            "uploads/".to_owned(),
            format!("uploads/{sid}"),
            format!("uploads/{sid}/"),
            format!("uploads/{sid}/seg_1.mp4"),
            format!("uploads/{sid}/seg_0000001.mp4"),
            format!("uploads/{sid}/seg_000001.mp4.bak"),
            format!("uploads/{sid}/seg_000001.mov"),
            format!("uploads/{sid}/sub/seg_000001.mp4"),
            format!("uploads/{upper}/seg_000001.mp4"),
            "uploads/not-a-uuid/seg_000001.mp4".to_owned(),
            format!("verified/{sid}/seg_000001.mp4"),
            format!("verified/{sid}/XYZ/seg_000001.mp4"),
            format!("verified/{sid}/0123456789ABCDEF/seg_000001.mp4"),
            format!("verified/{sid}/0123456789abcdef/x/seg_000001.mp4"),
            format!("backups/{sid}/seg_000001.mp4"),
            format!("/uploads/{sid}/seg_000001.mp4"),
        ] {
            assert_eq!(parse_key(&key), None, "{key}");
        }
    }
}
