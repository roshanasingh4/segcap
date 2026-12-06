//! Typed client for the segcap HTTP API (`docs/api.md`) and for presigned
//! storage URLs.

use crate::auth::{Admit, AuthWatch, DEFAULT_CONFIRM_DELAY};
use bytes::Bytes;
use futures_util::Stream;
use segcap_core::model::{SegmentIndex, SegmentInfo, SessionId, SessionMeta, SessionState};
use serde::{Deserialize, Serialize};
use std::pin::Pin;
use std::sync::{Arc, Mutex, Once};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    /// The segcap server answered with an error body.
    #[error("server returned {status}: {code}: {message}")]
    Server {
        status: u16,
        code: String,
        message: String,
    },
    /// Object storage rejected a presigned request. `code` is the S3
    /// error code, when the body had one.
    #[error("storage returned {status}: {code}")]
    Storage { status: u16, code: String },
    /// Network trouble. Never carries the URL: presigned URLs are bearer
    /// credentials and must not reach logs.
    #[error("{}", transport_text(.0))]
    Transport(reqwest::Error),
    /// An upload made no progress for the stall timeout and was abandoned.
    #[error("upload stalled: no progress for {0:?}")]
    Stalled(Duration),
    #[error("unexpected response: {0}")]
    Protocol(String),
}

/// A network failure whose cause the user can do something about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkProblem {
    /// The server's certificate was not accepted. On a network that
    /// inspects HTTPS this is the inspecting proxy's certificate.
    UntrustedCertificate,
    /// The proxy wants a sign-in this client cannot do (NTLM, Kerberos),
    /// or the credentials in the proxy URL are wrong.
    ProxySignIn,
    /// The proxy would not connect to the server.
    ProxyRefused,
}

impl NetworkProblem {
    /// What is the matter and what to do about it.
    pub fn message(self) -> &'static str {
        match self {
            Self::UntrustedCertificate => "The secure connection was refused: the certificate presented for the server is not trusted on this PC. If this network inspects HTTPS traffic, its root certificate has to be installed in the Windows certificate store (Trusted Root Certification Authorities); ask your IT department.",
            Self::ProxySignIn => "The proxy asks for a sign-in. Only a user name and password in the proxy address are supported (HTTPS_PROXY=http://user:password@host:port); Windows sign-in to the proxy (NTLM, Kerberos) is not.",
            Self::ProxyRefused => "The proxy refused to connect to the server. Ask for the server and its storage to be allowed through the proxy.",
        }
    }
}

/// Reads the cause of a network failure from the text of its error
/// chain. The TLS and proxy layers only say it in words.
pub fn diagnose(chain: &str) -> Option<NetworkProblem> {
    let text = chain.to_ascii_lowercase();
    if text.contains("proxy authorization required")
        || text.contains("proxy authentication required")
        || text.contains("407")
    {
        Some(NetworkProblem::ProxySignIn)
    } else if text.contains("unsuccessful tunnel") {
        Some(NetworkProblem::ProxyRefused)
    } else if text.contains("certificate") || text.contains("unknownissuer") {
        Some(NetworkProblem::UntrustedCertificate)
    } else {
        None
    }
}

