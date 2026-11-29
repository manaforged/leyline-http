#![expect(
    clippy::unwrap_used,
    reason = "test/example harness: unwrap doubles as the assertion - a failed helper panics with the test location"
)]
#[path = "it/tls_support/mod.rs"]
mod tls_support;

use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use leyline::{Protocol, Resolver, Session, Tls};
use leyline_bssl::hash::{MessageDigest, hash};
use leyline_bssl_tokio::SslStream;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

async fn self_signed_server() -> (u16, Vec<u8>) {
    let (cert, key) = tls_support::self_signed();
    let der = cert.to_der().unwrap();
    let port = tls_support::tls_server_per_connection(
        cert,
        key,
        Arc::new(AtomicUsize::new(0)),
        |_| tls_support::HTTP11,
        |_, stream| tls_support::serve_h1_ok(stream, "ok"),
    )
    .await;
    (port, der)
}

fn bare_trust() -> Tls {
    Tls::new().env_roots(false).system_roots(false)
}

async fn fetch(trust: Tls, url: String) -> leyline::Result<String> {
    Session::builder()
        .protocol(Protocol::Http1)
        .tls(trust)
        .build()
        .unwrap()
        .get(url)
        .send()
        .await?
        .text()
        .await
}

#[tokio::test]
async fn a_self_signed_server_is_refused_without_trust_and_reached_with_danger_accept() {
    let (port, _) = self_signed_server().await;
    let url = format!("https://127.0.0.1:{port}/");

    fetch(bare_trust(), url.clone())
        .await
        .expect_err("expected Err");
    assert_eq!(
        fetch(bare_trust().danger_accept_invalid_certs(true), url)
            .await
            .unwrap(),
        "ok"
    );
}

#[tokio::test]
async fn a_pinned_leaf_connects_only_when_the_pin_matches() {
    let (port, der) = self_signed_server().await;
    let url = format!("https://127.0.0.1:{port}/");
    let digest = hash(MessageDigest::sha256(), &der).unwrap();
    let mut pin = [0u8; 32];
    pin.copy_from_slice(&digest);

    assert_eq!(
        fetch(
            bare_trust().ca_der(der.clone()).pin_cert_sha256(pin),
            url.clone()
        )
        .await
        .unwrap(),
        "ok"
    );
    fetch(bare_trust().ca_der(der).pin_cert_sha256([7; 32]), url)
        .await
        .expect_err("expected Err");
}

struct Recording {
    target: SocketAddr,
    asked: Mutex<Vec<(String, u16)>>,
}

impl Resolver for Recording {
    fn resolve<'a>(
        &'a self,
        host: &'a str,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = std::io::Result<Vec<SocketAddr>>> + Send + 'a>> {
        self.asked.lock().unwrap().push((host.to_owned(), port));
        let target = self.target;
        Box::pin(async move { Ok(vec![target]) })
    }
}

