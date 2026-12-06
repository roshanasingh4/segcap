//! The engine under bad conditions: a disk that fills up, a backlog that
//! outgrows its quota. Same harness as the tests next door: a fake
//! recorder that seals real journal rows, and a host the test controls.

use super::*;

/// Seals the open segment claiming `bytes` of video, without writing
/// them: the backlog is counted from the journal.
fn seal_claiming(session: &FakeSession, bytes: u64) {
    let mut next = session.next.lock().unwrap();
    let (path, events) = session.paths(*next);
    std::fs::write(&path, b"x").unwrap();
    std::fs::write(&events, b"").unwrap();
    session
        .journal
        .seal_segment(&SegmentInfo {
            session_id: session.id,
            index: *next,
            start_hns: i64::from(*next) * 4 * HNS_PER_SEC,
            duration_hns: 4 * HNS_PER_SEC,
            size_bytes: bytes,
            sha256: "0".repeat(64),
            recovered: false,
        })
        .unwrap();
    *next += 1;
    session.begin(*next);
}

fn session_events(journal: &Journal, id: SessionId, kind: &str) -> Vec<serde_json::Value> {
    journal
        .events(id)
        .unwrap()
        .into_iter()
        .filter(|(_, k, _)| k == kind)
        .map(|(_, _, detail)| detail)
        .collect()
}

/// Every segment row of `id` is sealed: nothing was left half written.
fn all_sealed(e: &RealEngine, id: SessionId) -> usize {
    let core = e.inner.core.as_ref().unwrap();
    let rows = core.reads.segments(id).unwrap();
    for row in &rows {
        assert!(row.info.is_some(), "segment {} was left open", row.index);
        assert_eq!(row.state, SegmentState::Sealed, "segment {}", row.index);
        assert!(row.path.is_file(), "segment {} has no file", row.index);
    }
    rows.len()
}

#[test]
fn a_disk_under_its_floor_seals_the_recording_and_holds_it_until_there_is_room() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session();
    first.seal();
    first.seal();
    assert_eq!(e.status().storage.free_bytes, Some(100 << 30));
    assert_eq!(e.status().storage.blocked, None);

    // The disk fills up (somebody renders next to the recorder).
    h.host.set_free_gb(3);
    e.tick_now();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert_eq!(st.resuming.as_deref(), Some("Waiting for free disk space"));
    assert_eq!(st.storage.blocked, Some(DiskBlock::DiskLow));
    assert!(st.storage.message.as_deref().unwrap().contains("3 GB free"));
    assert_eq!(
        st.last_error, None,
        "a hold is not an error of the recording"
    );
    let errors = h.errors();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].code, "disk_low");
    assert!(errors[0].message.contains("Everything recorded was kept"));
    // Stopped like a stop by the user: the open segment was sealed, the
    // session is stopped, every file is there.
    assert_eq!(all_sealed(&e, first.id), 3);
    let core = e.inner.core.as_ref().unwrap();
    assert_eq!(
        core.reads.session(first.id).unwrap().unwrap().state,
        SessionState::Stopped
    );

    // No start is attempted while the disk is low, and not at the bare
    // line either: there has to be room to spare.
    for gb in [3, 5, 6] {
        h.host.set_free_gb(gb);
        e.tick_now();
        assert_eq!(e.status().state, RecorderState::Resuming, "{gb} GB free");
    }
    assert_eq!(h.fake.starts(), 1);

    // Room again: recording continues in a new session that names the
    // one it continues.
    h.host.set_free_gb(40);
    e.tick_now();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Recording);
    assert_eq!(st.storage.blocked, None);
    assert_eq!(h.fake.starts(), 2);
    let second = h.session();
    assert_ne!(second.id, first.id);
    assert!(st
        .notices
        .iter()
        .any(|n| n.contains("after disk space was freed")));
    let links = session_events(&core.reads, second.id, "session_continues");
    assert_eq!(links.len(), 1);
    assert_eq!(links[0]["previous_session_id"], first.id.to_string());
    assert_eq!(links[0]["reason"], "disk_space");
    // Nothing of the first session was touched meanwhile.
    assert_eq!(all_sealed(&e, first.id), 3);
    e.stop_recording().unwrap();
}

#[test]
fn a_backlog_over_its_quota_holds_the_recording_until_it_has_gone_down() {
    let h = Harness::new();
    h.write_settings(|s| s.storage.backlog_quota_gb = 2);
    h.host.set_free_gb(500);
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session();
    seal_claiming(&first, 1 << 30);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Recording);
    seal_claiming(&first, (1 << 30) + (200 << 20));
    e.tick_now();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert_eq!(st.storage.blocked, Some(DiskBlock::BacklogFull));
    assert_eq!(
        st.resuming.as_deref(),
        Some("Waiting for the backlog to upload")
    );
    assert_eq!(h.errors()[0].code, "backlog_full");
    // Not enrolled: the message does not promise an upload.
    assert!(h.errors()[0].message.contains("kept on this PC"));
    // Nothing sealed was dropped to get under the quota.
    let core = e.inner.core.as_ref().unwrap();
    assert_eq!(core.reads.segments(first.id).unwrap().len(), 3);
    assert_eq!(core.reads.pending_uploads().unwrap().len(), 3);

    // Still over: held. (Here the server would verify segments; the test
    // marks the big ones verified by hand.)
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert_eq!(h.fake.starts(), 1);
    for index in [0, 1] {
        core.journal
            .start_upload(first.id, index, "upload")
            .unwrap();
        core.journal.mark_uploaded(first.id, index).unwrap();
        core.journal.mark_verified(first.id, index).unwrap();
    }
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
    let links = session_events(&core.reads, h.session().id, "session_continues");
    assert_eq!(links[0]["reason"], "backlog_quota");
    e.stop_recording().unwrap();
}

#[test]
fn a_start_is_refused_while_the_disk_is_low_and_says_why() {
    let h = Harness::new();
    h.host.set_free_gb(2);
    let e = h.engine();
    // Shown before anybody presses Record.
    let st = e.status();
    assert_eq!(st.storage.blocked, Some(DiskBlock::DiskLow));
    assert!(st
        .storage
        .message
        .as_deref()
        .unwrap()
        .starts_with("Recording cannot start"));
    match e.start_recording() {
        Err(EngineFailure::Storage(message)) => {
            assert!(message.contains("2 GB free"), "{message}");
            assert!(message.contains("5 GB"), "{message}");
        }
        other => panic!("expected a storage refusal, got {other:?}"),
    }
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 0, "the recorder was never asked");
    // A lower floor in Settings lets it start.
    let mut s = e.settings();
    s.storage.min_free_gb = 1;
    e.save_settings(s, false).unwrap();
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
}

#[test]
fn stop_ends_a_hold_and_nothing_starts_when_there_is_room_again() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = h.engine();
    e.start_recording().unwrap();
    h.host.set_free_gb(1);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    e.stop_recording().unwrap();
    assert_eq!(e.status().state, RecorderState::Idle);
    h.host.set_free_gb(100);
    e.tick_now();
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 1);
}

#[test]
fn a_hold_is_dropped_when_the_app_quits() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = h.engine();
    e.start_recording().unwrap();
    h.host.set_free_gb(1);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert!(h.gate.begin_quit());
    h.host.set_free_gb(100);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 1);
}

#[test]
fn a_hold_waits_out_an_install_and_then_goes_ahead() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = h.engine();
    e.start_recording().unwrap();
    h.host.set_free_gb(1);
    e.tick_now();
    h.gate.begin_install().unwrap();
    h.host.set_free_gb(100);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert_eq!(h.fake.starts(), 1, "nothing starts while an install runs");
    h.gate.end_install();
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Recording);
    e.stop_recording().unwrap();
}

