//! Update decisions, without the window toolkit and without the network.
//!
//! The app shell fetches the channel manifest and downloads the bundle with
//! `tauri-plugin-updater`; everything it has to decide is decided here so it
//! can be tested: which channel this build belongs to, whether an offered
//! version may be installed (never an older one, never another channel's),
//! whether this install is inside the staged rollout, whether the channel is
//! halted, when to check next, and when installing would interrupt a
//! recording. See docs/release.md for the release side of the same rules.
//!
//! A channel manifest is Tauri's static update JSON plus four fields the
//! updater plugin ignores and this module reads:
//!
//! ```json
//! {
//!   "version": "0.2.0-canary.57",
//!   "notes": "...",
//!   "pub_date": "2026-01-01T00:00:00Z",
//!   "platforms": { "windows-x86_64": { "url": "...", "signature": "..." } },
//!   "channel": "canary",
//!   "rollout_percent": 25,
//!   "halted": false,
//!   "min_supported": "0.2.0-canary.40"
//! }
//! ```

use crate::engine::RecorderState;
use crate::store::write_atomic;
use semver::Version;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// The repository whose releases hold the channel manifests, unless the
/// build names another endpoint.
pub const DEFAULT_REPOSITORY: &str = "roshanasingh4/segcap";

pub const UPDATE_FILE: &str = "update.json";

/* ------------------------------------------------------------------ */
/* Channels                                                            */
/* ------------------------------------------------------------------ */

/// A release channel. It is baked into a build and never changes at run
/// time: moving to another channel means installing that channel's build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Channel {
    /// Every commit on the main branch.
    Canary,
    /// Hand-picked pre-releases.
    Dev,
    /// Releases.
    Stable,
}

impl Channel {
    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "canary" => Some(Self::Canary),
            "dev" => Some(Self::Dev),
            "stable" => Some(Self::Stable),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Canary => "canary",
            Self::Dev => "dev",
            Self::Stable => "stable",
        }
    }

    /// The channel a version belongs to, by its pre-release tag: none is
    /// stable, `canary.N` is canary, `dev.N` is dev. Anything else belongs
    /// to no channel and is never installed.
    pub fn of_version(v: &Version) -> Option<Self> {
        if v.pre.is_empty() {
            return Some(Self::Stable);
        }
        let (name, number) = v.pre.as_str().split_once('.')?;
        if number.is_empty() || !number.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        match name {
            "canary" => Some(Self::Canary),
            "dev" => Some(Self::Dev),
            _ => None,
        }
    }

    /// Where this channel's manifest lives for `repository` (`owner/name`):
    /// an asset of the rolling release `channel-<name>`.
    pub fn manifest_url(self, repository: &str) -> String {
        format!(
            "https://github.com/{repository}/releases/download/channel-{}/latest.json",
            self.as_str()
        )
    }
}

/* ------------------------------------------------------------------ */
/* What the build carries                                              */
/* ------------------------------------------------------------------ */

/// Values baked in at build time (`SEGCAP_CHANNEL`, `SEGCAP_UPDATER_PUBKEY`,
/// `SEGCAP_UPDATE_ENDPOINT`). Unset and empty mean the same.
#[derive(Debug, Clone, Copy, Default)]
pub struct BuildInputs<'a> {
    pub channel: Option<&'a str>,
    pub pubkey: Option<&'a str>,
    pub endpoint: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdaterSetup {
    pub channel: Channel,
    /// Base64 minisign public key, as the Tauri CLI prints it.
    pub pubkey: String,
    pub endpoint: url::Url,
}

/// Whether this build updates itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildUpdater {
    Enabled(UpdaterSetup),
    /// The build does not update itself; `reason` is a sentence for the
    /// About panel.
    Disabled {
        channel: Option<Channel>,
        reason: String,
    },
}

impl BuildUpdater {
    pub fn channel(&self) -> Option<Channel> {
        match self {
            Self::Enabled(s) => Some(s.channel),
            Self::Disabled { channel, .. } => *channel,
        }
    }
}

/// Decides from the baked values whether this build updates itself. A build
/// without a channel is a local build; a build without a public key cannot
/// verify anything and therefore never updates.
pub fn resolve_build(inputs: BuildInputs<'_>) -> BuildUpdater {
    fn clean(v: Option<&str>) -> Option<&str> {
        v.map(str::trim).filter(|v| !v.is_empty())
    }
    let Some(raw_channel) = clean(inputs.channel) else {
        return BuildUpdater::Disabled {
            channel: None,
            reason: "This is a local build. It does not update itself.".into(),
        };
    };
    let Some(channel) = Channel::parse(raw_channel) else {
        return BuildUpdater::Disabled {
            channel: None,
            reason: format!(
                "This build names an unknown channel ({raw_channel}). It does not update itself."
            ),
        };
    };
    let Some(pubkey) = clean(inputs.pubkey) else {
        return BuildUpdater::Disabled {
            channel: Some(channel),
            reason: "This build carries no update key, so it cannot verify updates and does not update itself. Install newer versions by hand.".into(),
        };
    };
    let endpoint = clean(inputs.endpoint)
        .map(str::to_owned)
        .unwrap_or_else(|| channel.manifest_url(DEFAULT_REPOSITORY));
    match url::Url::parse(&endpoint) {
        Ok(url) if url.scheme() == "https" => BuildUpdater::Enabled(UpdaterSetup {
            channel,
            pubkey: pubkey.to_owned(),
            endpoint: url,
        }),
        _ => BuildUpdater::Disabled {
            channel: Some(channel),
            reason:
                "This build's update address is not an https address. It does not update itself."
                    .into(),
        },
    }
}

/* ------------------------------------------------------------------ */
/* Manifest policy and the decision                                    */
/* ------------------------------------------------------------------ */

/// The rollout fields of a channel manifest. They are not signed: they can
/// only hold an update back or let it through, see `decide`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestPolicy {
    /// The channel the manifest says it is for, if it says.
    pub channel: Option<String>,
    /// Share of installs that may take the update, 0 to 100.
    pub rollout_percent: u8,
    /// Nobody takes anything from this channel while set.
    pub halted: bool,
    /// Installs older than this take the update whatever the rollout
    /// percentage is.
    pub min_supported: Option<Version>,
}

impl Default for ManifestPolicy {
    fn default() -> Self {
        Self {
            channel: None,
            rollout_percent: 100,
            halted: false,
            min_supported: None,
        }
    }
}

