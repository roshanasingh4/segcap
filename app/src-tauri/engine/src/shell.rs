//! Pure helpers for the app shell (tray and quit), kept next to the engine
//! so they are tested without the window toolkit.

use crate::engine::{Engine, EngineFailure, EngineResult, RecorderState, Status};
use segcap_core::redaction::RedactionScope;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// Why no recording may start right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leaving {
    /// The app is quitting.
    Quitting,
    /// An update is being installed; the app restarts when it works.
    Installing,
    /// Windows is ending the session (sign-out, restart, shutdown), or
    /// asking whether it may.
    SessionEnding,
}

impl Leaving {
    /// A sentence for the window.
    pub fn message(self) -> &'static str {
        match self {
            Self::Quitting => "segcap is quitting.",
            Self::Installing => {
                "segcap is installing an update. Start recording again after the restart."
            }
            Self::SessionEnding => "Windows is signing out or shutting down.",
        }
    }
}

/// Keeps recordings from starting once the app is on its way out.
///
/// Quitting and installing an update both seal the open recording and then
/// end the process. A recording that started after the seal would be cut
/// off, so starts go through this gate: once the gate is closed no new
/// start is let in, and whoever closed it waits for the starts already
/// inside (`wait_for_starts`) before sealing.
///
/// Every start goes through it: the user's (the window and the tray) and
/// the engine's own restart of an interrupted recording. A restart whose
/// moment comes while the gate is closed does not begin: it is cancelled
/// when the app is quitting and held while an update is being installed.
/// The installer's seal then cancels it, like it stops a recording that
/// got in before the gate closed. If the install is given up after that
/// (the channel withdrew the update, the installer did not start), a
/// recording the seal ended is started again, as a new session: see
/// [`resume_after_install`]. A restart already inside the recorder's
/// start holds a permit like any start, so the closer waits for it and
/// seals the session it started.
///
/// Quitting closes the gate for good. An install closes it until the
/// installer runs or the attempt is given up (`end_install`); a quit asked
/// for meanwhile is not lost, it is its own flag.
#[derive(Debug, Default)]
pub struct ExitGate {
    quitting: AtomicBool,
    installing: AtomicBool,
    session_ending: AtomicBool,
    starts: AtomicUsize,
}

/// One start in progress. Dropping it tells the gate the start returned.
#[derive(Debug)]
pub struct StartPermit(Arc<ExitGate>);

impl Drop for StartPermit {
    fn drop(&mut self) {
        self.0.starts.fetch_sub(1, Ordering::SeqCst);
    }
}

impl ExitGate {
    /// Why starts are refused, if they are.
    pub fn leaving(&self) -> Option<Leaving> {
        if self.quitting.load(Ordering::SeqCst) {
            Some(Leaving::Quitting)
        } else if self.session_ending.load(Ordering::SeqCst) {
            Some(Leaving::SessionEnding)
        } else if self.installing.load(Ordering::SeqCst) {
            Some(Leaving::Installing)
        } else {
            None
        }
    }

    pub fn quitting(&self) -> bool {
        self.quitting.load(Ordering::SeqCst)
    }

    /// The app starts to quit. False if it already was.
    pub fn begin_quit(&self) -> bool {
        !self.quitting.swap(true, Ordering::SeqCst)
    }

    /// An install starts. Refused while quitting (the quit installs a
    /// downloaded update itself), while Windows ends the session, and
    /// while another install runs.
    pub fn begin_install(&self) -> Result<(), Leaving> {
        if self.quitting() {
            return Err(Leaving::Quitting);
        }
        if self.session_ending.load(Ordering::SeqCst) {
            return Err(Leaving::SessionEnding);
        }
        if self.installing.swap(true, Ordering::SeqCst) {
            return Err(Leaving::Installing);
        }
        Ok(())
    }

    /// The install was given up: recordings may start again, unless the
    /// app is quitting by now.
    pub fn end_install(&self) {
        self.installing.store(false, Ordering::SeqCst);
    }

    /// Windows asks to end the session: no recording starts from here
    /// on. False if it already was ending.
    pub fn begin_session_end(&self) -> bool {
        !self.session_ending.swap(true, Ordering::SeqCst)
    }

    /// The end of the session was called off (another program, or the
    /// user, cancelled the shutdown): recordings may start again.
    pub fn end_session_end(&self) {
        self.session_ending.store(false, Ordering::SeqCst);
    }

    /// Asks to start a recording. Hold the permit until the start
    /// returned.
    pub fn enter_start(self: &Arc<Self>) -> Result<StartPermit, Leaving> {
        // Counted first, then checked: whoever closes the gate sets its
        // flag first and reads the count second, so either this start sees
        // the flag or the closer sees this start.
        self.starts.fetch_add(1, Ordering::SeqCst);
        let permit = StartPermit(self.clone());
        match self.leaving() {
            Some(why) => Err(why),
            None => Ok(permit),
        }
    }

    /// Waits until no start is in progress, for at most `timeout`. Call
    /// after closing the gate and before sealing. Returns whether all
    /// starts returned; a start that hangs is left to `seal_before_quit`,
    /// which is bounded too.
    pub fn wait_for_starts(&self, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while self.starts.load(Ordering::SeqCst) > 0 {
            if Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }
}

/// Pushes the current status to whoever shows it (the window and the
/// tray), from any thread, so that what they show ends up current.
///
/// A push is a request, not a value: the status is read when it is
/// delivered, and deliveries happen one at a time. Two threads that push at
/// the same moment can therefore not deliver in the wrong order, and the
/// last delivery is always of a status read after the last request. A
/// status equal to the one delivered last is not delivered again (a stop is
/// reported by the engine and again by the command that asked for it).
///
/// No lock is held while a status is read or delivered. Delivering talks
/// to the tray, which waits for the main thread, and the main thread may
/// itself be asking for a push: that request is noted and returns at once,
/// and the thread that is delivering picks it up when it is done.
#[derive(Debug, Default)]
pub struct StatusPusher {
    state: Mutex<PushState>,
}

#[derive(Debug, Default)]
struct PushState {
    /// What was delivered last.
    last: Option<serde_json::Value>,
    /// A push was asked for since the status was last read.
    wanted: bool,
    /// A thread is reading and delivering right now.
    delivering: bool,
}

impl StatusPusher {
    fn state(&self) -> std::sync::MutexGuard<'_, PushState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Somebody new is listening who has seen nothing (a window that was
    /// just created): the next push delivers the status even if it equals
    /// the one delivered last. Follow it with a [`push`](Self::push).
    ///
    /// A delivery under way at this moment is no problem either way. It
    /// noted what it delivers before delivering it, so either it is
    /// forgotten here and delivered again by the push that follows, or it
    /// is delivered after this call, when the new listener is there.
    pub fn new_listener(&self) {
        self.state().last = None;
    }

