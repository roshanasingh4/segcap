//! Whether a recording was meant to be running when the app last ended,
//! and whether the next launch may start it again.
//!
//! A recording that the user started and never stopped is an intent that
//! outlives the process: the PC restarts for an update, the user signs
//! out, the power fails. With the user's consent
//! ([`StartupSettings::resume_recording`], off by default) the next launch
//! starts recording again, in a new session.
//!
//! The intent is one small file, `intent.json`, in the config folder. It
//! is written when the intent changes, not when the app exits, so it is
//! also right after a crash.
//!
//! What sets and clears it:
//!
//! - a recording the user starts sets it, once the recorder runs;
//! - Stop clears it, from the window or the tray, and so does quitting
//!   the app: both are the user saying "no more". Their Stop clears it
//!   whenever it is pressed and whatever it is answered: also while the
//!   app seals for an install or a shutdown, also when the recorder is
//!   busy or already idle;
//! - a stop made *for* the user keeps it: the seal before an update is
//!   installed or before Windows ends the session
//!   ([`crate::engine::Engine::stop_for`]). The app is expected back.
//!   That seal has its own entry point; nothing the user can reach goes
//!   through it;
//! - if the app then does not leave after all (the install is given up,
//!   the shutdown called off) and the seal had ended no recording, the
//!   intent is over, unless it is held for a resume that failed before;
//! - a resume that fails (at launch, or after an install given up or a
//!   shutdown called off) keeps it, and keeps it held: the app could not
//!   start the recording, the user did not decide against it. The user
//!   is told, and the next launch tries again, within the limits below;
//! - a recording that is waiting to restart on its own (after sleep,
//!   after the disk filled) keeps it: the state is `resuming`, not idle;
//! - a recording that ended for good on its own clears it: the restart
//!   budget ran out, or the failure was one a restart does not fix. The
//!   user was shown an error and is the one to start again.
//!
//! At launch [`launch_decision`] decides once. Without an intent (and
//! that includes the first run, which has no file) nothing starts.
//! Without consent nothing starts and the intent is dropped, so consent
//! given later never revives an old one. And a resume that keeps ending
//! the app is not repeated without end: after [`MAX_RESUMES`] resumes
//! within [`RESUME_WINDOW_SECS`] the intent is dropped and the user is
//! told.
//!
//! An intent also grows old. The record says when the app last knew the
//! recording was meant to run (`confirmed_at`, written when it starts
//! and about once an hour while it runs). A launch more than
//! [`MAX_INTENT_AGE_SECS`] after that does not resume: a PC that was put
//! away for two weeks does not start recording when it is next switched
//! on. A record without that time is treated as old.

use crate::store::write_atomic;
use segcap_core::model::SessionId;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The file in the config folder.
pub const INTENT_FILE: &str = "intent.json";

/// How many launches in a row may resume a recording within
/// [`RESUME_WINDOW_SECS`].
pub const MAX_RESUMES: usize = 3;

/// The window [`MAX_RESUMES`] is counted in: ten minutes.
pub const RESUME_WINDOW_SECS: i64 = 600;

/// An intent older than this is not resumed: seven days since the app
/// last knew the recording was meant to run.
pub const MAX_INTENT_AGE_SECS: i64 = 7 * 86_400;

/// How often a running recording confirms the intent on disk.
pub const CONFIRM_EVERY_SECS: i64 = 3600;

/// The end of the sentence when a resume failed and the intent stands.
pub const RESUME_AGAIN: &str =
    "Press Record to start, or segcap tries again the next time it starts.";

/// What to tell the user to do after a resume failed. `consent`: the
/// user agreed to resuming at launch ([`StartupSettings::resume_recording`]);
/// without it the next launch does not try again, whatever the intent.
pub fn resume_again(consent: bool) -> &'static str {
    if consent {
        RESUME_AGAIN
    } else {
        "Press Record to start."
    }
}

