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
use aws_sdk_s3::config::{
    BehaviorVersion, Credentials, Region, RequestChecksumCalculation, ResponseChecksumValidation,
};
use aws_sdk_s3::error::ProvideErrorMetadata;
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

/// Key component naming one upload attempt. Upload ids are chosen by the
/// storage service and may hold any characters, so a digest is used.
fn upload_tag(upload_id: &str) -> String {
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
            .with_context(|| format!("CreateMultipartUpload {key}"))?;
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
            Err(e) => Err(anyhow::Error::new(e).context(format!("ListParts {key}"))),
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
                _ => Err(CompleteError::Other(
                    anyhow::Error::new(e).context(format!("CompleteMultipartUpload {key}")),
                )),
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
                    Err(anyhow::Error::new(e).context(format!("HeadObject {key}")))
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
            .with_context(|| format!("CopyObject {src} -> {dst}"))?;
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
            .with_context(|| format!("DeleteObject {key}"))?;
        Ok(())
    }

    /// Whether the bucket answers. For the readiness probe.
    pub async fn reachable(&self) -> anyhow::Result<()> {
        self.client
            .head_bucket()
            .bucket(&self.bucket)
            .send()
            .await
            .context("HeadBucket")?;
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
            Err(e) => Err(anyhow::Error::new(e).context(format!("GetObject {key}"))),
        }
    }
}
