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