fn error_chain(e: &(dyn std::error::Error + 'static)) -> String {
    let mut text = e.to_string();
    let mut source = e.source();
    while let Some(cause) = source {
        text.push_str(": ");
        text.push_str(&cause.to_string());
        source = cause.source();
    }
    text
}

fn transport_text(e: &reqwest::Error) -> String {
    match diagnose(&error_chain(e)) {
        Some(problem) => format!("{} (network error: {e})", problem.message()),
        None => format!("network error: {e}"),
    }
}

impl From<reqwest::Error> for ApiError {
    fn from(e: reqwest::Error) -> Self {
        Self::Transport(e.without_url())
    }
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
            Self::Stalled(_) | Self::Protocol(_) => None,
        }
    }

    /// The cause of a network failure, when it is one the user can do
    /// something about (see [`NetworkProblem`]). Such a failure is still
    /// transient: it is retried, and goes away when the cause does.
    pub fn problem(&self) -> Option<NetworkProblem> {
        match self {
            Self::Transport(e) => diagnose(&error_chain(e)),
            _ => None,
        }
    }

    /// Worth retrying as-is: network trouble, stalls, timeouts, 5xx, 408,
    /// and 429 rate limiting (but not a 429 quota, see [`Self::is_permanent`]).
    pub fn is_transient(&self) -> bool {
        match self {
            Self::Transport(_) | Self::Stalled(_) => true,
            Self::Server { status, .. } | Self::Storage { status, .. } => {
                (*status >= 500 || *status == 429 || *status == 408) && !self.is_permanent()
            }
            Self::Protocol(_) => false,
        }
    }

    /// The server will never accept this request as it is: validation
    /// errors, size caps and quotas. Retrying is pointless.
    pub fn is_permanent(&self) -> bool {
        match self {
            Self::Server { status, code, .. } => {
                matches!(*status, 400 | 413 | 422) || code == "limit_exceeded"
            }
            _ => false,
        }
    }

    /// The server does not know the session (never registered there, or
    /// its database was restored from before it was): register it again.
    /// A 404 for anything else (a segment, an unknown route) is not this.
    pub fn is_session_missing(&self) -> bool {
        matches!(self, Self::Server { status: 404, code, message }
            if code == "not_found" && message.contains("session not found"))
    }

    /// The server has no such route: it is older than this client.
    pub fn is_route_missing(&self) -> bool {
        match self {
            Self::Server {
                status: 404,
                code,
                message,
            } => code != "not_found" || message.contains("no such route"),
            Self::Server { status: 405, .. } => true,
            _ => false,
        }
    }

    /// The server does not accept the device token at all: 401. The
    /// device has to be enrolled again (see [`crate::auth`]).
    pub fn is_unauthorized(&self) -> bool {
        matches!(self, Self::Server { status: 401, .. })
    }

    /// The server refuses this device for the session (or altogether):
    /// 401 or 403. Retrying soon is pointless; someone has to fix it.
    pub fn is_refused(&self) -> bool {
        matches!(
            self,
            Self::Server {
                status: 401 | 403,
                ..
            }
        )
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
    /// For `failed`: checksum_mismatch, size_mismatch, malformed or
    /// limit_exceeded.
    #[serde(default)]
    pub error_code: Option<String>,
}

/// What blocks a session's processed watermark.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct BlockedOn {
    pub index: SegmentIndex,
    /// `pending`, `uploaded`, `failed` or `absent`.
    pub state: String,
    #[serde(default)]
    pub error_code: Option<String>,
}

/// `GET /v1/sessions/{id}/watermark`: how far the server has processed a
/// session. Every index below `final_through` is verified or lost there.
///
/// `session_id` and `device_id` are required: an answer that does not
/// say which session it is about is not trusted with anything (see
/// [`SessionWatermark::is_for`]).
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SessionWatermark {
    /// The session this answer is about.
    pub session_id: SessionId,
    /// The device that owns it on the server.
    pub device_id: String,
    pub final_through: u32,
    pub lost_in_prefix: u32,
    /// Segments the session produced, once it ended and said so.
    #[serde(default)]
    pub segment_count: Option<u32>,
    #[serde(default)]
    pub complete: bool,
    #[serde(default)]
    pub blocked_on: Option<BlockedOn>,
    /// The response's `ETag`: names this version of the view.
    #[serde(skip)]
    pub etag: Option<String>,
}

/// Whether an answer naming `session` and `device` is about the session
/// that was asked for, and about `expected_device` when that is known.
/// Device ids are UUIDs: compared without regard to case.
fn answer_is_for(
    asked: SessionId,
    expected_device: Option<&str>,
    session: SessionId,
    device: &str,
) -> bool {
    session == asked
        && !device.is_empty()
        && expected_device.is_none_or(|d| d.eq_ignore_ascii_case(device))
}

impl SessionWatermark {
    /// Whether this answer is about session `asked`, owned by
    /// `expected_device` (when the caller knows its device id). Anything
    /// else (a proxy or cache answering for another URL, a server bug)
    /// must be discarded, not acted on.
    pub fn is_for(&self, asked: SessionId, expected_device: Option<&str>) -> bool {
        answer_is_for(asked, expected_device, self.session_id, &self.device_id)
    }
}

