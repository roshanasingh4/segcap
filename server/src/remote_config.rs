//! Remote configuration and the kill switch.
//!
//! The server holds one configuration document for all devices (the
//! `default` scope) and, optionally, one per device. Each is a set of
//! optional fields ([`ConfigDoc`]); what applies to a device is the
//! device's value where it has one, else the default's, else the
//! built-in value ([`EffectiveConfig`]). Every stored document has a
//! version that grows by one with each change, and every change writes
//! an audit row with who made it and why.
//!
//! What the server enforces itself, whatever the client does:
//!
//! - `killed`: no new session and no new upload from the device
//!   (`device_disabled`). The default document's switch is for every
//!   device: a device's own document can add a kill, never lift one.
//! - `capture_allowed = false`: no new session (`capture_not_allowed`).
//!   Sessions that exist keep uploading what they recorded; to stop
//!   uploads too, set `upload_allowed` or the kill switch.
//! - `upload_allowed = false`: no new upload (`upload_not_allowed`).
//! - `min_client_version`: no new session from a device whose last
//!   heartbeat reported a lower `app_version` (`client_too_old`). The
//!   version is what the client says it is; a device that reported none
//!   is not refused. New sessions only, like `capture_allowed`.
//! - `injected_input_exempt` (a device's own document only): the ledger
//!   does not hold injected input against the device.
//!
//! A stored document is written strictly (an unknown field is refused,
//! so a typo cannot look like a change that took) and read leniently
//! (a field a newer server stored is skipped by an older one). A
//! document that cannot be read at all refuses the device everything
//! the kill switch would, and holds up its ledger, until it is stored
//! again: the server does not guess what an unreadable document meant.
//! - `apps`: recorded time with a foreground app the policy does not
//!   allow is not accepted by the ledger (`docs/ledger.md`).
//!
//! `max_bitrate_kbps` is for the client alone; the server stores and
//! serves it. The client contract is in `docs/api.md`.

use crate::error::{ApiError, ApiResult, ErrorCode};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::PgExecutor;
use uuid::Uuid;

/// Scope name of the document that applies to every device.
pub const DEFAULT_SCOPE: &str = "default";

/// Most entries in an app list, and the longest entry.
pub const MAX_APPS: usize = 256;
pub const MAX_APP_NAME: usize = 128;

/// How the app list is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AppMode {
    /// No restriction; the list is ignored.
    #[default]
    Any,
    /// Only the listed apps may be in the foreground.
    Allow,
    /// The listed apps may not be in the foreground.
    Block,
}

/// Which foreground apps count. Names are process names as the recorder
/// writes them in `focus_change` events (`chrome.exe`), compared without
/// regard to case.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AppPolicy {
    #[serde(default)]
    pub mode: AppMode,
    #[serde(default)]
    pub list: Vec<String>,
}

impl AppPolicy {
    /// Whether time with `app` in the foreground is refused by this
    /// policy. An empty name (the recorder did not know the app) is
    /// refused by an allow-list and passes a blocklist.
    pub fn refuses(&self, app: &str) -> bool {
        let app = app.trim().to_lowercase();
        let listed = self.list.contains(&app);
        match self.mode {
            AppMode::Any => false,
            AppMode::Allow => !listed,
            AppMode::Block => listed,
        }
    }
}

/// One stored configuration document: every field optional. A field
/// that is absent (or `null`) is inherited.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigDoc {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capture_allowed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_allowed: Option<bool>,
    /// The kill switch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub killed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub apps: Option<AppPolicy>,
    /// Highest video bitrate the client should encode at. 0: no cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_bitrate_kbps: Option<u32>,
    /// Lowest client version that may record, dotted numbers
    /// (`1.4.0`). Empty: no minimum.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_client_version: Option<String>,
    /// In a device's own document only: input the operating system
    /// marks as injected is not held against this device by the ledger
    /// (`docs/ledger.md`). For devices that are driven through remote
    /// desktop or assistive software.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub injected_input_exempt: Option<bool>,
}