/// What the user chose about launches.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StartupSettings {
    /// Start segcap when the user signs in to Windows, in the tray.
    pub autostart: bool,
    /// Consent: if a recording was running when segcap last ended
    /// without the user stopping it, start recording again at launch.
    pub resume_recording: bool,
}

/// What is kept between launches.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct IntentRecord {
    /// A recording was started by the user and not stopped by them.
    pub recording: bool,
    /// When the app last knew that, as Unix seconds.
    pub confirmed_at: i64,
    /// When launches resumed a recording, as Unix seconds, newest last.
    /// Only the last few are kept.
    pub resumes: Vec<i64>,
    /// The session that recorded last, and how it ended: what a session
    /// that a launch resumes continues (its `session_continues` event).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_session: Option<LastSession>,
}

/// The session that recorded last.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastSession {
    pub id: SessionId,
    /// The data folder it recorded into. A launch that records into
    /// another folder does not continue it: that folder's journal does
    /// not hold it. `None` in a record that does not say, which links
    /// nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data_dir: Option<PathBuf>,
    /// Its stop reason once it was sealed (`session_end` when Windows
    /// ended the session, `app_update` before an update was installed).
    /// `None` while it records, so also when the app ended without
    /// sealing it (a crash, a power loss): see [`INTERRUPTED`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<String>,
}

/// The `reason` of the link to a session that was never sealed: the app
/// ended while it recorded (a crash, a power loss), and crash recovery
/// marked it `interrupted`.
pub const INTERRUPTED: &str = "interrupted";

/// Why a launch does not start recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoResume {
    /// Nothing was recording when the app last ended, or the user had
    /// stopped it. The first run is this case.
    NotRecording,
    /// A recording was cut off, but the user has not agreed to resuming.
    NoConsent,
    /// Too many launches in a row resumed: resuming seems to be what
    /// ends the app.
    TooManyResumes,
    /// The recording was cut off more than [`MAX_INTENT_AGE_SECS`] ago.
    TooOld,
}

/// What a launch does about the recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchDecision {
    Resume,
    Stay(NoResume),
}

/// Decides at launch. `now` is in Unix seconds.
pub fn launch_decision(record: &IntentRecord, consent: bool, now: i64) -> LaunchDecision {
    if !record.recording {
        return LaunchDecision::Stay(NoResume::NotRecording);
    }
    if !consent {
        return LaunchDecision::Stay(NoResume::NoConsent);
    }
    // A clock that was set back makes the record look young, not old:
    // only a positive age counts.
    if now - record.confirmed_at > MAX_INTENT_AGE_SECS {
        return LaunchDecision::Stay(NoResume::TooOld);
    }
    let recent = record
        .resumes
        .iter()
        // A clock set back does not make an old resume recent for ever:
        // one "from the future" is not counted.
        .filter(|&&at| at <= now && now - at < RESUME_WINDOW_SECS)
        .count();
    if recent >= MAX_RESUMES {
        return LaunchDecision::Stay(NoResume::TooManyResumes);
    }
    LaunchDecision::Resume
}

/// The record after a launch decided `decision` at `now`: a resume is
/// counted, anything else drops the intent.
pub fn after_launch(record: &IntentRecord, decision: LaunchDecision, now: i64) -> IntentRecord {
    match decision {
        LaunchDecision::Resume => {
            let mut resumes: Vec<i64> = record
                .resumes
                .iter()
                .copied()
                .filter(|&at| at <= now && now - at < RESUME_WINDOW_SECS)
                .collect();
            resumes.push(now);
            // Not confirmed by the decision: only a recording that runs
            // confirms the intent (`Intent::started`). A resume that
            // keeps failing must not keep an intent young for ever.
            IntentRecord {
                recording: true,
                confirmed_at: record.confirmed_at,
                resumes,
                last_session: record.last_session.clone(),
            }
        }
        // The resumes are kept while the intent is dropped for too many
        // of them, so the count is not forgotten by the refusal itself.
        LaunchDecision::Stay(NoResume::TooManyResumes) => IntentRecord {
            recording: false,
            confirmed_at: 0,
            resumes: record.resumes.clone(),
            last_session: None,
        },
        LaunchDecision::Stay(_) => IntentRecord::default(),
    }
}