/// One row of `GET /v1/sessions/{id}/segments`: what the server holds for
/// a segment index.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct RemoteSegment {
    pub index: SegmentIndex,
    /// `pending`, `uploaded`, `verified`, `failed` or `lost`.
    pub state: String,
    /// SHA-256 of the video file the row is about.
    #[serde(default)]
    pub sha256: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    /// SHA-256 and size of the events file the row is about. Absent in
    /// answers of servers that do not report them: such a row vouches
    /// for no events file.
    #[serde(default)]
    pub events_sha256: Option<String>,
    #[serde(default)]
    pub events_size: Option<u64>,
    #[serde(default)]
    pub events_status: Option<String>,
    #[serde(default)]
    pub events_count: Option<u64>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub error_code: Option<String>,
}

/// `GET /v1/sessions/{id}/segments`: a range of a session's segment rows.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct SegmentPage {
    pub session_id: SessionId,
    pub device_id: String,
    /// Rows with index >= the requested `from`, by index. Indexes the
    /// server has no row for are simply not in the list.
    pub segments: Vec<RemoteSegment>,
    /// Where the next page starts; `None` at the end.
    #[serde(default)]
    pub next_from: Option<SegmentIndex>,
}

impl SegmentPage {
    /// See [`SessionWatermark::is_for`].
    pub fn is_for(&self, asked: SessionId, expected_device: Option<&str>) -> bool {
        answer_is_for(asked, expected_device, self.session_id, &self.device_id)
    }
}

/// Most rows one [`ApiClient::session_segments`] call may ask for.
pub const MAX_SEGMENTS_PAGE: u32 = 1000;

/// A session the uploader has stopped working on until someone fixes
/// what the server objects to.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParkedSession {
    pub session_id: SessionId,
    pub reason: String,
}

/// A segment the server will not take as it is (too large, over the
/// session's index limit, invalid). Its file stays on disk and nothing is
/// marked lost; the rest of its session carries on. Tried again now and
/// then, in case the server's limits change.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RefusedSegment {
    pub session_id: SessionId,
    pub index: SegmentIndex,
    pub reason: String,
}

/// A segment that was uploaded (or is about to be) without the events
/// its journal recorded at seal: the events file was certainly not there
/// for the whole grace period. `sealed_count` and `sealed_size` are what
/// the file held when the segment was sealed.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct EventsLostSegment {
    pub session_id: SessionId,
    pub index: SegmentIndex,
    pub sealed_count: u64,
    pub sealed_size: u64,
    /// An events file is on disk again. It is kept, together with the
    /// video: the server holds an empty events file for the segment, so
    /// pruning does not delete either.
    #[serde(default)]
    pub file_returned: bool,
}

/// A segment given up as lost whose video file is on disk again, too
/// late: the server had already recorded the segment as lost. The file
/// is kept and nothing is uploaded.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct KeptLostFile {
    pub session_id: SessionId,
    pub index: SegmentIndex,
}

/// What the uploader knows about a segment's events file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EventsDecl {
    /// Events in the file as counted when the segment was sealed.
    pub count: Option<u64>,
    /// `ok`, `missing`, `paused` or `dropped:<n>`.
    pub status: Option<String>,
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
    /// The recorded head of `session_id`: its highest sealed index and
    /// the session time that segment ends at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sealed_index: Option<SegmentIndex>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sealed_hns: Option<i64>,
    /// Sessions the uploader has parked, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub parked: Vec<ParkedSession>,
    /// Segments the server refuses as they are, with the reason.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<RefusedSegment>,
    /// Segments that went up without the events sealed with them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub events_lost: Vec<EventsLostSegment>,
    /// Lost segments whose file came back after the server had recorded
    /// the loss.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub lost_files_kept: Vec<KeptLostFile>,
    /// Sealed segments with a file that is certainly not there, waiting
    /// out the grace period before they are given up.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub waiting_for_files: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Enrollment {
    pub device_id: String,
    pub token: String,
}

