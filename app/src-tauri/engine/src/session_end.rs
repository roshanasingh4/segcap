//! What the recorder does when Windows ends the session (sign-out,
//! restart, shutdown), driven by the two messages Windows sends:
//! "may the session end?" and "it ends now" or "it was called off".
//!
//! The recording is sealed the way Stop seals it, so the last segment is
//! a complete file with its checksum instead of something for crash
//! recovery to repair. Windows gives a window about five seconds per
//! message, so the waits here are bounded:
//!
//! 1. On the question, the exit gate closes (nothing starts from here
//!    on) and the seal begins on a thread of its own. The answer waits
//!    for it for at most [`SessionEndLimits::query_wait`]. A seal usually
//!    takes well under a second, and then that is all: Windows is never
//!    shown a reason to wait.
//! 2. Only if the seal is still running after that does the app give
//!    Windows a reason ([`BLOCK_REASON`]), which the shutdown screen
//!    shows.
//!    While a reason is held Windows waits and sends nothing more. So
//!    the seal wakes the driver when it is done ([`SessionEndWaker`]),
//!    and the driver takes the reason back at that moment, on the
//!    thread that owns the window. If the seal hangs, the reason is
//!    taken back when it has been held for
//!    [`SessionEndLimits::hold_cap`], regardless: the PC is never left
//!    on the shutdown screen by this app ([`release_reason`]).
//! 3. On "it ends now" the seal gets at most
//!    [`SessionEndLimits::end_wait`] more. Then a reason that is still
//!    held is taken back, sealed or not, and Windows goes on.
//! 4. Whatever was not sealed by then is what a crash leaves behind:
//!    the next launch repairs it (crash recovery).
//!
//! A stop made here keeps the intent to record (see [`crate::intent`]):
//! with the user's consent the next launch goes on recording. A Stop
//! the user presses meanwhile ends it all the same.
//!
//! If the end of the session is called off, the gate opens again and a
//! recording this seal ended starts again, in a new session, like after
//! an install that was given up; a recording that was waiting for room
//! on the disk waits again. If that does not work the user is told; the
//! intent to record stands, and the next launch tries again.
//!
//! When the end is called off while the seal is still running, the
//! driver waits for the seal on the window's thread, for at most
//! [`SEAL_TIMEOUT`] and a second, before it starts anything again. A new
//! question from Windows in that time is answered only after the wait
//! (the window looks busy to Windows meanwhile, and the shutdown screen
//! offers to end it). This is kept on purpose: done on another thread,
//! the end of that wait would race with the new question over the exit
//! gate and could open it again under a seal that has just begun. It
//! only happens when a seal is still running after the question's own
//! wait ([`SessionEndLimits::query_wait`]), which takes a seal that is
//! held up (a stuck device, a disk that does not answer).
//!
//! Windows answers the question with "it ends now" or "called off". If
//! neither arrives within [`SessionEndLimits::answer_wait`], the end
//! counts as called off, so that recording is not refused for the rest
//! of the day with "Windows is signing out".
//!
//! An installer can send the same two messages through the Restart
//! Manager to make the app close. Then nobody ends the process: after
//! the seal the driver reports [`SessionEndEvent::CloseApp`] and the app
//! exits by itself. The intent to record stands, as for any update.
//!
//! The messages, the timer and the waker come from
//! `segcap_capture::host::session_end`.

use crate::engine::Engine;
use crate::shell::{resume_after_install, seal_before_session_end, ExitGate, Sealed};
pub use segcap_capture::host::session_end::{watch, SessionEndWaker, SessionEndWatch};
use segcap_capture::host::session_end::{SessionEndHandler, ShutdownBlock};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

/// What the shutdown screen says while the seal runs.
pub const BLOCK_REASON: &str = "Saving the last seconds of the recording.";

/// How long the seal thread itself keeps trying. Longer than both waits:
/// when the end is called off, the seal still finishes.
const SEAL_TIMEOUT: Duration = Duration::from_secs(15);

/// The limits of the waits.
#[derive(Debug, Clone, Copy)]
pub struct SessionEndLimits {
    /// Before answering "may the session end?". Windows allows five
    /// seconds.
    pub query_wait: Duration,
    /// After "it ends now". Windows allows five seconds here too.
    pub end_wait: Duration,
    /// The longest a reason is held with Windows, whatever the seal
    /// does. While a reason is held Windows waits on its "these apps are
    /// preventing shutdown" screen and sends nothing more, so nothing
    /// else would ever take it back if the seal hung.
    pub hold_cap: Duration,
    /// How long the answer to the question is waited for. If neither
    /// "it ends now" nor "called off" arrives in this time, the end
    /// counts as called off: the gate opens again and what was sealed
    /// goes on. A shutdown that does come later is sealed like one that
    /// never asked.
    pub answer_wait: Duration,
}

