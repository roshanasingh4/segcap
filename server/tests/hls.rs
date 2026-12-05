//! The served playlist only ever grows, whatever order segments arrive in.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::testing::TestServer;
use serde_json::json;

/// Assert that `next` extends `prev` (ignoring a trailing ENDLIST).
fn assert_extends(prev: &str, next: &str) {
    let base = prev.strip_suffix("#EXT-X-ENDLIST\n").unwrap_or(prev);
    assert!(
        next.starts_with(base),
        "playlist is not append-only\n--- before\n{prev}--- after\n{next}"
    );
}

#[tokio::test]
async fn playlist_grows_append_only_through_gaps_and_retries() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Api::new(&srv, &token);
    let viewer = Api::viewer(&srv);
    let sid = SessionId::new();
    dev.register(sid).await;
    let events = events_jsonl();
    let segs: Vec<_> = (0..5).map(|i| segment(sid, i, 2, 300)).collect();
    let mut history = vec![viewer.playlist(sid).await];
    let snap = |history: &mut Vec<String>, text: String| {
        assert_extends(history.last().unwrap(), &text);
        history.push(text);
    };

    // 0 verified.
    dev.upload(&segs[0].0, &segs[0].1, &events).await;
    wait_state(&dev, sid, 0, "verified").await;
    snap(&mut history, viewer.playlist(sid).await);

    // 1 lost while 2 is still in flight: the gap waits for 2.
    assert_eq!(dev.tombstone(sid, 1, 1).await, 204);
    let (st, _) = dev
        .post(
            &format!("/v1/sessions/{sid}/segments/2/uploads"),
            start_body(&segs[2].1, &events, 5 * MIB),
        )
        .await;
    assert_eq!(st, 200);
    let text = viewer.playlist(sid).await;
    assert!(!text.contains("#EXT-X-GAP"), "{text}");
    snap(&mut history, text);

    // 2 first fails verification, then verifies after a re-upload.
    let mut corrupt = segs[2].0.clone();
    let n = corrupt.len();
    corrupt[n - 5] ^= 1;
    dev.upload(&corrupt, &segs[2].1, &events).await;
    wait_state(&dev, sid, 2, "failed").await;
    snap(&mut history, viewer.playlist(sid).await);
    dev.upload(&segs[2].0, &segs[2].1, &events).await;
    wait_state(&dev, sid, 2, "verified").await;
    let text = viewer.playlist(sid).await;
    // 0 ends at 4 s, 2 starts at 8 s: one 4 s gap for 1.
    assert!(
        text.contains("#EXT-X-GAP\n#EXTINF:4.000000,\ngap-000001-0.mp4\n"),
        "{text}"
    );
    snap(&mut history, text);

    // Identical polls while nothing changes.
    let again = viewer.playlist(sid).await;
    assert_eq!(&again, history.last().unwrap());

    // 4 verified before 3: not listed until 3 is final.
    dev.upload(&segs[4].0, &segs[4].1, &events).await;
    wait_state(&dev, sid, 4, "verified").await;
    let text = viewer.playlist(sid).await;
    assert!(!text.contains("segments/4/media"));
    snap(&mut history, text);
    dev.upload(&segs[3].0, &segs[3].1, &events).await;
    wait_state(&dev, sid, 3, "verified").await;
    let text = viewer.playlist(sid).await;
    assert!(text.contains("segments/4/media"));
    snap(&mut history, text);

    // The session ends with five segments: ENDLIST, then nothing changes.
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 5}))
            .await,
        204
    );
    let text = viewer.playlist(sid).await;
    assert!(text.ends_with("#EXT-X-ENDLIST\n"));
    snap(&mut history, text);
    assert_eq!(&viewer.playlist(sid).await, history.last().unwrap());
    assert_eq!(
        history
            .last()
            .unwrap()
            .matches("#EXT-X-DISCONTINUITY")
            .count(),
        3
    );
}
