//! When uploads run, how fast, and why they wait, in words the window
//! can show.
//!
//! Recording is the urgent part; uploading can wait for a better moment.
//! [`plan`] decides from the settings and a few facts about the machine:
//!
//! - **Paused by the user** (`paused`): nothing is uploaded until they
//!   resume.
//! - **On battery**: recording continues, uploads wait for mains power,
//!   unless `on_battery` allows them. A laptop on battery is usually also
//!   away from its fast network.
//! - **Metered connection** (tethering, mobile broadband, a Wi-Fi the
//!   user marked as metered): by default uploads wait. `metered` can
//!   instead cap them at `metered_limit_kbps`, or allow them as on any
//!   connection.
//! - **Bandwidth cap** (`limit_kbps`, 0 for none): a token bucket over
//!   all segment uploads together.
//!
//! "Wait" means segment bytes: the device still says hello to the server
//! and registers sessions, which costs a few hundred bytes a minute.
//! Nothing recorded is deleted or given up while uploads wait; the
//! backlog quota ([`crate::disk`]) is what bounds it.
//!
//! Uploads can also be held up because the server no longer accepts this
//! device. The status carries one typed reason ([`UploadWait`]) and the
//! sentence that goes with it, so the window never has to guess from an
//! error string.

use serde::{Deserialize, Serialize};

/// What to do on a metered connection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MeteredPolicy {
    /// Uploads wait for an unmetered connection.
    #[default]
    Pause,
    /// Uploads run, capped at `metered_limit_kbps`.
    Limit,
    /// Uploads run as on any connection.
    Allow,
}

/// The largest cap that can be set, in kbit/s (100 Gbit/s).
pub const MAX_LIMIT_KBPS: u32 = 100_000_000;
/// The smallest cap other than "none", in kbit/s. Below this a single
/// part of a segment would take longer than its upload URL is valid.
pub const MIN_LIMIT_KBPS: u32 = 64;

/// The user's choices about uploads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UploadSettings {
    /// Uploads are paused until the user resumes them.
    pub paused: bool,
    /// Upload cap in kbit/s over all segments; 0 is no cap.
    pub limit_kbps: u32,
    pub metered: MeteredPolicy,
    /// The cap on a metered connection when `metered` is `limit`, in
    /// kbit/s.
    pub metered_limit_kbps: u32,
    /// Upload while the PC runs on battery.
    pub on_battery: bool,
}

impl Default for UploadSettings {
    fn default() -> Self {
        Self {
            paused: false,
            limit_kbps: 0,
            metered: MeteredPolicy::Pause,
            metered_limit_kbps: 1000,
            on_battery: false,
        }
    }
}

impl UploadSettings {
    pub fn validate(&self) -> Result<(), String> {
        let ok = |kbps: u32| (MIN_LIMIT_KBPS..=MAX_LIMIT_KBPS).contains(&kbps);
        if self.limit_kbps != 0 && !ok(self.limit_kbps) {
            return Err(format!(
                "Set the upload limit to at least {} Mbit/s, or 0 for no limit.",
                f64::from(MIN_LIMIT_KBPS) / 1000.0
            ));
        }
        if !ok(self.metered_limit_kbps) {
            return Err(format!(
                "Set the limit for metered connections to at least {} Mbit/s.",
                f64::from(MIN_LIMIT_KBPS) / 1000.0
            ));
        }
        Ok(())
    }
}

/// kbit/s to bytes per second.
pub fn kbps_to_bytes_per_sec(kbps: u32) -> u64 {
    u64::from(kbps) * 1000 / 8
}

/// Why nothing is being uploaded although there is a server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadWait {
    /// The server does not accept the device token (401), or the token is
    /// missing from the credential store: the device has to be enrolled
    /// again. Recording continues on this PC meanwhile.
    NeedsEnrollment,
    /// The user paused uploads.
    Paused,
    /// The connection is metered and the setting says to wait.
    Metered,
    /// The PC runs on battery and the setting says to wait.
    Battery,
}

impl UploadWait {
    /// Stable code, also used for the `error` event.
    pub fn code(self) -> &'static str {
        match self {
            Self::NeedsEnrollment => "needs_enrollment",
            Self::Paused => "paused",
            Self::Metered => "metered",
            Self::Battery => "battery",
        }
    }

    /// One or two sentences: what is the matter and what to do.
    pub fn message(self) -> &'static str {
        match self {
            Self::NeedsEnrollment => {
                "This device needs to be enrolled again: the server no longer accepts it. Recordings stay on this PC and are uploaded after the device is enrolled again."
            }
            Self::Paused => "Uploads are paused. Recordings stay on this PC until uploads are resumed.",
            Self::Metered => {
                "Uploads wait for an unmetered connection: this one is metered. Recordings stay on this PC meanwhile. Settings can allow uploads on metered connections."
            }
            Self::Battery => {
                "Uploads wait for mains power: this PC runs on battery. Recordings stay on this PC meanwhile. Settings can allow uploads on battery."
            }
        }
    }
}