impl Default for SessionEndLimits {
    fn default() -> Self {
        Self {
            query_wait: Duration::from_secs(3),
            end_wait: Duration::from_secs(4),
            hold_cap: Duration::from_secs(10),
            answer_wait: Duration::from_secs(45),
        }
    }
}

/// What happened, for whoever shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEndEvent {
    /// The session ends and nothing is left unsealed.
    Sealed,
    /// The session ends and the seal was not done in time: the next
    /// launch repairs the last segment.
    NotSealedInTime,
    /// The end was called off. `resumed` when a recording the seal had
    /// ended is running again (or waits again for what it waited for).
    CalledOff { resumed: bool },
    /// The end was called off and the recording could not be started
    /// again: a sentence for the user.
    ResumeFailed(String),
    /// An installer asked the app to close (Restart Manager) and the
    /// recording has been dealt with: the process has to exit by itself
    /// now, nobody ends it. Comes after `Sealed` or `NotSealedInTime`.
    CloseApp,
}

/// What to do about the reason held with Windows, given how things
/// stand. The reason is for the time the seal runs and not a moment
/// longer, and never for longer than the cap.
pub fn release_reason(holding: bool, seal_done: bool, held_for: Duration, cap: Duration) -> bool {
    holding && (seal_done || held_for >= cap)
}

/// When the driver has to look again on its own: when the reason
/// reaches its cap, and when the wait for the answer runs out. `None`
/// when neither is open.
pub fn next_look(
    held_for: Option<Duration>,
    asked_for: Option<Duration>,
    limits: &SessionEndLimits,
) -> Option<Duration> {
    let cap = held_for.map(|held| limits.hold_cap.saturating_sub(held));
    let answer = asked_for.map(|asked| limits.answer_wait.saturating_sub(asked));
    match (cap, answer) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Handles the messages for one engine.
pub struct SessionEnd {
    engine: Arc<dyn Engine>,
    gate: Arc<ExitGate>,
    limits: SessionEndLimits,
    /// Wakes the thread that calls this driver when the seal is done.
    waker: SessionEndWaker,
    /// The seal under way.
    seal: Option<mpsc::Receiver<Sealed>>,
    /// How the seal ended, once it has.
    sealed: Option<Sealed>,
    /// A reason is held with Windows since then.
    holding: Option<Instant>,
    /// Windows asked and has not answered since then.
    asked: Option<Instant>,
    report: Box<dyn Fn(SessionEndEvent) + Send>,
}

impl SessionEnd {
    pub fn new(
        engine: Arc<dyn Engine>,
        gate: Arc<ExitGate>,
        limits: SessionEndLimits,
        waker: SessionEndWaker,
        report: impl Fn(SessionEndEvent) + Send + 'static,
    ) -> Self {
        Self {
            engine,
            gate,
            limits,
            waker,
            seal: None,
            sealed: None,
            holding: None,
            asked: None,
            report: Box::new(report),
        }
    }

    /// Closes the gate and starts the seal, once.
    fn begin(&mut self) {
        self.gate.begin_session_end();
        if self.seal.is_some() || self.sealed.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let engine = self.engine.clone();
        let gate = self.gate.clone();
        let waker = self.waker.clone();
        let spawned = std::thread::Builder::new()
            .name("segcap-session-seal".into())
            .spawn(move || {
                // A start that got in before the gate closed returns
                // first, so the seal sees its recording.
                gate.wait_for_starts(SEAL_TIMEOUT);
                let sealed = seal_before_session_end(&engine, SEAL_TIMEOUT);
                drop(engine);
                let _ = tx.send(sealed);
                // The driver may be holding a reason for this seal and
                // hear nothing more from Windows until it is taken back.
                waker.wake();
            });
        match spawned {
            Ok(_) => self.seal = Some(rx),
            // No thread: nothing was sealed and nothing will be.
            Err(_) => {
                self.sealed = Some(Sealed {
                    idle: false,
                    ended_recording: false,
                })
            }
        }
    }

    /// Waits for the seal for at most `limit`. True once it has ended.
    fn wait(&mut self, limit: Duration) -> bool {
        if self.sealed.is_some() {
            return true;
        }
        let Some(seal) = &self.seal else {
            return false;
        };
        match seal.recv_timeout(limit) {
            Ok(sealed) => self.sealed = Some(sealed),
            Err(mpsc::RecvTimeoutError::Timeout) => return false,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                self.sealed = Some(Sealed {
                    idle: false,
                    ended_recording: false,
                })
            }
        }
        self.seal = None;
        true
    }

    fn release(&mut self, block: &dyn ShutdownBlock) {
        if self.holding.take().is_some() {
            block.release();
        }
    }

    fn next(&self) -> Option<Duration> {
        next_look(
            self.holding.map(|since| since.elapsed()),
            self.asked.map(|since| since.elapsed()),
            &self.limits,
        )
    }

    /// The end of the session was called off, by Windows or by the
    /// answer never coming.
    fn called_off(&mut self, block: &dyn ShutdownBlock) {
        // Nothing holds Windows up any more.
        self.release(block);
        self.asked = None;
        let began = self.seal.is_some() || self.sealed.is_some();
        if !began {
            (self.report)(SessionEndEvent::CalledOff { resumed: false });
            return;
        }
        // A seal cannot be taken back: it is let finish, then what it
        // ended is started again. Waited for on this thread, which
        // holds up the window's messages meanwhile: see the module
        // documentation for why.
        let done = self.wait(SEAL_TIMEOUT + Duration::from_secs(1));
        self.gate.end_session_end();
        let sealed = self.sealed.take();
        self.seal = None;
        let event =
            match sealed {
                Some(sealed) if done => {
                    match resume_after_install(&*self.engine, &self.gate, sealed) {
                    Ok(resumed) => SessionEndEvent::CalledOff { resumed },
                    Err(e) => SessionEndEvent::ResumeFailed(format!(
                        "Windows did not shut down after all, and recording could not be started again: {e} {}",
                        crate::intent::resume_again(self.engine.settings().startup.resume_recording)
                    )),
                }
                }
                _ => {
                    // The seal never came to rest. The app stays, and what
                    // was kept for the way out is settled all the same.
                    if self.gate.leaving().is_none() {
                        self.engine.leaving_called_off(false);
                    }
                    SessionEndEvent::CalledOff { resumed: false }
                }
            };
        (self.report)(event);
    }
}