    /// Asks for the current status to be delivered. `read` takes it,
    /// `deliver` hands it on. Either runs on this thread, or the request
    /// is left to the thread that is delivering at this moment, which
    /// reads the status again after this call.
    pub fn push<S: serde::Serialize>(&self, read: impl Fn() -> S, deliver: impl Fn(&S)) {
        {
            let mut state = self.state();
            state.wanted = true;
            if state.delivering {
                return;
            }
            state.delivering = true;
        }
        // If `read` or `deliver` panics, the next push must not find a
        // delivery under way that nobody is making. Whether the status
        // being delivered arrived is not known then, so it does not count
        // as delivered: the next push sends it (again), and a request
        // noted meanwhile stays noted.
        struct Delivering<'a>(&'a StatusPusher);
        impl Drop for Delivering<'_> {
            fn drop(&mut self) {
                let mut state = self.0.state();
                state.delivering = false;
                state.last = None;
                state.wanted = true;
            }
        }
        let delivering = Delivering(self);
        loop {
            {
                let mut state = self.state();
                if !state.wanted {
                    // Under the same lock that a request is noted with:
                    // none can slip in between this check and the end.
                    state.delivering = false;
                    // Another thread may be delivering from here on: the
                    // flag is no longer this thread's to clear.
                    std::mem::forget(delivering);
                    return;
                }
                state.wanted = false;
            }
            let status = read();
            let Ok(value) = serde_json::to_value(&status) else {
                continue;
            };
            {
                let mut state = self.state();
                if state.last.as_ref() == Some(&value) {
                    continue;
                }
                state.last = Some(value);
            }
            deliver(&status);
        }
    }
}

/// The tray has one menu per thing its first item means, and the app
/// swaps the whole menu when the recorder's state changes. The meaning of
/// an item never changes.
///
/// A label can be behind the recorder: the status reaches the tray a
/// moment after the state changes, and a menu that is open keeps showing
/// what it was opened with. If one item were relabelled from "Stopping..."
/// to "Start recording", a click on the old label would arrive under the
/// same id as a click on the new one, and nothing could tell them apart.
/// With an item per meaning, the id of a click says what the item read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayMenu {
    /// "Start recording".
    Start,
    /// "Stop recording", "Stop recording (restart pending)" or
    /// "Stopping...": one item, relabelled. All three mean stop.
    Stop,
    /// "Starting...", disabled.
    Starting,
}

impl TrayMenu {
    pub const ALL: [TrayMenu; 3] = [TrayMenu::Start, TrayMenu::Stop, TrayMenu::Starting];

    /// The id of this menu's first item, as menu events report it.
    pub fn item_id(self) -> &'static str {
        match self {
            TrayMenu::Start => "toggle-start",
            TrayMenu::Stop => "toggle-stop",
            TrayMenu::Starting => "toggle-starting",
        }
    }

    /// The menu whose first item has this id.
    pub fn of_item(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|menu| menu.item_id() == id)
    }
}

/// The menu the tray shows in `state`.
pub fn tray_menu(state: RecorderState) -> TrayMenu {
    match state {
        RecorderState::Idle => TrayMenu::Start,
        RecorderState::Recording | RecorderState::Resuming | RecorderState::Stopping => {
            TrayMenu::Stop
        }
        RecorderState::Starting => TrayMenu::Starting,
    }
}

/// What a click on a tray item leads to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Start,
    Stop,
    Nothing,
}

/// Decides what a click on the first item of menu `clicked` does while
/// the recorder is in `state`. The item decides what can happen at all;
/// the state only decides whether it still has to.
///
/// - The stop item can only stop. A stop is sent while there is a
///   recording to end, also while one is being saved: the recorder may
///   have ended on its own and be about to restart, and only the engine
///   knows; it remembers the stop and nothing restarts. If the recording
///   is over by now, the click got what it asked for and nothing is sent.
///   It never starts a recording.
/// - The start item can only start, and only while the recorder is idle.
///   If a recording is running or starting by now (started from the
///   window, or restarted on its own), that is what the click asked for:
///   nothing is sent, and above all no stop.
/// - The "Starting..." item does nothing.
pub fn tray_action(clicked: TrayMenu, state: RecorderState) -> TrayAction {
    match (clicked, state) {
        (TrayMenu::Start, RecorderState::Idle) => TrayAction::Start,
        (
            TrayMenu::Stop,
            RecorderState::Recording | RecorderState::Resuming | RecorderState::Stopping,
        ) => TrayAction::Stop,
        (TrayMenu::Start | TrayMenu::Stop | TrayMenu::Starting, _) => TrayAction::Nothing,
    }
}

/// Acts on a click on the first item of menu `clicked`: see
/// [`tray_action`]. A start goes through the exit gate. A stop that the
/// engine refuses as busy is no error: the recording is over, or it is
/// being saved because the user stopped it.
pub fn tray_click<E: Engine + ?Sized>(
    engine: &E,
    gate: &Arc<ExitGate>,
    clicked: TrayMenu,
) -> EngineResult<()> {
    match tray_action(clicked, engine.status().state) {
        TrayAction::Nothing => Ok(()),
        TrayAction::Stop => match engine.stop_recording() {
            Err(EngineFailure::Busy(_)) => Ok(()),
            other => other,
        },
        // Starting is not allowed while the app quits or installs an
        // update.
        TrayAction::Start => match gate.enter_start() {
            Ok(_permit) => engine.start_recording(),
            Err(why) => Err(EngineFailure::Busy(why.message().into())),
        },
    }
}

/// The text of the first item of the tray menu for `state`.
pub fn tray_toggle_label(state: RecorderState) -> &'static str {
    match state {
        RecorderState::Recording => "Stop recording",
        RecorderState::Starting => "Starting...",
        RecorderState::Stopping => "Stopping...",
        RecorderState::Resuming => "Stop recording (restart pending)",
        RecorderState::Idle => "Start recording",
    }
}

/// Whether the first item of the tray menu for this status can be
/// clicked. Everything that stops can, and such a click can only stop:
/// see [`tray_action`]. A start cannot while one is under way, and the
/// simulated recorder insists on enrollment (the real one also works
/// without a server; recordings then stay on this PC).
pub fn tray_toggle_enabled(status: &Status) -> bool {
    match status.state {
        RecorderState::Recording | RecorderState::Resuming | RecorderState::Stopping => true,
        RecorderState::Starting => false,
        RecorderState::Idle => status.enrolled || !status.simulated,
    }
}