#[test]
fn a_restart_after_sleep_is_not_attempted_while_the_disk_is_low() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session();
    first.fail_after_sleeping(600);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert_eq!(e.status().resuming.as_deref(), Some("Resuming after sleep"));
    // The machine is back, and the disk filled up while it slept.
    h.host.set_free_gb(2);
    h.fake.awake_for(10);
    e.tick_now();
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert_eq!(st.resuming.as_deref(), Some("Waiting for free disk space"));
    assert_eq!(h.fake.starts(), 1);
    assert!(h.errors().iter().any(|e| e.code == "disk_low"));
    // Room again: the restart happens, and still names the session the
    // sleep interrupted.
    h.host.set_free_gb(100);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Recording);
    let core = e.inner.core.as_ref().unwrap();
    let links = session_events(&core.reads, h.session().id, "session_continues");
    assert_eq!(links[0]["previous_session_id"], first.id.to_string());
    e.stop_recording().unwrap();
}

#[test]
fn a_stop_during_the_seal_of_a_disk_stop_leaves_nothing_held() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    // The user's stop arrives while the monitor is sealing: simulated by
    // asking for it from the seal's own callback.
    let stopper = e.clone();
    let asked = Arc::new(AtomicBool::new(false));
    let asked_in = asked.clone();
    *h.session().on_sealed.lock().unwrap() = Some(Box::new(move |_| {
        if !asked_in.swap(true, Ordering::SeqCst) {
            stopper.stop_recording().unwrap();
        }
    }));
    h.host.set_free_gb(1);
    e.tick_now();
    assert!(asked.load(Ordering::SeqCst));
    assert_eq!(e.status().state, RecorderState::Idle);
    h.host.set_free_gb(100);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 1);
}

/* ------------------------------------------------------------------ */
/* A server that no longer accepts the device                          */
/* ------------------------------------------------------------------ */

/// A server that enrolls like `fake_server`, handing out `sct_first` and
/// then `sct_second`, and that has forgotten the first device: requests
/// with the first token get 401, requests with the second get 404 (which
/// is all the uploader needs to count as accepted enough to keep asking).
fn forgetful_server() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let enrolled = Arc::new(AtomicU32::new(0));
    let log = seen.clone();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (log, enrolled) = (log.clone(), enrolled.clone());
            thread::spawn(move || {
                let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => req.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let head = String::from_utf8_lossy(&req).to_ascii_lowercase();
                log.lock()
                    .unwrap()
                    .push(head.lines().next().unwrap_or_default().to_string());
                let (status, body) = if head.starts_with("post /v1/devices ") {
                    let token = if enrolled.fetch_add(1, Ordering::SeqCst) == 0 {
                        "sct_first"
                    } else {
                        "sct_second"
                    };
                    (
                        "201 Created",
                        format!(r#"{{"device_id":"dev-1","token":"{token}"}}"#),
                    )
                } else if head.contains("authorization: bearer sct_first\r\n") {
                    (
                        "401 Unauthorized",
                        r#"{"error":"unauthorized","message":"unknown device token"}"#.to_string(),
                    )
                } else if head.starts_with("post /v1/heartbeat ") {
                    ("204 No Content", String::new())
                } else {
                    (
                        "404 Not Found",
                        r#"{"error":"not_found","message":"no such route"}"#.to_string(),
                    )
                };
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
            });
        }
    });
    (format!("http://{addr}"), seen)
}

#[test]
fn a_device_the_server_forgot_keeps_recording_and_uploads_again_after_enrolling_again() {
    let h = Harness::new();
    let (url, seen) = forgetful_server();
    let e = h.engine();
    e.enroll(&url, "good-key-123", false).unwrap();
    assert!(e.status().enrolled);

    // The uploader's first requests come back 401.
    wait_for("the engine to learn that the token is refused", || {
        e.tick_now();
        e.status().uploads.needs_enrollment
    });
    let st = e.status();
    assert_eq!(st.uploads.waiting, Some(UploadWait::NeedsEnrollment));
    assert!(st
        .uploads
        .message
        .as_deref()
        .unwrap()
        .contains("needs to be enrolled again"));
    // Said in its own words, not as an upload error that will be retried.
    assert_eq!(st.upload_error, None);
    assert_eq!(
        crate::shell::tray_tooltip(&st),
        "segcap: not recording, enroll this device again"
    );
    let told: Vec<_> = h
        .errors()
        .into_iter()
        .filter(|e| e.code == "needs_enrollment")
        .collect();
    assert_eq!(told.len(), 1, "said once");

    // Recording is not affected: it continues on this PC.
    e.start_recording().unwrap();
    h.session().seal();
    h.session().seal();
    e.stop_recording().unwrap();
    wait_for("the backlog to be counted", || {
        e.tick_now();
        e.status().backlog_segments == 3
    });
    let session = h.session().id;
    assert_eq!(all_sealed(&e, session), 3);
    // The uploader is not hammering the server meanwhile: after the
    // refusal only probes go out, and the first is a minute away.
    let after_refusal = seen.lock().unwrap().len();
    thread::sleep(Duration::from_millis(700));
    e.tick_now();
    assert_eq!(seen.lock().unwrap().len(), after_refusal);
    assert_eq!(
        h.errors()
            .iter()
            .filter(|e| e.code == "needs_enrollment")
            .count(),
        1
    );

    // Enrolled again with the same server: a new token, the same data
    // folder, the same backlog, and uploads are on their way again.
    e.enroll(&url, "good-key-123", false).unwrap();
    wait_for("the engine to see the new token accepted", || {
        e.tick_now();
        !e.status().uploads.needs_enrollment
    });
    let st = e.status();
    assert!(st.enrolled);
    assert_eq!(st.restart_required, None, "the same server: no new folder");
    assert_eq!(st.backlog_segments, 3, "nothing of the backlog was lost");
    assert_eq!(all_sealed(&e, session), 3);
    wait_for("the new token to be used for the backlog's session", || {
        seen.lock()
            .unwrap()
            .iter()
            .skip(after_refusal)
            .any(|line| line.contains(&format!("/v1/sessions/{session}")))
    });
    assert_eq!(
        FileTokenStore::new(&h.config_dir())
            .get(&url)
            .unwrap()
            .as_deref(),
        Some("sct_second")
    );
}

#[test]
fn an_enrollment_without_its_token_asks_to_enroll_again() {
    let h = Harness::new();
    let url = fake_server("sct_gone");
    {
        let e = h.engine();
        e.enroll(&url, "good-key-123", false).unwrap();
        e.shutdown();
    }
    // The credential store lost the token (a restored profile, say).
    FileTokenStore::new(&h.config_dir()).remove(&url).unwrap();
    let e = h.engine();
    let st = e.status();
    assert!(!st.enrolled);
    assert!(st.uploads.needs_enrollment);
    assert_eq!(st.uploads.waiting, Some(UploadWait::NeedsEnrollment));
    // Recording works without the server.
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    // Enrolling again clears it.
    e.enroll(&url, "good-key-123", false).unwrap();
    assert!(!e.status().uploads.needs_enrollment);
    assert!(e.status().enrolled);
}

/* ------------------------------------------------------------------ */
/* The intent to record, across launches                               */
/* ------------------------------------------------------------------ */

impl Harness {
    /// The process ended (however) and the app is started again: the
    /// engine is dropped without a word and a new one opens the same
    /// folders behind a new exit gate.
    fn relaunch(&mut self, e: RealEngine) -> RealEngine {
        drop(e);
        self.gate = Arc::new(ExitGate::default());
        let mut next = self.engine();
        // The old monitor thread may hold the data folder a moment longer.
        let deadline = Instant::now() + Duration::from_secs(10);
        while next.inner.core.is_none() {
            assert!(Instant::now() < deadline, "the data folder stayed busy");
            drop(next);
            thread::sleep(Duration::from_millis(20));
            next = self.engine();
        }
        next
    }

    fn consent_to_resume(&self) {
        self.write_settings(|s| s.startup.resume_recording = true);
    }

    fn intent_on_disk(&self) -> bool {
        crate::intent::Intent::load(&self.config_dir()).recording()
    }
}

#[test]
fn a_first_launch_never_starts_recording() {
    let h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 0);
    assert!(h.errors().is_empty());
}