/// Why the intent stands although the recorder may be idle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Hold {
    /// Not held: a recorder at rest ends the intent.
    No,
    /// The launch decided to resume and the start is on its way.
    Launch,
    /// The recording was sealed for an install or the end of the
    /// session ([`Intent::hold`]).
    Seal,
    /// A resume failed ([`Intent::resume_failed`]): the next launch
    /// tries again.
    ResumeFailed,
}

#[derive(Debug)]
struct State {
    record: IntentRecord,
    /// Whether, and why, the intent stands while the recorder is idle.
    held: Hold,
    /// The launch has decided; it decides once.
    launched: bool,
}

/// The intent, in memory and on disk.
#[derive(Debug)]
pub struct Intent {
    path: PathBuf,
    state: Mutex<State>,
}

impl Intent {
    /// Reads the file. A missing or unreadable one is "nothing was
    /// recording": an intent is never made up.
    pub fn load(config_dir: &Path) -> Self {
        let path = config_dir.join(INTENT_FILE);
        let record = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            state: Mutex::new(State {
                record,
                held: Hold::No,
                launched: false,
            }),
        }
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Writes the record. Called with the state locked, so the file
    /// always holds the latest record. A failure is not fatal: the
    /// intent then is as the file says, which errs towards not resuming
    /// only when the write that failed was the one that set it.
    fn store(&self, record: &IntentRecord) {
        let written = serde_json::to_vec_pretty(record)
            .map_err(anyhow::Error::from)
            .and_then(|json| write_atomic(&self.path, &json, false));
        if let Err(e) = written {
            eprintln!("could not write {}: {e:#}", self.path.display());
        }
    }

    fn set(&self, state: &mut State, record: IntentRecord) {
        if state.record != record {
            self.store(&record);
            state.record = record;
        }
    }

    /// Whether a recording is meant to be running.
    pub fn recording(&self) -> bool {
        self.state().record.recording
    }

    /// The launch's decision. Made once per process: asked again, the
    /// answer is to stay as it is.
    pub fn at_launch(&self, consent: bool, now: i64) -> LaunchDecision {
        let mut state = self.state();
        if std::mem::replace(&mut state.launched, true) {
            return LaunchDecision::Stay(NoResume::NotRecording);
        }
        let decision = launch_decision(&state.record, consent, now);
        let next = after_launch(&state.record, decision, now);
        state.held = if decision == LaunchDecision::Resume {
            Hold::Launch
        } else {
            Hold::No
        };
        self.set(&mut state, next);
        decision
    }

    /// A recording the user asked for is running. `now` in Unix seconds.
    pub fn started(&self, now: i64) {
        let mut state = self.state();
        state.held = Hold::No;
        let next = IntentRecord {
            recording: true,
            confirmed_at: now,
            resumes: state.record.resumes.clone(),
            last_session: state.record.last_session.clone(),
        };
        self.set(&mut state, next);
    }

    /// The recording is still meant to run. Written at most every
    /// [`CONFIRM_EVERY_SECS`], so the monitor can call it on every pass.
    pub fn confirm(&self, now: i64) {
        let mut state = self.state();
        if !state.record.recording {
            return;
        }
        let age = now - state.record.confirmed_at;
        if (0..CONFIRM_EVERY_SECS).contains(&age) {
            return;
        }
        let next = IntentRecord {
            confirmed_at: now,
            ..state.record.clone()
        };
        self.set(&mut state, next);
    }

