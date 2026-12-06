//! API errors: every non-2xx response is `{"error": "<code>", "message": "..."}`.

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    Unauthorized,
    Forbidden,
    NotFound,
    Conflict,
    /// The resource existed and was removed for good: a segment's file
    /// after its retention window (410).
    Gone,
    Invalid,
    UploadExpired,
    ChecksumMismatch,
    /// Not in the original contract list; only `POST /v1/devices` returns it (429).
    RateLimited,
    /// A size cap or per-device quota was hit (413 for sizes, 429 for quotas).
    LimitExceeded,
    /// Overloaded or too slow: the concurrency cap or request deadline (503).
    Unavailable,
    /// The kill switch is on for this device, or for all devices (403).
    DeviceDisabled,
    /// The device's remote configuration does not allow capture: no new
    /// session is registered (403).
    CaptureNotAllowed,
    /// The device's remote configuration does not allow uploads (403).
    UploadNotAllowed,
    /// The client reported a version below the configured minimum (403).
    ClientTooOld,
    /// The session was deleted by an administrator; nothing more is
    /// accepted for it (403).
    SessionDeleted,
    Internal,
}

impl ErrorCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::Forbidden => "forbidden",
            Self::NotFound => "not_found",
            Self::Conflict => "conflict",
            Self::Gone => "gone",
            Self::Invalid => "invalid",
            Self::UploadExpired => "upload_expired",
            Self::ChecksumMismatch => "checksum_mismatch",
            Self::RateLimited => "rate_limited",
            Self::LimitExceeded => "limit_exceeded",
            Self::Unavailable => "unavailable",
            Self::DeviceDisabled => "device_disabled",
            Self::CaptureNotAllowed => "capture_not_allowed",
            Self::UploadNotAllowed => "upload_not_allowed",
            Self::ClientTooOld => "client_too_old",
            Self::SessionDeleted => "session_deleted",
            Self::Internal => "internal",
        }
    }

    fn default_status(self) -> StatusCode {
        match self {
            Self::Unauthorized => StatusCode::UNAUTHORIZED,
            // Refusals a recorder must show are all 403: every client,
            // old or new, stops sending for the session and keeps its
            // files; a new one reads the code for the reason.
            Self::Forbidden
            | Self::DeviceDisabled
            | Self::CaptureNotAllowed
            | Self::UploadNotAllowed
            | Self::ClientTooOld
            | Self::SessionDeleted => StatusCode::FORBIDDEN,
            Self::NotFound | Self::UploadExpired => StatusCode::NOT_FOUND,
            Self::Conflict | Self::ChecksumMismatch => StatusCode::CONFLICT,
            Self::Gone => StatusCode::GONE,
            Self::Invalid => StatusCode::BAD_REQUEST,
            Self::RateLimited => StatusCode::TOO_MANY_REQUESTS,
            Self::LimitExceeded => StatusCode::PAYLOAD_TOO_LARGE,
            Self::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::Internal => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }
}

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: ErrorCode,
    pub message: String,
    /// Seconds for a `Retry-After` header, if the caller should come
    /// back later.
    pub retry_after: Option<u32>,
}

/// `Retry-After` of the answer to a request that found no free database
/// connection in time.
pub const POOL_RETRY_AFTER_SECS: u32 = 2;

/// `Retry-After` of the answer to a request that could not reach object
/// storage, or that storage answered with "unavailable".
pub const STORAGE_RETRY_AFTER_SECS: u32 = 5;

pub type ApiResult<T> = Result<T, ApiError>;

impl ApiError {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            status: code.default_status(),
            code,
            message: message.into(),
            retry_after: None,
        }
    }
    pub fn unauthorized() -> Self {
        Self::new(ErrorCode::Unauthorized, "missing or invalid bearer token")
    }
    pub fn forbidden(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::Forbidden, msg)
    }
    pub fn too_many_requests() -> Self {
        Self::new(
            ErrorCode::RateLimited,
            "too many enrollment attempts; retry later",
        )
    }
    pub fn not_found(what: impl Into<String>) -> Self {
        Self::new(ErrorCode::NotFound, what)
    }
    pub fn gone(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::Gone, msg)
    }
    pub fn conflict(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::Conflict, msg)
    }
    pub fn invalid(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::Invalid, msg)
    }
    pub fn upload_expired(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::UploadExpired, msg)
    }
    /// A size cap (413).
    pub fn too_large(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::LimitExceeded, msg)
    }
    /// A count quota (429).
    pub fn quota(msg: impl Into<String>) -> Self {
        Self {
            status: StatusCode::TOO_MANY_REQUESTS,
            ..Self::new(ErrorCode::LimitExceeded, msg)
        }
    }
    pub fn session_deleted() -> Self {
        Self::new(
            ErrorCode::SessionDeleted,
            "this session was deleted on the server; nothing more is accepted for it",
        )
    }
    pub fn unavailable(msg: impl Into<String>) -> Self {
        Self::new(ErrorCode::Unavailable, msg)
    }
    pub fn internal(err: impl std::fmt::Display) -> Self {
        // Details go to the log, never to the client.
        tracing::error!(error = %err, "internal error");
        Self::new(ErrorCode::Internal, "internal server error")
    }
}