#[test]
fn a_recording_cut_off_by_a_crash_resumes_at_launch_with_consent() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session().id;
    h.session().seal();
    assert!(h.intent_on_disk(), "written when the recording starts");

    // The power fails. The next launch starts recording again.
    let e = h.relaunch(e);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    let st = e.status();
    assert_eq!(st.state, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
    let second = h.session().id;
    assert_ne!(second, first, "a new session");
    assert!(
        st.notices
            .iter()
            .any(|n| n.contains("resumed when segcap started")),
        "{:?}",
        st.notices
    );
    let core = e.inner.core.as_ref().unwrap();
    assert_eq!(
        session_events(&core.reads, second, "resumed_on_launch").len(),
        1
    );
    // Asked again (it is not), the launch does not start a second one.
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(h.fake.starts(), 2);

    // The user stops it. The launch after that starts nothing.
    e.stop_recording().unwrap();
    assert!(!h.intent_on_disk());
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 2);
}

#[test]
fn nothing_resumes_without_consent_and_later_consent_does_not_revive_it() {
    let mut h = Harness::new();
    let e = h.engine();
    assert!(!e.settings().startup.resume_recording, "off by default");
    e.start_recording().unwrap();
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 1);
    assert!(!h.intent_on_disk(), "the intent is dropped by that launch");

    // The user switches resuming on a week later and restarts the app:
    // the recording from last week does not come back.
    h.consent_to_resume();
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(h.fake.starts(), 1);
}

#[test]
fn quitting_ends_the_intent() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    // Quit from the tray while recording: seal, then shut down.
    assert!(h.gate.begin_quit());
    assert!(seal_before_quit(&e, Duration::from_secs(20)));
    e.shutdown();
    assert!(!h.intent_on_disk());
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(h.fake.starts(), 1);
}

#[test]
fn a_recording_sealed_for_an_update_resumes_after_the_restart() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    // The installer closes the gate and seals; then it replaces the app.
    h.gate.begin_install().unwrap();
    let sealed = seal_before_install(&e, Duration::from_secs(20));
    assert!(sealed.idle && sealed.ended_recording);
    // Idle, and the monitor looks: the intent stands.
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Idle);
    assert!(h.intent_on_disk());

    // The new version starts and goes on recording.
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
}

#[test]
fn a_given_up_install_leaves_the_intent_to_the_user() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    h.gate.begin_install().unwrap();
    let sealed = seal_before_install(&e, Duration::from_secs(20));
    // Given up: the recording goes on (`resume_after_install`), and the
    // user then stops it. Nothing is resumed by the next launch.
    h.gate.end_install();
    assert!(matches!(
        resume_after_install(&*e, &h.gate, sealed),
        Ok(true)
    ));
    e.tick_now();
    assert!(h.intent_on_disk());
    e.stop_recording().unwrap();
    e.tick_now();
    assert!(!h.intent_on_disk());
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(h.fake.starts(), 2);
}

#[test]
fn a_recording_that_ended_for_good_on_its_own_is_not_resumed() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    // A failure a restart would repeat: the engine goes idle with an
    // error and the user is the one to start again.
    h.session()
        .fail_with(StopReason::Error, "encoder: device removed");
    wait_state(&e, RecorderState::Idle);
    e.tick_now();
    assert!(!h.intent_on_disk());
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(h.fake.starts(), 1);

    // The same when the restart budget runs out: ten minutes of attempts
    // that all fail.
    e.start_recording().unwrap();
    h.session()
        .fail_with(StopReason::DisplayLost, "the monitor is gone");
    wait_state(&e, RecorderState::Resuming);
    e.tick_now();
    assert!(h.intent_on_disk(), "kept while a restart is pending");
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    let starts = h.fake.starts();
    h.fake.awake_for(2);
    wait_for("an attempt", || h.fake.starts() > starts);
    h.fake.awake_for(600);
    wait_state(&e, RecorderState::Idle);
    e.tick_now();
    assert!(!h.intent_on_disk());
    *h.fake.refuse.lock().unwrap() = None;
    let starts = h.fake.starts();
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    assert_eq!(h.fake.starts(), starts);
}

#[test]
fn a_recording_waiting_to_restart_when_the_app_dies_is_resumed() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    // The PC goes to sleep, and never wakes this process up again.
    h.session()
        .fail_with(StopReason::Suspend, "the system is suspending");
    wait_state(&e, RecorderState::Resuming);
    e.tick_now();
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(e.status().state, RecorderState::Recording);
}

#[test]
fn resumes_that_keep_ending_the_app_are_given_up() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let mut e = h.engine();
    e.start_recording().unwrap();
    // The app dies right after every resume (a driver that crashes the
    // process when capture starts, say).
    for launch in 1..=crate::intent::MAX_RESUMES as u32 {
        e = h.relaunch(e);
        assert!(matches!(e.resume_on_launch(), Ok(true)), "launch {launch}");
        assert_eq!(h.fake.starts(), 1 + launch);
    }
    let starts = h.fake.starts();
    e = h.relaunch(e);
    let refused = e.resume_on_launch().unwrap_err().to_string();
    assert!(refused.contains("Recording was not resumed"), "{refused}");
    assert_eq!(h.fake.starts(), starts, "nothing was started");
    let st = e.status();
    assert_eq!(st.state, RecorderState::Idle);
    assert_eq!(st.last_error.as_deref(), Some(refused.as_str()));
    // The user can start by hand, as the message says.
    e.start_recording().unwrap();
    assert!(e.status().last_error.is_none());
}

#[test]
fn a_resume_onto_a_full_disk_waits_for_room() {
    let mut h = Harness::new();
    h.consent_to_resume();
    h.host.set_free_gb(100);
    let e = h.engine();
    e.start_recording().unwrap();
    h.host.set_free_gb(3);
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert_eq!(st.resuming.as_deref(), Some("Waiting for free disk space"));
    assert_eq!(h.fake.starts(), 1);
    e.tick_now();
    assert!(h.intent_on_disk());
    assert!(h.errors().iter().any(|e| e.code == "disk_low"));

    h.host.set_free_gb(100);
    e.tick_now();
    wait_state(&e, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
}

#[test]
fn a_resume_that_cannot_start_says_so_and_is_tried_again_at_the_next_launch() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    let e = h.relaunch(e);
    let refused = e.resume_on_launch().unwrap_err().to_string();
    assert!(
        refused.starts_with("Recording was not resumed."),
        "{refused}"
    );
    assert!(refused.contains("no monitor is attached"), "{refused}");
    assert!(refused.contains("tries again"), "{refused}");
    assert_eq!(e.status().last_error.as_deref(), Some(refused.as_str()));
    // The app failed, the user did not stop it: the intent stands, also
    // when the monitor finds the recorder idle.
    assert!(h.intent_on_disk());
    e.tick_now();
    assert!(h.intent_on_disk());
    *h.fake.refuse.lock().unwrap() = None;
    let starts = h.fake.starts();
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(h.fake.starts(), starts + 1);
    assert_eq!(e.status().state, RecorderState::Recording);
}

#[test]
fn the_users_stop_ends_an_intent_whose_resume_failed() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    let e = h.relaunch(e);
    assert!(e.resume_on_launch().is_err());
    assert!(h.intent_on_disk());
    // Stop, pressed with the recorder idle: the user's word.
    let _ = e.stop_recording();
    assert!(!h.intent_on_disk());
    *h.fake.refuse.lock().unwrap() = None;
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
}

/* ------------------------------------------------------------------ */
/* Starting with Windows                                               */
/* ------------------------------------------------------------------ */

#[test]
fn the_run_value_follows_the_setting() {
    let mut h = Harness::new();
    let e = h.engine();
    let asked = |h: &Harness| h.host.autostart.lock().unwrap().clone();
    // At launch the value is made to match the setting, which is off.
    assert_eq!(asked(&h), vec![false]);
    assert!(!e.settings().startup.autostart, "off by default");

    let mut s = e.settings();
    s.startup.autostart = true;
    let saved = e.save_settings(s.clone(), false).unwrap();
    assert!(saved.startup.autostart);
    assert_eq!(asked(&h), vec![false, true]);
    // Saving something else does not write it again.
    s.fps = 24;
    e.save_settings(s.clone(), false).unwrap();
    assert_eq!(asked(&h), vec![false, true]);

    // The next launch writes it again: the app may have moved.
    let e = h.relaunch(e);
    assert_eq!(asked(&h), vec![false, true, true]);

    // Windows refuses the write: the save fails and the setting stays.
    h.host.autostart_fails.store(true, Ordering::SeqCst);
    s.startup.autostart = false;
    let refused = e.save_settings(s.clone(), false).unwrap_err();
    assert!(matches!(refused, EngineFailure::Internal(_)), "{refused}");
    assert!(e.settings().startup.autostart);
    h.host.autostart_fails.store(false, Ordering::SeqCst);

    // A save that is refused for another reason puts the value back.
    s.fps = 100_000;
    assert!(e.save_settings(s, false).is_err());
    assert!(e.settings().startup.autostart);
    assert_eq!(asked(&h).last(), Some(&true));
}

