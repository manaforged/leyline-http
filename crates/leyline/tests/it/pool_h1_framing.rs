#![expect(
    clippy::unwrap_used,
    reason = "test/example harness: unwrap doubles as the assertion - a failed helper panics with the test location"
)]
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use leyline::internals::pool::{Pool, TransportBody, TransportResponse, send_request_h1_pooled};
use leyline::internals::profile::ProfileRegistry;
use leyline::internals::tls::FingerprintConnector;
use leyline::{Browser, Platform};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn connector() -> FingerprintConnector {
    let profiles = ProfileRegistry::builtin();
    let profile = profiles.get_browser(Browser::Chrome147).unwrap();
    let tcp_profile = Platform::default().tcp_profile();
    FingerprintConnector::new(profile, tcp_profile).unwrap()
}

async fn run_against(server_response: &'static [u8]) -> String {
    let (msg, stats) = run_against_with_stats(server_response).await;
    assert_eq!(
        stats.entries, 0,
        "framing-conflict socket stayed in the pool (stats: {stats:?})"
    );
    assert_eq!(
        stats.installs, 0,
        "framing-conflict socket was briefly installed in the pool before eviction (stats: {stats:?})"
    );
    msg
}

#[tokio::test]
async fn absolute_form_target_strips_userinfo_and_fragment() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut acc: Vec<u8> = Vec::with_capacity(2048);
        let mut buf = [0u8; 2048];
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        sock.flush().await.unwrap();
        String::from_utf8_lossy(&acc).to_string()
    });

    let pool = Arc::new(Pool::new());
    let connector = connector();
    let url = url::Url::parse("http://user:pw@example.com/a?b#frag").unwrap();
    let proxy = leyline::internals::pool::ProxyUrl::parse(format!("http://{addr}")).unwrap();
    let resp = send_request_h1_pooled(
        &pool,
        &connector,
        "GET",
        &url,
        vec![],
        leyline::Body::default(),
        Some(&proxy),
        false,
    )
    .await
    .expect("proxied request succeeds");

    assert_eq!(resp.status, 200);
    let request_line = server.await.unwrap();
    let request_line = request_line.lines().next().unwrap().to_string();
    assert_eq!(
        request_line, "GET http://example.com/a?b HTTP/1.1",
        "userinfo and fragment must be stripped from the absolute-form target"
    );
}

async fn run_against_with_stats(
    server_response: &'static [u8],
) -> (String, leyline::internals::pool::ConnectionStats) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut acc: Vec<u8> = Vec::with_capacity(2048);
        let mut buf = [0u8; 2048];
        loop {
            let n = sock.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            acc.extend_from_slice(&buf[..n]);
            if acc.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
        sock.write_all(server_response).await.unwrap();
        sock.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    let pool = Arc::new(Pool::new());
    let connector = connector();
    let url = url::Url::parse(&format!("http://{addr}/")).unwrap();
    let err = send_request_h1_pooled(
        &pool,
        &connector,
        "GET",
        &url,
        vec![],
        leyline::Body::default(),
        None,
        false,
    )
    .await
    .expect_err("must reject framing conflict");
    (format!("{err}"), pool.stats())
}

async fn informational_response(
    chunks: &'static [&'static [u8]],
    stream: bool,
) -> TransportResponse {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut req = Vec::new();
        let mut buf = [0u8; 2048];
        while !req.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = sock.read(&mut buf).await.unwrap();
            req.extend_from_slice(&buf[..n]);
        }
        for (index, chunk) in chunks.iter().enumerate() {
            sock.write_all(chunk).await.unwrap();
            sock.flush().await.unwrap();
            if index + 1 < chunks.len() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    });

    let pool = Arc::new(Pool::new());
    let connector = connector();
    let url = url::Url::parse(&format!("http://{addr}/")).unwrap();
    send_request_h1_pooled(
        &pool,
        &connector,
        "GET",
        &url,
        vec![],
        leyline::Body::default(),
        None,
        stream,
    )
    .await
    .expect("informational response succeeds")
}

#[tokio::test]
async fn coalesced_informational_and_final_buffered_response_preserves_final_bytes() {
    let response = informational_response(
        &[b"HTTP/1.1 103 Early Hints\r\nLink: </app.css>; rel=preload\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Final: yes\r\n\r\nhello"],
        false,
    )
    .await;

    assert_eq!(response.status, 200);
    assert!(
        response
            .headers
            .iter()
            .any(|(name, value)| name == "x-final" && value == "yes")
    );
    let TransportBody::Buffered(body) = response.body else {
        panic!("buffered request returns a buffered body");
    };
    assert_eq!(body.as_ref(), b"hello");
}

#[tokio::test]
async fn split_informational_and_final_streaming_response_preserves_final_bytes() {
    let response = informational_response(
        &[
            b"HTTP/1.1 103 Early Hints\r\nLink: </app.css>; rel=preload\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-Final: yes\r\n\r\nhello",
        ],
        true,
    )
    .await;

    assert_eq!(response.status, 200);
    assert!(
        response
            .headers
            .iter()
            .any(|(name, value)| name == "x-final" && value == "yes")
    );
    let TransportBody::Streaming(mut body) = response.body else {
        panic!("streaming request returns a streaming body");
    };
    assert_eq!(body.next().await.unwrap().unwrap().as_ref(), b"hello");
}