    /// The recording is about to be sealed for the user because the app
    /// is on its way out (an install, the end of the Windows session).
    /// The intent stands, and is protected from [`Self::idle`] from now
    /// on, before the recorder goes idle. Nothing is held when there is
    /// no intent: the user's stop may have come first.
    ///
    /// `running`: the recorder is recording or waiting to restart. Only
    /// then does the hold confirm the intent (`confirmed_at = now`). A
    /// seal of an idle recorder, or of a wish kept for a resume that
    /// failed, says nothing new about it: such an intent keeps its age,
    /// and grows too old to resume ([`MAX_INTENT_AGE_SECS`]) however many
    /// shutdowns come in between.
    pub fn hold(&self, now: i64, running: bool) {
        let mut state = self.state();
        if !state.record.recording {
            return;
        }
        // A resume that failed before stays the reason: what this seal
        // holds is that same wish.
        if state.held == Hold::ResumeFailed {
            return;
        }
        state.held = Hold::Seal;
        if running {
            let next = IntentRecord {
                confirmed_at: now,
                ..state.record.clone()
            };
            self.set(&mut state, next);
        }
    }

    /// The app is not on its way out any more: an intent that a seal
    /// held is again one that a recorder at rest ends ([`Self::idle`]).
    /// A hold for a failed resume stays.
    pub fn released(&self) {
        let mut state = self.state();
        if state.held == Hold::Seal {
            state.held = Hold::No;
        }
    }

    /// The app is not on its way out any more and nothing records: the
    /// seal had ended nothing that could be started again. An intent
    /// that the seal held (or that nothing held) is over; one held for a
    /// failed resume stands, and the next launch tries again.
    pub fn called_off_idle(&self) {
        let mut state = self.state();
        if matches!(state.held, Hold::ResumeFailed | Hold::Launch) {
            return;
        }
        state.held = Hold::No;
        let next = IntentRecord {
            recording: false,
            confirmed_at: 0,
            resumes: state.record.resumes.clone(),
            last_session: None,
        };
        self.set(&mut state, next);
    }

    /// The user's own stop, or their quit: the intent is over, held or
    /// not.
    pub fn cleared(&self) {
        let mut state = self.state();
        state.held = Hold::No;
        let next = IntentRecord {
            recording: false,
            confirmed_at: 0,
            resumes: state.record.resumes.clone(),
            last_session: None,
        };
        self.set(&mut state, next);
    }

    /// The monitor found the recorder idle while the app is not leaving.
    /// Unless the intent is held, a recording that was meant to run has
    /// ended for good on its own, and the intent with it.
    pub fn idle(&self) {
        let mut state = self.state();
        if state.held != Hold::No || !state.record.recording {
            return;
        }
        let next = IntentRecord {
            recording: false,
            confirmed_at: 0,
            resumes: state.record.resumes.clone(),
            last_session: None,
        };
        self.set(&mut state, next);
    }

    /// Session `id` records now, into the data folder `data_dir`: a
    /// launch that resumes after this process ends continues it.
    pub fn session_live(&self, id: SessionId, data_dir: &Path) {
        let mut state = self.state();
        let next = IntentRecord {
            last_session: Some(LastSession {
                id,
                data_dir: Some(data_dir.to_path_buf()),
                ended: None,
            }),
            ..state.record.clone()
        };
        self.set(&mut state, next);
    }

    /// Session `id` was sealed and ended for `reason` (its stop reason).
    pub fn session_ended(&self, id: SessionId, reason: &str) {
        let mut state = self.state();
        let Some(last) = state.record.last_session.as_ref() else {
            return;
        };
        if last.id != id || last.ended.as_deref() == Some(reason) {
            return;
        }
        let next = IntentRecord {
            last_session: Some(LastSession {
                ended: Some(reason.into()),
                ..last.clone()
            }),
            ..state.record.clone()
        };
        self.set(&mut state, next);
    }

    /// What a session that resumes the intent into the data folder
    /// `data_dir` continues: the session that recorded last and the
    /// reason it ended ([`INTERRUPTED`] when the app ended without sealing
    /// it). `None` without an intent, when the record does not name one
    /// (written by a version that did not), or when that session recorded
    /// into another data folder.
    pub fn continues(&self, data_dir: &Path) -> Option<(SessionId, String)> {
        let state = self.state();
        if !state.record.recording {
            return None;
        }
        state
            .record
            .last_session
            .as_ref()
            .filter(|last| last.data_dir.as_deref() == Some(data_dir))
            .map(|last| {
                (
                    last.id,
                    last.ended.clone().unwrap_or_else(|| INTERRUPTED.into()),
                )
            })
    }

