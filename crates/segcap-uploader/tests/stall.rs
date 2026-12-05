//! Presigned PUTs have no deadline, only progress-based stall detection.
//! These tests run against a raw TCP "storage" that reads slowly, stops
//! reading, or never answers. No database needed.

use bytes::Bytes;
use segcap_uploader::{ApiClient, ApiError};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

#[derive(Clone, Copy)]
enum Mode {
    /// Read `chunk` bytes every `every`, then answer 200.
    SlowRead { chunk: usize, every: Duration },
    /// Read the headers, then nothing more.
    NeverRead,
    /// Read everything, never answer.
    NeverRespond,
}

/// Minimal HTTP/1.1 PUT sink. Returns its base URL.
async fn storage(mode: Mode) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            tokio::spawn(serve(sock, mode));
        }
    });
    url
}

async fn serve(mut sock: TcpStream, mode: Mode) {
    // Headers.
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if sock.read(&mut byte).await.unwrap_or(0) == 0 {
            return;
        }
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_ascii_lowercase();
    let len: usize = head
        .lines()
        .find_map(|l| l.strip_prefix("content-length:"))
        .map(|v| v.trim().parse().unwrap())
        .unwrap_or(0);
    let (chunk, every) = match mode {
        Mode::NeverRead => {
            tokio::time::sleep(Duration::from_secs(3600)).await;
            return;
        }
        Mode::SlowRead { chunk, every } => (chunk, every),
        Mode::NeverRespond => (1 << 20, Duration::ZERO),
    };
    let mut buf = vec![0u8; chunk];
    let mut left = len;
    while left > 0 {
        let want = left.min(chunk);
        let mut got = 0;
        while got < want {
            match sock.read(&mut buf[got..want]).await {
                Ok(0) | Err(_) => return,
                Ok(n) => got += n,
            }
        }
        left -= want;
        if !every.is_zero() {
            tokio::time::sleep(every).await;
        }
    }
    if let Mode::NeverRespond = mode {
        tokio::time::sleep(Duration::from_secs(3600)).await;
        return;
    }
    let _ = sock
        .write_all(b"HTTP/1.1 200 OK\r\nETag: \"abc\"\r\nContent-Length: 0\r\n\r\n")
        .await;
}

fn client(stall: Duration) -> ApiClient {
    ApiClient::new("http://unused.invalid", "sct_test").with_stall_timeout(stall)
}

/// `n` chunks of `size` bytes, optionally pausing before each one (the
/// body's own wait, like the bandwidth limiter).
fn body(
    n: usize,
    size: usize,
    pause: Duration,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> + Send + 'static {
    let chunk = Bytes::from(vec![7u8; size]);
    futures_util::stream::unfold(0usize, move |i| {
        let chunk = chunk.clone();
        async move {
            if i >= n {
                return None;
            }
            if !pause.is_zero() {
                tokio::time::sleep(pause).await;
            }
            Some((Ok(chunk), i + 1))
        }
    })
}

#[tokio::test]
async fn slow_storage_is_not_a_stall() {
    // 24 MiB read at 1 MiB per 250 ms: about 6 s, far beyond the 1 s stall
    // timeout, but storage keeps taking bytes.
    let url = storage(Mode::SlowRead {
        chunk: 1 << 20,
        every: Duration::from_millis(250),
    })
    .await;
    let t = Instant::now();
    let etag = client(Duration::from_secs(1))
        .put_presigned(
            &format!("{url}/k"),
            body(384, 64 * 1024, Duration::ZERO),
            24 << 20,
        )
        .await
        .unwrap();
    assert_eq!(etag, "\"abc\"");
    assert!(t.elapsed() > Duration::from_secs(3), "{:?}", t.elapsed());
}

#[tokio::test]
async fn waiting_on_the_body_is_not_a_stall() {
    // The body pauses 400 ms before each chunk (a tight bandwidth limit):
    // 3.2 s in total with a 300 ms stall timeout.
    let url = storage(Mode::SlowRead {
        chunk: 64 * 1024,
        every: Duration::ZERO,
    })
    .await;
    client(Duration::from_millis(300))
        .put_presigned(
            &format!("{url}/k"),
            body(8, 64 * 1024, Duration::from_millis(400)),
            8 * 64 * 1024,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn storage_that_stops_reading_is_a_stall() {
    let url = storage(Mode::NeverRead).await;
    let t = Instant::now();
    // Far more than the socket buffers can hold.
    let err = client(Duration::from_secs(1))
        .put_presigned(
            &format!("{url}/k"),
            body(1024, 64 * 1024, Duration::ZERO),
            64 << 20,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::Stalled(_)), "{err}");
    assert!(err.is_transient());
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
}

#[tokio::test]
async fn storage_that_never_answers_is_a_stall() {
    let url = storage(Mode::NeverRespond).await;
    let err = client(Duration::from_millis(500))
        .put_presigned(&format!("{url}/k"), body(4, 1024, Duration::ZERO), 4096)
        .await
        .unwrap_err();
    assert!(matches!(err, ApiError::Stalled(_)), "{err}");
}