/// The fields of a stored document this server knows.
const DOC_FIELDS: [&str; 7] = [
    "capture_allowed",
    "upload_allowed",
    "killed",
    "apps",
    "max_bitrate_kbps",
    "min_client_version",
    "injected_input_exempt",
];

impl ConfigDoc {
    /// Read a stored document. Fields this server does not know are
    /// skipped; a known field of the wrong shape is an error.
    pub fn read(stored: &serde_json::Value) -> Result<Self, serde_json::Error> {
        let mut known = serde_json::Map::new();
        if let Some(obj) = stored.as_object() {
            for (k, v) in obj {
                if !DOC_FIELDS.contains(&k.as_str()) {
                    continue;
                }
                let v = match (k.as_str(), v.as_object()) {
                    ("apps", Some(apps)) => serde_json::Value::Object(
                        apps.iter()
                            .filter(|(k, _)| matches!(k.as_str(), "mode" | "list"))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect(),
                    ),
                    _ => v.clone(),
                };
                known.insert(k.clone(), v);
            }
        } else {
            return serde_json::from_value(stored.clone());
        }
        serde_json::from_value(serde_json::Value::Object(known))
    }

    /// Check and normalize a document an administrator sent: app names
    /// trimmed and lowercased, without duplicates.
    pub fn validated(mut self) -> ApiResult<Self> {
        if let Some(apps) = &mut self.apps {
            if apps.list.len() > MAX_APPS {
                return Err(ApiError::invalid(format!(
                    "apps.list may hold at most {MAX_APPS} names"
                )));
            }
            let mut names: Vec<String> = Vec::with_capacity(apps.list.len());
            for raw in &apps.list {
                let name = raw.trim().to_lowercase();
                if name.is_empty()
                    || name.len() > MAX_APP_NAME
                    || name.chars().any(char::is_control)
                {
                    return Err(ApiError::invalid(format!(
                        "an app name must be 1 to {MAX_APP_NAME} printable characters"
                    )));
                }
                if !names.contains(&name) {
                    names.push(name);
                }
            }
            if apps.mode == AppMode::Allow && names.is_empty() {
                return Err(ApiError::invalid(
                    "an allow-list needs at least one app; use mode \"any\" for no restriction",
                ));
            }
            apps.list = names;
        }
        if let Some(v) = &mut self.min_client_version {
            *v = v.trim().to_owned();
            if !v.is_empty() && parse_version(v).is_none() {
                return Err(ApiError::invalid(
                    "min_client_version must be dotted numbers such as 1.4.0",
                ));
            }
        }
        if self.max_bitrate_kbps.is_some_and(|k| k > 10_000_000) {
            return Err(ApiError::invalid(
                "max_bitrate_kbps must be at most 10000000",
            ));
        }
        Ok(self)
    }
}

/// The leading dotted numbers of a version string: `1.4.0-beta+7` is
/// `[1, 4, 0]`. `None` if it does not start with a number.
pub fn parse_version(v: &str) -> Option<Vec<u64>> {
    let core = v.trim().split(['-', '+']).next().unwrap_or_default();
    let parts: Option<Vec<u64>> = core.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| !p.is_empty() && p.len() <= 8)
}

/// Whether `have` is a lower version than `min`. Missing trailing
/// numbers count as zero. `false` when either does not parse: a version
/// the server cannot read refuses nobody.
pub fn version_below(have: &str, min: &str) -> bool {
    let (Some(mut have), Some(mut min)) = (parse_version(have), parse_version(min)) else {
        return false;
    };
    let n = have.len().max(min.len());
    have.resize(n, 0);
    min.resize(n, 0);
    have < min
}

