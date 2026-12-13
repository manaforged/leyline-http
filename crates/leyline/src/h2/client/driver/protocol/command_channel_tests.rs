use std::sync::Arc;

use super::{DriverCommand, Head, ResponseSink, command_channel};
use crate::h2::H2Error;
use crate::h2::connection::PseudoHeaders;
use crate::wire::Body;

#[tokio::test]
async fn command_channel_stores_a_box() {
    let (tx, mut rx) = command_channel(1);
    let (sink_tx, sink_rx) = crate::h2::client::slot::response_slot();
    tx.send(DriverCommand::SendRequest {
        head: Arc::new(Head::new(PseudoHeaders::default(), Vec::new())).into(),
        body: Body::default(),
        sink: ResponseSink::Buffered(sink_tx),
        slot: None,
    })
    .await
    .unwrap();
    let ResponseSink::Buffered(sink_tx) = rx.try_recv().unwrap().into_sink().unwrap() else {
        panic!("channel returned a different command");
    };
    if !sink_tx.send(Err(H2Error::NotSent)) {
        panic!("the response receiver closed");
    }
    assert!(matches!(sink_rx.await, Err(H2Error::NotSent)));
}

fn ping() -> DriverCommand {
    let (ack, _) = tokio::sync::oneshot::channel();
    DriverCommand::Ping((ack, std::time::Instant::now()))
}

async fn let_senders_park() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

#[tokio::test]
async fn a_batch_drain_wakes_every_waiting_sender() {
    let (tx, mut rx) = command_channel(2);
    tx.send(ping()).await.unwrap();
    tx.send(ping()).await.unwrap();
    let waiting: Vec<_> = (0..8)
        .map(|_| {
            let tx = tx.clone();
            tokio::spawn(async move { tx.send(ping()).await.is_ok() })
        })
        .collect();
    let_senders_park().await;
    rx.try_recv().unwrap();
    rx.try_recv().unwrap();
    for _ in 0..8 {
        let next = tokio::time::timeout(
            std::time::Duration::from_secs(1),
            std::future::poll_fn(|cx| rx.poll_recv(cx)),
        );
        assert!(
            next.await.is_ok(),
            "a sender stayed parked with room in the queue"
        );
    }
    for sender in waiting {
        assert!(sender.await.unwrap());
    }
}

#[tokio::test]
async fn closing_the_driver_side_fails_every_waiting_sender() {
    let (tx, rx) = command_channel(1);
    tx.send(ping()).await.unwrap();
    let waiting: Vec<_> = (0..4)
        .map(|_| {
            let tx = tx.clone();
            tokio::spawn(async move { tx.send(ping()).await.is_err() })
        })
        .collect();
    let_senders_park().await;
    drop(rx);
    for sender in waiting {
        let failed = tokio::time::timeout(std::time::Duration::from_secs(1), sender);
        assert!(
            failed
                .await
                .expect("a sender stayed parked after the driver ended")
                .unwrap()
        );
    }
}

#[test]
fn deferred_local_drain_wakes_sender_under_backpressure() {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    struct CountingWaker(AtomicUsize);
    impl Wake for CountingWaker {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    let (tx, mut rx) = command_channel(4);
    let wakes = Arc::new(CountingWaker(AtomicUsize::new(0)));
    let waker = Waker::from(Arc::clone(&wakes));
    let mut cx = Context::from_waker(&waker);

    for _ in 0..4 {
        let mut fut = std::pin::pin!(tx.send(ping()));
        assert!(
            matches!(fut.as_mut().poll(&mut cx), Poll::Ready(Ok(()))),
            "queue has room for initial fill"
        );
    }
    rx.try_recv().expect("swap batch into local and pop first");

    let mut blocked = std::pin::pin!(tx.send(ping()));
    assert!(
        matches!(blocked.as_mut().poll(&mut cx), Poll::Pending),
        "sender must park while deferred local decrement has not flushed"
    );
    assert_eq!(wakes.0.load(Ordering::Acquire), 0);

    rx.try_recv()
        .expect("second pop sees waiting sender and flushes deferred sub");
    assert!(
        wakes.0.load(Ordering::Acquire) > 0,
        "flushing deferred decrement must wake the parked sender"
    );
    assert!(
        matches!(blocked.as_mut().poll(&mut cx), Poll::Ready(Ok(()))),
        "woken sender must complete immediately"
    );
}
