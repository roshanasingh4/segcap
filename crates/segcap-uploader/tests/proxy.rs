//! Requests really go where the proxy plan says. A raw TCP "proxy"
//! records what it is sent and answers itself; the server it is asked
//! for does not exist, so a request that reached it proves the route.
//!
//! One test in its own binary: the plan in force is process-wide.

use segcap_uploader::proxy::{self, ProxyPlan, SystemProxy};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Starts the proxy; returns its address and the request heads it saw.
async fn fake_proxy() -> (String, Arc<Mutex<Vec<String>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let log = log.clone();
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") {
                    match sock.read(&mut byte).await {
                        Ok(1) => head.push(byte[0]),
                        _ => return,
                    }
                }
                let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
                // Read the body too, as a real proxy does. A socket closed
                // with unread bytes is reset on Windows, and the client
                // then sees the reset instead of the answer.
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length:"))
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .unwrap_or(0);
                let mut body = vec![0u8; length];
                if sock.read_exact(&mut body).await.is_err() {
                    return;
                }
                log.lock().unwrap().push(head);
                let body = r#"{"device_id":"dev-1","token":"sct_through_the_proxy"}"#;
                let _ = sock
                    .write_all(
                        format!(
                            "HTTP/1.1 201 Created\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                        .as_bytes(),
                    )
                    .await;
                let _ = sock.shutdown().await;
            });
        }
    });
    (addr, seen)
}

#[tokio::test]
async fn requests_go_through_the_proxy_of_the_plan_in_force() {
    let (addr, seen) = fake_proxy().await;
    // A name that resolves nowhere: only the proxy can answer for it.
    let server = "http://segcap-server.invalid";

    // The Windows manual proxy, no environment.
    proxy::install(ProxyPlan::resolve(
        |_| None,
        SystemProxy {
            proxy: Some(addr.clone()),
            ..SystemProxy::default()
        },
        None,
    ));
    let enrolled = segcap_uploader::enroll(server, "key", "pc", "test")
        .await
        .expect("answered by the proxy");
    assert_eq!(enrolled.token, "sct_through_the_proxy");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        // A plain HTTP request is handed to the proxy with the full URL.
        assert!(
            seen[0].starts_with("post http://segcap-server.invalid/v1/devices http/1.1\r\n"),
            "{}",
            seen[0]
        );
        assert!(!seen[0].contains("proxy-authorization"), "{}", seen[0]);
    }

    // The plan changes while the process runs (HTTPS_PROXY-style, with a
    // user and password): the next request follows it and signs in.
    proxy::install(ProxyPlan::resolve(
        |k| (k == "HTTP_PROXY").then(|| format!("http://user:pass@{addr}")),
        SystemProxy::default(),
        None,
    ));
    segcap_uploader::enroll(server, "key", "pc", "test")
        .await
        .expect("answered by the proxy");
    {
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        // "user:pass" in base64.
        assert!(
            seen[1].contains("proxy-authorization: basic dxnlcjpwyxnz\r\n"),
            "{}",
            seen[1]
        );
    }

    // An exception sends the same request direct, where nothing answers.
    proxy::install(ProxyPlan::resolve(
        |k| match k {
            "HTTP_PROXY" => Some(format!("http://{addr}")),
            "NO_PROXY" => Some("segcap-server.invalid".into()),
            _ => None,
        },
        SystemProxy::default(),
        None,
    ));
    let direct = segcap_uploader::enroll(server, "key", "pc", "test").await;
    assert!(direct.is_err(), "nothing answers for that name");
    assert_eq!(seen.lock().unwrap().len(), 2, "the proxy was not asked");
}