/// What applies to one device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveConfig {
    pub capture_allowed: bool,
    pub upload_allowed: bool,
    pub killed: bool,
    pub apps: AppPolicy,
    /// `null`: no cap.
    pub max_bitrate_kbps: Option<u32>,
    /// `null`: no minimum.
    pub min_client_version: Option<String>,
    /// Version of the default document (0: none was ever stored).
    pub default_version: i64,
    /// Version of the device's own document (0: none).
    pub device_version: i64,
    /// The kill switch came from the default document: it is on for
    /// every device.
    #[serde(default)]
    pub killed_for_all: bool,
    /// The ledger does not hold injected input against this device.
    #[serde(default, skip_serializing_if = "is_false")]
    pub injected_input_exempt: bool,
    /// A stored document that bears on this device cannot be read.
    /// Nothing new is accepted from it until the document is stored
    /// again.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unreadable: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl EffectiveConfig {
    pub fn resolve(default: Option<&Stored>, device: Option<&Stored>) -> Self {
        let empty = ConfigDoc::default();
        let d = default.map_or(&empty, |s| &s.config);
        let o = device.map_or(&empty, |s| &s.config);
        // The switch for all devices wins: a device's own document can
        // add a kill, it cannot lift the one that is on for everyone.
        let killed_for_all = d.killed == Some(true);
        let killed = killed_for_all || o.killed == Some(true);
        Self {
            capture_allowed: o.capture_allowed.or(d.capture_allowed).unwrap_or(true),
            upload_allowed: o.upload_allowed.or(d.upload_allowed).unwrap_or(true),
            killed,
            killed_for_all,
            injected_input_exempt: o.injected_input_exempt == Some(true),
            unreadable: default.is_some_and(|s| s.unreadable)
                || device.is_some_and(|s| s.unreadable),
            apps: o
                .apps
                .clone()
                .or_else(|| d.apps.clone())
                .unwrap_or_default(),
            max_bitrate_kbps: o.max_bitrate_kbps.or(d.max_bitrate_kbps).filter(|k| *k > 0),
            min_client_version: o
                .min_client_version
                .clone()
                .or_else(|| d.min_client_version.clone())
                .filter(|v| !v.is_empty()),
            default_version: default.map_or(0, |s| s.version),
            device_version: device.map_or(0, |s| s.version),
        }
    }

    /// Changes whenever anything a client is served changes. Quoted, as
    /// an `ETag` header value.
    pub fn etag(&self) -> String {
        let json = serde_json::to_vec(self).unwrap_or_default();
        let digest = Sha256::digest(&json);
        format!(
            "\"cfg-{}-{}-{}\"",
            self.default_version,
            self.device_version,
            hex::encode(&digest[..6])
        )
    }
}

/// One stored document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stored {
    /// `default` or a device id.
    pub scope: String,
    pub device_id: Option<Uuid>,
    pub version: i64,
    pub config: ConfigDoc,
    pub updated_at: DateTime<Utc>,
    /// The stored document could not be read; `config` is empty.
    #[serde(default, skip_serializing_if = "is_false")]
    pub unreadable: bool,
}

pub type StoredRow = (String, Option<Uuid>, i64, serde_json::Value, DateTime<Utc>);

pub fn stored(r: StoredRow) -> Stored {
    let (config, unreadable) = match ConfigDoc::read(&r.3) {
        Ok(doc) => (doc, false),
        Err(e) => {
            tracing::error!(scope = %r.0, version = r.2, error = %e,
                "a stored configuration document cannot be read; it refuses everything \
                 until it is stored again");
            (ConfigDoc::default(), true)
        }
    };
    Stored {
        scope: r.0,
        device_id: r.1,
        version: r.2,
        config,
        updated_at: r.4,
        unreadable,
    }
}

pub const STORED_COLUMNS: &str = "scope, device_id, version, config, updated_at";

/// The stored documents that bear on `device`: (default, the device's).
pub async fn load_stored<'e>(
    db: impl PgExecutor<'e>,
    device: Uuid,
) -> sqlx::Result<(Option<Stored>, Option<Stored>)> {
    let rows: Vec<StoredRow> = sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM remote_config WHERE scope = $1 OR device_id = $2"
    ))
    .bind(DEFAULT_SCOPE)
    .bind(device)
    .fetch_all(db)
    .await?;
    let mut default = None;
    let mut own = None;
    for r in rows.into_iter().map(stored) {
        if r.device_id.is_some() {
            own = Some(r);
        } else {
            default = Some(r);
        }
    }
    Ok((default, own))
}

