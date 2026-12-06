//! The fraud run: synthetic sessions that each show one thing the
//! ledger looks for, next to an honest one, through the real API, the
//! real verifier and the real ledger worker code. It asserts what each
//! session is accepted for and which signal fires, and prints the
//! table. Run it with `scripts/fraud-run.sh`.
//!
//! Every session is five 60 s segments (300 s) unless noted.

mod common;

use common::*;
use segcap_core::model::SessionId;
use segcap_server::ledger;
use segcap_server::testing::TestServer;
use serde_json::Value;

struct Case {
    name: &'static str,
    session: SessionId,
    /// Accepted seconds must fall in this range.
    accepted: (f64, f64),
    /// The signals that must fire: exactly these.
    signals: &'static [&'static str],
}

fn signal<'a>(ledger: &'a Value, kind: &str) -> &'a Value {
    ledger["signals"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["kind"] == kind)
        .unwrap_or_else(|| panic!("no {kind} signal in {ledger}"))
}

#[tokio::test(flavor = "multi_thread")]
async fn fraud_run() {
    let Some(srv) = TestServer::start().await else {
        return;
    };
    let viewer = Api::viewer(&srv);
    let t0 = chrono::Utc::now() - chrono::Duration::hours(6);
    let mut cases: Vec<Case> = Vec::new();
    let device = |name: &'static str| {
        let srv = &srv;
        async move {
            let (_, token) = enroll_earlier(srv, name).await;
            Api::new(srv, &token)
        }
    };

    // 1. Honest: uneven typing and pointer movement throughout.
    let honest = SessionId::new();
    let dev = device("honest").await;
    record(&dev, honest, t0, 16, 0, &[Input::Human; 5]).await;
    stop(&dev, honest, 5).await;
    cases.push(Case {
        name: "honest",
        session: honest,
        accepted: (300.0, 300.0),
        signals: &[],
    });

    // 2. Idle padding: one minute of work, then four minutes of nothing.
    // The first 120 s without input are allowed; the rest is not.
    let idle = SessionId::new();
    let dev = device("idle padding").await;
    let plan = [
        Input::Human,
        Input::Nothing,
        Input::Nothing,
        Input::Nothing,
        Input::Nothing,
    ];
    record(&dev, idle, t0, 17, 0, &plan).await;
    stop(&dev, idle, 5).await;
    cases.push(Case {
        name: "idle padding",
        session: idle,
        accepted: (177.0, 180.0),
        signals: &["idle"],
    });

    // 3. Injected input: every key event carries the injected flag.
    let injected = SessionId::new();
    let dev = device("injected input").await;
    record(&dev, injected, t0, 18, 0, &[Input::Injected; 5]).await;
    stop(&dev, injected, 5).await;
    cases.push(Case {
        name: "injected input",
        session: injected,
        accepted: (0.0, 0.0),
        signals: &["injected"],
    });

    // 4. Scripted input: not flagged as injected, but a press exactly
    // every second.
    let scripted = SessionId::new();
    let dev = device("scripted input").await;
    record(&dev, scripted, t0, 19, 0, &[Input::Scripted; 5]).await;
    stop(&dev, scripted, 5).await;
    cases.push(Case {
        name: "scripted input",
        session: scripted,
        accepted: (0.0, 0.0),
        // No pointer movement and nothing but the script: no other signal.
        signals: &["scripted"],
    });

    // 5. Replayed segments: another device uploads the honest session's
    // video files again (same bytes), with fresh input.
    let replayed = SessionId::new();
    let dev = device("replayed segments").await;
    record(&dev, replayed, t0, 16, 0, &[Input::Human; 5]).await;
    stop(&dev, replayed, 5).await;
    cases.push(Case {
        name: "replayed segments",
        session: replayed,
        accepted: (0.0, 0.0),
        signals: &["replayed"],
    });

    // 6. Overlapping sessions: one device, two sessions, the second
    // claiming to start two minutes into the first.
    let (first, second) = (SessionId::new(), SessionId::new());
    let dev = device("overlapping sessions").await;
    record(&dev, first, t0, 20, 0, &[Input::Human; 5]).await;
    stop(&dev, first, 5).await;
    let later = t0 + chrono::Duration::seconds(120);
    record(&dev, second, later, 21, 0, &[Input::Human; 5]).await;
    stop(&dev, second, 5).await;
    cases.push(Case {
        name: "overlapping sessions: first",
        session: first,
        accepted: (300.0, 300.0),
        signals: &[],
    });
    cases.push(Case {
        name: "overlapping sessions: second",
        session: second,
        // 180 s of overlap less the 2 s allowance.
        accepted: (122.0, 122.0),
        signals: &["overlap"],
    });

    let visits = ledger::run_until_idle(&srv.state).await.unwrap();
    assert!(visits >= cases.len() as u64);

    println!(
        "\n{:<30} {:>9} {:>9}  signals",
        "session", "accepted", "rejected"
    );
    for c in &cases {
        let (st, l) = viewer
            .get(&format!("/v1/ledger/sessions/{}", c.session))
            .await;
        assert_eq!(st, 200, "{}: {l}", c.name);
        let accepted = l["accepted_seconds"].as_f64().unwrap();
        let rejected = l["rejected_seconds"].as_f64().unwrap();
        let kinds: Vec<&str> = l["signals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["kind"].as_str().unwrap())
            .collect();
        println!(
            "{:<30} {accepted:>9.1} {rejected:>9.1}  {}",
            c.name,
            kinds.join(", ")
        );
        assert!(
            accepted >= c.accepted.0 && accepted <= c.accepted.1,
            "{}: accepted {accepted}, expected {:?}: {l}",
            c.name,
            c.accepted
        );
        assert_eq!(kinds, c.signals, "{}: {l}", c.name);
        // Every second is accounted for, once.
        assert!(
            (accepted + rejected - 300.0).abs() < 0.001,
            "{}: {l}",
            c.name
        );
        assert_eq!(l["pending_seconds"], 0.0, "{}", c.name);
        assert_eq!(l["payable_seconds"], l["accepted_seconds"], "{}", c.name);
    }

    // The evidence says what was seen, in numbers.
    let get = |id: SessionId| {
        let viewer = &viewer;
        async move { viewer.get(&format!("/v1/ledger/sessions/{id}")).await.1 }
    };
    let l = get(idle).await;
    let s = signal(&l, "idle");
    assert_eq!(s["rejects"], true);
    assert_eq!(s["evidence"]["allowed_seconds"], 120);
    assert_eq!(s["evidence"]["stretches"], 1);
    let span = &s["spans"][0];
    assert!(span[0].as_f64().unwrap() > 177.0 && span[1] == 300.0, "{s}");

    let l = get(injected).await;
    let ev = &signal(&l, "injected")["evidence"];
    assert_eq!(ev["injected_events"], ev["of_events"]);
    assert!(ev["injected_events"].as_u64().unwrap() > 100);

    let l = get(scripted).await;
    let ev = &signal(&l, "scripted")["evidence"];
    assert_eq!(ev["mean_gap_ms"], 1000.0);
    assert_eq!(ev["lowest_variation"], 0.0);

    let l = get(replayed).await;
    let ev = &signal(&l, "replayed")["evidence"];
    assert_eq!(ev["segments"], 5);
    assert_eq!(ev["examples"][0]["same_as_session"], honest.to_string());
    assert_eq!(ev["examples"][0]["same_as_index"], 0);

    let l = get(second).await;
    let s = signal(&l, "overlap");
    assert_eq!(s["evidence"]["examples"][0], first.to_string());
    assert_eq!(s["spans"][0], serde_json::json!([0.0, 178.0]));

    // Each session has exactly one ledger entry, however often the
    // worker comes by.
    for c in &cases {
        ledger::mark_dirty(&srv.state.db, c.session.0)
            .await
            .unwrap();
    }
    ledger::run_until_idle(&srv.state).await.unwrap();
    for c in &cases {
        let l = get(c.session).await;
        assert_eq!(l["entries"], 1, "{}", c.name);
        assert_eq!(l["entry_list"].as_array().unwrap().len(), 1);
    }
    srv.stop().await;
}
