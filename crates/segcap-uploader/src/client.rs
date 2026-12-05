//! Typed client for the segcap HTTP API (`docs/api.md`) and for presigned
//! storage URLs.

use segcap_core::model::{SegmentIndex, SegmentInfo, SessionId, SessionMeta, SessionState};
use serde::{Deserialize, Serialize};
use std::sync::Once;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The segcap server answered with an error body.
    #[error("server returned {status}: {code}: {message}")]
    Server {
        status: u16,
        code: String,
        message: String,
    },
    /// Object storage rejected a presigned request.
    #[error("storage returned {status}: {body}")]
    Storage { status: u16, body: String },
    #[error("network error: {0}")]
    Transport(#[from] reqwest::Error),
    #[error("unexpected response: {0}")]
    Protocol(String),
}

impl ApiError {
    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Server { code, .. } => Some(code),
            _ => None,
        }
    }

    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Server { status, .. } | Self::Storage { status, .. } => Some(*status),
            Self::Transport(e) => e.status().map(|s| s.as_u16()),
            Self::Protocol(_) => None,
        }
    }

    /// Worth retrying as-is: network trouble, timeouts, 5xx, 429, 408.
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) => true,
            Self::Server { status, .. } | Self::Storage { status, .. } => {
                *status >= 500 || *status == 429 || *status == 408
            }
            Self::Protocol(_) => false,
        }
    }

    /// A presigned URL that storage refuses (403) has most likely expired:
    /// ask the server for fresh ones.
    pub fn is_expired_url(&self) -> bool {
        matches!(self, Self::Storage { status: 403, .. })
    }
}