#[derive(Serialize)]
struct ErrorBody<'a> {
    error: &'a str,
    message: &'a str,
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorBody {
            error: self.code.as_str(),
            message: &self.message,
        };
        let mut response = (self.status, Json(body)).into_response();
        if let Some(secs) = self.retry_after {
            response
                .headers_mut()
                .insert(axum::http::header::RETRY_AFTER, secs.into());
        }
        response
    }
}

/// What the `sessions_refuse_deleted` trigger raises.
pub const SESSION_DELETED_SQLSTATE: &str = "SC410";

impl From<sqlx::Error> for ApiError {
    fn from(e: sqlx::Error) -> Self {
        match e {
            // Every connection is in use and none came free in time: the
            // server is overloaded, not broken. `503` with `Retry-After`
            // tells clients (and long polls in particular, which come
            // back by themselves) to wait instead of failing.
            sqlx::Error::PoolTimedOut => {
                tracing::warn!("no database connection in time; answering 503");
                Self {
                    retry_after: Some(POOL_RETRY_AFTER_SECS),
                    ..Self::unavailable("the database is busy; retry later")
                }
            }
            // The session's id carries a tombstone (the insert trigger of
            // migration 0010), or its row went away under a request that
            // was writing to it: only a deletion removes sessions.
            sqlx::Error::Database(d)
                if d.code().as_deref() == Some(SESSION_DELETED_SQLSTATE)
                    || (d.code().as_deref() == Some("23503")
                        && matches!(d.table(), Some("segments" | "session_events"))) =>
            {
                Self::session_deleted()
            }
            e => Self::internal(format_args!("database: {e}")),
        }
    }
}

impl From<anyhow::Error> for ApiError {
    fn from(e: anyhow::Error) -> Self {
        // Storage could not be reached or said it is unavailable: like a
        // busy database, that is trouble to wait out, not a bug.
        if e.downcast_ref::<crate::storage::StorageUnavailable>()
            .is_some()
        {
            tracing::warn!(error = %format_args!("{e:#}"), "storage unavailable; answering 503");
            return Self {
                retry_after: Some(STORAGE_RETRY_AFTER_SECS),
                ..Self::unavailable("object storage is unavailable; retry later")
            };
        }
        Self::internal(format_args!("{e:#}"))
    }
}

impl From<axum::extract::rejection::JsonRejection> for ApiError {
    fn from(e: axum::extract::rejection::JsonRejection) -> Self {
        if e.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Self::too_large("request body is too large")
        } else {
            Self::invalid(e.body_text())
        }
    }
}

impl From<axum::extract::rejection::PathRejection> for ApiError {
    fn from(e: axum::extract::rejection::PathRejection) -> Self {
        Self::invalid(e.body_text())
    }
}

impl From<axum::extract::rejection::QueryRejection> for ApiError {
    fn from(e: axum::extract::rejection::QueryRejection) -> Self {
        Self::invalid(e.body_text())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pool_timeout_is_503_with_retry_after_not_500() {
        let e = ApiError::from(sqlx::Error::PoolTimedOut);
        assert_eq!(e.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(e.code, ErrorCode::Unavailable);
        let response = e.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            response.headers()[axum::http::header::RETRY_AFTER],
            POOL_RETRY_AFTER_SECS.to_string().as_str()
        );
        let other = ApiError::from(sqlx::Error::RowNotFound);
        assert_eq!(other.status, StatusCode::INTERNAL_SERVER_ERROR);
        assert!(other.retry_after.is_none());
        assert!(!ApiError::invalid("x")
            .into_response()
            .headers()
            .contains_key(axum::http::header::RETRY_AFTER));
    }
}