#[test]
fn a_launch_that_is_already_quitting_starts_nothing() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    let e = h.relaunch(e);
    // Quit is clicked before the launch gets to resuming.
    assert!(h.gate.begin_quit());
    assert!(matches!(
        crate::shell::resume_on_launch(&e, &h.gate),
        Ok(false)
    ));
    assert_eq!(h.fake.starts(), 1);
    // Quitting ends the intent, as it does while recording.
    e.shutdown();
    assert!(!h.intent_on_disk());
    let e = h.relaunch(e);
    assert!(matches!(
        crate::shell::resume_on_launch(&e, &h.gate),
        Ok(false)
    ));
    assert_eq!(h.fake.starts(), 1);
}

/* ------------------------------------------------------------------ */
/* The end of the Windows session                                      */
/* ------------------------------------------------------------------ */

use crate::session_end::{SessionEnd, SessionEndEvent, SessionEndLimits, BLOCK_REASON};
use segcap_capture::host::session_end::{SessionEndHandler, SessionEndWaker, ShutdownBlock};

/// The reason Windows would show, as a list of what was done to it.
#[derive(Default)]
struct FakeBlock(Mutex<Vec<String>>);

impl FakeBlock {
    fn calls(&self) -> Vec<String> {
        self.0.lock().unwrap().clone()
    }
}

impl ShutdownBlock for FakeBlock {
    fn hold(&self, reason: &str) {
        self.0.lock().unwrap().push(format!("hold: {reason}"));
    }
    fn release(&self) {
        self.0.lock().unwrap().push("release".into());
    }
}

type Reported = Arc<Mutex<Vec<SessionEndEvent>>>;

fn session_end(
    h: &Harness,
    e: &Arc<RealEngine>,
    limits: SessionEndLimits,
) -> (SessionEnd, Reported) {
    let (driver, reported, _wakes) = session_end_woken(h, e, limits);
    (driver, reported)
}

/// The driver, what it reported, and how often the seal woke it.
fn session_end_woken(
    h: &Harness,
    e: &Arc<RealEngine>,
    limits: SessionEndLimits,
) -> (SessionEnd, Reported, Arc<AtomicU32>) {
    let reported = Reported::default();
    let sink = reported.clone();
    let wakes = Arc::new(AtomicU32::new(0));
    let woken = wakes.clone();
    let driver = SessionEnd::new(
        e.clone(),
        h.gate.clone(),
        limits,
        SessionEndWaker::new(move || {
            woken.fetch_add(1, Ordering::SeqCst);
        }),
        move |event| sink.lock().unwrap().push(event),
    );
    (driver, reported, wakes)
}

/// The seal has told the driver that it is done, as it tells the window
/// thread in the app.
fn wait_woken(wakes: &AtomicU32) {
    wait_for("the seal to wake the driver", || {
        wakes.load(Ordering::SeqCst) > 0
    });
}

#[test]
fn a_session_that_ends_while_idle_needs_no_reason_and_stops_nothing() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    assert_eq!(h.gate.leaving(), Some(Leaving::SessionEnding));
    end.end(true, false, &block);
    assert!(block.calls().is_empty(), "{:?}", block.calls());
    assert_eq!(*reported.lock().unwrap(), vec![SessionEndEvent::Sealed]);
    assert_eq!(h.fake.starts(), 0);
}

#[test]
fn a_recording_is_sealed_when_windows_asks_and_resumes_after_the_restart() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session();
    first.seal();
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();

    // "May the session end?" The answer comes with the recording sealed.
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(all_sealed(&e, first.id), 2);
    let core = e.inner.core.as_ref().unwrap();
    assert_eq!(
        core.reads.session(first.id).unwrap().unwrap().state,
        SessionState::Stopped
    );
    // The seal was quick: Windows was never given a reason to wait.
    assert!(block.calls().is_empty(), "{:?}", block.calls());
    // Nothing starts any more, also not from the tray.
    assert!(matches!(
        tray_click(&*e, &h.gate, TrayMenu::Start),
        Err(EngineFailure::Busy(_))
    ));

    // "It ends now."
    end.end(true, false, &block);
    assert!(block.calls().is_empty());
    assert_eq!(*reported.lock().unwrap(), vec![SessionEndEvent::Sealed]);
    // The monitor looks once more before the process is gone: the
    // intent to record stands.
    e.tick_now();
    assert!(h.intent_on_disk());
    drop(end);

    // After the restart of the PC the app goes on recording.
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(e.status().state, RecorderState::Recording);
    assert!(e.status().recovery.is_none(), "nothing had to be repaired");
}

/// The `session_continues` event of `id`: the one session it continues,
/// and why that one ended.
fn continues(e: &RealEngine, id: SessionId) -> (String, String) {
    let core = e.inner.core.as_ref().unwrap();
    let events = session_events(&core.reads, id, "session_continues");
    assert_eq!(events.len(), 1, "{events:?}");
    (
        events[0]["previous_session_id"]
            .as_str()
            .unwrap()
            .to_owned(),
        events[0]["reason"].as_str().unwrap().to_owned(),
    )
}

#[test]
fn a_restart_of_windows_ends_the_recording_for_the_system_not_the_user() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session();
    let (mut end, _reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    end.end(true, false, &block);
    assert_eq!(e.status().state, RecorderState::Idle);
    // The recorder was told why, so the session records the end of the
    // Windows session as its stop reason, not a stop by the user.
    assert_eq!(*first.asked.lock().unwrap(), Some(StopReason::SessionEnd));
    assert!(
        e.status().last_error.is_none(),
        "not an error of the recording"
    );
}

#[test]
fn a_stop_by_the_user_is_still_recorded_as_requested() {
    let h = Harness::new();
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session();
    e.stop_recording().unwrap();
    assert_eq!(*first.asked.lock().unwrap(), Some(StopReason::Requested));
}

#[test]
fn the_session_after_a_restart_of_windows_continues_the_one_before_it() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session().id;
    let (mut end, _reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    end.end(true, false, &block);
    drop(end);

    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    let second = h.session().id;
    assert_ne!(second, first);
    assert_eq!(
        continues(&e, second),
        (first.to_string(), "session_end".to_owned())
    );
}

#[test]
fn the_session_after_an_update_continues_the_one_before_it() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session();
    h.gate.begin_install().unwrap();
    assert!(seal_before_install(&e, Duration::from_secs(20)).ended_recording);
    assert_eq!(*first.asked.lock().unwrap(), Some(StopReason::AppUpdate));

    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(
        continues(&e, h.session().id),
        (first.id.to_string(), "app_update".to_owned())
    );
}

#[test]
fn the_session_after_a_crash_continues_the_one_it_cut_off() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session().id;
    // The power fails: nothing is told why the recording ended.
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(
        continues(&e, h.session().id),
        (first.to_string(), "interrupted".to_owned())
    );
}