impl ManifestPolicy {
    /// Reads the rollout fields. Missing fields mean "no restriction", so a
    /// plain Tauri manifest works; a field that is present but malformed
    /// fails, because guessing what a broken rollout field meant could
    /// release an update that was supposed to be held.
    pub fn from_manifest(manifest: &serde_json::Value) -> Result<Self, String> {
        let field = |name: &str| manifest.get(name).filter(|v| !v.is_null());
        let mut policy = Self::default();
        if let Some(v) = field("channel") {
            policy.channel = Some(
                v.as_str()
                    .ok_or("the manifest's channel is not a string")?
                    .to_owned(),
            );
        }
        if let Some(v) = field("rollout_percent") {
            let n = v
                .as_u64()
                .filter(|n| *n <= 100)
                .ok_or("the manifest's rollout_percent is not a whole number from 0 to 100")?;
            policy.rollout_percent = n as u8;
        }
        if let Some(v) = field("halted") {
            policy.halted = v
                .as_bool()
                .ok_or("the manifest's halted is not true or false")?;
        }
        if let Some(v) = field("min_supported") {
            let s = v
                .as_str()
                .ok_or("the manifest's min_supported is not a string")?;
            policy.min_supported = Some(
                Version::parse(s.trim_start_matches('v'))
                    .map_err(|_| "the manifest's min_supported is not a version")?,
            );
        }
        Ok(policy)
    }
}

/// Why an offered version is not acceptable at all.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// Older than what is installed. Never installed, whatever the manifest
    /// says: an old bundle still carries a valid signature.
    Downgrade,
    /// The manifest or the version belongs to another channel.
    WrongChannel,
    /// The manifest could not be understood.
    Invalid(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Download it. `required` when the installed version is older than the
    /// manifest's `min_supported`.
    Take {
        required: bool,
    },
    UpToDate,
    /// The channel is halted.
    Halted,
    /// Newer, but this install is outside the rollout so far.
    Held {
        bucket: u8,
        percent: u8,
    },
    Refused(Refusal),
}

/// Semver precedence; build metadata does not take part.
fn precedence(a: &Version, b: &Version) -> Ordering {
    a.cmp_precedence(b)
}

/// Whether the build `current` on `channel` should take `offered`.
///
/// The order of the checks is the trust model. First what no manifest can
/// override: the channel must match and the version must be newer. Then
/// what the manifest may restrict: a halt stops everyone, and the rollout
/// percentage holds back installs whose bucket is not inside it, except
/// installs older than `min_supported`.
pub fn decide(
    current: &Version,
    channel: Channel,
    install_id: &str,
    offered: &Version,
    policy: &ManifestPolicy,
) -> Decision {
    if policy
        .channel
        .as_deref()
        .is_some_and(|c| c != channel.as_str())
        || Channel::of_version(offered) != Some(channel)
    {
        return Decision::Refused(Refusal::WrongChannel);
    }
    match precedence(offered, current) {
        Ordering::Equal => return Decision::UpToDate,
        Ordering::Less => return Decision::Refused(Refusal::Downgrade),
        Ordering::Greater => {}
    }
    if policy.halted {
        return Decision::Halted;
    }
    if policy
        .min_supported
        .as_ref()
        .is_some_and(|min| precedence(current, min) == Ordering::Less)
    {
        return Decision::Take { required: true };
    }
    let bucket = rollout_bucket(install_id, offered);
    if bucket < policy.rollout_percent {
        Decision::Take { required: false }
    } else {
        Decision::Held {
            bucket,
            percent: policy.rollout_percent,
        }
    }
}

/// The same decision from the raw manifest and version strings, as the
/// shell has them.
pub fn decide_from_manifest(
    current: &str,
    channel: Channel,
    install_id: &str,
    offered: &str,
    manifest: &serde_json::Value,
) -> Decision {
    let invalid = |m: String| Decision::Refused(Refusal::Invalid(m));
    let Ok(current) = Version::parse(current) else {
        return invalid(format!("this build's own version ({current}) is not valid"));
    };
    let Ok(offered) = Version::parse(offered.trim_start_matches('v')) else {
        return invalid("the offered version is not a version".into());
    };
    match ManifestPolicy::from_manifest(manifest) {
        Ok(policy) => decide(&current, channel, install_id, &offered, &policy),
        Err(e) => invalid(e.to_string()),
    }
}

/// A stable bucket from 0 to 99 for this install and this version. Hashing
/// the version in means a different set of installs goes first each
/// release; for one release, raising the percentage only ever adds
/// installs.
pub fn rollout_bucket(install_id: &str, version: &Version) -> u8 {
    let mut h = Sha256::new();
    h.update(b"segcap-rollout-v1\0");
    h.update(install_id.as_bytes());
    h.update(b"\0");
    // Without build metadata, like the comparison.
    h.update(
        format!(
            "{}.{}.{}-{}",
            version.major, version.minor, version.patch, version.pre
        )
        .as_bytes(),
    );
    let digest = h.finalize();
    let n = u64::from_be_bytes(digest[..8].try_into().expect("eight bytes"));
    (n % 100) as u8
}

/* ------------------------------------------------------------------ */
/* When to check, when to install                                      */
/* ------------------------------------------------------------------ */

/// When automatic checks run. `unit` arguments are random numbers from 0
/// up to 1 that spread installs out, so a fleet started by the same logon
/// script does not ask at the same second.
#[derive(Debug, Clone, Copy)]
pub struct Schedule {
    /// After launch, before the first check.
    pub startup_delay: Duration,
    pub startup_jitter: Duration,
    /// A launch does not check again sooner than this after the last check.
    pub min_gap: Duration,
    /// Between checks while running.
    pub interval: Duration,
    pub interval_jitter: Duration,
    /// After a check that failed.
    pub retry: Duration,
}

impl Default for Schedule {
    fn default() -> Self {
        Self {
            startup_delay: Duration::from_secs(45),
            startup_jitter: Duration::from_secs(60),
            min_gap: Duration::from_secs(10 * 60),
            interval: Duration::from_secs(4 * 3600),
            interval_jitter: Duration::from_secs(3600),
            retry: Duration::from_secs(20 * 60),
        }
    }
}

impl Schedule {
    /// How long after launch the first automatic check runs. `last_check`
    /// and `now` are Unix seconds; a last check in the future (the clock
    /// was set back) is ignored.
    pub fn first_delay(&self, last_check: Option<u64>, now: u64, unit: f64) -> Duration {
        let base = self.startup_delay + self.startup_jitter.mul_f64(unit.clamp(0.0, 1.0));
        let since = last_check
            .filter(|last| *last <= now)
            .map(|last| Duration::from_secs(now - last));
        match since {
            Some(since) if since < self.min_gap => base.max(self.min_gap - since),
            _ => base,
        }
    }

    /// How long after a check the next automatic one runs.
    pub fn next_delay(&self, last_ok: bool, unit: f64) -> Duration {
        let base = if last_ok { self.interval } else { self.retry };
        base + self.interval_jitter.mul_f64(unit.clamp(0.0, 1.0))
    }
}

/// A random number from 0 up to 1 for the schedule's jitter.
pub fn random_unit() -> f64 {
    let bits = (uuid::Uuid::new_v4().as_u128() >> 75) as u64;
    bits as f64 / (1u64 << 53) as f64
}