// Hand-written so the token never ends up in logs.
impl std::fmt::Debug for Enrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Enrollment")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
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
    // No read or total timeout here: a part on a slow or throttled link can
    // legitimately take many minutes. API calls set a per-request timeout;
    // uploads use progress-based stall detection instead (see
    // `ApiClient::put_presigned`).
    reqwest::Client::builder()
        // The proxy is chosen per request from the plan in force (see
        // `crate::proxy`), so a change of the system's settings reaches
        // clients that exist already. reqwest's own reading of the
        // environment is off: the plan reads it.
        .no_proxy()
        // Only what is known is read here: this runs on the async
        // runtime, and asking Windows about a setup script can take
        // seconds. `proxy::prepare` asks before the request is sent.
        .proxy(reqwest::Proxy::custom(|url| {
            crate::proxy::current().route_known(url).0
        }))
        .connect_timeout(Duration::from_secs(15))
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
    let endpoint = format!("{}/v1/devices", server_url.trim_end_matches('/'));
    if let Ok(url) = reqwest::Url::parse(&endpoint) {
        crate::proxy::prepare(&url).await;
    }
    let resp = http_client()
        .post(endpoint)
        .bearer_auth(enroll_key)
        .timeout(API_TIMEOUT)
        .json(&serde_json::json!({"name": name, "os_version": os_version}))
        .send()
        .await?;
    let status = resp.status();
    if status.is_success() && status.as_u16() != 201 {
        // A success body can hold a device token: it is never copied into
        // an error, which may be shown or logged.
        return Err(ApiError::Protocol(format!(
            "expected 201 Created for an enrollment, got {}",
            status.as_u16()
        )));
    }
    if !status.is_success() {
        return Err(server_error(resp).await);
    }
    // A body that does not parse is reported without its content, for the
    // same reason.
    let body = resp.bytes().await?;
    serde_json::from_slice(&body)
        .map_err(|_| ApiError::Protocol("the enrollment response was not understood".into()))
}