/// What applies to `device` right now.
pub async fn effective<'e>(db: impl PgExecutor<'e>, device: Uuid) -> sqlx::Result<EffectiveConfig> {
    let (default, own) = load_stored(db, device).await?;
    Ok(EffectiveConfig::resolve(default.as_ref(), own.as_ref()))
}

/// What a device is about to do, for [`enforce`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Register a session the server does not have yet.
    NewSession,
    /// Start (or resume) the upload of a segment.
    NewUpload,
}

/// The refusal, if the configuration refuses `action`. `app_version`
/// is what the device last reported in a heartbeat.
pub fn refusal(
    cfg: &EffectiveConfig,
    action: Action,
    app_version: Option<&str>,
) -> Option<(ErrorCode, String)> {
    if cfg.unreadable {
        return Some((
            ErrorCode::DeviceDisabled,
            "the configuration stored for this device cannot be read; nothing new is accepted \
             until an administrator stores it again"
                .into(),
        ));
    }
    if cfg.killed {
        let who = if cfg.killed_for_all {
            "recording is switched off for all devices"
        } else {
            "this device is switched off"
        };
        return Some((
            ErrorCode::DeviceDisabled,
            format!("{who} on the server; nothing new is accepted until it is switched on again"),
        ));
    }
    match action {
        Action::NewSession => {
            if !cfg.capture_allowed {
                return Some((
                    ErrorCode::CaptureNotAllowed,
                    "capture is not allowed for this device; no new session is accepted".into(),
                ));
            }
            if let (Some(min), Some(have)) = (&cfg.min_client_version, app_version) {
                if version_below(have, min) {
                    return Some((
                        ErrorCode::ClientTooOld,
                        format!(
                            "this recorder is version {have}; the server accepts new sessions \
                             from version {min} on"
                        ),
                    ));
                }
            }
            None
        }
        Action::NewUpload => (!cfg.upload_allowed).then(|| {
            (
                ErrorCode::UploadNotAllowed,
                "uploads are not allowed for this device; no new upload is accepted".into(),
            )
        }),
    }
}

/// Refuse `action` if the device's configuration says so. One query.
pub async fn enforce(state: &crate::AppState, device: Uuid, action: Action) -> ApiResult<()> {
    let cfg = effective(&state.db, device).await?;
    let app_version: Option<String> =
        if action == Action::NewSession && cfg.min_client_version.is_some() {
            sqlx::query_scalar("SELECT last_heartbeat->>'app_version' FROM devices WHERE id = $1")
                .bind(device)
                .fetch_optional(&state.db)
                .await?
                .flatten()
        } else {
            None
        };
    match refusal(&cfg, action, app_version.as_deref()) {
        None => Ok(()),
        Some((code, message)) => {
            state.metrics.config_refusal(code);
            tracing::info!(%device, code = code.as_str(), "request refused by remote configuration");
            Err(ApiError::new(code, message))
        }
    }
}

/// The codes [`enforce`] can refuse with: the label set of
/// `segcap_config_refusals_total`.
pub const REFUSAL_CODES: [ErrorCode; 4] = [
    ErrorCode::DeviceDisabled,
    ErrorCode::CaptureNotAllowed,
    ErrorCode::UploadNotAllowed,
    ErrorCode::ClientTooOld,
];

/// Who changed a document and why. There is one admin token, so the
/// name is what the caller says it is: the audit trail records a
/// declared actor, not an authenticated one.
#[derive(Debug, Clone, Deserialize)]
pub struct Change {
    pub config: ConfigDoc,
    pub actor: String,
    pub reason: String,
    /// The version the caller read. If given and the stored version is
    /// another, the change is refused (`409`).
    #[serde(default)]
    pub expected_version: Option<i64>,
}