/// Why an update cannot be installed right now, as a sentence for the
/// window; `None` when it can. Installing restarts the app, so it only
/// happens while nothing is being recorded.
pub fn install_blocker(state: RecorderState) -> Option<&'static str> {
    match state {
        RecorderState::Idle => None,
        RecorderState::Recording => {
            Some("Stop recording to install the update. It is also installed when you quit segcap.")
        }
        // A recording that was interrupted is about to start again on its
        // own, or is starting right now: that is a recording too.
        RecorderState::Resuming => Some(
            "The recording is about to restart on its own. Stop recording to install the update. It is also installed when you quit segcap.",
        ),
        RecorderState::Starting | RecorderState::Stopping => {
            Some("The recorder is busy. Try again in a moment.")
        }
    }
}

/// Checks a downloaded bundle before it is kept: the bytes must verify
/// against `signature` (from the manifest) with the key baked into this
/// build, and the signature must have been made for exactly the version
/// the manifest announced.
///
/// The updater plugin makes the same check, but only binds the version
/// while `requireSignedVersion` is set in tauri.conf.json. This one has no
/// switch: without the binding, a manifest could offer an old, validly
/// signed bundle under a newer version number, which is a downgrade that
/// `decide` cannot see.
pub fn check_download(
    setup: &UpdaterSetup,
    announced_version: &str,
    signature: &str,
    bytes: &[u8],
) -> Result<(), String> {
    crate::update_sig::verify_bundle(bytes, signature, &setup.pubkey, announced_version)
}

/// What asking the channel again, right before installing, came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Recheck<'a> {
    /// The manifest could not be fetched or read.
    Unreachable(&'a str),
    /// The channel offers nothing.
    Nothing,
    /// The channel offers `version`, and `decision` was made about it.
    Offer {
        version: &'a str,
        decision: &'a Decision,
    },
}

/// Whether a bundle downloaded earlier may be installed now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallGate {
    /// The channel still offers exactly this bundle to this install.
    Go,
    /// Not now, but the bundle stays: nothing said it is wrong. The reason
    /// completes "The update could not be installed (...)".
    Keep(String),
    /// Not this bundle any more: drop it.
    Drop(String),
}

/// Decides whether the bundle downloaded for `downloaded` may be installed,
/// from a check of the channel made immediately before.
///
/// A bundle can wait a long time between download and install (until the
/// recorder is idle, or until quit). In that time the channel may have been
/// halted, its rollout narrowed, or the version replaced. So an install
/// needs a fresh answer that still says "take this version".
///
/// Without an answer nothing is installed, whoever asked: not on quit, not
/// on "Install and restart", and not on any unattended path. Being offline
/// is exactly when a halt cannot be seen, and waiting costs little: the
/// bundle is kept (or downloaded again after a restart) and installs the
/// next time the channel can be asked.
pub fn install_gate(downloaded: &str, recheck: Recheck<'_>) -> InstallGate {
    let same_version = |offered: &str| match (
        Version::parse(offered.trim_start_matches('v')),
        Version::parse(downloaded.trim_start_matches('v')),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => offered == downloaded,
    };
    match recheck {
        Recheck::Unreachable(why) => InstallGate::Keep(format!(
            "the update channel could not be asked whether version {downloaded} is still current: {why}"
        )),
        Recheck::Nothing => InstallGate::Drop(format!(
            "the update channel no longer offers version {downloaded}"
        )),
        Recheck::Offer { version, decision } => match decision {
            Decision::Take { .. } if same_version(version) => InstallGate::Go,
            Decision::Take { .. } => InstallGate::Drop(format!(
                "version {version} has replaced version {downloaded}; it is downloaded at the next check"
            )),
            Decision::Halted => InstallGate::Drop(
                "updates on this channel were paused by the publisher".into(),
            ),
            Decision::Held { percent, .. } => InstallGate::Drop(format!(
                "the rollout of version {version} was narrowed to {percent} % of installs and no longer includes this PC"
            )),
            Decision::UpToDate => InstallGate::Drop(format!(
                "the update channel no longer offers version {downloaded}"
            )),
            Decision::Refused(_) => InstallGate::Drop(
                "the update channel's answer could not be used".into(),
            ),
        },
    }
}

/* ------------------------------------------------------------------ */
/* What is kept on disk                                                */
/* ------------------------------------------------------------------ */

/// `<config dir>/update.json`: the install id and the last check. The
/// install id is a random UUID made on first use. It is not the device id
/// or the device token and is never sent anywhere: it only places this
/// install in a rollout bucket.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UpdateRecord {
    pub install_id: String,
    /// Unix seconds of the last check that got an answer.
    pub last_check: Option<u64>,
}

pub struct UpdateStore {
    path: PathBuf,
}

impl UpdateStore {
    pub fn new(config_dir: &Path) -> Self {
        Self {
            path: config_dir.join(UPDATE_FILE),
        }
    }

    /// Loads the record, creating the install id if there is none (first
    /// run, or a file that cannot be read). The second value says why the
    /// id could not be stored, if it could not: it then lasts for this run
    /// only, which moves the install to another rollout bucket next time
    /// and does no other harm.
    pub fn load_or_create(&self) -> (UpdateRecord, Option<String>) {
        let mut record = std::fs::read(&self.path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<UpdateRecord>(&bytes).ok())
            .unwrap_or_default();
        if uuid::Uuid::parse_str(&record.install_id).is_ok() {
            return (record, None);
        }
        record.install_id = uuid::Uuid::new_v4().to_string();
        let warning = self.save(&record).err().map(|e| {
            format!(
                "The update state file {} could not be written ({e}).",
                self.path.display()
            )
        });
        (record, warning)
    }

    pub fn save(&self, record: &UpdateRecord) -> anyhow::Result<()> {
        write_atomic(&self.path, &serde_json::to_vec_pretty(record)?, false)
    }
}

/* ------------------------------------------------------------------ */
/* What the window shows                                               */
/* ------------------------------------------------------------------ */

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdatePhase {
    Idle,
    Checking,
    Downloading,
    /// Downloaded and verified; waiting for a moment to install.
    Ready,
    Installing,
}

/// How the last check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutcomeKind {
    UpToDate,
    Available,
    Held,
    Halted,
    Refused,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Outcome {
    pub kind: OutcomeKind,
    /// One or two sentences for the window.
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AvailableUpdate {
    pub version: String,
    pub notes: Option<String>,
    /// The installed version is older than the channel still supports.
    pub required: bool,
}

/// Everything the About panel shows. Serialized as the `update` event and
/// the result of the update commands.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UpdateStatus {
    /// The running version.
    pub version: String,
    /// `None` for a local build.
    pub channel: Option<Channel>,
    /// Short commit id the build was made from, if it was baked in.
    pub commit: Option<String>,
    /// Whether this build updates itself.
    pub enabled: bool,
    /// Why not, when it does not.
    pub disabled_reason: Option<String>,
    pub phase: UpdatePhase,
    /// Unix seconds of the last check that got an answer.
    pub last_check: Option<u64>,
    pub outcome: Option<Outcome>,
    /// Set from the moment an update is being downloaded until it is
    /// installed or dropped.
    pub available: Option<AvailableUpdate>,
    pub downloaded_bytes: u64,
    pub total_bytes: Option<u64>,
}