/// What the engine knows that decides whether uploads wait.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadFacts {
    /// The server answered that it does not accept the device token, or
    /// there is an enrollment without a token.
    pub token_refused: bool,
    /// Windows says the connection is metered. False when unknown.
    pub metered: bool,
    /// The PC runs on battery. False when unknown.
    pub on_battery: bool,
}

/// What the uploader is told, and what the user is told.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct UploadPlan {
    /// Segment uploads are held back.
    pub hold: bool,
    /// The cap in bytes per second; 0 is none.
    pub bytes_per_sec: u64,
    /// The one reason shown, if uploads wait.
    pub waiting: Option<UploadWait>,
}

/// Decides. The reasons are looked at in the order the user can act on
/// them: enrolling again comes first (nothing else matters until then),
/// then their own pause, then the conditions of the machine.
pub fn plan(settings: &UploadSettings, facts: UploadFacts) -> UploadPlan {
    let mut bytes_per_sec = kbps_to_bytes_per_sec(settings.limit_kbps);
    let mut hold = None;
    if settings.paused {
        hold = Some(UploadWait::Paused);
    }
    if facts.metered {
        match settings.metered {
            MeteredPolicy::Pause => hold = hold.or(Some(UploadWait::Metered)),
            MeteredPolicy::Limit => {
                // The lower of the two caps.
                let metered = kbps_to_bytes_per_sec(settings.metered_limit_kbps);
                bytes_per_sec = if bytes_per_sec == 0 {
                    metered
                } else {
                    bytes_per_sec.min(metered)
                };
            }
            MeteredPolicy::Allow => {}
        }
    }
    if facts.on_battery && !settings.on_battery {
        hold = hold.or(Some(UploadWait::Battery));
    }
    UploadPlan {
        hold: hold.is_some(),
        bytes_per_sec,
        waiting: if facts.token_refused {
            Some(UploadWait::NeedsEnrollment)
        } else {
            hold
        },
    }
}

/// The uploads part of the status.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadsStatus {
    /// Why uploads wait, while they do.
    pub waiting: Option<UploadWait>,
    /// The sentence that goes with `waiting`.
    pub message: Option<String>,
    /// The device has to be enrolled again before anything is uploaded.
    pub needs_enrollment: bool,
    /// Sessions the server refuses for this device (for example sessions
    /// it holds under an earlier enrollment). Their segments stay on this
    /// PC and are offered again every hour.
    pub refused_sessions: u32,
    /// The user paused uploads (the setting).
    pub paused: bool,
    /// The cap in force, in bytes per second; 0 is none. On a metered
    /// connection with the `limit` policy this is the metered cap.
    pub limit_bytes_per_sec: u64,
    /// Windows says the connection is metered.
    pub metered: bool,
    /// The PC runs on battery.
    pub on_battery: bool,
}