pub type ApiResult<T> = Result<T, ApiError>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PartUrl {
    pub part_number: u32,
    pub url: String,
    pub offset: u64,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StartUpload {
    pub upload_id: String,
    pub video_parts: Vec<PartUrl>,
    pub events_url: String,
    pub already_uploaded: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SegmentStatus {
    pub index: SegmentIndex,
    pub state: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Heartbeat {
    pub session_id: Option<SessionId>,
    pub backlog_segments: u64,
    pub backlog_bytes: u64,
    pub cpu_percent: Option<f64>,
    pub gpu_percent: Option<f64>,
    pub encoder: Option<String>,
    pub app_version: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Enrollment {
    pub device_id: String,
    pub token: String,
}

#[derive(Deserialize)]
struct ErrorBody {
    error: String,
    message: String,
}

static RUSTLS_PROVIDER: Once = Once::new();

/// HTTP client used for everything. rustls with the `ring` provider, so
/// Windows builds need neither OpenSSL nor cmake/NASM. Installs `ring` as
/// the process-wide rustls provider if none is installed yet.
pub fn http_client() -> reqwest::Client {
    RUSTLS_PROVIDER.call_once(|| {
        // rustls deprecates the ring provider because it lacks post-quantum
        // key exchange. ring is still maintained and builds on Windows with
        // only the MSVC toolchain, whereas aws-lc-rs also needs NASM/cmake;
        // revisit when PQ key exchange matters for this traffic.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    });
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        // Per read, not per request: a large part on a slow link may take
        // minutes, but a stalled connection is detected quickly.
        .read_timeout(Duration::from_secs(60))
        .user_agent(concat!("segcap-uploader/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("build HTTP client")
}

/// Timeout for small JSON API calls.
const API_TIMEOUT: Duration = Duration::from_secs(30);

async fn server_error(resp: reqwest::Response) -> ApiError {
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    match serde_json::from_str::<ErrorBody>(&text) {
        Ok(b) => ApiError::Server {
            status,
            code: b.error,
            message: b.message,
        },
        Err(_) => ApiError::Server {
            status,
            code: "http".into(),
            message: text.chars().take(500).collect(),
        },
    }
}

/// Register a new device with the enrollment key. Store the returned token
/// in the client config; the enrollment key itself is not needed again.
pub async fn enroll(
    server_url: &str,
    enroll_key: &str,
    name: &str,
    os_version: &str,
) -> ApiResult<Enrollment> {
    let resp = http_client()
        .post(format!("{}/v1/devices", server_url.trim_end_matches('/')))
        .bearer_auth(enroll_key)
        .timeout(API_TIMEOUT)
        .json(&serde_json::json!({"name": name, "os_version": os_version}))
        .send()
        .await?;
    if resp.status().as_u16() != 201 {
        return Err(server_error(resp).await);
    }
    Ok(resp.json().await?)
}

#[derive(Clone)]
pub struct ApiClient {
    http: reqwest::Client,
    base: String,
    token: String,
}

impl std::fmt::Debug for ApiClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ApiClient")
            .field("base", &self.base)
            .finish_non_exhaustive()
    }
}

impl ApiClient {
    pub fn new(server_url: &str, device_token: &str) -> Self {
        Self {
            http: http_client(),
            base: server_url.trim_end_matches('/').to_owned(),
            token: device_token.to_owned(),
        }
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(API_TIMEOUT)
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> ApiResult<reqwest::Response> {
        let resp = rb.send().await?;
        if resp.status().is_success() {
            Ok(resp)
        } else {
            Err(server_error(resp).await)
        }
    }

    /// `PUT /v1/sessions/{id}`. Returns whether the server created it.
    pub async fn register_session(&self, meta: &SessionMeta) -> ApiResult<bool> {
        #[derive(Deserialize)]
        struct R {
            created: bool,
        }
        let path = format!("/v1/sessions/{}", meta.session_id);
        let r: R = self
            .send(self.req(reqwest::Method::PUT, &path).json(meta))
            .await?
            .json()
            .await?;
        Ok(r.created)
    }

    pub async fn set_session_state(&self, id: SessionId, state: SessionState) -> ApiResult<()> {
        let path = format!("/v1/sessions/{id}/state");
        self.send(
            self.req(reqwest::Method::POST, &path)
                .json(&serde_json::json!({"state": state})),
        )
        .await?;
        Ok(())
    }

    pub async fn post_event(
        &self,
        id: SessionId,
        kind: &str,
        detail: &serde_json::Value,
        client_event_id: i64,
    ) -> ApiResult<()> {
        let path = format!("/v1/sessions/{id}/events");
        self.send(
            self.req(reqwest::Method::POST, &path)
                .json(&serde_json::json!({
                    "kind": kind,
                    "detail": detail,
                    "client_event_id": client_event_id,
                })),
        )
        .await?;
        Ok(())
    }

    pub async fn start_upload(
        &self,
        info: &SegmentInfo,
        events_size_bytes: u64,
        events_sha256: &str,
        part_size: u64,
    ) -> ApiResult<StartUpload> {
        let path = format!(
            "/v1/sessions/{}/segments/{}/uploads",
            info.session_id, info.index
        );
        Ok(self
            .send(
                self.req(reqwest::Method::POST, &path)
                    .json(&serde_json::json!({
                        "info": info,
                        "events_size_bytes": events_size_bytes,
                        "events_sha256": events_sha256,
                        "part_size": part_size,
                    })),
            )
            .await?
            .json()
            .await?)
    }

    /// `parts`: (part_number, etag). Returns the server's segment state.
    pub async fn complete_upload(
        &self,
        id: SessionId,
        index: SegmentIndex,
        upload_id: &str,
        parts: &[(u32, String)],
    ) -> ApiResult<String> {
        #[derive(Deserialize)]
        struct R {
            state: String,
        }
        let path = format!("/v1/sessions/{id}/segments/{index}/complete");
        let parts: Vec<_> = parts
            .iter()
            .map(|(n, e)| serde_json::json!({"part_number": n, "etag": e}))
            .collect();
        let r: R = self
            .send(
                self.req(reqwest::Method::POST, &path)
                    .json(&serde_json::json!({
                        "upload_id": upload_id,
                        "parts": parts,
                    })),
            )
            .await?
            .json()
            .await?;
        Ok(r.state)
    }

    pub async fn segment_status(
        &self,
        id: SessionId,
        index: SegmentIndex,
    ) -> ApiResult<SegmentStatus> {
        let path = format!("/v1/sessions/{id}/segments/{index}");
        Ok(self
            .send(self.req(reqwest::Method::GET, &path))
            .await?
            .json()
            .await?)
    }

    pub async fn heartbeat(&self, hb: &Heartbeat) -> ApiResult<()> {
        self.send(self.req(reqwest::Method::POST, "/v1/heartbeat").json(hb))
            .await?;
        Ok(())
    }

    /// PUT a body to a presigned URL; returns the ETag (quotes included,
    /// as storage sent it).
    pub async fn put_presigned(
        &self,
        url: &str,
        body: reqwest::Body,
        len: u64,
    ) -> ApiResult<String> {
        // Presigned PUTs must not use chunked transfer encoding: S3 and R2
        // require Content-Length.
        let resp = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(body)
            .send()
            .await?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiError::Storage {
                status: status.as_u16(),
                body: body.chars().take(500).collect(),
            });
        }
        Ok(resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification() {
        let s = |status| ApiError::Server {
            status,
            code: "x".into(),
            message: String::new(),
        };
        assert!(s(503).is_transient());
        assert!(s(429).is_transient());
        assert!(!s(409).is_transient());
        assert!(!s(404).is_transient());
        let st = ApiError::Storage {
            status: 403,
            body: String::new(),
        };
        assert!(st.is_expired_url());
        assert!(!st.is_transient());
        assert_eq!(s(404).code(), Some("x"));
    }
}