#[test]
fn a_restart_sealed_while_it_was_starting_is_what_the_next_launch_continues() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let (slow, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    slow.wait_entered();
    slow.open();
    starter.join().unwrap().unwrap();
    let first = h.session().id;

    // The display is lost and the restart begins; starting the recorder
    // takes longer than the seal for an update waits.
    h.session()
        .fail_with(StopReason::DeviceLost, "the graphics device was reset");
    wait_state(&e, RecorderState::Resuming);
    h.fake.awake_for(2);
    wait_for("the restart to begin", || {
        slow.entered.load(Ordering::SeqCst) == 2
    });
    h.gate.begin_install().unwrap();
    let sealed = seal_before_install(&e, Duration::from_millis(300));
    assert!(!sealed.idle);
    // The restart gets its recorder after all: the new session is sealed
    // at once, for the update.
    slow.open();
    wait_state(&e, RecorderState::Idle);
    let second = h.session();
    assert_ne!(second.id, first);
    assert_eq!(*second.asked.lock().unwrap(), Some(StopReason::AppUpdate));
    assert_eq!(
        continues(&e, second.id),
        (first.to_string(), "device_lost".to_owned())
    );
    assert!(lock(&e.inner.rec).cancelled_by.is_none());

    // After the update the launch continues the session that was sealed
    // for it, not the one the display loss ended.
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    let third = h.session().id;
    assert_ne!(third, second.id);
    assert_eq!(
        continues(&e, third),
        (second.id.to_string(), "app_update".to_owned())
    );
}

#[test]
fn a_resume_after_a_disk_hold_sealed_while_it_was_starting_is_what_the_next_launch_continues() {
    let mut h = Harness::new();
    h.consent_to_resume();
    h.host.set_free_gb(100);
    let (slow, start) = Gate::new();
    let e = h.hooked_engine(Hooks {
        start,
        ..Hooks::default()
    });
    let starter = {
        let e = e.clone();
        thread::spawn(move || e.start_recording())
    };
    slow.wait_entered();
    slow.open();
    starter.join().unwrap().unwrap();
    let first = h.session().id;

    // The disk fills up and the recording is held; when there is room
    // again, starting the recorder takes longer than the seal for an
    // update waits.
    h.host.set_free_gb(3);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert_eq!(e.status().storage.blocked, Some(DiskBlock::DiskLow));
    h.host.set_free_gb(100);
    let ticker = {
        let e = e.clone();
        thread::spawn(move || e.tick_now())
    };
    wait_for("the resume to begin", || {
        slow.entered.load(Ordering::SeqCst) == 2
    });
    h.gate.begin_install().unwrap();
    let sealed = seal_before_install(&e, Duration::from_millis(300));
    assert!(!sealed.idle);
    // The resume gets its recorder after all: the new session is sealed
    // at once, for the update.
    slow.open();
    ticker.join().unwrap();
    wait_state(&e, RecorderState::Idle);
    let second = h.session();
    assert_ne!(second.id, first);
    assert_eq!(*second.asked.lock().unwrap(), Some(StopReason::AppUpdate));
    assert_eq!(
        continues(&e, second.id),
        (first.to_string(), "disk_space".to_owned())
    );
    assert!(lock(&e.inner.rec).cancelled_by.is_none());

    // After the update the launch continues the session that was sealed
    // for it, not the one the disk ended.
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    let third = h.session().id;
    assert_ne!(third, second.id);
    assert_eq!(
        continues(&e, third),
        (second.id.to_string(), "app_update".to_owned())
    );
}

#[test]
fn a_launch_into_another_data_folder_continues_nothing() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    let first = h.session().id;
    // The power fails, and the next launch records into another folder.
    let other = h.data_dir().with_file_name("other-data");
    h.write_settings(|s| {
        s.data_dir = other.to_string_lossy().into_owned();
        s.startup.resume_recording = true;
    });
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    let second = h.session().id;
    assert_ne!(second, first);
    let core = e.inner.core.as_ref().unwrap();
    assert_ne!(core.data_dir, h.data_dir());
    // The session before is not in this folder's journal: no link to it.
    assert!(session_events(&core.reads, second, "session_continues").is_empty());
}

#[test]
fn a_launch_after_a_stop_by_the_user_continues_nothing() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(false)));
    // Started by hand, the next session is a new recording, not a
    // continuation.
    e.start_recording().unwrap();
    let core = e.inner.core.as_ref().unwrap();
    assert!(session_events(&core.reads, h.session().id, "session_continues").is_empty());
}

#[test]
fn a_slow_seal_holds_a_reason_only_until_it_is_done() {
    let h = Harness::new();
    let (slow, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    let first = h.session().id;
    let limits = SessionEndLimits {
        query_wait: Duration::from_millis(100),
        end_wait: Duration::from_secs(20),
        ..SessionEndLimits::default()
    };
    let (mut end, reported) = session_end(&h, &e, limits);
    let block = Arc::new(FakeBlock::default());

    // The disk is slow: the seal is still running when the answer is
    // due. Windows gets a reason, once.
    end.query(&*block);
    slow.wait_entered();
    assert_eq!(block.calls(), vec![format!("hold: {BLOCK_REASON}")]);
    end.query(&*block);
    assert_eq!(block.calls().len(), 1, "asked again: still one reason");

    // "It ends now" waits for the seal, which finishes meanwhile.
    let opener = {
        let block = block.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            // Still held while the seal runs.
            assert_eq!(block.calls().len(), 1);
            slow.open();
        })
    };
    end.end(true, false, &*block);
    opener.join().unwrap();
    assert_eq!(
        block.calls(),
        vec![format!("hold: {BLOCK_REASON}"), "release".to_string()]
    );
    assert_eq!(*reported.lock().unwrap(), vec![SessionEndEvent::Sealed]);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(all_sealed(&e, first), 1);
}

#[test]
fn a_seal_that_takes_too_long_gives_the_reason_back_and_leaves_the_rest_to_recovery() {
    let h = Harness::new();
    let (stuck, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    let limits = SessionEndLimits {
        query_wait: Duration::from_millis(50),
        end_wait: Duration::from_millis(100),
        ..SessionEndLimits::default()
    };
    let (mut end, reported) = session_end(&h, &e, limits);
    let block = FakeBlock::default();
    end.query(&block);
    let began = Instant::now();
    end.end(true, false, &block);
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "bounded by the limit"
    );
    assert_eq!(
        block.calls(),
        vec![format!("hold: {BLOCK_REASON}"), "release".to_string()]
    );
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::NotSealedInTime]
    );
    // Let the stuck stop go so the test ends tidily.
    stuck.wait_entered();
    stuck.open();
    wait_state(&e, RecorderState::Idle);
}

#[test]
fn a_shutdown_that_is_called_off_goes_on_recording() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session().id;
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);

    // Another program has unsaved work and the user cancels.
    end.end(false, false, &block);
    assert_eq!(h.gate.leaving(), None);
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_ne!(h.session().id, first, "in a new session");
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::CalledOff { resumed: true }]
    );
    assert!(block.calls().is_empty());

    // The next shutdown is handled like the first.
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);
    end.end(true, false, &block);
    assert_eq!(reported.lock().unwrap().len(), 2);
    assert_eq!(h.fake.starts(), 2);
}

/// What the recorder of the current session was given: the rules in its
/// configuration, which are in force before its first frame, and the
/// rules it was told when it went live.
fn rules_of_the_session(h: &Harness) -> (RedactionRules, Vec<RedactionRules>) {
    let configured = h.fake.config.lock().unwrap().clone().unwrap().redaction;
    let told = h.session().redaction_rules.lock().unwrap().clone();
    (configured, told)
}

#[test]
fn a_recording_resumed_at_launch_leaves_out_what_the_rules_say_from_its_first_frame() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    let mut s = e.settings();
    s.redaction.blocklist.push(AppRule::app("notepad.exe"));
    s.redaction.allow_only = true;
    s.redaction.allowlist = vec![AppRule::window("code.exe", "segcap")];
    let rules = e.save_settings(s, false).unwrap().redaction;
    assert_ne!(rules, RedactionRules::default());
    e.start_recording().unwrap();
    h.session().seal();
    let first = h.session().id;

    // The power fails. The recording that the next launch starts on its
    // own is configured with the saved rules, like one the user starts.
    let e = h.relaunch(e);
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_ne!(h.session().id, first);
    let (configured, told) = rules_of_the_session(&h);
    assert_eq!(configured, rules, "in force before the first frame");
    assert_eq!(told, [rules], "and said again when it went live");
}