/// Check the actor and reason every admin change carries.
pub fn check_actor_reason(actor: &str, reason: &str) -> ApiResult<(String, String)> {
    let clean = |field: &str, v: &str, max: usize| {
        let v = v.trim();
        if v.is_empty() || v.chars().count() > max || v.chars().any(char::is_control) {
            return Err(ApiError::invalid(format!(
                "{field} must be 1 to {max} printable characters"
            )));
        }
        Ok(v.to_owned())
    };
    Ok((clean("actor", actor, 128)?, clean("reason", reason, 1000)?))
}

/// Store `change` as the document of `device` (`None`: the default)
/// and write the audit row, in one transaction. An empty document
/// clears the scope: everything is inherited again.
pub async fn set(db: &sqlx::PgPool, device: Option<Uuid>, change: Change) -> ApiResult<Stored> {
    let (actor, reason) = check_actor_reason(&change.actor, &change.reason)?;
    let config = change.config.validated()?;
    if device.is_none() && config.injected_input_exempt.is_some() {
        return Err(ApiError::invalid(
            "injected_input_exempt is set per device, not in the default document",
        ));
    }
    let scope = device.map_or_else(|| DEFAULT_SCOPE.to_owned(), |d| d.to_string());
    let mut tx = db.begin().await?;
    // Serializes changes of one scope, also the first one (no row yet).
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended('segcap.remote_config.' || $1, 0))")
        .bind(&scope)
        .execute(&mut *tx)
        .await?;
    let before: Option<StoredRow> = sqlx::query_as(&format!(
        "SELECT {STORED_COLUMNS} FROM remote_config WHERE scope = $1"
    ))
    .bind(&scope)
    .fetch_optional(&mut *tx)
    .await?;
    let before = before.map(stored);
    let had = before.as_ref().map_or(0, |b| b.version);
    if change.expected_version.is_some_and(|v| v != had) {
        return Err(ApiError::conflict(format!(
            "the stored configuration is version {had}; read it again"
        )));
    }
    let row: StoredRow = sqlx::query_as(&format!(
        "INSERT INTO remote_config (scope, device_id, version, config)
         VALUES ($1, $2, 1, $3)
         ON CONFLICT (scope) DO UPDATE
            SET version = remote_config.version + 1, config = EXCLUDED.config,
                updated_at = now()
         RETURNING {STORED_COLUMNS}"
    ))
    .bind(&scope)
    .bind(device)
    .bind(sqlx::types::Json(&config))
    .fetch_one(&mut *tx)
    .await?;
    let after = stored(row);
    sqlx::query(
        "INSERT INTO remote_config_audit (scope, device_id, version, action, actor, reason,
                                          before, after)
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8)",
    )
    .bind(&scope)
    .bind(device)
    .bind(after.version)
    .bind(if config == ConfigDoc::default() {
        "clear"
    } else {
        "set"
    })
    .bind(&actor)
    .bind(&reason)
    .bind(before.as_ref().map(|b| sqlx::types::Json(&b.config)))
    .bind(sqlx::types::Json(&after.config))
    .execute(&mut *tx)
    .await?;
    let was_exempt = before
        .as_ref()
        .is_some_and(|b| b.config.injected_input_exempt == Some(true));
    if let Some(device) = device {
        if was_exempt != (after.config.injected_input_exempt == Some(true)) {
            // The ledger assesses the device's sessions again, with or
            // without the injected rule.
            sqlx::query(
                "INSERT INTO ledger_dirty (session_id)
                 SELECT id FROM sessions WHERE device_id = $1
                 ON CONFLICT (session_id) DO UPDATE SET seq = ledger_dirty.seq + 1",
            )
            .bind(device)
            .execute(&mut *tx)
            .await?;
        }
    }
    tx.commit().await?;
    tracing::warn!(
        %scope,
        version = after.version,
        %actor,
        killed = ?after.config.killed,
        "remote configuration changed"
    );
    Ok(after)
}