/// Default for [`ApiClient::with_stall_timeout`].
pub const DEFAULT_STALL_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub struct ApiClient {
    http: reqwest::Client,
    base: String,
    token: String,
    stall_timeout: Duration,
    /// Whether the server accepts the token; shared by all clones.
    auth: Arc<AuthWatch>,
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
            stall_timeout: DEFAULT_STALL_TIMEOUT,
            auth: Arc::new(AuthWatch::default().with_confirm_delay(DEFAULT_CONFIRM_DELAY)),
        }
    }

    /// How long after the server refused the token the first probe goes
    /// out (see [`crate::auth`]). Call before the client is cloned.
    pub fn with_auth_probe_delay(mut self, delay: Duration) -> Self {
        self.auth = Arc::new(AuthWatch::new(delay).with_confirm_delay(DEFAULT_CONFIRM_DELAY));
        self
    }

    /// Whether the server accepts the device token.
    pub fn auth(&self) -> &AuthWatch {
        &self.auth
    }

    /// Abandon an upload when storage has not taken a byte for this long
    /// (or has not answered this long after the last byte).
    pub fn with_stall_timeout(mut self, t: Duration) -> Self {
        self.stall_timeout = t;
        self
    }

    fn req(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.base))
            .bearer_auth(&self.token)
            .timeout(API_TIMEOUT)
    }

    /// Sends a request made with the device token, unless the server is
    /// known to refuse the token, and notes what the answer says about
    /// the token. `about_device`: the route is about the device itself,
    /// not about a session, so a 403 refuses the device too.
    async fn dispatch(
        &self,
        rb: reqwest::RequestBuilder,
        about_device: bool,
    ) -> ApiResult<reqwest::Response> {
        let admit = self.auth.admit(Instant::now());
        if let Admit::Refuse(reason) = admit {
            return Err(ApiError::Server {
                status: 401,
                code: "unauthorized".into(),
                message: format!("not sent, the server refuses this device's token ({reason})"),
            });
        }
        // The proxy for the server is known before the request goes out.
        if let Ok(url) = reqwest::Url::parse(&self.base) {
            crate::proxy::prepare(&url).await;
        }
        let resp = rb.send().await?;
        let status = resp.status().as_u16();
        if status == 401 || (status == 403 && about_device) {
            let reason = format!("the server answered {status}");
            if admit == Admit::Probe {
                self.auth.probe_refused(Instant::now(), reason);
            } else {
                self.auth.refused(Instant::now(), reason);
            }
        } else if resp.status().is_success() || status == 304 {
            self.auth.accepted();
        }
        Ok(resp)
    }

    async fn send(&self, rb: reqwest::RequestBuilder) -> ApiResult<reqwest::Response> {
        self.checked(rb, false).await
    }

    async fn checked(
        &self,
        rb: reqwest::RequestBuilder,
        about_device: bool,
    ) -> ApiResult<reqwest::Response> {
        let resp = self.dispatch(rb, about_device).await?;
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

    /// `segment_count`: with a final state, how many segments the session
    /// produced, so the server knows when its playlist is complete.
    pub async fn set_session_state(
        &self,
        id: SessionId,
        state: SessionState,
        segment_count: Option<u32>,
    ) -> ApiResult<()> {
        let path = format!("/v1/sessions/{id}/state");
        let mut body = serde_json::json!({ "state": state });
        if let Some(n) = segment_count {
            body["segment_count"] = n.into();
        }
        self.send(self.req(reqwest::Method::POST, &path).json(&body))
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
        self.start_upload_with(
            info,
            events_size_bytes,
            events_sha256,
            part_size,
            &EventsDecl::default(),
        )
        .await
    }

    /// [`ApiClient::start_upload`], also declaring what the recorder knows
    /// about the events file, for the server's verifier to check.
    pub async fn start_upload_with(
        &self,
        info: &SegmentInfo,
        events_size_bytes: u64,
        events_sha256: &str,
        part_size: u64,
        events: &EventsDecl,
    ) -> ApiResult<StartUpload> {
        let mut body = serde_json::json!({
            "info": info,
            "events_size_bytes": events_size_bytes,
            "events_sha256": events_sha256,
            "part_size": part_size,
        });
        if let Some(n) = events.count {
            body["events_count"] = n.into();
        }
        if let Some(s) = &events.status {
            body["events_status"] = s.as_str().into();
        }
        let path = format!(
            "/v1/sessions/{}/segments/{}/uploads",
            info.session_id, info.index
        );
        Ok(self
            .send(self.req(reqwest::Method::POST, &path).json(&body))
            .await?
            .json()
            .await?)
    }

    /// The session's processed watermark. With `after` and `wait`, the
    /// server holds the request until the watermark passes `after`,
    /// something else about it changes, or `wait` runs out (long poll).
    /// `known` is the `etag` of the view the caller already has: the
    /// answer is `None` if that is still the current one.
    pub async fn session_watermark(
        &self,
        id: SessionId,
        after: Option<u32>,
        wait: Option<Duration>,
        known: Option<&str>,
    ) -> ApiResult<Option<SessionWatermark>> {
        let mut path = format!("/v1/sessions/{id}/watermark");
        let mut timeout = API_TIMEOUT;
        if let (Some(after), Some(wait)) = (after, wait) {
            path.push_str(&format!("?after={after}&wait={}", wait.as_secs()));
            timeout += wait;
        }
        let mut rb = self.req(reqwest::Method::GET, &path).timeout(timeout);
        if let Some(etag) = known {
            rb = rb.header(reqwest::header::IF_NONE_MATCH, etag);
        }
        let resp = self.dispatch(rb, false).await?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(server_error(resp).await);
        }
        let etag = resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let mut w: SessionWatermark = resp.json().await?;
        w.etag = etag;
        Ok(Some(w))
    }

    /// `GET /v1/sessions/{id}/segments`: up to `limit` segment rows from
    /// index `from` on (`limit` at most [`MAX_SEGMENTS_PAGE`]).
    pub async fn session_segments(
        &self,
        id: SessionId,
        from: SegmentIndex,
        limit: u32,
    ) -> ApiResult<SegmentPage> {
        let limit = limit.clamp(1, MAX_SEGMENTS_PAGE);
        let path = format!("/v1/sessions/{id}/segments?from={from}&limit={limit}");
        Ok(self
            .send(self.req(reqwest::Method::GET, &path))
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
        // About the device, not a session: a 403 here refuses the device.
        self.checked(
            self.req(reqwest::Method::POST, "/v1/heartbeat").json(hb),
            true,
        )
        .await?;
        Ok(())
    }

    /// PUT `len` bytes from `body` to a presigned URL; returns the ETag
    /// (quotes included, as storage sent it).
    ///
    /// There is no overall deadline, so slow links and bandwidth limits are
    /// fine. Instead the upload is abandoned with [`ApiError::Stalled`] when
    /// storage stops making progress: the connection was handed a chunk
    /// and has not asked for the next one within the stall timeout. Time
    /// the body itself spends waiting (for the bandwidth limiter or the
    /// disk) does not count. After the last chunk, socket buffers may still
    /// hold a lot of data, so the wait for the answer may additionally take
    /// as long as the upload took so far (at most [`MAX_DRAIN_GRACE`]).
    pub async fn put_presigned<S>(&self, url: &str, body: S, len: u64) -> ApiResult<String>
    where
        S: Stream<Item = std::io::Result<Bytes>> + Send + 'static,
    {
        // The proxy for the storage host is known before the clock of
        // the upload starts: asking about it can take seconds.
        if let Ok(target) = reqwest::Url::parse(url) {
            crate::proxy::prepare(&target).await;
        }
        let progress = Arc::new(Mutex::new(Progress {
            started: Instant::now(),
            owed_since: Some(Instant::now()),
            left: len,
            ended: false,
        }));
        let watched = Watched {
            inner: Box::pin(body),
            progress: progress.clone(),
        };
        // Presigned PUTs must not use chunked transfer encoding: S3 and R2
        // require Content-Length, and it is signed into the URL.
        let send = self
            .http
            .put(url)
            .header(reqwest::header::CONTENT_LENGTH, len)
            .body(reqwest::Body::wrap_stream(watched))
            .send();
        let stall = self.stall_timeout;
        let watchdog = async {
            let tick = (stall / 4).max(Duration::from_millis(10));
            loop {
                tokio::time::sleep(tick).await;
                let p = progress.lock().unwrap_or_else(|e| e.into_inner());
                let Some(since) = p.owed_since else { continue };
                let grace = if p.ended {
                    since.duration_since(p.started).min(MAX_DRAIN_GRACE)
                } else {
                    Duration::ZERO
                };
                if since.elapsed() >= stall + grace {
                    return;
                }
            }
        };
        let resp = tokio::select! {
            r = send => r?,
            _ = watchdog => return Err(ApiError::Stalled(stall)),
        };
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(ApiError::Storage {
                status: status.as_u16(),
                code: storage_error_code(&body),
            });
        }
        Ok(resp
            .headers()
            .get(reqwest::header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_owned())
    }

    /// [`Self::put_presigned`] for a small in-memory body.
    pub async fn put_presigned_bytes(&self, url: &str, data: Bytes) -> ApiResult<String> {
        let len = data.len() as u64;
        let body = futures_util::stream::iter([Ok::<_, std::io::Error>(data)]);
        self.put_presigned(url, body, len).await
    }
}