fn format_elapsed(hns: i64) -> String {
    let s = hns / 10_000_000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
}

fn lower_first(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        Some(first) => first.to_lowercase().chain(chars).collect(),
        None => String::new(),
    }
}

/// The tray icon's tooltip for a status.
pub fn tray_tooltip(status: &Status) -> String {
    let tip = match status.state {
        RecorderState::Recording if status.input_logging => {
            format!("segcap: recording {}", format_elapsed(status.elapsed_hns))
        }
        RecorderState::Recording => format!(
            "segcap: recording {}, input logging paused",
            format_elapsed(status.elapsed_hns)
        ),
        RecorderState::Starting => "segcap: starting".into(),
        RecorderState::Stopping => "segcap: stopping".into(),
        RecorderState::Resuming => match &status.resuming {
            Some(what) => format!("segcap: {}", lower_first(what)),
            None => "segcap: restarting the recording".into(),
        },
        // A change of folder or server waits for a restart: nothing records
        // or uploads until then.
        RecorderState::Idle if status.restart_required.is_some() => {
            "segcap: restart needed before recording".into()
        }
        // The server no longer accepts this device: nothing uploads
        // until it is enrolled again.
        RecorderState::Idle if status.uploads.needs_enrollment => {
            if status.backlog_segments > 0 {
                format!(
                    "segcap: stopped, {} segments on this PC, enroll this device again",
                    status.backlog_segments
                )
            } else {
                "segcap: not recording, enroll this device again".into()
            }
        }
        // Uploads are held (paused, a metered connection, battery): say
        // that they wait and why, never that they upload.
        RecorderState::Idle
            if status.backlog_segments > 0
                && status.enrolled
                && status.uploads.waiting.is_some() =>
        {
            let why = match status.uploads.waiting {
                Some(crate::uploads::UploadWait::Paused) => "uploads are paused",
                Some(crate::uploads::UploadWait::Metered) => "the connection is metered",
                Some(crate::uploads::UploadWait::Battery) => "on battery",
                _ => "uploads wait",
            };
            format!(
                "segcap: stopped, {} segments waiting, {why}",
                status.backlog_segments
            )
        }
        // Enrolled but not getting through: do not claim progress.
        RecorderState::Idle
            if status.backlog_segments > 0 && status.enrolled && status.upload_error.is_some() =>
        {
            format!(
                "segcap: stopped, {} segments waiting, uploads are failing",
                status.backlog_segments
            )
        }
        RecorderState::Idle if status.backlog_segments > 0 && status.enrolled => format!(
            "segcap: stopped, uploading {} segments",
            status.backlog_segments
        ),
        // No server: say where the recordings are, never that they upload.
        RecorderState::Idle if status.backlog_segments > 0 => format!(
            "segcap: not recording, {} segments on this PC",
            status.backlog_segments
        ),
        RecorderState::Idle => "segcap: not recording".into(),
    };
    // What is being left out right now, in a few words.
    let tip = match status
        .redaction
        .filter(|_| status.state == RecorderState::Recording)
    {
        Some(reason) if reason.scope() == RedactionScope::Keys => {
            format!("{tip}, leaving out keys")
        }
        Some(_) => format!("{tip}, not recording this window"),
        None => tip,
    };
    if status.simulated {
        format!("{tip} (simulated)")
    } else {
        tip
    }
}

/// Brings the recorder to idle before the app exits: waits out a start that
/// is under way and stops what it started, stops a running recording, and
/// waits for a stop that is under way to finish sealing. Gives up after
/// `timeout`, whatever the recorder is doing; crash recovery then repairs
/// the open segment on the next launch. Returns whether the recorder is
/// idle.
///
/// The stop itself runs on a helper thread: it blocks until the last
/// segment is sealed, which a stuck device can hold up for longer than the
/// time allowed here. A helper that is still running at the deadline is
/// left behind; the process is about to exit.
pub fn seal_before_quit<E: Engine + ?Sized>(engine: &Arc<E>, timeout: Duration) -> bool {
    // A quit is the user's own stop.
    seal(engine, timeout, None).idle
}

/// How [`seal_before_install`] left the recorder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sealed {
    /// The recorder is idle.
    pub idle: bool,
    /// The seal itself ended a recording, or cancelled a restart that was
    /// pending: one that got in between the check that nothing records
    /// and the closing of the gate. This is taken from the answer to the
    /// seal's own stop: only one the engine accepted counts. A recording
    /// the user stopped does not, whether their stop was under way when
    /// the seal began or got in just ahead of the seal's (which is then
    /// refused as busy), and neither does a stop that failed.
    pub ended_recording: bool,
}

/// [`seal_before_quit`] for an install, which unlike a quit can be given
/// up: also says whether the seal ended a recording, so that it can be
/// started again then ([`resume_after_install`]).
///
/// The stop it makes is made for the user ([`Engine::stop_for`]): their
/// wish to record stands.
pub fn seal_before_install<E: Engine + ?Sized>(engine: &Arc<E>, timeout: Duration) -> Sealed {
    seal(engine, timeout, Some(Leaving::Installing))
}

/// [`seal_before_install`] for the end of the Windows session, which can
/// be called off like an install can be given up.
pub fn seal_before_session_end<E: Engine + ?Sized>(engine: &Arc<E>, timeout: Duration) -> Sealed {
    seal(engine, timeout, Some(Leaving::SessionEnding))
}