#[test]
fn a_recording_resumed_after_a_called_off_shutdown_has_the_current_rules_from_its_first_frame() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    let mut s = e.settings();
    s.redaction.blocklist.push(AppRule::app("notepad.exe"));
    let rules = e.save_settings(s, false).unwrap().redaction;
    e.start_recording().unwrap();
    let first = h.session().id;
    let (mut end, _reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);

    // The list changes while nothing records: the session that follows
    // starts with the new list, not the one the sealed session had.
    let mut s = e.settings();
    s.redaction.blocklist.push(AppRule::app("winword.exe"));
    let changed = e.save_settings(s, false).unwrap().redaction;
    assert_ne!(changed, rules);

    end.end(false, false, &block);
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_ne!(h.session().id, first, "in a new session");
    let (configured, told) = rules_of_the_session(&h);
    assert_eq!(configured, changed, "in force before the first frame");
    assert_eq!(told, [changed], "and said again when it went live");
}

#[test]
fn a_reason_is_taken_back_when_the_seal_is_done_without_waiting_for_windows() {
    let h = Harness::new();
    let (slow, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    let limits = SessionEndLimits {
        query_wait: Duration::from_millis(50),
        hold_cap: Duration::from_secs(600),
        ..SessionEndLimits::default()
    };
    let (mut end, reported, wakes) = session_end_woken(&h, &e, limits);
    let block = FakeBlock::default();

    // The seal is slower than the answer: Windows is given a reason and
    // from here on waits on its shutdown screen, sending nothing.
    let look_again = end.query(&block);
    slow.wait_entered();
    assert_eq!(block.calls(), vec![format!("hold: {BLOCK_REASON}")]);
    assert!(look_again.is_some(), "the cap is watched by a timer");
    // A look while the seal still runs changes nothing.
    assert!(end.tick(&block).is_some());
    assert_eq!(block.calls().len(), 1);

    // The seal finishes and wakes the driver, which takes the reason
    // back on that look: no message from Windows was needed.
    slow.open();
    wait_woken(&wakes);
    end.tick(&block);
    assert_eq!(
        block.calls(),
        vec![format!("hold: {BLOCK_REASON}"), "release".to_string()]
    );
    assert_eq!(e.status().state, RecorderState::Idle);
    assert!(reported.lock().unwrap().is_empty(), "nothing has ended yet");

    // Windows goes on. Nothing is left to take back.
    end.end(true, false, &block);
    assert_eq!(block.calls().len(), 2);
    assert_eq!(*reported.lock().unwrap(), vec![SessionEndEvent::Sealed]);
}

#[test]
fn a_seal_that_was_done_before_the_answer_never_holds_a_reason() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let (mut end, _reported, wakes) = session_end_woken(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);
    // The seal's wake arrives after the fact: nothing to take back.
    wait_woken(&wakes);
    end.tick(&block);
    assert!(block.calls().is_empty(), "{:?}", block.calls());
}

#[test]
fn a_reason_is_taken_back_at_the_cap_even_if_the_seal_hangs() {
    let h = Harness::new();
    let (stuck, stop) = Gate::new();
    let e = h.hooked_engine(Hooks {
        stop,
        ..Hooks::default()
    });
    e.start_recording().unwrap();
    let limits = SessionEndLimits {
        query_wait: Duration::from_millis(50),
        hold_cap: Duration::from_millis(300),
        ..SessionEndLimits::default()
    };
    let (mut end, reported, wakes) = session_end_woken(&h, &e, limits);
    let block = FakeBlock::default();
    let look_again = end.query(&block).expect("a timer for the cap");
    stuck.wait_entered();
    assert!(look_again <= Duration::from_millis(300), "{look_again:?}");
    assert_eq!(block.calls().len(), 1);

    // The cap passes with the seal still running: the reason goes, so
    // that the PC does not sit on the shutdown screen.
    thread::sleep(Duration::from_millis(350));
    end.tick(&block);
    assert_eq!(
        block.calls(),
        vec![format!("hold: {BLOCK_REASON}"), "release".to_string()]
    );
    assert_eq!(e.status().state, RecorderState::Stopping);
    assert_eq!(wakes.load(Ordering::SeqCst), 0);

    // The seal ends after the reason is gone: nothing is taken back
    // twice, and no new reason is given.
    stuck.open();
    wait_woken(&wakes);
    end.tick(&block);
    assert_eq!(block.calls().len(), 2);
    end.end(true, false, &block);
    assert_eq!(block.calls().len(), 2);
    assert_eq!(*reported.lock().unwrap(), vec![SessionEndEvent::Sealed]);
}

#[test]
fn an_answer_that_never_comes_counts_as_called_off() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session().id;
    // Long enough that the seal and the status read below finish well
    // inside it on a slow machine: the tick before it runs out must find
    // it not yet overdue.
    let limits = SessionEndLimits {
        answer_wait: Duration::from_secs(2),
        ..SessionEndLimits::default()
    };
    let (mut end, reported) = session_end(&h, &e, limits);
    let block = FakeBlock::default();
    let look_again = end.query(&block).expect("a timer for the answer");
    assert!(look_again <= Duration::from_secs(2));
    assert_eq!(e.status().state, RecorderState::Idle);
    // Not yet overdue: starts stay refused.
    end.tick(&block);
    assert_eq!(h.gate.leaving(), Some(Leaving::SessionEnding));

    // Windows never says how it ended. The gate opens again and the
    // recording goes on, instead of "Windows is signing out" for ever.
    thread::sleep(Duration::from_millis(2100));
    assert_eq!(end.tick(&block), None, "nothing left to watch");
    assert_eq!(h.gate.leaving(), None);
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_ne!(h.session().id, first);
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::CalledOff { resumed: true }]
    );

    // A shutdown that does come later is sealed like one that never
    // asked.
    end.end(true, false, &block);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(
        reported.lock().unwrap().last(),
        Some(&SessionEndEvent::Sealed)
    );
    assert!(block.calls().is_empty());
}

#[test]
fn an_installer_that_asks_the_app_to_close_gets_it_sealed_and_told_to_exit() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session().id;
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    // The Restart Manager's "close now": sealed first, then the app is
    // told to exit, since nobody ends the process for it.
    assert_eq!(end.end(true, true, &block), None);
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::Sealed, SessionEndEvent::CloseApp]
    );
    assert_eq!(all_sealed(&e, first), 1);
    // Like any update: the new version goes on recording.
    e.tick_now();
    assert!(h.intent_on_disk());
    e.shutdown();
    assert!(h.intent_on_disk(), "closing for an installer is not a quit");
    drop(end);
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
}

/* ------------------------------------------------------------------ */
/* The user's Stop while the app is on its way out                     */
/* ------------------------------------------------------------------ */

/// The two ways the app seals a recording for the user.
#[derive(Debug, Clone, Copy)]
enum Way {
    Install,
    SessionEnd,
}

impl Way {
    const BOTH: [Way; 2] = [Way::Install, Way::SessionEnd];

    fn begin(self, gate: &ExitGate) {
        match self {
            Way::Install => gate.begin_install().unwrap(),
            Way::SessionEnd => assert!(gate.begin_session_end()),
        }
    }

    fn seal(self, e: &Arc<RealEngine>) -> Sealed {
        match self {
            Way::Install => seal_before_install(e, Duration::from_secs(20)),
            Way::SessionEnd => seal_before_session_end(e, Duration::from_secs(20)),
        }
    }

    /// The install is given up, the shutdown called off.
    fn call_off(self, gate: &ExitGate) {
        match self {
            Way::Install => gate.end_install(),
            Way::SessionEnd => gate.end_session_end(),
        }
    }
}