#[tokio::test]
async fn request_early_hints_callback_fires_before_final_response() {
    use std::sync::{Arc, Mutex};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind local listener");
    let addr = listener.local_addr().expect("listener local addr");
    let (hint_seen_tx, hint_seen_rx) = tokio::sync::oneshot::channel();
    let hint_seen_tx = Arc::new(Mutex::new(Some(hint_seen_tx)));

    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut req_buf = [0u8; 4096];
        let _ = sock.read(&mut req_buf).await.expect("read request");
        sock.write_all(b"HTTP/1.1 103 Early Hints\r\nLink: </app.css>; rel=preload\r\n\r\n")
            .await
            .expect("write 103");
        sock.flush().await.expect("flush 103");
        hint_seen_rx
            .await
            .expect("early_hints callback must fire before final response is sent");
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .expect("write 200");
    });

    let seen_links = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_clone = Arc::clone(&seen_links);
    let tx_clone = Arc::clone(&hint_seen_tx);
    let session = leyline::Session::new();
    let resp = session
        .get(format!("http://{addr}/"))
        .early_hints(move |headers| {
            if let Some(link) = headers.get("link").and_then(|v| v.to_str().ok()) {
                seen_clone.lock().expect("lock").push(link.to_string());
            }
            if let Some(tx) = tx_clone.lock().expect("lock").take() {
                tx.send(()).expect("notify server");
            }
        })
        .send()
        .await
        .expect("request succeeds");

    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.expect("body"), "ok");
    assert_eq!(
        *seen_links.lock().expect("lock"),
        vec!["</app.css>; rel=preload".to_string()]
    );
    server.await.expect("server task");
}

#[tokio::test]
async fn early_hints_panic_is_isolated_and_final_response_arrives() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    struct PanickingDrop;
    impl Drop for PanickingDrop {
        fn drop(&mut self) {
            panic!("payload drop panic");
        }
    }

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.expect("accept");
        let mut req = [0u8; 512];
        let _ = sock.read(&mut req).await.expect("read req");
        sock.write_all(
            b"HTTP/1.1 103 Early Hints\r\nLink: </app.css>; rel=preload\r\n\r\n\
              HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok",
        )
        .await
        .expect("write 103+200");
    });

    let session = leyline::Session::new();
    let resp = session
        .get(format!("http://{addr}/"))
        .early_hints(|_| std::panic::panic_any(PanickingDrop))
        .send()
        .await
        .expect("request succeeds despite panicking early_hints hook");

    assert_eq!(resp.status().as_u16(), 200);
    assert_eq!(resp.text().await.expect("body"), "ok");
    server.await.expect("server task");
}

#[tokio::test]
async fn multiple_content_length_headers_rejected() {
    let msg = run_against(
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nContent-Length: 10\r\n\r\n1234567890",
    )
    .await;
    assert!(
        msg.contains("multiple Content-Length"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn content_length_with_list_value_rejected() {
    let msg = run_against(b"HTTP/1.1 200 OK\r\nContent-Length: 10, 10\r\n\r\n1234567890").await;
    assert!(msg.contains("multiple values"), "unexpected error: {msg}");
}

#[tokio::test]
async fn content_length_and_transfer_encoding_rejected() {
    let msg = run_against(
        b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    )
    .await;
    assert!(
        msg.contains("both Content-Length and Transfer-Encoding"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn transfer_encoding_chunked_not_last_rejected() {
    let msg =
        run_against(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked, gzip\r\n\r\n0\r\n\r\n").await;
    assert!(
        msg.contains("`chunked` must be the final coding"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn content_length_with_plus_sign_rejected() {
    let msg = run_against(b"HTTP/1.1 200 OK\r\nContent-Length: +10\r\n\r\n1234567890").await;
    assert!(
        msg.contains("not a valid decimal integer"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn content_length_with_trailing_garbage_rejected() {
    let msg = run_against(b"HTTP/1.1 200 OK\r\nContent-Length: 10 foo\r\n\r\n1234567890").await;
    assert!(
        msg.contains("not a valid decimal integer"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn content_length_hex_rejected() {
    let msg = run_against(b"HTTP/1.1 200 OK\r\nContent-Length: 0x10\r\n\r\n1234567890").await;
    assert!(
        msg.contains("not a valid decimal integer"),
        "unexpected error: {msg}"
    );
}

#[tokio::test]
async fn content_length_u64_overflow_rejected() {
    let msg =
        run_against(b"HTTP/1.1 200 OK\r\nContent-Length: 99999999999999999999\r\n\r\n1234567890")
            .await;
    assert!(
        msg.contains("not a valid decimal integer"),
        "unexpected error: {msg}"
    );
}