#[tokio::test]
async fn a_custom_resolver_decides_where_a_hostname_connects() {
    let (port, der) = self_signed_server().await;
    let resolver = Arc::new(Recording {
        target: SocketAddr::from(([127, 0, 0, 1], port)),
        asked: Mutex::new(Vec::new()),
    });

    let body = Session::builder()
        .protocol(Protocol::Http1)
        .tls(bare_trust().ca_der(der).danger_accept_invalid_certs(true))
        .dns_resolver(Arc::clone(&resolver) as Arc<dyn Resolver>)
        .build()
        .unwrap()
        .get(format!("https://shop.invalid:{port}/"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();

    assert_eq!(body, "ok");
    assert_eq!(
        resolver.asked.lock().unwrap().as_slice(),
        &[("shop.invalid".to_owned(), port)]
    );
}

fn http1_session(trust: Tls) -> Session {
    Session::builder()
        .protocol(Protocol::Http1)
        .tls(trust)
        .build()
        .unwrap()
}

struct ResumingServer {
    url: String,
    der: Vec<u8>,
    pem: Vec<u8>,
    resumed: Arc<AtomicUsize>,
}

async fn resuming_server() -> ResumingServer {
    let (cert, key) = tls_support::self_signed();
    let der = cert.to_der().unwrap();
    let pem = cert.to_pem().unwrap();
    let resumed = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&resumed);
    let port = tls_support::tls_server_per_connection(
        cert,
        key,
        Arc::new(AtomicUsize::new(0)),
        |_| tls_support::HTTP11,
        move |_, stream: SslStream<TcpStream>| {
            let counter = Arc::clone(&counter);
            async move {
                if stream.ssl().session_reused() {
                    counter.fetch_add(1, Ordering::SeqCst);
                }
                tls_support::serve_h1_ok(stream, "ok").await;
            }
        },
    )
    .await;
    ResumingServer {
        url: format!("https://127.0.0.1:{port}/"),
        der,
        pem,
        resumed,
    }
}

fn scratch_file(name: &str, contents: &[u8]) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("leyline-trust-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

fn unrelated_pem() -> Vec<u8> {
    tls_support::self_signed().0.to_pem().unwrap()
}

#[tokio::test]
async fn a_saved_tls_session_resumes_only_under_the_trust_that_made_it() {
    let server = resuming_server().await;
    let unpinned = http1_session(bare_trust().ca_der(server.der.clone()));
    let first = unpinned.get(server.url.clone()).send().await.unwrap();
    assert_eq!(first.text().await.unwrap(), "ok");
    let state = leyline::internals::connection_state(&unpinned);

    let pinned = http1_session(
        bare_trust()
            .ca_der(server.der.clone())
            .pin_cert_sha256([7; 32]),
    );
    leyline::internals::restore(&pinned, &state);
    let refused = pinned.get(server.url.clone()).send().await.unwrap_err();
    assert!(
        std::error::Error::source(&refused)
            .and_then(|s| s.downcast_ref::<leyline::internals::TlsError>())
            .is_some(),
        "{refused:?}"
    );
    assert_eq!(server.resumed.load(Ordering::SeqCst), 0);

    let same = http1_session(bare_trust().ca_der(server.der));
    leyline::internals::restore(&same, &state);
    let again = same.get(server.url).send().await.unwrap();
    assert_eq!(again.text().await.unwrap(), "ok");
    assert_eq!(server.resumed.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn a_derived_session_keeps_the_trust_its_parent_loaded() {
    let server = resuming_server().await;
    let ca_file = scratch_file("derived-ca.pem", &server.pem);
    let parent = http1_session(bare_trust().ca_file(&ca_file));
    std::fs::remove_file(&ca_file).unwrap();
    let child = parent
        .to_builder()
        .cookies(leyline::cookie::Jar::new())
        .build()
        .unwrap();
    let resp = child.get(server.url).send().await.unwrap();
    assert_eq!(resp.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn a_fresh_pool_labels_its_tickets_with_the_roots_it_loaded() {
    let server = resuming_server().await;
    let ca_file = scratch_file("fresh-pool-ca.pem", &server.pem);
    let original = http1_session(bare_trust().ca_file(&ca_file));
    let copy = original
        .to_builder()
        .share_connections(false)
        .build()
        .unwrap();
    std::fs::write(&ca_file, unrelated_pem()).unwrap();
    let first = copy.get(server.url.clone()).send().await.unwrap();
    assert_eq!(first.text().await.unwrap(), "ok");
    let state = leyline::internals::connection_state(&copy);

    let rotated = http1_session(bare_trust().ca_file(&ca_file));
    leyline::internals::restore(&rotated, &state);
    let refused = rotated.get(server.url).send().await.unwrap_err();
    assert!(
        std::error::Error::source(&refused)
            .and_then(|s| s.downcast_ref::<leyline::internals::TlsError>())
            .is_some(),
        "{refused:?}"
    );
    assert_eq!(server.resumed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_saved_tls_session_does_not_resume_after_the_client_certificate_rotates() {
    let server = resuming_server().await;
    let (cert, key) = tls_support::self_signed();
    let chain = scratch_file("client-chain.pem", &cert.to_pem().unwrap());
    let private = scratch_file("client-key.pem", &key.private_key_to_pem_pkcs8().unwrap());
    let with_identity = || {
        http1_session(
            bare_trust()
                .ca_der(server.der.clone())
                .client_cert(&chain, &private),
        )
    };
    let before = with_identity();
    let first = before.get(server.url.clone()).send().await.unwrap();
    assert_eq!(first.text().await.unwrap(), "ok");
    let state = leyline::internals::connection_state(&before);

    let (next_cert, next_key) = tls_support::self_signed();
    std::fs::write(&chain, next_cert.to_pem().unwrap()).unwrap();
    std::fs::write(&private, next_key.private_key_to_pem_pkcs8().unwrap()).unwrap();
    let after = with_identity();
    leyline::internals::restore(&after, &state);
    let again = after.get(server.url.clone()).send().await.unwrap();
    assert_eq!(again.text().await.unwrap(), "ok");
    assert_eq!(server.resumed.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn a_client_certificate_in_a_trusted_certificate_block_loads() {
    let server = resuming_server().await;
    let (cert, key) = tls_support::self_signed();
    let pem = String::from_utf8(cert.to_pem().unwrap())
        .unwrap()
        .replace("CERTIFICATE-----", "TRUSTED CERTIFICATE-----");
    let chain = scratch_file("trusted-client-chain.pem", pem.as_bytes());
    let private = scratch_file(
        "trusted-client-key.pem",
        &key.private_key_to_pem_pkcs8().unwrap(),
    );
    let session = Session::builder()
        .protocol(Protocol::Http1)
        .tls(
            bare_trust()
                .ca_der(server.der.clone())
                .client_cert(&chain, &private),
        )
        .build()
        .unwrap();
    let response = session.get(server.url).send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
}

#[tokio::test]
async fn the_server_receives_the_client_leaf_and_its_chain_in_order() {
    use leyline_bssl::ssl::{SslContextBuilder, SslMethod, SslVerifyMode};
    let (server_cert, server_key) = tls_support::self_signed();
    let server_der = server_cert.to_der().unwrap();
    let mut context = SslContextBuilder::new(SslMethod::tls()).unwrap();
    context.set_certificate(&server_cert).unwrap();
    context.set_private_key(&server_key).unwrap();
    context.set_verify_callback(SslVerifyMode::PEER, |_, _| true);
    let context = context.build();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (seen_tx, seen_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let ssl = leyline_bssl::ssl::Ssl::new(&context).unwrap();
        let stream = leyline_bssl_tokio::SslStreamBuilder::new(ssl, tcp)
            .accept()
            .await
            .unwrap();
        let leaf = stream.ssl().peer_certificate().map(|c| c.to_der().unwrap());
        let chain: Vec<Vec<u8>> = stream
            .ssl()
            .peer_cert_chain()
            .map(|chain| chain.iter().map(|c| c.to_der().unwrap()).collect())
            .unwrap_or_default();
        seen_tx.send((leaf, chain)).unwrap();
        tls_support::serve_h1_ok(stream, "ok").await;
    });

    let (leaf, leaf_key) = tls_support::self_signed();
    let (intermediate, _) = tls_support::self_signed();
    let mut pem = String::from_utf8(leaf.to_pem().unwrap())
        .unwrap()
        .replace("CERTIFICATE-----", "TRUSTED CERTIFICATE-----");
    pem.push_str(&String::from_utf8(intermediate.to_pem().unwrap()).unwrap());
    let session = http1_session(
        bare_trust()
            .ca_der(server_der)
            .client_cert_pem(pem, leaf_key.private_key_to_pem_pkcs8().unwrap()),
    );
    let response = session
        .get(format!("https://127.0.0.1:{port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    let (seen_leaf, seen_chain) = seen_rx.await.unwrap();
    assert_eq!(seen_leaf, Some(leaf.to_der().unwrap()));
    let intermediate = intermediate.to_der().unwrap();
    let after_leaf: Vec<&Vec<u8>> = seen_chain
        .iter()
        .filter(|der| **der != leaf.to_der().unwrap())
        .collect();
    assert_eq!(after_leaf, [&intermediate]);
}

#[tokio::test]
async fn restored_tickets_for_other_trust_are_not_kept() {
    let server = resuming_server().await;
    let unpinned = http1_session(bare_trust().ca_der(server.der.clone()));
    let first = unpinned.get(server.url.clone()).send().await.unwrap();
    assert_eq!(first.text().await.unwrap(), "ok");
    let state = leyline::internals::connection_state(&unpinned);
    let saved = serde_json::to_value(&state).unwrap();
    assert!(!saved["tls_sessions"].as_array().unwrap().is_empty());

    let pinned = http1_session(bare_trust().ca_der(server.der).pin_cert_sha256([7; 32]));
    leyline::internals::restore(&pinned, &state);
    let kept = serde_json::to_value(leyline::internals::connection_state(&pinned)).unwrap();
    assert_eq!(kept["tls_sessions"].as_array().map(Vec::len), Some(0));
}

async fn tunnel_proxy() -> u16 {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut client, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match client.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(read) => head.extend_from_slice(&buf[..read]),
                    }
                }
                let line = String::from_utf8_lossy(&head)
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned();
                let Some(target) = line.split_whitespace().nth(1) else {
                    return;
                };
                let Ok(mut upstream) = TcpStream::connect(target).await else {
                    return;
                };
                if client
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }
                drop(tokio::io::copy_bidirectional(&mut client, &mut upstream).await);
            });
        }
    });
    port
}

#[tokio::test]
async fn saved_tickets_through_a_proxy_hold_no_proxy_credentials() {
    let server = resuming_server().await;
    let proxy = tunnel_proxy().await;
    let session = Session::builder()
        .protocol(Protocol::Http1)
        .tls(bare_trust().ca_der(server.der))
        .proxy(
            leyline::Proxy::new()
                .env(false)
                .all(format!("http://tunneluser:tunnelsecret@127.0.0.1:{proxy}")),
        )
        .build()
        .unwrap();
    let response = session.get(server.url).send().await.unwrap();
    assert_eq!(response.text().await.unwrap(), "ok");
    let saved = serde_json::to_string(&leyline::internals::connection_state(&session)).unwrap();
    assert!(saved.contains("tls_sessions"), "{saved}");
    assert!(
        !saved.contains("tunneluser"),
        "the proxy user name was saved"
    );
    assert!(
        !saved.contains("tunnelsecret"),
        "the proxy password was saved"
    );
}

async fn read_request(stream: &mut SslStream<TcpStream>) -> Option<usize> {
    let mut head = Vec::new();
    let mut buf = [0u8; 4096];
    let end = loop {
        if let Some(end) = head.windows(4).position(|window| window == b"\r\n\r\n") {
            break end + 4;
        }
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => head.extend_from_slice(&buf[..read]),
        }
    };
    let text = String::from_utf8_lossy(&head[..end]).to_ascii_lowercase();
    let length = text
        .lines()
        .find_map(|line| line.strip_prefix("content-length:"))
        .map_or(0, |value| value.trim().parse().unwrap());
    let mut body = head.len() - end;
    while body < length {
        match stream.read(&mut buf).await {
            Ok(0) | Err(_) => return None,
            Ok(read) => body += read,
        }
    }
    Some(length)
}

#[tokio::test]
async fn a_key_update_from_the_server_rekeys_both_directions() {
    run_key_update_check(false).await;
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ktls_tls13_key_update_rekeys_both_directions() {
    run_key_update_check(true).await;
}

async fn run_key_update_check(ktls: bool) {
    use foreign_types::ForeignTypeRef;

    let (cert, key) = tls_support::self_signed();
    let der = cert.to_der().expect("cert der");
    let read_sequence = Arc::new(Mutex::new(None));
    let seen = Arc::clone(&read_sequence);
    let port = tls_support::tls_server_per_connection(
        cert,
        key,
        Arc::new(AtomicUsize::new(0)),
        |_| tls_support::HTTP11,
        move |_, mut stream: SslStream<TcpStream>| {
            let seen = Arc::clone(&seen);
            async move {
                let mut served = 0;
                while let Some(length) = read_request(&mut stream).await {
                    served += 1;
                    if served == 3 {
                        // SAFETY: the SSL is live for the whole borrow.
                        let sequence = unsafe {
                            leyline_bssl_sys::SSL_get_read_sequence(stream.ssl().as_ptr())
                        };
                        *seen.lock().expect("lock") = Some(sequence);
                    }
                    let body = if served == 4 {
                        vec![b'x'; length]
                    } else {
                        b"ok".to_vec()
                    };
                    if served == 2 {
                        // SAFETY: the SSL is live for the whole borrow.
                        let queued = unsafe {
                            leyline_bssl_sys::SSL_key_update(
                                stream.ssl().as_ptr(),
                                leyline_bssl_sys::SSL_KEY_UPDATE_REQUESTED,
                            )
                        };
                        assert_eq!(queued, 1);
                    }
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len());
                    if stream.write_all(head.as_bytes()).await.is_err()
                        || stream.write_all(&body).await.is_err()
                    {
                        return;
                    }
                }
            }
        },
    )
    .await;
    let session = http1_session(bare_trust().ca_der(der).ktls(ktls));
    let url = format!("https://127.0.0.1:{port}/");
    for _ in 0..3 {
        let reply = session
            .get(&url)
            .send()
            .await
            .expect("GET across key update");
        assert_eq!(reply.text().await.expect("body"), "ok");
    }
    let reply = session
        .post(&url)
        .body(vec![b'y'; 100 * 1024])
        .send()
        .await
        .expect("large POST after key update");
    assert_eq!(reply.bytes().await.expect("large body").len(), 100 * 1024);
    assert_eq!(*read_sequence.lock().expect("lock"), Some(1));
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn ktls_tls13_roundtrip_and_large_body() {
    let (cert, key) = tls_support::self_signed();
    let der = cert.to_der().expect("cert der");
    let port = tls_support::tls_server_per_connection(
        cert,
        key,
        Arc::new(AtomicUsize::new(0)),
        |_| tls_support::HTTP11,
        |_, mut stream: SslStream<TcpStream>| async move {
            let mut served = 0;
            while let Some(length) = read_request(&mut stream).await {
                served += 1;
                let payload = if served == 4 {
                    vec![b'k'; length]
                } else {
                    b"ktls-ok".to_vec()
                };
                let resp_head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n",
                    payload.len()
                );
                if stream.write_all(resp_head.as_bytes()).await.is_err()
                    || stream.write_all(&payload).await.is_err()
                {
                    return;
                }
            }
        },
    )
    .await;
    let session = http1_session(bare_trust().ca_der(der).ktls(true));
    let url = format!("https://127.0.0.1:{port}/");
    for _ in 0..3 {
        let reply = session.get(&url).send().await.expect("small kTLS GET");
        assert_eq!(reply.text().await.expect("small body"), "ktls-ok");
    }
    let reply = session
        .post(&url)
        .body(vec![b'k'; 64 * 1024])
        .send()
        .await
        .expect("large kTLS POST");
    let body = reply.bytes().await.expect("large body");
    assert_eq!(body.len(), 64 * 1024);
    assert!(body.iter().all(|&b| b == b'k'));
}