#[test]
fn a_stop_by_the_user_just_before_the_seal_is_not_undone_by_the_next_launch() {
    for way in Way::BOTH {
        let mut h = Harness::new();
        h.consent_to_resume();
        let e = Arc::new(h.engine());
        e.start_recording().unwrap();
        assert!(h.intent_on_disk());
        // The gate is closed; the seal has not made its stop yet when
        // the user's Stop arrives, and is accepted.
        way.begin(&h.gate);
        e.stop_recording().unwrap();
        assert!(!h.intent_on_disk(), "{way:?}");
        let sealed = way.seal(&e);
        assert_eq!(
            sealed,
            Sealed {
                idle: true,
                ended_recording: false
            }
        );
        e.tick_now();
        assert!(!h.intent_on_disk(), "{way:?}");
        // The app is replaced, or the PC restarts.
        let e = h.relaunch(Arc::into_inner(e).unwrap());
        assert!(matches!(e.resume_on_launch(), Ok(false)), "{way:?}");
        assert_eq!(e.status().state, RecorderState::Idle);
        assert_eq!(h.fake.starts(), 1);
    }
}

#[test]
fn a_stop_by_the_user_that_is_answered_busy_during_the_seal_still_counts() {
    for way in Way::BOTH {
        let mut h = Harness::new();
        h.consent_to_resume();
        let (slow, stop) = Gate::new();
        let e = h.hooked_engine(Hooks {
            stop,
            ..Hooks::default()
        });
        e.start_recording().unwrap();
        way.begin(&h.gate);
        let sealer = {
            let e = e.clone();
            thread::spawn(move || way.seal(&e))
        };
        // The seal's own stop is saving the last segment.
        slow.wait_entered();
        assert_eq!(e.status().state, RecorderState::Stopping);
        assert!(h.intent_on_disk(), "the seal alone keeps the intent");
        // Stop from the tray: the recorder is busy, the tray swallows
        // that. It is the user saying "no more" all the same.
        tray_click(&*e, &h.gate, TrayMenu::Stop).unwrap();
        // And from the window, where the answer is shown.
        assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
        assert!(!h.intent_on_disk(), "{way:?}");
        slow.open();
        let sealed = sealer.join().unwrap();
        assert!(sealed.idle && sealed.ended_recording);
        e.tick_now();
        assert!(!h.intent_on_disk(), "{way:?}");

        // The app stays after all: what the user stopped stays stopped.
        way.call_off(&h.gate);
        assert!(matches!(
            resume_after_install(&*e, &h.gate, sealed),
            Ok(false)
        ));
        assert_eq!(e.status().state, RecorderState::Idle);
        assert_eq!(h.fake.starts(), 1);
        assert!(h.errors().is_empty());
        // And the next launch starts nothing.
        let e = h.relaunch(Arc::into_inner(e).unwrap());
        assert!(matches!(e.resume_on_launch(), Ok(false)), "{way:?}");
        assert_eq!(h.fake.starts(), 1);
    }
}

#[test]
fn a_stop_by_the_user_after_the_seal_ends_the_intent_although_nothing_records() {
    for way in Way::BOTH {
        let mut h = Harness::new();
        h.consent_to_resume();
        let e = Arc::new(h.engine());
        e.start_recording().unwrap();
        way.begin(&h.gate);
        let sealed = way.seal(&e);
        assert!(sealed.idle && sealed.ended_recording);
        e.tick_now();
        assert!(h.intent_on_disk(), "sealed for the user: kept");
        // The window still shows the recording for a moment, or the user
        // just wants to be sure: Stop, with the recorder idle.
        assert!(matches!(e.stop_recording(), Err(EngineFailure::Busy(_))));
        assert!(!h.intent_on_disk(), "{way:?}");
        e.tick_now();
        assert!(!h.intent_on_disk(), "{way:?}");

        // Whether the app stays...
        way.call_off(&h.gate);
        assert!(matches!(
            resume_after_install(&*e, &h.gate, sealed),
            Ok(false)
        ));
        assert_eq!(e.status().state, RecorderState::Idle);
        // ...or goes: nothing records again on its own.
        let e = h.relaunch(Arc::into_inner(e).unwrap());
        assert!(matches!(e.resume_on_launch(), Ok(false)), "{way:?}");
        assert_eq!(h.fake.starts(), 1);
    }
}

#[test]
fn a_recording_that_could_not_be_started_again_is_resumed_by_the_next_launch() {
    for way in Way::BOTH {
        let mut h = Harness::new();
        h.consent_to_resume();
        let e = Arc::new(h.engine());
        e.start_recording().unwrap();
        way.begin(&h.gate);
        let sealed = way.seal(&e);
        assert!(h.intent_on_disk());
        // The app stays after all, and the recorder does not start: the
        // user is told that nothing records.
        *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
        way.call_off(&h.gate);
        assert!(matches!(
            resume_after_install(&*e, &h.gate, sealed),
            Err(EngineFailure::Internal(_))
        ));
        assert_eq!(e.status().state, RecorderState::Idle);
        // The app failed, the user did not stop it: the intent stands,
        // also when the monitor finds the recorder idle.
        assert!(h.intent_on_disk(), "{way:?}");
        e.tick_now();
        assert!(h.intent_on_disk(), "{way:?}");
        *h.fake.refuse.lock().unwrap() = None;
        let starts = h.fake.starts();
        let resumed = h.relaunch(Arc::into_inner(e).unwrap());
        assert!(matches!(resumed.resume_on_launch(), Ok(true)), "{way:?}");
        assert_eq!(h.fake.starts(), starts + 1);

        // Nothing is stuck: a recording that then ends for good on its
        // own takes the intent along.
        h.session()
            .fail_with(StopReason::Error, "encoder: device removed");
        wait_state(&resumed, RecorderState::Idle);
        resumed.tick_now();
        assert!(!h.intent_on_disk(), "{way:?}");
        let starts = h.fake.starts();
        let e = h.relaunch(resumed);
        assert!(matches!(e.resume_on_launch(), Ok(false)), "{way:?}");
        assert_eq!(h.fake.starts(), starts);
    }
}

#[test]
fn a_called_off_shutdown_that_cannot_resume_says_so_and_keeps_the_intent() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    end.end(false, false, &block);
    let reported = reported.lock().unwrap().clone();
    assert!(
        matches!(&reported[..], [SessionEndEvent::ResumeFailed(m)]
            if m.contains("Press Record") && m.contains("tries again the next time it starts")),
        "{reported:?}"
    );
    assert_eq!(h.gate.leaving(), None);
    assert!(h.intent_on_disk());
    e.tick_now();
    assert!(h.intent_on_disk());
    drop(end);
    *h.fake.refuse.lock().unwrap() = None;
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(e.status().state, RecorderState::Recording);
}

#[test]
fn a_called_off_shutdown_after_a_failed_resume_keeps_the_intent() {
    let mut h = Harness::new();
    h.consent_to_resume();
    let e = h.engine();
    e.start_recording().unwrap();
    // The launch's resume fails: the user is told segcap tries again.
    *h.fake.refuse.lock().unwrap() = Some("no monitor is attached".into());
    let e = Arc::new(h.relaunch(e));
    assert!(e.resume_on_launch().is_err());
    assert!(h.intent_on_disk());
    // Later a shutdown is asked for and called off, with nothing
    // recording: the seal ended nothing, and what the user was told
    // still holds.
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    end.end(false, false, &block);
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::CalledOff { resumed: false }]
    );
    assert!(h.intent_on_disk());
    e.tick_now();
    assert!(h.intent_on_disk());
    drop(end);
    *h.fake.refuse.lock().unwrap() = None;
    let e = h.relaunch(Arc::into_inner(e).unwrap());
    assert!(matches!(e.resume_on_launch(), Ok(true)));
    assert_eq!(e.status().state, RecorderState::Recording);
}