/// The `<Code>` of an S3 error body. The rest of the body is dropped: it
/// can echo the request, including the credential scope.
fn storage_error_code(body: &str) -> String {
    body.split_once("<Code>")
        .and_then(|(_, rest)| rest.split_once("</Code>"))
        .map(|(code, _)| code.chars().take(64).collect())
        .unwrap_or_else(|| "unknown".into())
}

/// Longest extra wait for storage's answer after the last byte was handed
/// to the connection (see [`ApiClient::put_presigned`]).
pub const MAX_DRAIN_GRACE: Duration = Duration::from_secs(600);

struct Progress {
    started: Instant,
    /// `Some(t)`: a chunk (or the end of the body) was handed to the
    /// connection at `t`, and it has not come back since. `None`: the
    /// connection is waiting on the body.
    owed_since: Option<Instant>,
    /// Bytes still to hand over.
    left: u64,
    /// The whole body has been handed over. The connection stops polling
    /// once it has `Content-Length` bytes, so this is set by counting
    /// rather than by waiting for the end of the stream.
    ended: bool,
}

/// Body wrapper that records whether the connection owes us a poll.
struct Watched {
    inner: Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>,
    progress: Arc<Mutex<Progress>>,
}

impl Stream for Watched {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let r = self.inner.as_mut().poll_next(cx);
        let mut p = self.progress.lock().unwrap_or_else(|e| e.into_inner());
        p.owed_since = match &r {
            Poll::Ready(_) => Some(Instant::now()),
            Poll::Pending => None,
        };
        if let Poll::Ready(Some(Ok(chunk))) = &r {
            p.left = p.left.saturating_sub(chunk.len() as u64);
        }
        p.ended |= p.left == 0 || matches!(r, Poll::Ready(None));
        r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_failures_with_a_known_cause_are_named() {
        // As rustls reports a certificate signed by an inspecting proxy
        // whose root is not installed.
        assert_eq!(
            diagnose("error sending request: client error (Connect): invalid peer certificate: UnknownIssuer"),
            Some(NetworkProblem::UntrustedCertificate)
        );
        // As the Windows verifier words it.
        assert_eq!(
            diagnose("invalid peer certificate: Other(OtherError(\"A certificate chain processed, but terminated in a root certificate which is not trusted by the trust provider.\"))"),
            Some(NetworkProblem::UntrustedCertificate)
        );
        assert_eq!(
            diagnose("error sending request: client error (Connect): proxy authorization required"),
            Some(NetworkProblem::ProxySignIn)
        );
        assert_eq!(
            diagnose("client error (Connect): unsuccessful tunnel"),
            Some(NetworkProblem::ProxyRefused)
        );
        assert_eq!(diagnose("error sending request: connection refused"), None);
        assert_eq!(diagnose("operation timed out"), None);
        for p in [
            NetworkProblem::UntrustedCertificate,
            NetworkProblem::ProxySignIn,
            NetworkProblem::ProxyRefused,
        ] {
            assert!(p.message().ends_with('.'));
        }
    }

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
            code: String::new(),
        };
        assert!(st.is_expired_url());
        assert!(!st.is_transient());
        assert_eq!(s(404).code(), Some("x"));
        assert!(ApiError::Stalled(Duration::from_secs(1)).is_transient());

        let quota = ApiError::Server {
            status: 429,
            code: "limit_exceeded".into(),
            message: String::new(),
        };
        assert!(quota.is_permanent());
        assert!(!quota.is_transient());
        let limited = ApiError::Server {
            status: 429,
            code: "rate_limited".into(),
            message: String::new(),
        };
        assert!(limited.is_transient());
        assert!(s(400).is_permanent());
        assert!(!s(409).is_permanent());
    }

    #[test]
    fn answers_about_another_session_or_device_are_not_accepted() {
        let (asked, other) = (SessionId::new(), SessionId::new());
        let device = "0193a1b2-0000-7000-8000-00000000000a";
        let body = |session: SessionId, device: &str| {
            serde_json::json!({
                "session_id": session, "device_id": device, "state": "stopped",
                "segment_count": 3, "final_through": 3, "lost_in_prefix": 0,
                "watermark_hns": 0, "advanced_at": null, "complete": true,
                "stale": false, "blocked_on": null,
            })
        };
        let w: SessionWatermark = serde_json::from_value(body(asked, device)).unwrap();
        assert_eq!((w.session_id, w.segment_count), (asked, Some(3)));
        assert!(w.is_for(asked, None));
        assert!(w.is_for(asked, Some(device)));
        assert!(w.is_for(asked, Some(&device.to_uppercase())));
        assert!(!w.is_for(other, None), "another session");
        assert!(!w.is_for(asked, Some("0193a1b2-0000-7000-8000-00000000000b")));
        let w: SessionWatermark = serde_json::from_value(body(other, device)).unwrap();
        assert!(!w.is_for(asked, Some(device)));
        let w: SessionWatermark = serde_json::from_value(body(asked, "")).unwrap();
        assert!(!w.is_for(asked, None), "no owner named");

        // An answer that does not say what it is about does not parse.
        let mut anonymous = body(asked, device);
        anonymous.as_object_mut().unwrap().remove("session_id");
        assert!(serde_json::from_value::<SessionWatermark>(anonymous).is_err());
        let mut anonymous = body(asked, device);
        anonymous.as_object_mut().unwrap().remove("device_id");
        assert!(serde_json::from_value::<SessionWatermark>(anonymous).is_err());

        let page: SegmentPage = serde_json::from_value(serde_json::json!({
            "session_id": asked, "device_id": device, "next_from": null,
            "segments": [{"index": 0, "state": "verified", "sha256": "ab", "size_bytes": 5,
                          "recovered": false, "error": null, "error_code": null}],
        }))
        .unwrap();
        assert!(page.is_for(asked, Some(device)) && !page.is_for(other, Some(device)));
        assert_eq!(page.segments[0].sha256.as_deref(), Some("ab"));
    }

    #[test]
    fn storage_codes_only() {
        let body = r#"<?xml version="1.0"?><Error><Code>SignatureDoesNotMatch</Code><StringToSign>AWS4-HMAC-SHA256 scope</StringToSign></Error>"#;
        assert_eq!(storage_error_code(body), "SignatureDoesNotMatch");
        assert_eq!(storage_error_code("garbage"), "unknown");
    }

    #[test]
    fn enrollment_debug_hides_the_token() {
        let e = Enrollment {
            device_id: "d".into(),
            token: "sct_secret".into(),
        };
        assert!(!format!("{e:?}").contains("sct_secret"));
    }
}
