//! What idle or unauthenticated clients can make the server hold: metric
//! series, request slots and readiness probes.

mod common;

use common::*;
use reqwest::Method;
use segcap_core::model::SessionId;
use segcap_server::config::Limits;
use segcap_server::testing::{TestOptions, TestServer};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

async fn metrics_text(srv: &TestServer) -> String {
    let r = Api::viewer(srv).get_raw("/metrics").await;
    assert_eq!(r.status(), 200);
    r.text().await.unwrap()
}

/// Requests with made-up methods and paths, sent without any token, are
/// counted under fixed labels: they never add a series.
#[tokio::test]
async fn odd_methods_and_paths_add_no_metric_series() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let http = reqwest::Client::new();
    let send = |method: Method, path: String| {
        let req = http.request(method, srv.url(&path));
        async move { req.send().await.expect("request").status().as_u16() }
    };
    // One of each kind first, so the series they map to exist.
    let odd = |i: usize| Method::from_bytes(format!("PROBE{i}").as_bytes()).unwrap();
    assert_eq!(send(odd(0), "/v1/nothing/0".into()).await, 404);
    assert_eq!(send(odd(0), "/v1/sessions".into()).await, 405);
    assert_eq!(send(Method::GET, "/v1/nothing/0".into()).await, 404);
    let sid = SessionId::new();
    assert_eq!(send(Method::GET, format!("/v1/sessions/{sid}")).await, 401);
    let before = srv.state.metrics.request_series();

    for i in 1..300 {
        assert_eq!(send(odd(i), format!("/v1/nothing/{i}")).await, 404);
        assert_eq!(send(odd(i), "/v1/sessions".into()).await, 405);
        assert_eq!(send(Method::GET, format!("/v1/nothing/{i}/x")).await, 404);
        let sid = SessionId::new();
        assert_eq!(send(Method::GET, format!("/v1/sessions/{sid}")).await, 401);
    }
    assert_eq!(
        srv.state.metrics.request_series(),
        before,
        "requests with new methods, paths and ids added series"
    );
    assert!(before <= 4, "{before} series for four kinds of request");

    let text = metrics_text(&srv).await;
    for want in [
        "segcap_http_requests_total{method=\"other\",route=\"unmatched\",status=\"404\"} 300\n",
        "segcap_http_requests_total{method=\"other\",route=\"/v1/sessions\",status=\"405\"} 300\n",
        "segcap_http_requests_total{method=\"GET\",route=\"unmatched\",status=\"404\"} 300\n",
        "segcap_http_requests_total{method=\"GET\",route=\"/v1/sessions/{session_id}\",status=\"401\"} 300\n",
    ] {
        assert!(text.contains(want), "missing {want:?} in:\n{text}");
    }
    assert!(!text.contains("PROBE"), "a raw method became a label");
    assert!(!text.contains("nothing"), "a raw path became a label");
    srv.stop().await;
}

/// Long polls that sit waiting do not use up the API's request slots:
/// with more of them than there are slots, a heartbeat and a read are
/// still served.
#[tokio::test]
async fn held_long_polls_do_not_block_other_requests() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        limits: Limits {
            max_concurrent_requests: 4,
            ..Limits::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, token) = srv.enroll("A").await;
    let dev = Arc::new(Api::new(&srv, &token));
    let viewer = Arc::new(Api::viewer(&srv));
    let sid = SessionId::new();
    dev.register(sid).await;
    let path = format!("/v1/sessions/{sid}/watermark?after=0&wait=20");

    // One at a time: until it waits, a long poll holds a request slot like
    // any other request, and a fifth request in flight is refused with 503
    // at once. So each is started only once the one before is waiting.
    // Getting there has no bound but the request deadline.
    let deadline = srv.state.config.limits.request_timeout;
    let mut waiters = Vec::new();
    for api in [&dev, &viewer] {
        for _ in 0..6 {
            let (api, path) = (api.clone(), path.clone());
            let w = tokio::spawn(async move { api.get(&path).await });
            let want = waiters.len() + 1;
            let t = Instant::now();
            while srv.state.long_polls.waiting() < want {
                if w.is_finished() {
                    panic!("long poll {want} answered at once: {:?}", w.await);
                }
                assert!(t.elapsed() < deadline, "long poll {want} never waited");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            waiters.push(w);
        }
    }
    assert_eq!(srv.state.long_polls.waiting(), 12);
    assert_eq!(
        srv.state.request_slots.available_permits(),
        4,
        "waiting long polls hold request slots"
    );

    let t = Instant::now();
    let (st, v) = dev
        .post(
            "/v1/heartbeat",
            json!({"session_id": sid, "backlog_segments": 0, "backlog_bytes": 0}),
        )
        .await;
    assert_eq!(st, 204, "{v}");
    assert_eq!(viewer.get("/v1/sessions").await.0, 200);
    assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
    for w in &waiters {
        assert!(!w.is_finished(), "a long poll answered early");
    }

    // They are still woken by a change.
    assert_eq!(
        dev.set_state(sid, json!({"state": "stopped", "segment_count": 0}))
            .await,
        204
    );
    for w in waiters {
        let (st, v) = w.await.unwrap();
        assert_eq!(st, 200, "{v}");
        assert_eq!(v["complete"], true, "{v}");
    }
    assert_eq!(srv.state.long_polls.waiting(), 0);
    srv.stop().await;
}