#[test]
fn a_recording_held_by_the_disk_is_held_again_after_a_called_off_shutdown() {
    let h = Harness::new();
    h.host.set_free_gb(100);
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session().id;
    h.host.set_free_gb(3);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    assert_eq!(e.status().storage.blocked, Some(DiskBlock::DiskLow));
    let errors = h.errors().len();

    // Windows asks: the hold is sealed away like a recording.
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);

    // Called off, with the disk as full as before. A plain start would
    // be refused and the recording lost; it waits for room again.
    end.end(false, false, &block);
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::CalledOff { resumed: true }]
    );
    let st = e.status();
    assert_eq!(st.state, RecorderState::Resuming);
    assert_eq!(st.resuming.as_deref(), Some("Waiting for free disk space"));
    assert_eq!(st.storage.blocked, Some(DiskBlock::DiskLow));
    assert_eq!(h.fake.starts(), 1);
    assert_eq!(h.errors().len(), errors, "nothing new to report");
    e.tick_now();
    assert!(h.intent_on_disk(), "still meant to record");

    // Room again: the recording goes on and names the session the disk
    // interrupted.
    h.host.set_free_gb(40);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Recording);
    assert_eq!(h.fake.starts(), 2);
    assert_ne!(h.session().id, first);

    // The user's Stop on a hold that a seal put aside drops it for good.
    h.host.set_free_gb(3);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Resuming);
    end.query(&block);
    assert_eq!(e.status().state, RecorderState::Idle);
    let _ = e.stop_recording();
    end.end(false, false, &block);
    assert_eq!(e.status().state, RecorderState::Idle);
    h.host.set_free_gb(40);
    e.tick_now();
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 2);
}

#[test]
fn a_called_off_shutdown_does_not_start_what_the_user_had_stopped() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    e.stop_recording().unwrap();
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.query(&block);
    end.end(false, false, &block);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(h.fake.starts(), 1);
    assert_eq!(
        *reported.lock().unwrap(),
        vec![SessionEndEvent::CalledOff { resumed: false }]
    );
}

#[test]
fn a_critical_shutdown_that_never_asked_is_sealed_too() {
    let h = Harness::new();
    let e = Arc::new(h.engine());
    e.start_recording().unwrap();
    let first = h.session().id;
    let (mut end, reported) = session_end(&h, &e, SessionEndLimits::default());
    let block = FakeBlock::default();
    end.end(true, false, &block);
    assert_eq!(e.status().state, RecorderState::Idle);
    assert_eq!(all_sealed(&e, first), 1);
    assert_eq!(*reported.lock().unwrap(), vec![SessionEndEvent::Sealed]);
    assert!(h.intent_on_disk());
}

/* ------------------------------------------------------------------ */
/* When uploads run, and how fast                                      */
/* ------------------------------------------------------------------ */

use segcap_uploader::UploadLimits;

/// What the running uploader was last told.
fn limits(e: &RealEngine) -> UploadLimits {
    lock(&e.inner.uploader)
        .as_ref()
        .expect("an uploader runs")
        .handle
        .limits()
}

#[test]
fn pausing_uploads_holds_them_keeps_recording_and_survives_a_restart() {
    let mut h = Harness::new();
    let url = fake_server("sct_pause");
    let e = h.engine();
    e.enroll(&url, "good-key-123", false).unwrap();
    assert_eq!(limits(&e), UploadLimits::default());
    assert_eq!(e.status().uploads.waiting, None);

    e.set_uploads_paused(true).unwrap();
    assert!(limits(&e).paused);
    let st = e.status();
    assert!(st.uploads.paused);
    assert_eq!(st.uploads.waiting, Some(UploadWait::Paused));
    assert!(st
        .uploads
        .message
        .unwrap()
        .starts_with("Uploads are paused"));
    // Recording is not affected, and what is recorded is kept.
    e.start_recording().unwrap();
    h.session().seal();
    e.stop_recording().unwrap();
    assert_eq!(e.status().state, RecorderState::Idle);
    // The uploader counts the backlog on its own pass over the journal.
    wait_for("both segments are counted as waiting", || {
        e.status().backlog_segments == 2
    });

    // The pause is a setting: the next launch starts paused.
    e.shutdown();
    let e = h.relaunch(e);
    assert!(e.settings().uploads.paused);
    assert!(limits(&e).paused, "the uploader starts paused");
    assert_eq!(e.status().uploads.waiting, Some(UploadWait::Paused));

    e.set_uploads_paused(false).unwrap();
    assert_eq!(limits(&e), UploadLimits::default());
    assert_eq!(e.status().uploads.waiting, None);
    assert!(!e.settings().uploads.paused);
}

#[test]
fn a_saved_cap_reaches_the_running_uploader() {
    let h = Harness::new();
    let url = fake_server("sct_cap");
    let e = h.engine();
    e.enroll(&url, "good-key-123", false).unwrap();
    let mut s = e.settings();
    // 8 Mbit/s is 1 MB/s.
    s.uploads.limit_kbps = 8000;
    e.save_settings(s.clone(), false).unwrap();
    assert_eq!(
        limits(&e),
        UploadLimits {
            paused: false,
            bytes_per_sec: 1_000_000
        }
    );
    assert_eq!(e.status().uploads.limit_bytes_per_sec, 1_000_000);
    // Too low to be useful is refused, with the floor in the message.
    s.uploads.limit_kbps = 5;
    let refused = e.save_settings(s.clone(), false).unwrap_err();
    assert!(matches!(refused, EngineFailure::Invalid(_)), "{refused}");
    assert_eq!(limits(&e).bytes_per_sec, 1_000_000);
    // 0 lifts it.
    s.uploads.limit_kbps = 0;
    e.save_settings(s, false).unwrap();
    assert_eq!(limits(&e), UploadLimits::default());
}

#[test]
fn uploads_wait_on_a_metered_connection_and_on_battery_and_say_why() {
    let h = Harness::new();
    let url = fake_server("sct_conditions");
    let e = h.engine();
    e.enroll(&url, "good-key-123", false).unwrap();
    let changes = h.state_changes();

    // The laptop is unplugged. Recording goes on; uploads wait.
    h.host.on_battery.store(true, Ordering::SeqCst);
    e.tick_now();
    assert!(limits(&e).paused);
    let st = e.status();
    assert_eq!(st.uploads.waiting, Some(UploadWait::Battery));
    assert!(st.uploads.on_battery && !st.uploads.paused);
    assert!(h.state_changes() > changes, "the window is told");
    e.start_recording().unwrap();
    assert_eq!(e.status().state, RecorderState::Recording);
    e.stop_recording().unwrap();
    // The user opts in.
    let mut s = e.settings();
    s.uploads.on_battery = true;
    e.save_settings(s.clone(), false).unwrap();
    assert!(!limits(&e).paused);
    assert_eq!(e.status().uploads.waiting, None);

    // Tethered to a phone: metered. Waits by default.
    h.host.metered.store(true, Ordering::SeqCst);
    e.tick_now();
    assert!(limits(&e).paused);
    assert_eq!(e.status().uploads.waiting, Some(UploadWait::Metered));
    // Capped instead.
    s.uploads.metered = crate::uploads::MeteredPolicy::Limit;
    s.uploads.metered_limit_kbps = 800;
    e.save_settings(s.clone(), false).unwrap();
    assert_eq!(
        limits(&e),
        UploadLimits {
            paused: false,
            bytes_per_sec: 100_000
        }
    );
    let st = e.status();
    assert_eq!(st.uploads.waiting, None);
    assert!(st.uploads.metered);
    assert_eq!(st.uploads.limit_bytes_per_sec, 100_000);

    // Back on the office network and on mains: no cap, nothing waits.
    h.host.metered.store(false, Ordering::SeqCst);
    h.host.on_battery.store(false, Ordering::SeqCst);
    e.tick_now();
    assert_eq!(limits(&e), UploadLimits::default());
    // The fake server answers enrollment only, so the session recorded
    // above is refused when the uploader registers it, which it does
    // whether segment uploads wait or not. When that shows in the status
    // depends on the uploader's thread: wait for it, then the status is
    // exactly that refusal, with nothing waiting.
    let deadline = Instant::now() + Duration::from_secs(10);
    while e.status().uploads.refused_sessions == 0 {
        assert!(Instant::now() < deadline, "the session was never refused");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        e.status().uploads,
        crate::uploads::UploadsStatus {
            refused_sessions: 1,
            ..crate::uploads::UploadsStatus::default()
        }
    );
}

#[test]
fn an_uploader_that_starts_on_battery_starts_held() {
    let h = Harness::new();
    let url = fake_server("sct_battery_start");
    h.host.on_battery.store(true, Ordering::SeqCst);
    let e = h.engine();
    e.enroll(&url, "good-key-123", false).unwrap();
    assert!(limits(&e).paused);
    assert_eq!(e.status().uploads.waiting, Some(UploadWait::Battery));
}
