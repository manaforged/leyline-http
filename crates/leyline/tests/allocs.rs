#![allow(
    clippy::unwrap_used,
    reason = "integration test helpers outside #[test] fns"
)]
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use leyline::Session;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Counting;

static ALLOCS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static SERIAL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// SAFETY: every call forwards to the system allocator with the caller's layout and pointer.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
        // SAFETY: the caller upholds GlobalAlloc::alloc's contract for this layout.
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: ptr came from System.alloc with this layout.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        ALLOCS.fetch_add(1, Ordering::Relaxed);
        BYTES.fetch_add(
            new_size.saturating_sub(layout.size()) as u64,
            Ordering::Relaxed,
        );
        // SAFETY: ptr came from System.alloc with this layout.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: Counting = Counting;

const RESPONSE: &[u8] =
    b"HTTP/1.1 200 OK\r\ncontent-length: 10\r\ncontent-type: text/plain\r\n\r\nok-10byte!";
const WARM: u64 = 64;
const MEASURED: u64 = 256;
const ALLOCS_PER_REQUEST: u64 = 4;
const BYTES_PER_REQUEST: u64 = 6_900;
const SIGNED_POST_ALLOCS_PER_REQUEST: u64 = 13;
const SIGNED_POST_BYTES_PER_REQUEST: u64 = 8_600;

async fn origin() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept");
        let mut buf = [0u8; 4096];
        let mut filled = 0;
        loop {
            let n = stream.read(&mut buf[filled..]).await.expect("read");
            if n == 0 {
                return;
            }
            filled += n;
            while let Some(end) = buf[..filled].windows(4).position(|w| w == b"\r\n\r\n") {
                stream.write_all(RESPONSE).await.expect("write");
                buf.copy_within(end + 4..filled, 0);
                filled -= end + 4;
            }
        }
    });
    format!("http://{addr}/")
}

#[tokio::test]
async fn a_warm_http1_request_stays_within_its_allocation_budget() {
    let _guard = SERIAL.lock().await;
    let url = origin().await;
    let session = Session::new();
    let fetch = || async {
        let response = session.get(url.as_str()).send().await.expect("send");
        assert_eq!(&response.bytes().await.expect("body")[..], b"ok-10byte!");
    };
    for _ in 0..WARM {
        fetch().await;
    }
    let before = ALLOCS.load(Ordering::Relaxed);
    let bytes_before = BYTES.load(Ordering::Relaxed);
    for _ in 0..MEASURED {
        fetch().await;
    }
    let total_allocs = ALLOCS.load(Ordering::Relaxed) - before;
    let total_bytes = BYTES.load(Ordering::Relaxed) - bytes_before;
    assert!(
        total_allocs <= ALLOCS_PER_REQUEST * MEASURED,
        "{total_allocs} allocations across {MEASURED} requests ({:.2}/req > {ALLOCS_PER_REQUEST})",
        total_allocs as f64 / MEASURED as f64
    );
    assert!(
        total_bytes <= BYTES_PER_REQUEST * MEASURED,
        "{total_bytes} bytes allocated across {MEASURED} requests ({:.1} B/req > {BYTES_PER_REQUEST})",
        total_bytes as f64 / MEASURED as f64
    );
}

#[tokio::test]
async fn a_warm_signed_post_with_before_send_stays_within_budget() {
    let _guard = SERIAL.lock().await;
    let url = origin().await;
    let session = Session::builder()
        .before_send(|req| {
            req.headers_mut()
                .insert("x-sig", http::HeaderValue::from_static("deadbeef01234567"));
            Ok(())
        })
        .build()
        .expect("session");
    session.preconnect(url.as_str()).await.expect("preconnect");
    assert_eq!(session.stats().installs(), 1);
    let body = br#"{"symbol":"BTCUSDT","side":"BUY","qty":"0.1"}"#;
    let fetch = || async {
        let response = session
            .post(url.as_str())
            .header("content-type", "application/json")
            .body(body.as_slice())
            .await
            .expect("send");
        assert_eq!(&response.bytes().await.expect("body")[..], b"ok-10byte!");
    };
    for _ in 0..WARM {
        fetch().await;
    }
    let before = ALLOCS.load(Ordering::Relaxed);
    let bytes_before = BYTES.load(Ordering::Relaxed);
    for _ in 0..MEASURED {
        fetch().await;
    }
    assert_eq!(session.stats().installs(), 1);
    assert!(session.stats().hits(http::Version::HTTP_11) >= WARM + MEASURED);
    let total_allocs = ALLOCS.load(Ordering::Relaxed) - before;
    let total_bytes = BYTES.load(Ordering::Relaxed) - bytes_before;
    let allocs_per_req = total_allocs as f64 / MEASURED as f64;
    let bytes_per_req = total_bytes as f64 / MEASURED as f64;
    assert!(
        total_allocs <= SIGNED_POST_ALLOCS_PER_REQUEST * MEASURED,
        "{total_allocs} allocations across {MEASURED} signed POSTs ({allocs_per_req:.2}/req > {SIGNED_POST_ALLOCS_PER_REQUEST})"
    );
    assert!(
        total_bytes <= SIGNED_POST_BYTES_PER_REQUEST * MEASURED,
        "{total_bytes} bytes allocated across {MEASURED} signed POSTs ({bytes_per_req:.1} B/req > {SIGNED_POST_BYTES_PER_REQUEST})"
    );
}
