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
//! 3. On "it ends now" the seal gets at most
//!    [`SessionEndLimits::end_wait`] more. Then the reason is taken back,
//!    sealed or not, and Windows goes on. The reason is never held longer
//!    than the seal runs, and never longer than the two limits together.
//! 4. Whatever was not sealed by then is what a crash leaves behind:
//!    the next launch repairs it (crash recovery).
//!
//! A stop made here keeps the intent to record (see [`crate::intent`]):
//! with the user's consent the next launch goes on recording.
//!
//! If the end of the session is called off, the gate opens again and a
//! recording this seal ended starts again, in a new session, like after
//! an install that was given up.
//!
//! The messages come from `segcap_capture::host::session_end`.

use crate::engine::Engine;
use crate::shell::{resume_after_install, seal_before_install, ExitGate, Sealed};
pub use segcap_capture::host::session_end::{watch, SessionEndWatch};
use segcap_capture::host::session_end::{SessionEndHandler, ShutdownBlock};
use std::sync::{mpsc, Arc};
use std::time::Duration;

/// What the shutdown screen says while the seal runs.
pub const BLOCK_REASON: &str = "Saving the last seconds of the recording.";

/// How long the seal thread itself keeps trying. Longer than both waits:
/// when the end is called off, the seal still finishes.
const SEAL_TIMEOUT: Duration = Duration::from_secs(15);

/// How long each message waits for the seal.
#[derive(Debug, Clone, Copy)]
pub struct SessionEndLimits {
    /// Before answering "may the session end?". Windows allows five
    /// seconds.
    pub query_wait: Duration,
    /// After "it ends now". Windows allows five seconds here too.
    pub end_wait: Duration,
}

impl Default for SessionEndLimits {
    fn default() -> Self {
        Self {
            query_wait: Duration::from_secs(3),
            end_wait: Duration::from_secs(4),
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
    /// ended is running again.
    CalledOff { resumed: bool },
    /// The end was called off and the recording could not be started
    /// again: a sentence for the user.
    ResumeFailed(String),
}

/// Handles the two messages for one engine.
pub struct SessionEnd {
    engine: Arc<dyn Engine>,
    gate: Arc<ExitGate>,
    limits: SessionEndLimits,
    /// The seal under way.
    seal: Option<mpsc::Receiver<Sealed>>,
    /// How the seal ended, once it has.
    sealed: Option<Sealed>,
    /// A reason is held with Windows.
    holding: bool,
    report: Box<dyn Fn(SessionEndEvent) + Send>,
}

impl SessionEnd {
    pub fn new(
        engine: Arc<dyn Engine>,
        gate: Arc<ExitGate>,
        limits: SessionEndLimits,
        report: impl Fn(SessionEndEvent) + Send + 'static,
    ) -> Self {
        Self {
            engine,
            gate,
            limits,
            seal: None,
            sealed: None,
            holding: false,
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
        let spawned = std::thread::Builder::new()
            .name("segcap-session-seal".into())
            .spawn(move || {
                // A start that got in before the gate closed returns
                // first, so the seal sees its recording.
                gate.wait_for_starts(SEAL_TIMEOUT);
                let _ = tx.send(seal_before_install(&engine, SEAL_TIMEOUT));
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
        if std::mem::take(&mut self.holding) {
            block.release();
        }
    }
}

impl SessionEndHandler for SessionEnd {
    fn query(&mut self, block: &dyn ShutdownBlock) {
        self.begin();
        if !self.wait(self.limits.query_wait) && !self.holding {
            block.hold(BLOCK_REASON);
            self.holding = true;
        }
    }

    fn end(&mut self, ending: bool, block: &dyn ShutdownBlock) {
        if ending {
            // A critical shutdown tells without asking first.
            self.begin();
            let done = self.wait(self.limits.end_wait);
            self.release(block);
            let idle = self.sealed.is_some_and(|s| s.idle);
            (self.report)(if done && idle {
                SessionEndEvent::Sealed
            } else {
                SessionEndEvent::NotSealedInTime
            });
            return;
        }
        // Called off. Nothing holds Windows up any more.
        self.release(block);
        // A seal cannot be taken back: it is let finish, then what it
        // ended is started again.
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
                        "Windows did not shut down after all, and recording could not be started again: {e} Press Record to start."
                    )),
                }
                }
                _ => SessionEndEvent::CalledOff { resumed: false },
            };
        (self.report)(event);
    }
}