/// The seal. `stop_for`: why the app is leaving when the stop is made
/// for the user; `None` when it is the user's own (a quit).
fn seal<E: Engine + ?Sized>(
    engine: &Arc<E>,
    timeout: Duration,
    stop_for: Option<Leaving>,
) -> Sealed {
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    // The stop under way, if any: answers whether it was this seal's stop
    // that ended the recording.
    let mut stopping: Option<mpsc::Receiver<bool>> = None;
    let mut ended_recording = false;
    loop {
        match engine.status().state {
            RecorderState::Idle => {
                // The engine is idle a moment before the stop that made
                // it so returns: hear how it went.
                if let Some(done) = stopping.take() {
                    ended_recording |= done.recv_timeout(left()).unwrap_or(false);
                }
                return Sealed {
                    idle: true,
                    ended_recording,
                };
            }
            // A pending restart is cancelled the same way a recording is
            // stopped; an attempt that is under way is stopped as soon as
            // it has started.
            RecorderState::Recording | RecorderState::Resuming if stopping.is_none() => {
                let (done_tx, done) = mpsc::channel();
                let engine = engine.clone();
                let spawned = std::thread::Builder::new()
                    .name("segcap-quit-stop".into())
                    .spawn(move || {
                        // A refusal means the state moved under us (the
                        // user stopped it first, for one); the loop sees
                        // where to. Only a stop that was accepted is
                        // this seal's doing.
                        let stopped = match stop_for {
                            Some(leaving) => engine.stop_for(leaving),
                            None => engine.stop_recording(),
                        };
                        if let Err(e @ EngineFailure::Internal(_)) = &stopped {
                            eprintln!("stop on quit failed: {e}");
                        }
                        // Let go of the engine before answering: once
                        // the seal has its answer, this thread holds
                        // nothing of the engine any more.
                        drop(engine);
                        let _ = done_tx.send(stopped.is_ok());
                    });
                match spawned {
                    Ok(_) => stopping = Some(done),
                    Err(e) => eprintln!("stop on quit could not start: {e}"),
                }
            }
            RecorderState::Recording
            | RecorderState::Resuming
            | RecorderState::Starting
            | RecorderState::Stopping => {}
        }
        if left().is_zero() {
            eprintln!("the recording was not sealed in time; if the app exits now it is repaired on the next start");
            return Sealed {
                idle: false,
                ended_recording,
            };
        }
        let pause = Duration::from_millis(50).min(left());
        match &stopping {
            // Wakes as soon as the stop returns, and never waits past the
            // deadline for it.
            Some(done) => match done.recv_timeout(pause) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                answer => {
                    ended_recording |= answer.unwrap_or(false);
                    stopping = None;
                }
            },
            None => std::thread::sleep(pause),
        }
    }
}

/// An install was given up after its seal: starts recording again if the
/// seal ended a recording (or cancelled a pending restart), so that an
/// update that does not happen costs a few seconds of recording and not
/// the rest of it. Call after [`ExitGate::end_install`]. Returns whether a
/// recording was started.
///
/// Nothing starts when the seal ended nothing, when the recorder did not
/// come to rest (it is not known what a start would meet), or when the
/// app is quitting by now. The recording is a new session, started like
/// one by the user and through the same gate.
///
/// An error means the recording did not start and nothing is recording:
/// tell the user. A start that is refused because a recording is already
/// running or starting is not one.
///
/// Either way the engine is told that the app stays
/// ([`Engine::leaving_called_off`]): if the seal ended nothing, the wish
/// to record that it had kept is over. If the start failed, the wish
/// stands: the app failed, the user did not decide to stop, and the next
/// launch tries again (with the user's consent, see [`crate::intent`]).
pub fn resume_after_install<E: Engine + ?Sized>(
    engine: &E,
    gate: &Arc<ExitGate>,
    sealed: Sealed,
) -> EngineResult<bool> {
    // Quitting, or the next install or shutdown has begun: whoever closed
    // the gate seals for itself, and what was kept stays kept for it.
    if gate.leaving().is_some() {
        return Ok(false);
    }
    let resumed = resume_what_was_sealed(engine, gate, sealed);
    engine.leaving_called_off(resumed.is_err());
    resumed
}

fn resume_what_was_sealed<E: Engine + ?Sized>(
    engine: &E,
    gate: &Arc<ExitGate>,
    sealed: Sealed,
) -> EngineResult<bool> {
    if !(sealed.idle && sealed.ended_recording) {
        return Ok(false);
    }
    match gate.enter_start() {
        Ok(_permit) => match engine.resume_after_seal() {
            Ok(resumed) => Ok(resumed),
            // Busy has two meanings. Someone else started a recording in
            // the meantime (the user, from the window): it is recording,
            // which is what was wanted. Or the start was refused although
            // nothing records (the data folder or the server was changed
            // and waits for a restart of the app): that is a recording
            // the user loses, and they are told.
            Err(EngineFailure::Busy(_)) if engine.status().state != RecorderState::Idle => {
                Ok(false)
            }
            Err(e) => Err(e),
        },
        // Quitting, or the next install has begun: either seals for itself.
        Err(_) => Ok(false),
    }
}

/// Errors raised while there was no window to show them.
///
/// The window (and its webview) exists only while the user has it open;
/// the recorder runs on without it. An `error` event sent meanwhile would
/// reach nobody, so it is kept here instead and handed to the window when
/// it next loads. Only the newest [`MissedErrors::KEPT`] are kept: the
/// window shows one message at a time, and what matters for the state is
/// in the status anyway.
#[derive(Debug, Default)]
pub struct MissedErrors {
    state: Mutex<Missed>,
}

#[derive(Debug, Default)]
struct Missed {
    /// The window has loaded and listens for events.
    listening: bool,
    kept: std::collections::VecDeque<crate::engine::EngineError>,
}

impl MissedErrors {
    /// How many errors are kept for the window.
    pub const KEPT: usize = 8;

    fn state(&self) -> std::sync::MutexGuard<'_, Missed> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// An error is to be shown. Returns it back when a window listens
    /// (the caller sends it as an event); otherwise keeps it.
    pub fn report(&self, error: crate::engine::EngineError) -> Option<crate::engine::EngineError> {
        let mut state = self.state();
        if state.listening {
            return Some(error);
        }
        if state.kept.len() == Self::KEPT {
            state.kept.pop_front();
        }
        state.kept.push_back(error);
        None
    }

    /// The window has loaded: from now on it gets errors as events, and
    /// here is what it missed, oldest first.
    pub fn window_loaded(&self) -> Vec<crate::engine::EngineError> {
        let mut state = self.state();
        state.listening = true;
        state.kept.drain(..).collect()
    }

    /// The window is gone.
    pub fn window_closed(&self) {
        self.state().listening = false;
    }
}

