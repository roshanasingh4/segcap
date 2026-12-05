//! Pure helpers for the app shell (tray and quit), kept next to the engine
//! so they are tested without the window toolkit.

use crate::engine::{Engine, EngineFailure, RecorderState, Status};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

fn format_elapsed(hns: i64) -> String {
    let s = hns / 10_000_000;
    format!("{:02}:{:02}:{:02}", s / 3600, s / 60 % 60, s % 60)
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
        // A change of folder or server waits for a restart: nothing records
        // or uploads until then.
        RecorderState::Idle if status.restart_required.is_some() => {
            "segcap: restart needed before recording".into()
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
    let deadline = Instant::now() + timeout;
    let left = || deadline.saturating_duration_since(Instant::now());
    let mut stopping: Option<mpsc::Receiver<()>> = None;
    loop {
        match engine.status().state {
            RecorderState::Idle => return true,
            RecorderState::Recording if stopping.is_none() => {
                let (done_tx, done) = mpsc::channel();
                let engine = engine.clone();
                let spawned = std::thread::Builder::new()
                    .name("segcap-quit-stop".into())
                    .spawn(move || {
                        // A refusal means the state moved under us; the
                        // loop sees where to.
                        if let Err(e @ EngineFailure::Internal(_)) = engine.stop_recording() {
                            eprintln!("stop on quit failed: {e}");
                        }
                        let _ = done_tx.send(());
                    });
                match spawned {
                    Ok(_) => stopping = Some(done),
                    Err(e) => eprintln!("stop on quit could not start: {e}"),
                }
            }
            RecorderState::Recording | RecorderState::Starting | RecorderState::Stopping => {}
        }
        if left().is_zero() {
            eprintln!("quitting before the recording was sealed; it is repaired on the next start");
            return false;
        }
        let pause = Duration::from_millis(50).min(left());
        match &stopping {
            // Wakes as soon as the stop returns, and never waits past the
            // deadline for it.
            Some(done) => {
                if !matches!(
                    done.recv_timeout(pause),
                    Err(mpsc::RecvTimeoutError::Timeout)
                ) {
                    stopping = None;
                }
            }
            None => std::thread::sleep(pause),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::{
        EngineResult, Enrollment, MockEngine, MockOptions, RecentSession, Settings,
    };
    use std::sync::atomic::{AtomicBool, Ordering};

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

    /// Records, and never comes back from a stop.
    struct StuckStop {
        inner: MockEngine,
        stopping: AtomicBool,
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
            self.stopping.store(true, Ordering::SeqCst);
            loop {
                std::thread::sleep(Duration::from_secs(3600));
            }
        }
        fn set_input_logging(&self, enabled: bool) -> EngineResult<()> {
            self.inner.set_input_logging(enabled)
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
    fn mock_toggle_flips_input_logging() {
        let e = MockEngine::new(Arc::new(|_| {}), MockOptions::default());
        let before = e.status().input_logging;
        assert_eq!(e.toggle_input_logging().unwrap(), !before);
        assert_eq!(e.toggle_input_logging().unwrap(), before);
    }
}
