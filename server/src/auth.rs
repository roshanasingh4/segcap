//! Bearer-token authentication.
//!
//! Four kinds of token:
//! - the enrollment key (`SEGCAP_ENROLL_KEY`), only for `POST /v1/devices`;
//! - device tokens, issued at enrollment and stored only as SHA-256 hashes;
//! - the viewer token (`SEGCAP_VIEWER_TOKEN`), read-only routes;
//! - the admin token (`SEGCAP_ADMIN_TOKEN`, optional), the routes under
//!   `/v1/admin`: remote configuration and the kill switch, ledger
//!   adjustments and deletion. It opens nothing else: an admin reads
//!   with the viewer token like everybody.
//!
//! Device tokens are write-scoped: a device writes only to sessions it
//! created and reads only the status of its own segments.
//!
//! Static secrets are compared in constant time on their SHA-256 digests
//! (so the comparison does not even leak the length). Device tokens are
//! looked up by hash: the database only ever sees a digest of 256 bits of
//! randomness, so index timing reveals nothing useful about the token.

use crate::error::ApiError;
use crate::AppState;
use axum::extract::FromRequestParts;
use axum::http::request::Parts;
use base64::Engine;
use rand::RngCore;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use uuid::Uuid;

const TOKEN_PREFIX: &str = "sct_";
/// Length of a device token: the prefix plus 32 bytes in unpadded base64.
const TOKEN_LEN: usize = TOKEN_PREFIX.len() + 43;

/// Whether `token` has the shape of a device token. Not a secret check:
/// it only keeps anything else from costing a database query.
fn looks_like_device_token(token: &str) -> bool {
    token.len() == TOKEN_LEN && token.starts_with(TOKEN_PREFIX)
}

/// A fresh device token: prefix + 32 random bytes, base64url.
pub fn generate_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    format!(
        "{TOKEN_PREFIX}{}",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
    )
}

pub fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

/// Constant-time equality of two secrets of arbitrary length.
pub fn secret_eq(presented: &str, expected: &str) -> bool {
    hash_token(presented).ct_eq(&hash_token(expected)).into()
}

pub fn bearer(parts: &Parts) -> Option<&str> {
    let v = parts.headers.get(axum::http::header::AUTHORIZATION)?;
    let v = v.to_str().ok()?;
    let (scheme, token) = v.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    (!token.is_empty()).then_some(token)
}

/// Request authenticated with the enrollment key.
pub struct EnrollAuth;

impl FromRequestParts<AppState> for EnrollAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        match bearer(parts) {
            Some(t) if secret_eq(t, &state.config.enroll_key) => Ok(Self),
            _ => Err(ApiError::unauthorized()),
        }
    }
}

/// Request authenticated with a device token.
#[derive(Debug, Clone, Copy)]
pub struct DeviceAuth {
    pub device_id: Uuid,
}

async fn device_from_token(token: &str, state: &AppState) -> Result<Option<Uuid>, ApiError> {
    if !looks_like_device_token(token) {
        return Ok(None);
    }
    // One round trip: resolve the token and touch last_seen_at (at most every
    // 30 s, to avoid a write per request).
    let id = sqlx::query_scalar(
        "WITH d AS (SELECT id, last_seen_at FROM devices WHERE token_hash = $1),
              touch AS (
                UPDATE devices SET last_seen_at = now()
                 WHERE id IN (SELECT id FROM d
                               WHERE last_seen_at IS NULL
                                  OR last_seen_at < now() - interval '30 seconds'))
         SELECT id FROM d",
    )
    .bind(hash_token(token).as_slice())
    .fetch_optional(&state.db)
    .await?;
    Ok(id)
}

impl FromRequestParts<AppState> for DeviceAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let token = bearer(parts).ok_or_else(ApiError::unauthorized)?;
        match device_from_token(token, state).await? {
            Some(device_id) => Ok(Self { device_id }),
            None => Err(ApiError::unauthorized()),
        }
    }
}

/// Request authenticated with the viewer token (read routes).
pub struct ViewerAuth;

impl FromRequestParts<AppState> for ViewerAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        match bearer(parts) {
            Some(t) if secret_eq(t, &state.config.viewer_token) => Ok(Self),
            _ => Err(ApiError::unauthorized()),
        }
    }
}

/// Request authenticated with the admin token. Without
/// `SEGCAP_ADMIN_TOKEN` on the server every admin request is refused
/// (`403`), whatever it carries.
pub struct AdminAuth;

impl FromRequestParts<AppState> for AdminAuth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let Some(expected) = &state.config.admin_token else {
            return Err(ApiError::forbidden(
                "admin routes are disabled: SEGCAP_ADMIN_TOKEN is not set on the server",
            ));
        };
        match bearer(parts) {
            Some(t) if secret_eq(t, expected) => Ok(Self),
            _ => Err(ApiError::unauthorized()),
        }
    }
}

/// Viewer token or a device token. Only the segment status route accepts
/// either; the handler must check that a device owns the session.
#[derive(Debug, Clone, Copy)]
pub enum ViewerOrDevice {
    Viewer,
    Device(Uuid),
}

impl FromRequestParts<AppState> for ViewerOrDevice {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        let token = bearer(parts).ok_or_else(ApiError::unauthorized)?;
        if secret_eq(token, &state.config.viewer_token) {
            return Ok(Self::Viewer);
        }
        match device_from_token(token, state).await? {
            Some(id) => Ok(Self::Device(id)),
            None => Err(ApiError::unauthorized()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_unique_and_prefixed() {
        let a = generate_token();
        let b = generate_token();
        assert_ne!(a, b);
        assert!(a.starts_with(TOKEN_PREFIX));
        assert_eq!(a.len(), TOKEN_LEN);
    }

    #[test]
    fn token_shape() {
        assert!(looks_like_device_token(&generate_token()));
        let t = generate_token();
        assert!(!looks_like_device_token(&t[..t.len() - 1]));
        assert!(!looks_like_device_token(&format!("{t}x")));
        assert!(!looks_like_device_token(&t.replacen("sct_", "xct_", 1)));
        assert!(!looks_like_device_token(""));
        assert!(!looks_like_device_token("viewer-token"));
    }

    #[test]
    fn secret_eq_works() {
        assert!(secret_eq("abc", "abc"));
        assert!(!secret_eq("abc", "abd"));
        assert!(!secret_eq("abc", "abcd"));
        assert!(!secret_eq("", "abc"));
    }

    #[test]
    fn parses_bearer() {
        let req = axum::http::Request::builder()
            .header("authorization", "Bearer  tok123 ")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(bearer(&parts), Some("tok123"));

        let req = axum::http::Request::builder()
            .header("authorization", "Basic abc")
            .body(())
            .unwrap();
        let (parts, _) = req.into_parts();
        assert_eq!(bearer(&parts), None);
    }
}