/// The update state machine behind [`UpdateStatus`]. The shell calls these
/// in the order things happen and shows `status()` after each.
#[derive(Debug, Clone)]
pub struct UpdateTracker {
    status: UpdateStatus,
}

/// What the shell does after a check was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AfterCheck {
    /// Nothing to do.
    Nothing,
    /// Download the offered bundle.
    Download,
    /// The bundle for this version is already downloaded.
    KeepDownloaded,
    /// Throw away a bundle downloaded earlier: it must not be installed
    /// any more (the channel was halted, the offer changed or was refused).
    DropDownloaded,
}

impl UpdateTracker {
    pub fn new(
        version: &str,
        commit: Option<&str>,
        build: &BuildUpdater,
        last_check: Option<u64>,
    ) -> Self {
        let (enabled, disabled_reason) = match build {
            BuildUpdater::Enabled(_) => (true, None),
            BuildUpdater::Disabled { reason, .. } => (false, Some(reason.clone())),
        };
        Self {
            status: UpdateStatus {
                version: version.to_owned(),
                channel: build.channel(),
                commit: commit
                    .map(str::trim)
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned),
                enabled,
                disabled_reason,
                phase: UpdatePhase::Idle,
                last_check,
                outcome: None,
                available: None,
                downloaded_bytes: 0,
                total_bytes: None,
            },
        }
    }

    pub fn status(&self) -> UpdateStatus {
        self.status.clone()
    }

    /// Whether a check may start now: not while one runs, a download runs
    /// or an install is under way.
    pub fn can_check(&self) -> bool {
        self.status.enabled && matches!(self.status.phase, UpdatePhase::Idle | UpdatePhase::Ready)
    }

    /// A check starts. Returns false (and changes nothing) if it may not.
    pub fn begin_check(&mut self) -> bool {
        if !self.can_check() {
            return false;
        }
        // A downloaded update stays offered while the check runs.
        if self.status.phase == UpdatePhase::Idle {
            self.status.phase = UpdatePhase::Checking;
        }
        true
    }

    fn settle(&mut self) {
        self.status.phase = if self.status.available.is_some() {
            UpdatePhase::Ready
        } else {
            UpdatePhase::Idle
        };
    }

    /// The manifest could not be fetched or read. A bundle downloaded
    /// earlier stays: nothing said it should not be installed.
    pub fn check_failed(&mut self, error: &str) {
        if self.status.phase == UpdatePhase::Installing {
            return;
        }
        self.settle();
        self.status.outcome = Some(Outcome {
            kind: OutcomeKind::Failed,
            message: format!(
                "Could not check for updates ({error}). segcap keeps running this version and tries again later."
            ),
        });
    }

    /// The manifest was read and says there is nothing for this build.
    pub fn check_found_nothing(&mut self, now: u64) -> AfterCheck {
        self.check_answered(now, "", None, &Decision::UpToDate)
    }

    /// The manifest was read and `decision` was made about `offered`.
    ///
    /// A check that was already under way when an install began reports
    /// into the void: the install asks the channel itself, right before the
    /// installer runs, and the answer of an older request must not take the
    /// status out of `Installing` or drop the bundle under it.
    pub fn check_answered(
        &mut self,
        now: u64,
        offered: &str,
        notes: Option<&str>,
        decision: &Decision,
    ) -> AfterCheck {
        if self.status.phase == UpdatePhase::Installing {
            return AfterCheck::Nothing;
        }
        self.status.last_check = Some(now);
        let had = self.status.available.take();
        let (kind, message, after) = match decision {
            Decision::Take { required } => {
                let same = had.as_ref().is_some_and(|a| a.version == offered);
                self.status.available = Some(AvailableUpdate {
                    version: offered.to_owned(),
                    notes: notes
                        .map(str::trim)
                        .filter(|n| !n.is_empty())
                        .map(str::to_owned),
                    required: *required,
                });
                let message = if *required {
                    format!("Version {offered} is available. This version is no longer supported; install the update soon.")
                } else {
                    format!("Version {offered} is available.")
                };
                let after = if same && self.status.phase == UpdatePhase::Ready {
                    AfterCheck::KeepDownloaded
                } else {
                    AfterCheck::Download
                };
                (OutcomeKind::Available, message, after)
            }
            Decision::UpToDate => (
                OutcomeKind::UpToDate,
                "segcap is up to date.".to_owned(),
                AfterCheck::Nothing,
            ),
            Decision::Halted => (
                OutcomeKind::Halted,
                "Updates on this channel are paused by the publisher. Nothing was installed.".to_owned(),
                AfterCheck::Nothing,
            ),
            Decision::Held { percent, .. } => (
                OutcomeKind::Held,
                format!(
                    "Version {offered} is rolling out gradually ({percent} % of installs so far). This PC gets it later."
                ),
                AfterCheck::Nothing,
            ),
            Decision::Refused(Refusal::Downgrade) => (
                OutcomeKind::Refused,
                format!(
                    "The update server offered version {offered}, which is older than this one. segcap never installs an older version; nothing was changed."
                ),
                AfterCheck::Nothing,
            ),
            Decision::Refused(Refusal::WrongChannel) => (
                OutcomeKind::Refused,
                format!(
                    "The update server offered version {offered}, which does not belong to this channel. Nothing was installed."
                ),
                AfterCheck::Nothing,
            ),
            Decision::Refused(Refusal::Invalid(why)) => (
                OutcomeKind::Refused,
                format!(
                    "The update information could not be used ({why}). Nothing was installed."
                ),
                AfterCheck::Nothing,
            ),
        };
        self.status.outcome = Some(Outcome { kind, message });
        let after = match after {
            AfterCheck::Nothing if had.is_some() => AfterCheck::DropDownloaded,
            other => other,
        };
        match after {
            AfterCheck::Download => {
                self.status.phase = UpdatePhase::Downloading;
                self.status.downloaded_bytes = 0;
                self.status.total_bytes = None;
            }
            AfterCheck::KeepDownloaded => self.status.phase = UpdatePhase::Ready,
            AfterCheck::Nothing | AfterCheck::DropDownloaded => {
                self.status.phase = UpdatePhase::Idle
            }
        }
        after
    }

    pub fn download_progress(&mut self, chunk: u64, total: Option<u64>) {
        self.status.downloaded_bytes += chunk;
        self.status.total_bytes = total;
    }

    /// The bundle is downloaded and its signature is good.
    pub fn download_finished(&mut self) {
        self.status.phase = UpdatePhase::Ready;
    }

    /// The bundle could not be downloaded, or its signature is not ours.
    pub fn download_failed(&mut self, error: &str) {
        let version = self
            .status
            .available
            .take()
            .map(|a| a.version)
            .unwrap_or_default();
        self.status.phase = UpdatePhase::Idle;
        self.status.outcome = Some(Outcome {
            kind: OutcomeKind::Failed,
            message: format!(
                "Version {version} could not be downloaded or verified ({error}). Nothing was installed; segcap keeps running this version and tries again later."
            ),
        });
    }

    /// The installer is about to run. Returns false if nothing is ready.
    pub fn begin_install(&mut self) -> bool {
        if self.status.phase != UpdatePhase::Ready {
            return false;
        }
        self.status.phase = UpdatePhase::Installing;
        true
    }

    /// The installer could not be started after the app had already shut
    /// its recorder and tray down for it, so the app starts itself again.
    pub fn install_failed_restarting(&mut self, error: &str) {
        self.status.available = None;
        self.status.phase = UpdatePhase::Idle;
        self.status.outcome = Some(Outcome {
            kind: OutcomeKind::Failed,
            message: format!(
                "The installer could not be started ({error}). Nothing was installed. segcap is restarting in this version and downloads the update again later."
            ),
        });
    }

    /// The update was not installed and the app carries on. With `keep`
    /// the bundle is still offered (the recorder was busy, or the channel
    /// could not be asked); without it the bundle is dropped.
    pub fn install_failed(&mut self, error: &str, keep: bool) {
        if !keep {
            self.status.available = None;
        }
        self.settle();
        self.status.outcome = Some(Outcome {
            kind: OutcomeKind::Failed,
            message: format!(
                "The update could not be installed ({error}). segcap keeps running this version."
            ),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(s: &str) -> Version {
        Version::parse(s).unwrap()
    }

    const ID: &str = "3f1f0c0e-8a52-4a43-9d0e-5f6d2f1b7c11";

    fn open() -> ManifestPolicy {
        ManifestPolicy::default()
    }

    #[test]
    fn a_build_without_channel_or_key_does_not_update() {
        let local = resolve_build(BuildInputs::default());
        assert!(matches!(
            &local,
            BuildUpdater::Disabled { channel: None, reason } if reason.contains("local build")
        ));
        // Empty values, as a workflow without the variable sets them.
        let unsigned = resolve_build(BuildInputs {
            channel: Some("canary"),
            pubkey: Some(""),
            endpoint: Some(""),
        });
        assert!(matches!(
            &unsigned,
            BuildUpdater::Disabled { channel: Some(Channel::Canary), reason } if reason.contains("no update key")
        ));
        assert!(matches!(
            resolve_build(BuildInputs {
                channel: Some("nightly"),
                pubkey: Some("key"),
                endpoint: None
            }),
            BuildUpdater::Disabled { channel: None, .. }
        ));
    }

    #[test]
    fn a_signed_channel_build_uses_its_channel_manifest() {
        let BuildUpdater::Enabled(setup) = resolve_build(BuildInputs {
            channel: Some("stable"),
            pubkey: Some(" key "),
            endpoint: None,
        }) else {
            panic!("enabled");
        };
        assert_eq!(setup.channel, Channel::Stable);
        assert_eq!(setup.pubkey, "key");
        assert_eq!(
            setup.endpoint.as_str(),
            "https://github.com/roshanasingh4/segcap/releases/download/channel-stable/latest.json"
        );
        // A fork names its own endpoint; plain http is never accepted.
        let fork = resolve_build(BuildInputs {
            channel: Some("dev"),
            pubkey: Some("key"),
            endpoint: Some(
                "https://github.com/someone/segcap/releases/download/channel-dev/latest.json",
            ),
        });
        assert!(
            matches!(&fork, BuildUpdater::Enabled(s) if s.endpoint.path().starts_with("/someone/"))
        );
        assert!(matches!(
            resolve_build(BuildInputs {
                channel: Some("dev"),
                pubkey: Some("key"),
                endpoint: Some("http://updates.example/latest.json"),
            }),
            BuildUpdater::Disabled {
                channel: Some(Channel::Dev),
                ..
            }
        ));
    }

    #[test]
    fn versions_name_their_channel() {
        assert_eq!(Channel::of_version(&v("1.2.3")), Some(Channel::Stable));
        assert_eq!(
            Channel::of_version(&v("0.1.0-canary.42")),
            Some(Channel::Canary)
        );
        assert_eq!(Channel::of_version(&v("0.2.0-dev.3")), Some(Channel::Dev));
        // Build metadata does not change the channel.
        assert_eq!(Channel::of_version(&v("1.2.3+7")), Some(Channel::Stable));
        for odd in [
            "1.0.0-beta.1",
            "1.0.0-canary",
            "1.0.0-canary.x",
            "1.0.0-dev.1.2",
        ] {
            assert_eq!(Channel::of_version(&v(odd)), None, "{odd}");
        }
    }

    #[test]
    fn newer_versions_of_the_same_channel_are_taken() {
        let take = Decision::Take { required: false };
        assert_eq!(
            decide(
                &v("0.1.0-canary.9"),
                Channel::Canary,
                ID,
                &v("0.1.0-canary.10"),
                &open()
            ),
            take
        );
        // The base version moved on: still newer.
        assert_eq!(
            decide(
                &v("0.1.0-canary.99"),
                Channel::Canary,
                ID,
                &v("0.2.0-canary.100"),
                &open()
            ),
            take
        );
        assert_eq!(
            decide(&v("0.1.0"), Channel::Stable, ID, &v("0.1.1"), &open()),
            take
        );
        assert_eq!(
            decide(
                &v("0.2.0-dev.3"),
                Channel::Dev,
                ID,
                &v("0.2.0-dev.4"),
                &open()
            ),
            take
        );
        assert_eq!(
            decide(&v("0.1.0"), Channel::Stable, ID, &v("0.1.0"), &open()),
            Decision::UpToDate
        );
        // Build metadata is not a difference.
        assert_eq!(
            decide(&v("0.1.0+1"), Channel::Stable, ID, &v("0.1.0+2"), &open()),
            Decision::UpToDate
        );
    }

    #[test]
    fn an_older_version_is_refused_whatever_the_manifest_says() {
        let pushy = ManifestPolicy {
            min_supported: Some(v("9.0.0")),
            ..open()
        };
        for (current, offered, channel) in [
            ("0.1.1", "0.1.0", Channel::Stable),
            ("0.1.0-canary.10", "0.1.0-canary.9", Channel::Canary),
            ("0.2.0-canary.3", "0.1.0-canary.900", Channel::Canary),
        ] {
            assert_eq!(
                decide(&v(current), channel, ID, &v(offered), &pushy),
                Decision::Refused(Refusal::Downgrade),
                "{current} -> {offered}"
            );
        }
    }

    #[test]
    fn another_channels_version_is_refused() {
        let wrong = Decision::Refused(Refusal::WrongChannel);
        // A stable build is never moved to a pre-release, and the reverse.
        assert_eq!(
            decide(
                &v("0.1.0"),
                Channel::Stable,
                ID,
                &v("0.2.0-canary.5"),
                &open()
            ),
            wrong
        );
        assert_eq!(
            decide(
                &v("0.1.0-canary.5"),
                Channel::Canary,
                ID,
                &v("0.1.0"),
                &open()
            ),
            wrong
        );
        assert_eq!(
            decide(
                &v("0.1.0-dev.5"),
                Channel::Dev,
                ID,
                &v("0.1.0-canary.6"),
                &open()
            ),
            wrong
        );
        // The manifest of another channel, even with a fitting version.
        let other = ManifestPolicy {
            channel: Some("dev".into()),
            ..open()
        };
        assert_eq!(
            decide(&v("0.1.0"), Channel::Stable, ID, &v("0.1.1"), &other),
            wrong
        );
    }

    #[test]
    fn a_halt_stops_everyone_even_below_min_supported() {
        let halted = ManifestPolicy {
            halted: true,
            min_supported: Some(v("0.1.5")),
            ..open()
        };
        assert_eq!(
            decide(&v("0.1.0"), Channel::Stable, ID, &v("0.2.0"), &halted),
            Decision::Halted
        );
    }

    #[test]
    fn the_rollout_percentage_holds_back_installs_outside_it() {
        let offered = v("0.2.0");
        let bucket = rollout_bucket(ID, &offered);
        let at = |percent: u8| {
            decide(
                &v("0.1.0"),
                Channel::Stable,
                ID,
                &offered,
                &ManifestPolicy {
                    rollout_percent: percent,
                    ..open()
                },
            )
        };
        assert_eq!(at(0), Decision::Held { bucket, percent: 0 });
        assert_eq!(
            at(bucket),
            Decision::Held {
                bucket,
                percent: bucket
            }
        );
        assert_eq!(at(bucket + 1), Decision::Take { required: false });
        assert_eq!(at(100), Decision::Take { required: false });
        // An install the channel no longer supports is not held back.
        let required = ManifestPolicy {
            rollout_percent: 0,
            min_supported: Some(v("0.1.5")),
            ..open()
        };
        assert_eq!(
            decide(&v("0.1.0"), Channel::Stable, ID, &offered, &required),
            Decision::Take { required: true }
        );
        // At the supported floor itself the rollout applies again.
        assert!(matches!(
            decide(&v("0.1.5"), Channel::Stable, ID, &offered, &required),
            Decision::Held { .. }
        ));
    }

    #[test]
    fn buckets_are_stable_spread_out_and_differ_per_version() {
        let version = v("0.2.0");
        assert_eq!(rollout_bucket(ID, &version), rollout_bucket(ID, &version));
        // Build metadata does not move an install.
        assert_eq!(
            rollout_bucket(ID, &version),
            rollout_bucket(ID, &v("0.2.0+5"))
        );
        let mut counts = [0u32; 100];
        let mut moved = 0;
        for i in 0..20_000u32 {
            let id = format!("install-{i}");
            let b = rollout_bucket(&id, &version);
            assert!(b < 100);
            counts[b as usize] += 1;
            if b != rollout_bucket(&id, &v("0.2.1")) {
                moved += 1;
            }
        }
        // 200 expected per bucket; far outside this would be a broken hash.
        assert!(counts.iter().all(|c| (120..=280).contains(c)), "{counts:?}");
        // A different set of installs goes first for another version.
        assert!(moved > 19_000, "{moved}");
        // A quarter of installs is inside a 25 % rollout.
        let inside: u32 = counts[..25].iter().sum();
        assert!((4_500..=5_500).contains(&inside), "{inside}");
    }

    #[test]
    fn manifest_fields_default_open_and_fail_closed() {
        let plain = serde_json::json!({ "version": "0.1.1", "platforms": {} });
        assert_eq!(ManifestPolicy::from_manifest(&plain).unwrap(), open());
        let full = serde_json::json!({
            "channel": "stable", "rollout_percent": 25, "halted": true,
            "min_supported": "v0.1.0"
        });
        assert_eq!(
            ManifestPolicy::from_manifest(&full).unwrap(),
            ManifestPolicy {
                channel: Some("stable".into()),
                rollout_percent: 25,
                halted: true,
                min_supported: Some(v("0.1.0")),
            }
        );
        let nulls = serde_json::json!({ "min_supported": null, "channel": null });
        assert_eq!(ManifestPolicy::from_manifest(&nulls).unwrap(), open());
        for broken in [
            serde_json::json!({ "rollout_percent": 101 }),
            serde_json::json!({ "rollout_percent": -1 }),
            serde_json::json!({ "rollout_percent": "50" }),
            serde_json::json!({ "rollout_percent": 12.5 }),
            serde_json::json!({ "halted": "false" }),
            serde_json::json!({ "halted": 0 }),
            serde_json::json!({ "min_supported": "soon" }),
            serde_json::json!({ "channel": 3 }),
        ] {
            assert!(ManifestPolicy::from_manifest(&broken).is_err(), "{broken}");
            assert!(matches!(
                decide_from_manifest("0.1.0", Channel::Stable, ID, "0.2.0", &broken),
                Decision::Refused(Refusal::Invalid(_))
            ));
        }
        assert_eq!(
            decide_from_manifest("0.1.0", Channel::Stable, ID, "v0.2.0", &plain),
            Decision::Take { required: false }
        );
        assert!(matches!(
            decide_from_manifest("0.1.0", Channel::Stable, ID, "latest", &plain),
            Decision::Refused(Refusal::Invalid(_))
        ));
    }

    #[test]
    fn checks_wait_after_launch_and_are_spread_out() {
        let s = Schedule::default();
        let now = 1_800_000_000;
        // Never at once, never all at the same second.
        assert_eq!(s.first_delay(None, now, 0.0), Duration::from_secs(45));
        assert_eq!(s.first_delay(None, now, 0.5), Duration::from_secs(75));
        assert!(s.first_delay(None, now, 1.0) <= Duration::from_secs(105));
        // Restarting the app does not check again within ten minutes.
        assert_eq!(
            s.first_delay(Some(now - 120), now, 0.0),
            Duration::from_secs(480)
        );
        assert_eq!(
            s.first_delay(Some(now - 3600), now, 0.0),
            Duration::from_secs(45)
        );
        // A clock that was set back does not postpone the check.
        assert_eq!(
            s.first_delay(Some(now + 86_400), now, 0.0),
            Duration::from_secs(45)
        );
        assert_eq!(s.next_delay(true, 0.0), Duration::from_secs(4 * 3600));
        assert_eq!(
            s.next_delay(true, 0.5),
            Duration::from_secs(4 * 3600 + 1800)
        );
        assert_eq!(s.next_delay(false, 0.0), Duration::from_secs(20 * 60));
        // Out-of-range jitter is clamped, not trusted.
        assert_eq!(s.next_delay(true, 7.0), Duration::from_secs(5 * 3600));
        for _ in 0..1000 {
            let u = random_unit();
            assert!((0.0..1.0).contains(&u), "{u}");
        }
    }

    #[test]
    fn installing_waits_for_the_recorder() {
        assert_eq!(install_blocker(RecorderState::Idle), None);
        assert!(install_blocker(RecorderState::Recording)
            .unwrap()
            .contains("Stop recording"));
        assert!(install_blocker(RecorderState::Starting).is_some());
        assert!(install_blocker(RecorderState::Stopping).is_some());
        // A restart that is pending or under way is a recording: the
        // install waits for it like for any other.
        assert!(install_blocker(RecorderState::Resuming)
            .unwrap()
            .contains("Stop recording"));
    }

    #[test]
    fn the_install_id_is_created_once_and_survives() {
        let dir = tempfile::tempdir().unwrap();
        let store = UpdateStore::new(dir.path());
        let (first, warn) = store.load_or_create();
        assert!(warn.is_none());
        assert!(uuid::Uuid::parse_str(&first.install_id).is_ok());
        assert_eq!(first.last_check, None);
        let mut seen = first.clone();
        seen.last_check = Some(1_800_000_000);
        store.save(&seen).unwrap();
        let (again, _) = store.load_or_create();
        assert_eq!(again, seen);
        // A broken file gets a new id instead of stopping the app.
        std::fs::write(dir.path().join(UPDATE_FILE), b"{ not json").unwrap();
        let (fresh, warn) = store.load_or_create();
        assert!(warn.is_none());
        assert_ne!(fresh.install_id, first.install_id);
        // So does a file whose id was edited into something else.
        std::fs::write(dir.path().join(UPDATE_FILE), br#"{"install_id":"me"}"#).unwrap();
        assert!(uuid::Uuid::parse_str(&store.load_or_create().0.install_id).is_ok());
    }

    #[test]
    fn an_unwritable_state_file_is_reported_not_fatal() {
        let dir = tempfile::tempdir().unwrap();
        // The config "directory" is a file: nothing can be created in it.
        let blocked = dir.path().join("blocked");
        std::fs::write(&blocked, b"").unwrap();
        let (record, warn) = UpdateStore::new(&blocked).load_or_create();
        assert!(uuid::Uuid::parse_str(&record.install_id).is_ok());
        assert!(warn.unwrap().contains("could not be written"));
    }

    fn enabled() -> BuildUpdater {
        resolve_build(BuildInputs {
            channel: Some("stable"),
            pubkey: Some("key"),
            endpoint: None,
        })
    }

    #[test]
    fn tracker_walks_from_check_to_ready() {
        let mut t = UpdateTracker::new("0.1.0", Some("abc1234"), &enabled(), None);
        let s = t.status();
        assert!(s.enabled && s.channel == Some(Channel::Stable));
        assert_eq!(s.commit.as_deref(), Some("abc1234"));
        assert!(t.begin_check());
        assert_eq!(t.status().phase, UpdatePhase::Checking);
        // No second check while one runs.
        assert!(!t.begin_check());
        let take = Decision::Take { required: false };
        assert_eq!(
            t.check_answered(100, "0.2.0", Some(" Fixes. "), &take),
            AfterCheck::Download
        );
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Downloading);
        assert_eq!(s.last_check, Some(100));
        assert_eq!(
            s.available.as_ref().unwrap().notes.as_deref(),
            Some("Fixes.")
        );
        assert!(!t.begin_check());
        assert!(!t.begin_install());
        t.download_progress(10, Some(30));
        t.download_progress(20, Some(30));
        assert_eq!(t.status().downloaded_bytes, 30);
        t.download_finished();
        assert_eq!(t.status().phase, UpdatePhase::Ready);
        // A later check that offers the same version downloads nothing new.
        assert!(t.begin_check());
        assert_eq!(t.status().phase, UpdatePhase::Ready);
        assert_eq!(
            t.check_answered(200, "0.2.0", None, &take),
            AfterCheck::KeepDownloaded
        );
        // A newer offer replaces the downloaded one.
        assert!(t.begin_check());
        assert_eq!(
            t.check_answered(300, "0.2.1", None, &take),
            AfterCheck::Download
        );
        t.download_finished();
        assert!(t.begin_install());
        assert_eq!(t.status().phase, UpdatePhase::Installing);
        assert!(!t.begin_check());
    }

    #[test]
    fn a_halt_after_the_download_drops_the_bundle() {
        let mut t = UpdateTracker::new("0.1.0", None, &enabled(), None);
        t.begin_check();
        t.check_answered(1, "0.2.0", None, &Decision::Take { required: false });
        t.download_finished();
        t.begin_check();
        assert_eq!(
            t.check_answered(2, "0.2.0", None, &Decision::Halted),
            AfterCheck::DropDownloaded
        );
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Idle);
        assert!(s.available.is_none());
        assert_eq!(s.outcome.unwrap().kind, OutcomeKind::Halted);
        assert!(!t.begin_install());
    }

    #[test]
    fn failures_leave_the_app_on_its_version_and_say_so() {
        let mut t = UpdateTracker::new("0.1.0", None, &enabled(), Some(5));
        t.begin_check();
        t.check_failed("the server is unreachable");
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Idle);
        // Only an answered check moves the time.
        assert_eq!(s.last_check, Some(5));
        let o = s.outcome.unwrap();
        assert_eq!(o.kind, OutcomeKind::Failed);
        assert!(o.message.contains("keeps running"), "{}", o.message);

        t.begin_check();
        t.check_answered(9, "0.2.0", None, &Decision::Take { required: true });
        assert!(t
            .status()
            .outcome
            .unwrap()
            .message
            .contains("no longer supported"));
        t.download_failed("the signature does not match");
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Idle);
        assert!(s.available.is_none());
        let o = s.outcome.unwrap();
        assert!(o.message.contains("0.2.0") && o.message.contains("Nothing was installed"));

        // A failed check keeps a bundle that is already verified.
        t.begin_check();
        t.check_answered(10, "0.2.0", None, &Decision::Take { required: false });
        t.download_finished();
        t.begin_check();
        t.check_failed("timeout");
        assert_eq!(t.status().phase, UpdatePhase::Ready);
        // An install that could not start because the recorder was busy
        // keeps it too; one that failed outright drops it.
        assert!(t.begin_install());
        t.install_failed("a recording is running", true);
        assert_eq!(t.status().phase, UpdatePhase::Ready);
        assert!(t.begin_install());
        t.install_failed("the installer could not be started", false);
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Idle);
        assert!(s.available.is_none());
    }

    #[test]
    fn refusals_are_said_in_words() {
        let mut t = UpdateTracker::new("0.2.0", None, &enabled(), None);
        for (decision, needle) in [
            (
                Decision::Refused(Refusal::Downgrade),
                "never installs an older version",
            ),
            (
                Decision::Refused(Refusal::WrongChannel),
                "does not belong to this channel",
            ),
            (
                Decision::Refused(Refusal::Invalid("x".into())),
                "could not be used",
            ),
            (
                Decision::Held {
                    bucket: 80,
                    percent: 25,
                },
                "25 % of installs",
            ),
            (Decision::UpToDate, "up to date"),
        ] {
            t.begin_check();
            assert_eq!(
                t.check_answered(1, "0.1.0", None, &decision),
                AfterCheck::Nothing
            );
            let o = t.status().outcome.unwrap();
            assert!(o.message.contains(needle), "{}", o.message);
            assert_eq!(t.status().phase, UpdatePhase::Idle);
        }
    }

    #[test]
    fn a_disabled_build_never_checks() {
        let mut t = UpdateTracker::new(
            "0.1.0",
            Some("  "),
            &resolve_build(BuildInputs::default()),
            None,
        );
        assert!(!t.begin_check());
        let s = t.status();
        assert!(!s.enabled && s.channel.is_none() && s.commit.is_none());
        assert!(s.disabled_reason.unwrap().contains("local build"));
    }

    /// A tracker with version 0.2.0 downloaded and ready to install.
    fn ready() -> UpdateTracker {
        let mut t = UpdateTracker::new("0.1.0", None, &enabled(), Some(5));
        assert!(t.begin_check());
        t.check_answered(100, "0.2.0", None, &Decision::Take { required: false });
        t.download_finished();
        assert_eq!(t.status().phase, UpdatePhase::Ready);
        t
    }

    #[test]
    fn a_check_in_flight_does_not_disturb_an_install() {
        // The check starts while the bundle is ready; the install begins
        // before the answer is back.
        for answer in ["failed", "halted", "newer", "same", "nothing"] {
            let mut t = ready();
            assert!(t.begin_check());
            assert!(t.begin_install());
            let before = t.status();
            let after = match answer {
                "failed" => {
                    t.check_failed("timed out");
                    AfterCheck::Nothing
                }
                "halted" => t.check_answered(200, "0.2.0", None, &Decision::Halted),
                "newer" => {
                    t.check_answered(200, "0.3.0", None, &Decision::Take { required: false })
                }
                "same" => t.check_answered(200, "0.2.0", None, &Decision::Take { required: true }),
                _ => t.check_found_nothing(200),
            };
            // Nothing for the shell to do (in particular: no dropping of
            // the bundle that is being installed), and nothing changed.
            assert_eq!(after, AfterCheck::Nothing, "{answer}");
            assert_eq!(t.status(), before, "{answer}");
            assert_eq!(t.status().phase, UpdatePhase::Installing, "{answer}");
            // No new check starts while installing either.
            assert!(!t.begin_check(), "{answer}");
        }
    }

    #[test]
    fn a_failed_install_says_what_happens_next() {
        // The app carries on: the message says so.
        let mut t = ready();
        assert!(t.begin_install());
        t.install_failed("the recorder did not come to rest", true);
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Ready);
        assert!(s.outcome.unwrap().message.contains("keeps running"));
        // The app had already shut down for the installer: it restarts,
        // and the message does not claim it keeps running.
        let mut t = ready();
        assert!(t.begin_install());
        t.install_failed_restarting("ShellExecuteW failed with code 5");
        let s = t.status();
        assert_eq!(s.phase, UpdatePhase::Idle);
        assert!(s.available.is_none());
        let message = s.outcome.unwrap().message;
        assert!(message.contains("restarting") && !message.contains("keeps running"));
        assert!(message.contains("code 5"), "{message}");
    }

    #[test]
    fn a_downloaded_bundle_installs_only_if_the_channel_still_offers_it() {
        let take = Decision::Take { required: false };
        let offer = |version, decision| Recheck::Offer { version, decision };
        assert_eq!(
            install_gate("0.2.0", offer("0.2.0", &take)),
            InstallGate::Go
        );
        assert_eq!(
            install_gate("0.2.0", offer("v0.2.0", &take)),
            InstallGate::Go
        );
        assert_eq!(
            install_gate("0.2.0", offer("0.2.0", &Decision::Take { required: true })),
            InstallGate::Go
        );

        // Halted, narrowed, replaced, withdrawn or unusable since the
        // download: the bundle is dropped.
        let held = Decision::Held {
            bucket: 60,
            percent: 5,
        };
        let refused = Decision::Refused(Refusal::Invalid("rollout_percent".into()));
        for (recheck, needle) in [
            (offer("0.2.0", &Decision::Halted), "paused"),
            (offer("0.2.0", &held), "5 %"),
            (offer("0.3.0", &take), "0.3.0 has replaced version 0.2.0"),
            (offer("0.2.0", &Decision::UpToDate), "no longer offers"),
            (
                offer("0.1.0", &Decision::Refused(Refusal::Downgrade)),
                "could not be used",
            ),
            (offer("0.2.0", &refused), "could not be used"),
            (Recheck::Nothing, "no longer offers"),
        ] {
            match install_gate("0.2.0", recheck) {
                InstallGate::Drop(why) => assert!(why.contains(needle), "{why}"),
                other => panic!("{recheck:?} gave {other:?}"),
            }
        }
    }

    #[test]
    fn nothing_is_installed_without_a_fresh_answer_from_the_channel() {
        // Offline is when a halt cannot be seen. The bundle is kept for
        // the next attempt.
        match install_gate("0.2.0", Recheck::Unreachable("dns error")) {
            InstallGate::Keep(why) => {
                assert!(
                    why.contains("could not be asked") && why.contains("dns error"),
                    "{why}"
                )
            }
            other => panic!("{other:?}"),
        }
    }

    fn setup_with(pubkey: &str) -> UpdaterSetup {
        match resolve_build(BuildInputs {
            channel: Some("canary"),
            pubkey: Some(pubkey),
            endpoint: None,
        }) {
            BuildUpdater::Enabled(setup) => setup,
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_download_is_kept_only_if_it_was_signed_for_the_announced_version() {
        use crate::update_sig::testkit::signed;
        let bytes = b"installer bytes";
        let (pubkey, sig) = signed(
            bytes,
            "timestamp:1800000000\tfile:segcap_0.2.0-canary.7_x64-setup.exe\tversion:0.2.0-canary.7",
        );
        let setup = setup_with(&pubkey);
        check_download(&setup, "0.2.0-canary.7", &sig, bytes).unwrap();

        // An old bundle with its own good signature, announced under a
        // newer version number: the downgrade a manifest could attempt.
        let e = check_download(&setup, "0.2.0-canary.9", &sig, bytes).unwrap_err();
        assert!(e.contains("made for version 0.2.0-canary.7"), "{e}");
        // Other bytes, or a signature by another key.
        assert!(check_download(&setup, "0.2.0-canary.7", &sig, b"other bytes").is_err());
        let (other_key, _) = signed(bytes, "version:0.2.0-canary.7");
        assert!(check_download(&setup_with(&other_key), "0.2.0-canary.7", &sig, bytes).is_err());
    }

    #[test]
    fn a_download_whose_signature_names_no_version_is_refused() {
        // This is what the updater plugin lets through when
        // `requireSignedVersion` is missing from tauri.conf.json. Here
        // there is no switch.
        use crate::update_sig::testkit::signed;
        let bytes = b"installer bytes";
        let (pubkey, sig) = signed(bytes, "timestamp:1800000000\tfile:segcap-setup.exe");
        let e = check_download(&setup_with(&pubkey), "0.2.0-canary.7", &sig, bytes).unwrap_err();
        assert!(e.contains("names no version"), "{e}");
    }
}