impl SessionEndHandler for SessionEnd {
    fn query(&mut self, block: &dyn ShutdownBlock) -> Option<Duration> {
        self.begin();
        self.asked.get_or_insert_with(Instant::now);
        if !self.wait(self.limits.query_wait) && self.holding.is_none() {
            block.hold(BLOCK_REASON);
            self.holding = Some(Instant::now());
        }
        self.next()
    }

    fn end(
        &mut self,
        ending: bool,
        close_app: bool,
        block: &dyn ShutdownBlock,
    ) -> Option<Duration> {
        if !ending {
            self.called_off(block);
            return self.next();
        }
        // A critical shutdown tells without asking first.
        self.begin();
        self.asked = None;
        let done = self.wait(self.limits.end_wait);
        self.release(block);
        let idle = self.sealed.is_some_and(|s| s.idle);
        (self.report)(if done && idle {
            SessionEndEvent::Sealed
        } else {
            SessionEndEvent::NotSealedInTime
        });
        if close_app {
            (self.report)(SessionEndEvent::CloseApp);
        }
        self.next()
    }

    fn tick(&mut self, block: &dyn ShutdownBlock) -> Option<Duration> {
        let seal_done = self.wait(Duration::ZERO);
        let held_for = self.holding.map(|since| since.elapsed());
        if release_reason(
            held_for.is_some(),
            seal_done,
            held_for.unwrap_or_default(),
            self.limits.hold_cap,
        ) {
            self.release(block);
        }
        if self
            .asked
            .is_some_and(|since| since.elapsed() >= self.limits.answer_wait)
        {
            self.called_off(block);
        }
        self.next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const S: Duration = Duration::from_secs(1);

    #[test]
    fn the_reason_is_held_only_while_the_seal_runs_and_never_past_the_cap() {
        let cap = 10 * S;
        // No reason, nothing to release.
        assert!(!release_reason(false, true, Duration::ZERO, cap));
        // The seal runs: held.
        assert!(!release_reason(true, false, S, cap));
        // The seal is done: released at once, however short the hold.
        assert!(release_reason(true, true, Duration::ZERO, cap));
        // The seal hangs: released at the cap regardless.
        assert!(!release_reason(true, false, cap - S, cap));
        assert!(release_reason(true, false, cap, cap));
        assert!(release_reason(true, false, cap + S, cap));
    }

    #[test]
    fn the_driver_looks_again_when_the_next_limit_runs_out() {
        let limits = SessionEndLimits {
            query_wait: 3 * S,
            end_wait: 4 * S,
            hold_cap: 10 * S,
            answer_wait: 45 * S,
        };
        // Nothing open: no timer.
        assert_eq!(next_look(None, None, &limits), None);
        // Asked, no reason held: when the answer is overdue.
        assert_eq!(next_look(None, Some(5 * S), &limits), Some(40 * S));
        // A reason is held: its cap comes first.
        assert_eq!(next_look(Some(2 * S), Some(5 * S), &limits), Some(8 * S));
        // Past a limit: at once, not never.
        assert_eq!(next_look(Some(11 * S), None, &limits), Some(Duration::ZERO));
        assert_eq!(next_look(None, Some(50 * S), &limits), Some(Duration::ZERO));
    }
}