/// Over a long-poll cap (per device, for the viewer token, in total) a
/// long poll is answered at once with the current state, not refused.
#[tokio::test]
async fn long_polls_over_a_cap_are_answered_at_once() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        limits: Limits {
            max_long_polls: 5,
            max_long_polls_per_device: 2,
            max_long_polls_per_viewer: 2,
            ..Limits::default()
        },
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let (_, ta) = srv.enroll("A").await;
    let (_, tb) = srv.enroll("B").await;
    let (a, b) = (Arc::new(Api::new(&srv, &ta)), Arc::new(Api::new(&srv, &tb)));
    let viewer = Arc::new(Api::viewer(&srv));
    let (sa, sb) = (SessionId::new(), SessionId::new());
    a.register(sa).await;
    b.register(sb).await;
    let path = |sid: SessionId| format!("/v1/sessions/{sid}/watermark?after=0&wait=20");
    let hold = |api: &Arc<Api>, sid: SessionId| {
        let (api, path) = (api.clone(), path(sid));
        tokio::spawn(async move { api.get(&path).await })
    };
    let waiting = |n: usize| {
        let polls = srv.state.long_polls.clone();
        async move {
            for _ in 0..100 {
                if polls.waiting() == n {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            panic!("{} long polls waiting, expected {n}", polls.waiting());
        }
    };
    let at_once = |api: Arc<Api>, sid: SessionId| {
        let path = path(sid);
        async move {
            let t = Instant::now();
            let (st, v) = api.get(&path).await;
            assert_eq!(st, 200, "{v}");
            assert_eq!(v["final_through"], 0);
            assert_eq!(v["session_id"], sid.to_string());
            assert!(t.elapsed() < Duration::from_secs(3), "{:?}", t.elapsed());
        }
    };

    // Device A may hold two; its third is answered immediately.
    let mut held = vec![hold(&a, sa), hold(&a, sa)];
    waiting(2).await;
    at_once(a.clone(), sa).await;
    // That is A's cap, not everyone's: the viewer still waits, up to its own.
    held.push(hold(&viewer, sa));
    held.push(hold(&viewer, sb));
    waiting(4).await;
    at_once(viewer.clone(), sa).await;
    // Device B takes the last place overall; then B is over the total.
    held.push(hold(&b, sb));
    waiting(5).await;
    at_once(b.clone(), sb).await;

    let text = metrics_text(&srv).await;
    assert!(
        text.contains("segcap_watermark_long_polls_over_cap_total 3\n"),
        "{text}"
    );
    assert!(text.contains("segcap_watermark_long_polls 5\n"), "{text}");
    for h in &held {
        assert!(!h.is_finished());
        h.abort();
    }
    // A client that goes away gives its place back.
    waiting(0).await;
    srv.stop().await;
}

/// `/readyz` needs no token; however often it is called, the database
/// and the bucket are probed about once a second.
#[tokio::test]
async fn readiness_is_probed_at_most_once_a_second() {
    let Some(srv) = TestServer::start_with(TestOptions {
        verify_workers: 0,
        ..Default::default()
    })
    .await
    else {
        return;
    };
    let http = reqwest::Client::new();
    let started = Instant::now();
    let calls: Vec<_> = (0..40)
        .map(|_| {
            let req = http.get(srv.url("/readyz"));
            tokio::spawn(async move {
                let r = req.send().await.unwrap();
                (
                    r.status().as_u16(),
                    r.json::<serde_json::Value>().await.unwrap(),
                )
            })
        })
        .collect();
    for c in calls {
        let (st, v) = c.await.unwrap();
        assert_eq!(st, 200);
        assert_eq!(v, json!({"ready": true, "postgres": "ok", "bucket": "ok"}));
    }
    // 40 requests within the cache's lifetime: one probe (two if the test
    // machine was slow enough for the first result to expire meanwhile).
    let probes = srv.state.readiness.probes();
    let allowed = 1 + started.elapsed().as_secs();
    assert!(probes >= 1 && probes <= allowed, "{probes} probes");

    tokio::time::sleep(Duration::from_millis(1100)).await;
    let r = http.get(srv.url("/readyz")).send().await.unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(
        srv.state.readiness.probes(),
        probes + 1,
        "the result expires"
    );
    srv.stop().await;
}