impl UploadsStatus {
    pub fn of(settings: &UploadSettings, facts: UploadFacts, refused_sessions: u32) -> Self {
        let plan = plan(settings, facts);
        Self {
            waiting: plan.waiting,
            message: plan.waiting.map(|w| w.message().to_string()),
            needs_enrollment: plan.waiting == Some(UploadWait::NeedsEnrollment),
            refused_sessions,
            paused: settings.paused,
            limit_bytes_per_sec: plan.bytes_per_sec,
            metered: facts.metered,
            on_battery: facts.on_battery,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const QUIET: UploadFacts = UploadFacts {
        token_refused: false,
        metered: false,
        on_battery: false,
    };

    #[test]
    fn by_default_uploads_run_uncapped_on_mains_and_an_unmetered_network() {
        let s = UploadSettings::default();
        assert_eq!(plan(&s, QUIET), UploadPlan::default());
        assert_eq!(UploadsStatus::of(&s, QUIET, 0), UploadsStatus::default());
    }

    #[test]
    fn a_refused_token_asks_for_enrollment_before_anything_else() {
        let s = UploadSettings {
            paused: true,
            ..UploadSettings::default()
        };
        let facts = UploadFacts {
            token_refused: true,
            metered: true,
            on_battery: true,
        };
        let st = UploadsStatus::of(&s, facts, 2);
        assert_eq!(st.waiting, Some(UploadWait::NeedsEnrollment));
        assert!(st.needs_enrollment);
        assert!(st
            .message
            .as_deref()
            .unwrap()
            .starts_with("This device needs to be enrolled again"));
        assert_eq!(st.refused_sessions, 2);
        // Still held for the other reasons once enrolled.
        assert!(plan(&s, facts).hold);
        assert_eq!(
            serde_json::to_string(&UploadWait::NeedsEnrollment).unwrap(),
            "\"needs_enrollment\""
        );
    }

    #[test]
    fn the_users_pause_holds_uploads_and_is_named_first() {
        let s = UploadSettings {
            paused: true,
            ..UploadSettings::default()
        };
        let p = plan(&s, QUIET);
        assert!(p.hold);
        assert_eq!(p.waiting, Some(UploadWait::Paused));
        // Also when the machine has reasons of its own: resuming is the
        // thing the user can do right now.
        let p = plan(
            &s,
            UploadFacts {
                metered: true,
                on_battery: true,
                ..QUIET
            },
        );
        assert_eq!(p.waiting, Some(UploadWait::Paused));
    }

    #[test]
    fn a_metered_connection_waits_by_default_and_can_be_capped_or_allowed() {
        let metered = UploadFacts {
            metered: true,
            ..QUIET
        };
        let mut s = UploadSettings::default();
        let p = plan(&s, metered);
        assert!(p.hold);
        assert_eq!(p.waiting, Some(UploadWait::Metered));

        s.metered = MeteredPolicy::Limit;
        let p = plan(&s, metered);
        assert!(!p.hold);
        assert_eq!(p.waiting, None);
        // 1 Mbit/s is 125 kB/s.
        assert_eq!(p.bytes_per_sec, 125_000);
        // The lower cap wins, either way round.
        s.limit_kbps = 400;
        assert_eq!(plan(&s, metered).bytes_per_sec, 50_000);
        s.limit_kbps = 8000;
        assert_eq!(plan(&s, metered).bytes_per_sec, 125_000);
        // Off the metered connection the user's own cap is back.
        assert_eq!(plan(&s, QUIET).bytes_per_sec, 1_000_000);

        s.metered = MeteredPolicy::Allow;
        let p = plan(&s, metered);
        assert!(!p.hold);
        assert_eq!(p.bytes_per_sec, 1_000_000);
    }

    #[test]
    fn on_battery_uploads_wait_unless_allowed() {
        let battery = UploadFacts {
            on_battery: true,
            ..QUIET
        };
        let mut s = UploadSettings::default();
        let p = plan(&s, battery);
        assert!(p.hold);
        assert_eq!(p.waiting, Some(UploadWait::Battery));
        let st = UploadsStatus::of(&s, battery, 0);
        assert!(st.on_battery && !st.paused);
        assert!(st.message.unwrap().contains("mains power"));

        s.on_battery = true;
        assert_eq!(plan(&s, battery), UploadPlan::default());
        // Metered is said before battery: tethering on the train is both.
        s.on_battery = false;
        let both = UploadFacts {
            metered: true,
            on_battery: true,
            ..QUIET
        };
        assert_eq!(plan(&s, both).waiting, Some(UploadWait::Metered));
    }

    #[test]
    fn caps_have_a_floor_and_zero_means_none() {
        let mut s = UploadSettings::default();
        assert!(s.validate().is_ok());
        s.limit_kbps = 10;
        assert!(s.validate().unwrap_err().contains("0.064 Mbit/s"));
        s.limit_kbps = 64;
        assert!(s.validate().is_ok());
        s.limit_kbps = MAX_LIMIT_KBPS + 1;
        assert!(s.validate().is_err());
        s.limit_kbps = 0;
        s.metered_limit_kbps = 0;
        assert!(s.validate().is_err());
        assert_eq!(kbps_to_bytes_per_sec(8), 1000);
        assert_eq!(kbps_to_bytes_per_sec(0), 0);
    }

    #[test]
    fn every_reason_has_a_code_and_a_sentence() {
        for (wait, code) in [
            (UploadWait::NeedsEnrollment, "needs_enrollment"),
            (UploadWait::Paused, "paused"),
            (UploadWait::Metered, "metered"),
            (UploadWait::Battery, "battery"),
        ] {
            assert_eq!(wait.code(), code);
            assert_eq!(serde_json::to_string(&wait).unwrap(), format!("\"{code}\""));
            assert!(wait.message().ends_with('.'));
        }
        // Old settings files have no `uploads` at all, or only some of it.
        let partial: UploadSettings = serde_json::from_str(r#"{"limit_kbps": 2000}"#).unwrap();
        assert_eq!(partial.limit_kbps, 2000);
        assert_eq!(partial.metered, MeteredPolicy::Pause);
        assert!(!partial.on_battery);
    }
}