    /// A resume did not get a recording going: the one at launch, or
    /// the one after an install given up or a shutdown called off. That
    /// was the app's failure, not the user's choice: the intent stands
    /// and stays held, so the monitor does not end it while the
    /// recorder is idle. The user's Stop, their quit or a recording that
    /// runs and ends for good still ends it; otherwise the next launch
    /// tries again ([`MAX_RESUMES`], [`MAX_INTENT_AGE_SECS`]).
    pub fn resume_failed(&self) {
        let mut state = self.state();
        if state.record.recording {
            state.held = Hold::ResumeFailed;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;

    fn recording(resumes: &[i64]) -> IntentRecord {
        IntentRecord {
            recording: true,
            confirmed_at: NOW,
            resumes: resumes.to_vec(),
            last_session: None,
        }
    }

    #[test]
    fn the_first_run_never_resumes() {
        // No file: the default record, whatever the consent.
        let first = IntentRecord::default();
        for consent in [false, true] {
            assert_eq!(
                launch_decision(&first, consent, NOW),
                LaunchDecision::Stay(NoResume::NotRecording)
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let intent = Intent::load(dir.path());
        assert!(!intent.recording());
        assert_eq!(
            intent.at_launch(true, NOW),
            LaunchDecision::Stay(NoResume::NotRecording)
        );
    }

    #[test]
    fn a_cut_off_recording_resumes_only_with_consent() {
        assert_eq!(
            launch_decision(&recording(&[]), false, NOW),
            LaunchDecision::Stay(NoResume::NoConsent)
        );
        assert_eq!(
            launch_decision(&recording(&[]), true, NOW),
            LaunchDecision::Resume
        );
    }

    #[test]
    fn a_launch_without_consent_drops_the_intent() {
        // Consent given later must not revive a recording from long ago.
        let dir = tempfile::tempdir().unwrap();
        Intent::load(dir.path()).started(NOW);
        let second = Intent::load(dir.path());
        assert!(second.recording());
        assert_eq!(
            second.at_launch(false, NOW),
            LaunchDecision::Stay(NoResume::NoConsent)
        );
        assert!(!second.recording());
        let third = Intent::load(dir.path());
        assert_eq!(
            third.at_launch(true, NOW + 5),
            LaunchDecision::Stay(NoResume::NotRecording)
        );
    }

    #[test]
    fn resumes_that_keep_ending_the_app_stop_after_three() {
        let dir = tempfile::tempdir().unwrap();
        Intent::load(dir.path()).started(NOW);
        // Three launches a minute apart resume; none ends with a stop
        // (the app dies each time).
        for i in 0..MAX_RESUMES as i64 {
            let launch = Intent::load(dir.path());
            assert_eq!(launch.at_launch(true, NOW + 60 * i), LaunchDecision::Resume);
        }
        let fourth = Intent::load(dir.path());
        assert_eq!(
            fourth.at_launch(true, NOW + 60 * MAX_RESUMES as i64),
            LaunchDecision::Stay(NoResume::TooManyResumes)
        );
        assert!(!fourth.recording(), "the intent is dropped with it");
        // And it stays dropped: the next launch has nothing to resume.
        let fifth = Intent::load(dir.path());
        assert_eq!(
            fifth.at_launch(true, NOW + 60 * 5),
            LaunchDecision::Stay(NoResume::NotRecording)
        );
    }

    #[test]
    fn old_resumes_do_not_count() {
        // Three resumes, but spread over days: each restart of the PC.
        let old = recording(&[NOW - 3 * 86_400, NOW - 2 * 86_400, NOW - 86_400]);
        assert_eq!(launch_decision(&old, true, NOW), LaunchDecision::Resume);
        let next = after_launch(&old, LaunchDecision::Resume, NOW);
        assert_eq!(next.resumes, vec![NOW], "only recent ones are kept");
        // A clock that was set back: resumes "from the future" are not
        // counted and not kept.
        let future = recording(&[NOW + 100, NOW + 200, NOW + 300]);
        assert_eq!(launch_decision(&future, true, NOW), LaunchDecision::Resume);
        assert_eq!(
            after_launch(&future, LaunchDecision::Resume, NOW).resumes,
            vec![NOW]
        );
    }

    #[test]
    fn a_resumed_launch_knows_the_session_it_continues_and_why_it_ended() {
        let dir = tempfile::tempdir().unwrap();
        let first = SessionId::new();
        let data = dir.path().join("data");
        let intent = Intent::load(dir.path());
        intent.session_live(first, &data);
        intent.started(NOW);
        // Windows restarts: the seal records why the session ended.
        intent.hold(NOW + 10, true);
        intent.session_ended(first, "session_end");
        // An unrelated session's end changes nothing.
        intent.session_ended(SessionId::new(), "requested");
        let launch = Intent::load(dir.path());
        assert_eq!(launch.at_launch(true, NOW + 60), LaunchDecision::Resume);
        assert_eq!(launch.continues(&data), Some((first, "session_end".into())));

        // That session records and the power fails: never sealed.
        let second = SessionId::new();
        launch.session_live(second, &data);
        launch.started(NOW + 61);
        let launch = Intent::load(dir.path());
        assert_eq!(launch.at_launch(true, NOW + 120), LaunchDecision::Resume);
        assert_eq!(launch.continues(&data), Some((second, INTERRUPTED.into())));
        // A launch that records into another data folder continues
        // nothing: the session is not in that folder's journal.
        assert_eq!(launch.continues(&dir.path().join("elsewhere")), None);

        // Without an intent there is nothing to continue, and a stop by
        // the user forgets the session.
        launch.cleared();
        assert_eq!(launch.continues(&data), None);
        assert_eq!(Intent::load(dir.path()).continues(&data), None);
        // A record from before the field existed resumes without a link.
        std::fs::write(
            dir.path().join(INTENT_FILE),
            format!(r#"{{"recording":true,"confirmed_at":{NOW},"resumes":[]}}"#),
        )
        .unwrap();
        let old = Intent::load(dir.path());
        assert_eq!(old.at_launch(true, NOW + 5), LaunchDecision::Resume);
        assert_eq!(old.continues(&data), None);
    }

    #[test]
    fn the_launch_decides_once() {
        let dir = tempfile::tempdir().unwrap();
        Intent::load(dir.path()).started(NOW);
        let intent = Intent::load(dir.path());
        assert_eq!(intent.at_launch(true, NOW), LaunchDecision::Resume);
        assert_eq!(
            intent.at_launch(true, NOW),
            LaunchDecision::Stay(NoResume::NotRecording)
        );
    }

    #[test]
    fn a_stop_by_the_user_clears_and_a_stop_for_the_user_keeps() {
        let dir = tempfile::tempdir().unwrap();
        let intent = Intent::load(dir.path());
        intent.started(NOW);
        // Sealed for an install: idle, but the intent stands, also when
        // the monitor looks.
        intent.hold(NOW + 10, true);
        intent.idle();
        assert!(intent.recording());
        assert!(Intent::load(dir.path()).recording(), "and it is on disk");
        // The install was given up and the recording started again; now
        // the user stops it.
        intent.started(NOW + 20);
        intent.cleared();
        assert!(!intent.recording());
        assert!(!Intent::load(dir.path()).recording());
    }

    #[test]
    fn the_users_stop_ends_an_intent_that_is_held() {
        let dir = tempfile::tempdir().unwrap();
        let intent = Intent::load(dir.path());
        intent.started(NOW);
        intent.hold(NOW, true);
        // Stop, pressed while the app seals for an install or a shutdown.
        intent.cleared();
        assert!(!intent.recording());
        assert!(!Intent::load(dir.path()).recording());
        // A hold that comes after it holds nothing: there is no intent.
        intent.hold(NOW, true);
        assert!(!intent.recording());
        assert!(!Intent::load(dir.path()).recording());
    }

    #[test]
    fn an_intent_that_was_held_can_end_again_once_it_is_released() {
        let dir = tempfile::tempdir().unwrap();
        let intent = Intent::load(dir.path());
        intent.started(NOW);
        intent.hold(NOW, true);
        intent.idle();
        assert!(intent.recording(), "held: the app is on its way out");
        // The app stays after all and nothing records.
        intent.released();
        assert!(intent.recording(), "releasing alone decides nothing");
        intent.idle();
        assert!(!intent.recording());
        assert!(!Intent::load(dir.path()).recording());
    }

    #[test]
    fn an_old_intent_is_not_resumed() {
        let mut record = recording(&[]);
        record.confirmed_at = NOW - MAX_INTENT_AGE_SECS;
        assert_eq!(launch_decision(&record, true, NOW), LaunchDecision::Resume);
        record.confirmed_at = NOW - MAX_INTENT_AGE_SECS - 1;
        assert_eq!(
            launch_decision(&record, true, NOW),
            LaunchDecision::Stay(NoResume::TooOld)
        );
        // It is dropped, not kept for a later launch.
        assert_eq!(
            after_launch(&record, LaunchDecision::Stay(NoResume::TooOld), NOW),
            IntentRecord::default()
        );
        // A clock that was set back does not make a record old.
        record.confirmed_at = NOW + 86_400;
        assert_eq!(launch_decision(&record, true, NOW), LaunchDecision::Resume);
        // A record that does not say when is old.
        record.confirmed_at = 0;
        assert_eq!(
            launch_decision(&record, true, NOW),
            LaunchDecision::Stay(NoResume::TooOld)
        );
    }

    #[test]
    fn a_running_recording_confirms_the_intent_about_once_an_hour() {
        let dir = tempfile::tempdir().unwrap();
        let intent = Intent::load(dir.path());
        let on_disk = || Intent::load(dir.path()).state().record.confirmed_at;
        // Nothing to confirm without an intent.
        intent.confirm(NOW);
        assert_eq!(on_disk(), 0);
        intent.started(NOW);
        intent.confirm(NOW + CONFIRM_EVERY_SECS - 1);
        assert_eq!(on_disk(), NOW, "not written on every pass");
        intent.confirm(NOW + CONFIRM_EVERY_SECS);
        assert_eq!(on_disk(), NOW + CONFIRM_EVERY_SECS);
        // A recording that ran for a month and was cut off a moment ago
        // is not old.
        let month = NOW + 30 * 86_400;
        intent.confirm(month);
        let next = Intent::load(dir.path());
        assert_eq!(next.at_launch(true, month + 60), LaunchDecision::Resume);
    }

    #[test]
    fn a_recording_that_ended_on_its_own_takes_the_intent_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let intent = Intent::load(dir.path());
        intent.started(NOW);
        intent.idle();
        assert!(!intent.recording());
        assert!(!Intent::load(dir.path()).recording());
    }

    #[test]
    fn a_failed_resume_keeps_the_intent_and_its_hold() {
        let dir = tempfile::tempdir().unwrap();
        Intent::load(dir.path()).started(NOW);
        let launch = Intent::load(dir.path());
        assert_eq!(launch.at_launch(true, NOW + 60), LaunchDecision::Resume);
        launch.resume_failed();
        // The monitor finds the recorder idle: still meant to record.
        launch.idle();
        assert!(launch.recording());
        assert!(Intent::load(dir.path()).recording(), "and on disk");
        // The decision did not make the intent younger: a resume that
        // fails at every launch still grows old.
        assert_eq!(Intent::load(dir.path()).state().record.confirmed_at, NOW);
        let late = Intent::load(dir.path());
        assert_eq!(
            late.at_launch(true, NOW + MAX_INTENT_AGE_SECS + 1),
            LaunchDecision::Stay(NoResume::TooOld)
        );
        // The user's stop still ends a held intent.
        let next = Intent::load(dir.path());
        next.started(NOW);
        next.hold(NOW, true);
        next.resume_failed();
        next.cleared();
        assert!(!Intent::load(dir.path()).recording());
        // Without an intent nothing is held.
        next.resume_failed();
        next.idle();
        assert!(!next.recording());
    }

    #[test]
    fn a_called_off_seal_does_not_end_an_intent_whose_resume_failed() {
        let dir = tempfile::tempdir().unwrap();
        Intent::load(dir.path()).started(NOW);
        let launch = Intent::load(dir.path());
        assert_eq!(launch.at_launch(true, NOW + 60), LaunchDecision::Resume);
        launch.resume_failed();
        // A shutdown is asked for and called off; nothing records.
        launch.hold(NOW + 100, true);
        launch.released();
        launch.called_off_idle();
        launch.idle();
        assert!(launch.recording());
        assert!(Intent::load(dir.path()).recording());
        // A seal's own hold ends when nothing records after it.
        let other = tempfile::tempdir().unwrap();
        let intent = Intent::load(other.path());
        intent.started(NOW);
        intent.hold(NOW, true);
        intent.called_off_idle();
        assert!(!intent.recording());
    }

    #[test]
    fn trying_again_is_only_promised_with_consent() {
        assert!(resume_again(true).contains("tries again"));
        assert!(!resume_again(false).contains("tries again"));
        assert!(resume_again(false).contains("Press Record"));
    }

    #[test]
    fn a_wish_kept_for_a_failed_resume_still_grows_old() {
        let dir = tempfile::tempdir().unwrap();
        Intent::load(dir.path()).started(NOW);
        let launch = Intent::load(dir.path());
        assert_eq!(launch.at_launch(true, NOW + 60), LaunchDecision::Resume);
        launch.resume_failed();
        // Ten days later a shutdown seals: nothing records, and the
        // seal does not make the wish young again.
        let day = 86_400;
        launch.hold(NOW + 10 * day, false);
        launch.hold(NOW + 10 * day, true);
        assert_eq!(Intent::load(dir.path()).state().record.confirmed_at, NOW);
        let next = Intent::load(dir.path());
        assert_eq!(
            next.at_launch(true, NOW + 10 * day + 60),
            LaunchDecision::Stay(NoResume::TooOld)
        );
        // A seal of an idle recorder does not confirm either; one of a
        // running recording does.
        let other = tempfile::tempdir().unwrap();
        let intent = Intent::load(other.path());
        intent.started(NOW);
        intent.hold(NOW + day, false);
        assert_eq!(intent.state().record.confirmed_at, NOW);
        intent.hold(NOW + 2 * day, true);
        assert_eq!(intent.state().record.confirmed_at, NOW + 2 * day);
    }

    #[test]
    fn an_unreadable_file_is_no_intent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(INTENT_FILE), b"{ not json").unwrap();
        assert!(!Intent::load(dir.path()).recording());
        // Unknown fields from a later version are ignored, missing ones
        // default.
        std::fs::write(
            dir.path().join(INTENT_FILE),
            format!(r#"{{"recording": true, "confirmed_at": {NOW}, "later": 1}}"#),
        )
        .unwrap();
        let intent = Intent::load(dir.path());
        assert!(intent.recording());
        assert_eq!(intent.at_launch(true, NOW), LaunchDecision::Resume);
        // Without the time it was last confirmed the record is too old
        // to act on.
        std::fs::write(dir.path().join(INTENT_FILE), br#"{"recording": true}"#).unwrap();
        let intent = Intent::load(dir.path());
        assert_eq!(
            intent.at_launch(true, NOW),
            LaunchDecision::Stay(NoResume::TooOld)
        );
        assert!(!intent.recording());
    }
}