/// Clear the document of a device whose data was deleted, as a change
/// like any other: the row stays (empty, one version on) and the trail
/// gains a row. Nothing happens if the device has no document or an
/// empty one.
pub async fn clear_for_deleted_device(
    db: &sqlx::PgPool,
    device: Uuid,
    actor: &str,
    deletion: i64,
) -> ApiResult<()> {
    let has: Option<serde_json::Value> =
        sqlx::query_scalar("SELECT config FROM remote_config WHERE device_id = $1")
            .bind(device)
            .fetch_optional(db)
            .await?;
    if has.is_none_or(|c| c == serde_json::json!({})) {
        return Ok(());
    }
    set(
        db,
        Some(device),
        Change {
            config: ConfigDoc::default(),
            actor: actor.to_owned(),
            reason: format!("the device's data was deleted (deletion {deletion})"),
            expected_version: None,
        },
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(json: serde_json::Value) -> ConfigDoc {
        serde_json::from_value(json).unwrap()
    }

    fn stored_doc(device: bool, version: i64, json: serde_json::Value) -> Stored {
        Stored {
            scope: "x".into(),
            device_id: device.then(Uuid::new_v4),
            version,
            config: doc(json),
            updated_at: Utc::now(),
            unreadable: false,
        }
    }

    #[test]
    fn built_in_values_allow_everything() {
        let e = EffectiveConfig::resolve(None, None);
        assert!(e.capture_allowed && e.upload_allowed && !e.killed);
        assert_eq!(e.apps, AppPolicy::default());
        assert_eq!(e.max_bitrate_kbps, None);
        assert_eq!(e.min_client_version, None);
        assert_eq!((e.default_version, e.device_version), (0, 0));
        for a in [Action::NewSession, Action::NewUpload] {
            assert_eq!(refusal(&e, a, Some("0.0.1")), None);
        }
    }

    #[test]
    fn a_device_value_wins_field_by_field() {
        let default = stored_doc(
            false,
            3,
            serde_json::json!({"upload_allowed": false, "max_bitrate_kbps": 8000,
                               "apps": {"mode": "block", "list": ["game.exe"]}}),
        );
        let own = stored_doc(
            true,
            2,
            serde_json::json!({"upload_allowed": true, "max_bitrate_kbps": 0}),
        );
        let e = EffectiveConfig::resolve(Some(&default), Some(&own));
        assert!(e.upload_allowed, "the device's own value");
        assert_eq!(e.max_bitrate_kbps, None, "0 lifts the default's cap");
        assert_eq!(e.apps.mode, AppMode::Block, "inherited");
        assert_eq!((e.default_version, e.device_version), (3, 2));
        let inherited = EffectiveConfig::resolve(Some(&default), None);
        assert!(!inherited.upload_allowed);
        assert_eq!(inherited.max_bitrate_kbps, Some(8000));
        assert_ne!(e.etag(), inherited.etag());
        assert_eq!(e.etag(), e.clone().etag());
    }

    #[test]
    fn the_kill_switch_refuses_sessions_and_uploads() {
        let all = stored_doc(false, 1, serde_json::json!({"killed": true}));
        let e = EffectiveConfig::resolve(Some(&all), None);
        assert!(e.killed && e.killed_for_all);
        for a in [Action::NewSession, Action::NewUpload] {
            let (code, message) = refusal(&e, a, None).unwrap();
            assert_eq!(code, ErrorCode::DeviceDisabled);
            assert!(message.contains("all devices"), "{message}");
        }
        // The switch for all devices is not lifted by a device's own
        // document; one device can be killed on its own.
        let own = stored_doc(true, 1, serde_json::json!({"killed": false}));
        let e = EffectiveConfig::resolve(Some(&all), Some(&own));
        assert!(e.killed && e.killed_for_all);
        let one = stored_doc(true, 1, serde_json::json!({"killed": true}));
        let e = EffectiveConfig::resolve(None, Some(&one));
        assert!(e.killed && !e.killed_for_all);
        assert!(refusal(&e, Action::NewUpload, None)
            .unwrap()
            .1
            .contains("this device"));
    }

    #[test]
    fn capture_and_upload_are_refused_separately() {
        let no_capture = stored_doc(false, 1, serde_json::json!({"capture_allowed": false}));
        let e = EffectiveConfig::resolve(Some(&no_capture), None);
        assert_eq!(
            refusal(&e, Action::NewSession, None).unwrap().0,
            ErrorCode::CaptureNotAllowed
        );
        assert_eq!(refusal(&e, Action::NewUpload, None), None);
        let no_upload = stored_doc(false, 1, serde_json::json!({"upload_allowed": false}));
        let e = EffectiveConfig::resolve(Some(&no_upload), None);
        assert_eq!(refusal(&e, Action::NewSession, None), None);
        assert_eq!(
            refusal(&e, Action::NewUpload, None).unwrap().0,
            ErrorCode::UploadNotAllowed
        );
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(version_below("0.9.0", "0.10.0"));
        assert!(version_below("1.4", "1.4.1"));
        assert!(!version_below("1.4.0", "1.4"));
        assert!(!version_below("2.0.0-beta", "1.9.9"));
        assert!(version_below("1.9.9+build7", "2"));
        // What cannot be read refuses nobody.
        assert!(!version_below("dev", "1.0.0"));
        assert!(!version_below("1.0.0", "next"));
        assert_eq!(parse_version("1.2.3-rc1"), Some(vec![1, 2, 3]));
        assert_eq!(parse_version(""), None);

        let min = stored_doc(false, 1, serde_json::json!({"min_client_version": "0.2.0"}));
        let e = EffectiveConfig::resolve(Some(&min), None);
        assert_eq!(
            refusal(&e, Action::NewSession, Some("0.1.9")).unwrap().0,
            ErrorCode::ClientTooOld
        );
        assert_eq!(refusal(&e, Action::NewSession, Some("0.2.0")), None);
        assert_eq!(refusal(&e, Action::NewSession, None), None);
        assert_eq!(refusal(&e, Action::NewUpload, Some("0.1.9")), None);
    }

    #[test]
    fn documents_are_validated_and_normalized() {
        let d = doc(serde_json::json!({"apps": {"mode": "allow",
                                             "list": [" Chrome.EXE ", "chrome.exe", "code.exe"]}}))
        .validated()
        .unwrap();
        let apps = d.apps.unwrap();
        assert_eq!(apps.list, vec!["chrome.exe", "code.exe"]);
        assert!(!apps.refuses("CHROME.exe"));
        assert!(apps.refuses("steam.exe"));
        assert!(apps.refuses(""), "an unknown app is not on an allow-list");
        let block = AppPolicy {
            mode: AppMode::Block,
            list: vec!["steam.exe".into()],
        };
        assert!(block.refuses("Steam.exe") && !block.refuses("") && !block.refuses("code.exe"));

        for bad in [
            serde_json::json!({"apps": {"mode": "allow", "list": []}}),
            serde_json::json!({"apps": {"mode": "block", "list": [""]}}),
            serde_json::json!({"min_client_version": "latest"}),
            serde_json::json!({"max_bitrate_kbps": 4_000_000_000u64}),
        ] {
            assert!(
                serde_json::from_value::<ConfigDoc>(bad.clone())
                    .map_err(|_| ())
                    .and_then(|d| d.validated().map_err(|_| ()))
                    .is_err(),
                "{bad}"
            );
        }
        // A field this server does not know is an error, not ignored: a
        // typo in "killed" must not look like a change that took.
        assert!(serde_json::from_value::<ConfigDoc>(serde_json::json!({"kiled": true})).is_err());
        assert!(check_actor_reason("", "x").is_err());
        assert!(check_actor_reason("ops", " ").is_err());
        assert_eq!(
            check_actor_reason(" ops ", " why ").unwrap(),
            ("ops".to_owned(), "why".to_owned())
        );
    }
}