/// At launch: starts recording again if a recording was cut off when the
/// app last ended and the user agreed to that (see [`crate::intent`]).
/// Goes through the gate like every start: if the app is already on its
/// way out, nothing starts.
pub fn resume_on_launch<E: Engine + ?Sized>(
    engine: &E,
    gate: &Arc<ExitGate>,
) -> EngineResult<bool> {
    match gate.enter_start() {
        Ok(_permit) => engine.resume_on_launch(),
        Err(_) => Ok(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{Enrollment, MockEngine, MockOptions, RecentSession, Settings};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    #[test]
    fn errors_raised_without_a_window_wait_for_the_next_one() {
        let error = |n: usize| crate::engine::EngineError {
            code: "test".into(),
            message: format!("error {n}"),
        };
        let missed = MissedErrors::default();
        // No window yet (started in the tray): kept.
        assert!(missed.report(error(1)).is_none());
        assert!(missed.report(error(2)).is_none());
        // The window loads: it is handed both, in order, once.
        let shown: Vec<String> = missed
            .window_loaded()
            .into_iter()
            .map(|e| e.message)
            .collect();
        assert_eq!(shown, ["error 1", "error 2"]);
        assert!(missed.window_loaded().is_empty());
        // While it listens, errors go straight to it.
        assert_eq!(missed.report(error(3)).unwrap().message, "error 3");
        assert!(missed.window_loaded().is_empty());
        // Closed again: kept again, the newest eight.
        missed.window_closed();
        for n in 10..10 + MissedErrors::KEPT + 3 {
            assert!(missed.report(error(n)).is_none());
        }
        let shown = missed.window_loaded();
        assert_eq!(shown.len(), MissedErrors::KEPT);
        assert_eq!(shown[0].message, "error 13");
        assert_eq!(shown.last().unwrap().message, "error 20");
    }

    #[test]
    fn no_recording_starts_once_the_app_is_quitting() {
        let gate = Arc::new(ExitGate::default());
        assert_eq!(gate.leaving(), None);
        drop(gate.enter_start().unwrap());
        assert!(gate.begin_quit());
        assert!(!gate.begin_quit(), "quitting happens once");
        assert_eq!(gate.enter_start().unwrap_err(), Leaving::Quitting);
        // A refused start is not counted as in progress.
        assert!(gate.wait_for_starts(Duration::ZERO));
        // Nothing reopens the gate.
        gate.end_install();
        assert_eq!(gate.leaving(), Some(Leaving::Quitting));
    }

    #[test]
    fn an_install_closes_the_gate_until_it_is_given_up() {
        let gate = Arc::new(ExitGate::default());
        gate.begin_install().unwrap();
        assert_eq!(gate.begin_install(), Err(Leaving::Installing));
        assert_eq!(gate.enter_start().unwrap_err(), Leaving::Installing);
        gate.end_install();
        drop(gate.enter_start().unwrap());
        gate.begin_install().unwrap();
    }

    #[test]
    fn a_quit_during_an_install_is_kept_and_blocks_the_next_install() {
        let gate = Arc::new(ExitGate::default());
        gate.begin_install().unwrap();
        // Quit is clicked while the installer is being prepared.
        assert!(gate.begin_quit(), "the quit is accepted, not dropped");
        // The install fails and is given up: the app is still quitting.
        gate.end_install();
        assert!(gate.quitting());
        assert_eq!(gate.enter_start().unwrap_err(), Leaving::Quitting);
        assert_eq!(gate.begin_install(), Err(Leaving::Quitting));
    }

    #[test]
    fn closing_the_gate_waits_for_a_start_already_inside() {
        let gate = Arc::new(ExitGate::default());
        let permit = gate.enter_start().unwrap();
        assert!(gate.begin_quit());
        assert!(
            !gate.wait_for_starts(Duration::from_millis(30)),
            "the start has not returned yet"
        );
        let waiter = {
            let gate = gate.clone();
            std::thread::spawn(move || gate.wait_for_starts(Duration::from_secs(10)))
        };
        std::thread::sleep(Duration::from_millis(30));
        drop(permit);
        assert!(waiter.join().unwrap());
    }

    #[test]
    fn tray_says_what_a_pending_restart_waits_for() {
        let mut st = Status::idle(&Settings::default());
        st.state = RecorderState::Resuming;
        st.resuming = Some("Resuming after sleep".into());
        assert_eq!(tray_tooltip(&st), "segcap: resuming after sleep");
        st.resuming = None;
        assert_eq!(tray_tooltip(&st), "segcap: restarting the recording");
    }

    #[test]
    fn tray_says_when_something_is_left_out() {
        use segcap_core::redaction::RedactionReason;
        let mut st = Status::idle(&Settings::default());
        st.state = RecorderState::Recording;
        st.elapsed_hns = 75 * 10_000_000;
        let plain = tray_tooltip(&st);
        st.redaction = Some(RedactionReason::BlockedApp);
        assert_eq!(
            tray_tooltip(&st),
            format!("{plain}, not recording this window")
        );
        st.redaction = Some(RedactionReason::SecureDesktop);
        assert_eq!(
            tray_tooltip(&st),
            format!("{plain}, not recording this window")
        );
        st.redaction = Some(RedactionReason::PasswordField);
        assert_eq!(tray_tooltip(&st), format!("{plain}, leaving out keys"));
        // Nothing is redacted when nothing records.
        st.state = RecorderState::Idle;
        assert_eq!(tray_tooltip(&st), "segcap: not recording");
    }

    #[test]
    fn tray_says_why_uploads_wait() {
        use crate::uploads::UploadWait;
        let mut st = Status::idle(&Settings::default());
        st.enrolled = true;
        st.backlog_segments = 2;
        for (wait, why) in [
            (UploadWait::Paused, "uploads are paused"),
            (UploadWait::Metered, "the connection is metered"),
            (UploadWait::Battery, "on battery"),
        ] {
            st.uploads.waiting = Some(wait);
            assert_eq!(
                tray_tooltip(&st),
                format!("segcap: stopped, 2 segments waiting, {why}")
            );
        }
        // With nothing to upload there is nothing to say about it.
        st.backlog_segments = 0;
        assert_eq!(tray_tooltip(&st), "segcap: not recording");
    }

    #[test]
    fn tray_never_claims_to_upload_while_uploads_fail() {
        let mut st = Status::idle(&Settings::default());
        assert_eq!(tray_tooltip(&st), "segcap: not recording");
        st.backlog_segments = 3;
        assert_eq!(
            tray_tooltip(&st),
            "segcap: not recording, 3 segments on this PC"
        );
        st.enrolled = true;
        assert_eq!(tray_tooltip(&st), "segcap: stopped, uploading 3 segments");
        st.upload_error = Some("the server is unreachable".into());
        let tip = tray_tooltip(&st);
        assert!(!tip.contains("uploading"), "{tip}");
        assert!(tip.contains("3 segments waiting"), "{tip}");
        // A pending restart is said instead of anything about uploads.
        st.restart_required = Some("Restart segcap to record into D:\\segcap-2.".into());
        assert_eq!(tray_tooltip(&st), "segcap: restart needed before recording");
    }

    #[test]
    fn a_new_listener_is_sent_the_status_the_others_already_have() {
        let pusher = StatusPusher::default();
        let delivered = Mutex::new(Vec::new());
        let push = |status: &'static str| {
            pusher.push(|| status, |s| delivered.lock().unwrap().push(*s));
        };
        push("redacting");
        push("redacting");
        assert_eq!(*delivered.lock().unwrap(), ["redacting"]);
        // A window is created and its page listens: it has seen nothing,
        // so it is sent what is true now, once.
        pusher.new_listener();
        push("redacting");
        push("redacting");
        assert_eq!(*delivered.lock().unwrap(), ["redacting", "redacting"]);
    }

    #[test]
    fn the_same_status_is_not_pushed_twice_in_a_row() {
        let pusher = StatusPusher::default();
        let now = AtomicU64::new(1);
        let seen = Mutex::new(Vec::new());
        let push = || {
            pusher.push(
                || now.load(Ordering::SeqCst),
                |s| seen.lock().unwrap().push(*s),
            )
        };
        push();
        push();
        now.store(2, Ordering::SeqCst);
        push();
        push();
        // Back to an earlier status is a change like any other.
        now.store(1, Ordering::SeqCst);
        push();
        assert_eq!(*seen.lock().unwrap(), [1, 2, 1]);
    }

    #[test]
    fn a_push_during_a_delivery_is_delivered_after_it_never_before() {
        let pusher = Arc::new(StatusPusher::default());
        let now = Arc::new(AtomicU64::new(1));
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        // The first push is held inside its delivery, as a tray call that
        // waits for the main thread is.
        let first = {
            let (pusher, now, seen) = (pusher.clone(), now.clone(), seen.clone());
            std::thread::spawn(move || {
                pusher.push(
                    || now.load(Ordering::SeqCst),
                    |s| {
                        if *s == 1 {
                            entered_tx.send(()).unwrap();
                            release.recv().unwrap();
                        }
                        seen.lock().unwrap().push(*s);
                    },
                )
            })
        };
        entered.recv().unwrap();
        // The status changes and is pushed from another thread meanwhile.
        // That push does not deliver past the one under way, and it does
        // not wait for it either.
        now.store(2, Ordering::SeqCst);
        pusher.push(
            || now.load(Ordering::SeqCst),
            |_| panic!("delivered out of turn"),
        );
        assert!(seen.lock().unwrap().is_empty());
        release_tx.send(()).unwrap();
        first.join().unwrap();
        // The newer status went out second, so it is what is shown.
        assert_eq!(*seen.lock().unwrap(), [1, 2]);
    }

    #[test]
    fn pushes_from_many_threads_end_on_the_current_status() {
        for _ in 0..20 {
            let pusher = Arc::new(StatusPusher::default());
            let now = Arc::new(AtomicU64::new(0));
            let seen = Arc::new(Mutex::new(Vec::new()));
            let inside = Arc::new(AtomicBool::new(false));
            let threads: Vec<_> = (0..8)
                .map(|_| {
                    let (pusher, now, seen, inside) =
                        (pusher.clone(), now.clone(), seen.clone(), inside.clone());
                    std::thread::spawn(move || {
                        for _ in 0..50 {
                            now.fetch_add(1, Ordering::SeqCst);
                            pusher.push(
                                || now.load(Ordering::SeqCst),
                                |s| {
                                    assert!(
                                        !inside.swap(true, Ordering::SeqCst),
                                        "two deliveries at once"
                                    );
                                    std::thread::yield_now();
                                    seen.lock().unwrap().push(*s);
                                    inside.store(false, Ordering::SeqCst);
                                },
                            );
                        }
                    })
                })
                .collect();
            for t in threads {
                t.join().unwrap();
            }
            let seen = seen.lock().unwrap();
            // The status only ever grows here, so anything delivered out
            // of order shows as a step back.
            assert!(seen.windows(2).all(|w| w[0] < w[1]), "{seen:?}");
            assert_eq!(seen.last(), Some(&400), "the last one shown is stale");
        }
    }

    #[test]
    fn a_delivery_that_panics_does_not_block_later_pushes() {
        let pusher = StatusPusher::default();
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pusher.push(|| 1u64, |_| panic!("the tray is gone"))
        }));
        assert!(failed.is_err());
        let seen = Mutex::new(Vec::new());
        pusher.push(|| 2u64, |s| seen.lock().unwrap().push(*s));
        assert_eq!(*seen.lock().unwrap(), [2]);
    }

    #[test]
    fn a_status_whose_delivery_panicked_is_not_taken_as_delivered() {
        let pusher = StatusPusher::default();
        let seen = Mutex::new(Vec::new());
        let deliver = |s: &u64| seen.lock().unwrap().push(*s);
        pusher.push(|| 1u64, deliver);
        // The status changes to 2, and delivering it fails half way.
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pusher.push(|| 2u64, |_| panic!("the tray is gone"))
        }));
        assert!(failed.is_err());
        // The same status again: it never arrived, so it is not skipped
        // as a repeat.
        pusher.push(|| 2u64, deliver);
        assert_eq!(*seen.lock().unwrap(), [1, 2]);
        // Delivered now, and a repeat again.
        pusher.push(|| 2u64, deliver);
        assert_eq!(*seen.lock().unwrap(), [1, 2]);

        // Neither is the one before it: after a failure, whatever is
        // current is sent, also if it equals the last one that arrived.
        let failed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            pusher.push(|| 3u64, |_| panic!("the tray is gone"))
        }));
        assert!(failed.is_err());
        pusher.push(|| 2u64, deliver);
        assert_eq!(*seen.lock().unwrap(), [1, 2, 2]);
    }

    #[test]
    fn a_request_noted_during_a_delivery_that_panics_is_kept() {
        let pusher = Arc::new(StatusPusher::default());
        let now = Arc::new(AtomicU64::new(1));
        let (entered_tx, entered) = mpsc::channel();
        let (release_tx, release) = mpsc::channel::<()>();
        let first = {
            let (pusher, now) = (pusher.clone(), now.clone());
            std::thread::spawn(move || {
                pusher.push(
                    || now.load(Ordering::SeqCst),
                    |_| {
                        entered_tx.send(()).unwrap();
                        release.recv().unwrap();
                        panic!("the tray is gone");
                    },
                )
            })
        };
        entered.recv().unwrap();
        // Noted while the first delivery is under way, and left to it.
        now.store(2, Ordering::SeqCst);
        pusher.push(|| now.load(Ordering::SeqCst), |_| panic!("out of turn"));
        release_tx.send(()).unwrap();
        assert!(first.join().is_err());
        {
            let state = pusher.state();
            assert!(state.wanted, "the noted request was dropped");
            assert!(!state.delivering && state.last.is_none());
        }
        // Whoever pushes next delivers what is current.
        let seen = Mutex::new(Vec::new());
        pusher.push(
            || now.load(Ordering::SeqCst),
            |s| seen.lock().unwrap().push(*s),
        );
        assert_eq!(*seen.lock().unwrap(), [2]);
    }

    #[test]
    fn the_tray_toggle_can_be_clicked_whenever_it_would_stop() {
        let mut st = Status::idle(&Settings::default());
        st.enrolled = true;
        for (state, enabled, label) in [
            (RecorderState::Idle, true, "Start recording"),
            (RecorderState::Starting, false, "Starting..."),
            (RecorderState::Recording, true, "Stop recording"),
            (RecorderState::Stopping, true, "Stopping..."),
            (
                RecorderState::Resuming,
                true,
                "Stop recording (restart pending)",
            ),
        ] {
            st.state = state;
            assert_eq!(tray_toggle_enabled(&st), enabled, "{state:?}");
            assert_eq!(tray_toggle_label(state), label);
        }
        // Only the simulated recorder needs a server to start; a stop
        // never does.
        st.enrolled = false;
        st.state = RecorderState::Idle;
        st.simulated = false;
        assert!(tray_toggle_enabled(&st));
        st.simulated = true;
        assert!(!tray_toggle_enabled(&st));
        st.state = RecorderState::Stopping;
        assert!(tray_toggle_enabled(&st));
    }

    fn demo_engine() -> MockEngine {
        MockEngine::new(
            Arc::new(|_| {}),
            MockOptions {
                demo: true,
                recovery: false,
            },
        )
    }

    const STATES: [RecorderState; 5] = [
        RecorderState::Idle,
        RecorderState::Starting,
        RecorderState::Recording,
        RecorderState::Stopping,
        RecorderState::Resuming,
    ];

    #[test]
    fn every_tray_item_has_one_meaning_in_every_state() {
        use RecorderState::*;
        // Every item with every state of the recorder at the click.
        for state in STATES {
            // The start item starts from idle and does nothing otherwise.
            assert_eq!(
                tray_action(TrayMenu::Start, state),
                if state == Idle {
                    TrayAction::Start
                } else {
                    TrayAction::Nothing
                },
                "start item, {state:?}"
            );
            // The stop item stops what there is to stop, and nothing else.
            assert_eq!(
                tray_action(TrayMenu::Stop, state),
                if matches!(state, Recording | Stopping | Resuming) {
                    TrayAction::Stop
                } else {
                    TrayAction::Nothing
                },
                "stop item, {state:?}"
            );
            assert_eq!(
                tray_action(TrayMenu::Starting, state),
                TrayAction::Nothing,
                "starting item, {state:?}"
            );
            // And for no state at all: the stop item never starts, the
            // start item never stops.
            assert_ne!(tray_action(TrayMenu::Stop, state), TrayAction::Start);
            assert_ne!(tray_action(TrayMenu::Start, state), TrayAction::Stop);
        }
    }

    #[test]
    fn the_tray_menu_follows_the_state_and_its_ids_are_distinct() {
        use RecorderState::*;
        assert_eq!(tray_menu(Idle), TrayMenu::Start);
        assert_eq!(tray_menu(Starting), TrayMenu::Starting);
        for state in [Recording, Stopping, Resuming] {
            assert_eq!(tray_menu(state), TrayMenu::Stop);
        }
        // The menu shown in a state is the one whose item acts in it (or
        // the disabled one).
        for state in STATES {
            let shown = tray_menu(state);
            assert_eq!(
                tray_action(shown, state) == TrayAction::Nothing,
                shown == TrayMenu::Starting
            );
        }
        for menu in TrayMenu::ALL {
            assert_eq!(TrayMenu::of_item(menu.item_id()), Some(menu));
            for other in TrayMenu::ALL {
                assert_eq!(menu.item_id() == other.item_id(), menu == other);
            }
        }
        // The ids of the items every menu shares, and the id the single
        // relabelled item used to have, are none of them.
        for id in ["show", "quit", "toggle", ""] {
            assert_eq!(TrayMenu::of_item(id), None);
        }
    }

    #[test]
    fn the_tray_items_start_stop_and_respect_the_gate() {
        let engine = demo_engine();
        let gate = Arc::new(ExitGate::default());
        tray_click(&engine, &gate, TrayMenu::Start).unwrap();
        assert_eq!(engine.status().state, RecorderState::Recording);
        tray_click(&engine, &gate, TrayMenu::Stop).unwrap();
        assert_eq!(engine.status().state, RecorderState::Idle);
        // No start while an update is being installed, and the permit of
        // the refused start is not kept.
        gate.begin_install().unwrap();
        assert!(matches!(
            tray_click(&engine, &gate, TrayMenu::Start),
            Err(EngineFailure::Busy(_))
        ));
        assert_eq!(engine.status().state, RecorderState::Idle);
        assert!(gate.wait_for_starts(Duration::ZERO));
    }

    #[test]
    fn a_click_on_the_stop_item_never_starts_a_recording() {
        let engine = demo_engine();
        let gate = Arc::new(ExitGate::default());
        // The menu was opened while it read "Stopping..." or "Stop
        // recording"; the save finished before the click, so the recorder
        // is idle by now. Clicked at once and clicked a minute later are
        // the same click: it has the stop item's id.
        for _ in 0..3 {
            assert_eq!(engine.status().state, RecorderState::Idle);
            tray_click(&engine, &gate, TrayMenu::Stop).unwrap();
            assert_eq!(engine.status().state, RecorderState::Idle);
            assert!(engine.status().session_id.is_none());
        }
        // "Starting..." does nothing, whatever the recorder does.
        tray_click(&engine, &gate, TrayMenu::Starting).unwrap();
        assert_eq!(engine.status().state, RecorderState::Idle);
        engine.start_recording().unwrap();
        tray_click(&engine, &gate, TrayMenu::Starting).unwrap();
        assert_eq!(engine.status().state, RecorderState::Recording);
        assert!(gate.wait_for_starts(Duration::ZERO));
    }

    #[test]
    fn a_click_on_the_start_item_never_stops_a_recording() {
        let engine = demo_engine();
        let gate = Arc::new(ExitGate::default());
        // The menu was opened while it read "Start recording"; a recording
        // was started from the window before the click. It is what the
        // click asked for.
        engine.start_recording().unwrap();
        let session = engine.status().session_id;
        assert!(session.is_some());
        tray_click(&engine, &gate, TrayMenu::Start).unwrap();
        let st = engine.status();
        assert_eq!(st.state, RecorderState::Recording);
        assert_eq!(st.session_id, session, "not stopped, not started again");
        // A deliberate start right after a stop is a start: nothing waits.
        tray_click(&engine, &gate, TrayMenu::Stop).unwrap();
        tray_click(&engine, &gate, TrayMenu::Start).unwrap();
        let st = engine.status();
        assert_eq!(st.state, RecorderState::Recording);
        assert_ne!(st.session_id, session);
    }

    /// Records, and answers a stop in an awkward way.
    struct StuckStop {
        inner: MockEngine,
        stopping: AtomicBool,
        how: StopGoes,
    }

    impl Engine for StuckStop {
        fn status(&self) -> Status {
            let mut st = self.inner.status();
            if self.stopping.load(Ordering::SeqCst) {
                st.state = RecorderState::Stopping;
            }
            st
        }
        fn start_recording(&self) -> EngineResult<()> {
            self.inner.start_recording()
        }
        fn stop_recording(&self) -> EngineResult<()> {
            match self.how {
                StopGoes::Never => {
                    self.stopping.store(true, Ordering::SeqCst);
                    loop {
                        std::thread::sleep(Duration::from_secs(3600));
                    }
                }
                StopGoes::UserWasFirst => {
                    self.inner.stop_recording()?;
                    Err(EngineFailure::Busy("Not recording.".into()))
                }
                StopGoes::Fails => {
                    self.inner.stop_recording()?;
                    Err(EngineFailure::Internal("the disk is full".into()))
                }
            }
        }
        fn set_input_logging(&self, enabled: bool) -> EngineResult<()> {
            self.inner.set_input_logging(enabled)
        }
        fn set_uploads_paused(&self, paused: bool) -> EngineResult<()> {
            self.inner.set_uploads_paused(paused)
        }
        fn choose_local_only(&self) -> EngineResult<()> {
            self.inner.choose_local_only()
        }
        fn toggle_input_logging(&self) -> EngineResult<bool> {
            self.inner.toggle_input_logging()
        }
        fn settings(&self) -> Settings {
            self.inner.settings()
        }
        fn save_settings(&self, settings: Settings, confirm: bool) -> EngineResult<Settings> {
            self.inner.save_settings(settings, confirm)
        }
        fn enroll(&self, url: &str, key: &str, confirm: bool) -> EngineResult<Enrollment> {
            self.inner.enroll(url, key, confirm)
        }
        fn recent_sessions(&self) -> Vec<RecentSession> {
            self.inner.recent_sessions()
        }
        fn dismiss_recovery(&self) {
            self.inner.dismiss_recovery()
        }
    }

    /// How the stop of a [`StuckStop`] goes.
    #[derive(Clone, Copy)]
    enum StopGoes {
        /// It never comes back.
        Never,
        /// The user's stop got in just ahead: the recording is stopped,
        /// and this stop is refused as busy.
        UserWasFirst,
        /// The recording stops, with an error.
        Fails,
    }

    #[test]
    fn quitting_is_bounded_even_when_the_stop_never_returns() {
        let engine = Arc::new(StuckStop {
            inner: MockEngine::new(
                Arc::new(|_| {}),
                MockOptions {
                    demo: true,
                    recovery: false,
                },
            ),
            stopping: AtomicBool::new(false),
            how: StopGoes::Never,
        });
        engine.start_recording().unwrap();
        let began = Instant::now();
        assert!(!seal_before_quit(&engine, Duration::from_millis(300)));
        let took = began.elapsed();
        assert!(took >= Duration::from_millis(300), "{took:?}");
        assert!(took < Duration::from_secs(5), "{took:?}");
        // The stop was attempted, once.
        assert!(engine.stopping.load(Ordering::SeqCst));
    }

    #[test]
    fn a_seal_only_claims_a_recording_its_own_stop_ended() {
        let gate = Arc::new(ExitGate::default());
        let limit = Duration::from_secs(10);
        // The seal's stop is accepted: it ended the recording, and a
        // given-up install starts it again.
        let engine = Arc::new(demo_engine());
        engine.start_recording().unwrap();
        let sealed = seal_before_install(&engine, limit);
        assert_eq!(
            sealed,
            Sealed {
                idle: true,
                ended_recording: true
            }
        );
        assert!(matches!(
            resume_after_install(&*engine, &gate, sealed),
            Ok(true)
        ));
        assert_eq!(engine.status().state, RecorderState::Recording);

        // The user's stop got in just ahead of the seal's, or the stop
        // failed: the recording is over, but not by this seal, and a
        // given-up install leaves it stopped.
        for how in [StopGoes::UserWasFirst, StopGoes::Fails] {
            let engine = Arc::new(StuckStop {
                inner: demo_engine(),
                stopping: AtomicBool::new(false),
                how,
            });
            engine.start_recording().unwrap();
            let sealed = seal_before_install(&engine, limit);
            assert_eq!(
                sealed,
                Sealed {
                    idle: true,
                    ended_recording: false
                }
            );
            assert!(matches!(
                resume_after_install(&*engine, &gate, sealed),
                Ok(false)
            ));
            assert_eq!(engine.status().state, RecorderState::Idle);
        }
        assert!(gate.wait_for_starts(Duration::ZERO));
    }

    #[test]
    fn a_resume_that_finds_a_recording_running_is_no_failure() {
        let gate = Arc::new(ExitGate::default());
        let engine = demo_engine();
        let sealed = Sealed {
            idle: true,
            ended_recording: true,
        };
        // The user started one from the window before the resume got to
        // it: the engine answers busy, and a recording is running.
        engine.start_recording().unwrap();
        let session = engine.status().session_id;
        assert!(matches!(
            resume_after_install(&engine, &gate, sealed),
            Ok(false)
        ));
        let st = engine.status();
        assert_eq!(st.state, RecorderState::Recording);
        assert_eq!(st.session_id, session);
        assert!(gate.wait_for_starts(Duration::ZERO));
    }

    #[test]
    fn mock_toggle_flips_input_logging() {
        let e = MockEngine::new(Arc::new(|_| {}), MockOptions::default());
        let before = e.status().input_logging;
        assert_eq!(e.toggle_input_logging().unwrap(), !before);
        assert_eq!(e.toggle_input_logging().unwrap(), before);
    }
}
