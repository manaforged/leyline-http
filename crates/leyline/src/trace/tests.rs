use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::Notify;

use super::{Event, Trace};
use crate::Session;
use crate::util::lock;

#[derive(Default)]
struct Recorder {
    lines: Mutex<Vec<String>>,
    ids: Mutex<Vec<u64>>,
}

impl Recorder {
    fn lines(&self) -> Vec<String> {
        lock(&self.lines).clone()
    }

    fn ids(&self) -> Vec<u64> {
        lock(&self.ids).clone()
    }

    fn push(&self, id: u64, line: String) {
        lock(&self.lines).push(line);
        lock(&self.ids).push(id);
    }
}

impl Trace for Recorder {
    fn event(&self, event: &Event<'_>) {
        match *event {
            Event::Connect { id, reused, .. } => self.push(id, format!("connect reused={reused}")),
            Event::Sent { id, .. } => self.push(id, "sent".to_string()),
            Event::Head { id, status, .. } => {
                self.push(id, format!("head status={}", status.as_u16()))
            }
            Event::Done { id, outcome, .. } => {
                self.push(id, format!("done ok={}", outcome.is_ok()))
            }
            _ => {}
        }
    }
}

async fn serve(count: usize) -> std::net::SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        for _ in 0..count {
            let mut buf = [0u8; 4096];
            let read = sock.read(&mut buf).await.unwrap();
            if read == 0 {
                return;
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nhi")
                .await
                .unwrap();
        }
    });
    addr
}

fn session(hook: &Arc<Recorder>) -> Session {
    Session::builder().trace(Arc::clone(hook)).build().unwrap()
}

#[tokio::test]
async fn order_is_connect_sent_head_done() {
    let addr = serve(1).await;
    let hook = Arc::new(Recorder::default());
    let session = session(&hook);

    let resp = session
        .get(format!("http://{addr}/one"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);

    let lines = hook.lines();
    assert_eq!(
        lines,
        vec![
            "connect reused=false".to_string(),
            "sent".to_string(),
            "head status=200".to_string(),
            "done ok=true".to_string(),
        ],
        "unexpected event order: {lines:?}"
    );
    let ids = hook.ids();
    assert!(
        ids.windows(2).all(|w| w[0] == w[1]),
        "one attempt shares one id: {ids:?}"
    );
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn tcp_info_event_fires_on_linux_connect() {
    #[derive(Default)]
    struct TcpRecorder {
        cwnds: Mutex<Vec<u32>>,
    }

    impl Trace for TcpRecorder {
        fn event(&self, event: &Event<'_>) {
            if let Event::Tcp { cwnd, .. } = *event {
                lock(&self.cwnds).push(cwnd);
            }
        }
    }

    let addr = serve(1).await;
    let hook = Arc::new(TcpRecorder::default());
    let session = Session::builder()
        .trace(Arc::clone(&hook))
        .build()
        .expect("build traced session");

    let resp = session
        .get(format!("http://{addr}/tcp"))
        .send()
        .await
        .expect("send request");
    assert_eq!(resp.status().as_u16(), 200);
    let cwnds = lock(&hook.cwnds).clone();
    assert!(
        !cwnds.is_empty() && cwnds[0] > 0,
        "expected Linux Event::Tcp with cwnd > 0, got {cwnds:?}"
    );
}

#[tokio::test]
async fn a_pooled_second_request_reports_reuse() {
    let addr = serve(2).await;
    let hook = Arc::new(Recorder::default());
    let session = session(&hook);

    drop(
        session
            .get(format!("http://{addr}/one"))
            .send()
            .await
            .unwrap(),
    );
    let first = hook.lines().len();
    drop(
        session
            .get(format!("http://{addr}/two"))
            .send()
            .await
            .unwrap(),
    );

    let second = hook.lines().split_off(first);
    assert_eq!(
        second,
        vec![
            "connect reused=true".to_string(),
            "sent".to_string(),
            "head status=200".to_string(),
            "done ok=true".to_string(),
        ],
        "the pooled attempt should report reuse: {second:?}"
    );

    let ids = hook.ids();
    assert_ne!(ids[0], ids[first], "each attempt gets its own id: {ids:?}");
}

#[tokio::test]
async fn done_carries_the_error() {
    let hook = Arc::new(Recorder::default());
    let session = session(&hook);

    drop(
        session
            .get("http://127.0.0.1:1/refused")
            .send()
            .await
            .unwrap_err(),
    );

    let lines = hook.lines();
    assert_eq!(lines.last().map(String::as_str), Some("done ok=false"));
}

#[tokio::test]
async fn response_timing_reports_a_fresh_dial() {
    let addr = serve(1).await;
    let session = Session::builder().build().unwrap();
    let resp = session
        .get(format!("http://{addr}/one"))
        .send()
        .await
        .unwrap();

    assert!(!resp.reused(), "a fresh dial is not a reuse");
    assert!(
        resp.connect_time().is_some(),
        "a fresh dial records connect"
    );
}

#[derive(Default)]
struct HeadWait {
    head: Mutex<Option<Duration>>,
    done: Mutex<Option<Duration>>,
    arrived: Notify,
}

impl Trace for HeadWait {
    fn event(&self, event: &Event<'_>) {
        match *event {
            Event::Head { elapsed, .. } => {
                *lock(&self.head) = Some(elapsed);
                self.arrived.notify_one();
            }
            Event::Done { elapsed, .. } => *lock(&self.done) = Some(elapsed),
            _ => {}
        }
    }
}

#[tokio::test]
async fn head_time_ends_when_the_headers_arrive() {
    const BODY_WAIT: Duration = Duration::from_millis(200);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hook = Arc::new(HeadWait::default());
    let server_hook = Arc::clone(&hook);
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 4096];
        assert!(sock.read(&mut buf).await.unwrap() > 0);
        sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n")
            .await
            .unwrap();
        drop(tokio::time::timeout(Duration::from_secs(5), server_hook.arrived.notified()).await);
        tokio::time::sleep(BODY_WAIT).await;
        sock.write_all(b"hi").await.unwrap();
    });
    let session = Session::builder().trace(Arc::clone(&hook)).build().unwrap();

    let resp = session.get(format!("http://{addr}/")).send().await.unwrap();
    assert_eq!(resp.text().await.unwrap(), "hi");

    let head = lock(&hook.head).expect("a head event");
    let done = lock(&hook.done).expect("a done event");
    assert!(
        head + BODY_WAIT <= done,
        "head time includes the body wait: head {head:?}, done {done:?}"
    );
}
