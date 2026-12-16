use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::util::notify_on_pending;

use super::H2ConnectStream;

struct CountWaker(AtomicUsize);

impl Wake for CountWaker {
    fn wake(self: Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
    fn wake_by_ref(self: &Arc<Self>) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }
}

async fn spawn_parked_shutdown(
    mut writer: tokio::io::WriteHalf<H2ConnectStream>,
    write_rx: &mut tokio::sync::mpsc::Receiver<std::io::Result<Bytes>>,
) -> tokio::task::JoinHandle<std::io::Result<()>> {
    let (fut, parked) = notify_on_pending(async move { writer.shutdown().await });
    let handle = tokio::spawn(fut);
    assert!(write_rx.recv().await.is_none());
    parked.await.expect("shutdown task must park");
    handle
}

#[test]
fn poll_write_backpressure_wakes_when_capacity_frees() {
    let mut t = H2ConnectStream::for_test(1, 1);
    t.write_tx
        .try_send(Ok(Bytes::from_static(b"fill")))
        .unwrap();

    let woken = Arc::new(CountWaker(AtomicUsize::new(0)));
    let waker = Waker::from(woken.clone());
    let mut cx = Context::from_waker(&waker);

    assert!(
        Pin::new(&mut t.stream)
            .poll_write(&mut cx, b"hello")
            .is_pending(),
        "first write must hit backpressure"
    );

    let _frame = t
        .write_rx
        .try_recv()
        .expect("a queued write frees capacity");
    assert!(
        woken.0.load(Ordering::SeqCst) > 0,
        "freeing channel capacity must wake the parked writer"
    );

    match Pin::new(&mut t.stream).poll_write(&mut cx, b"hello") {
        Poll::Ready(Ok(n)) => assert_eq!(n, 5),
        other => panic!("expected Ready(Ok(5)), got {other:?}"),
    }
}

#[tokio::test]
async fn split_shutdown_wakes_when_reader_task_observes_peer_close_and_eof() {
    let mut t = H2ConnectStream::for_test(4, 4);
    drop(t.write_tx);
    let (mut reader, writer) = tokio::io::split(t.stream);

    let writer_task = spawn_parked_shutdown(writer, &mut t.write_rx).await;

    let (read_fut, reader_parked) = notify_on_pending(async move {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        out
    });
    let reader_task = tokio::spawn(read_fut);
    reader_parked.await.expect("reader task must park");

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    let read_bytes = tokio::time::timeout(std::time::Duration::from_secs(1), reader_task)
        .await
        .expect("reader_task must finish on EOF")
        .unwrap();
    assert_eq!(read_bytes, &[0x88, 0x00]);

    let shutdown_res = tokio::time::timeout(std::time::Duration::from_secs(1), writer_task)
        .await
        .expect("writer_task shutdown must wake and complete after reader_task observes EOF")
        .unwrap();
    shutdown_res.unwrap();
}

#[tokio::test]
async fn split_shutdown_wakes_when_reader_stops_after_close_frame_before_eof() {
    let mut t = H2ConnectStream::for_test(4, 4);
    drop(t.write_tx);
    let (mut reader, writer) = tokio::io::split(t.stream);

    let writer_task = spawn_parked_shutdown(writer, &mut t.write_rx).await;

    let (read_fut, reader_parked) = notify_on_pending(async move {
        let mut buf = [0u8; 2];
        reader.read_exact(&mut buf).await.unwrap();
        buf
    });
    let reader_task = tokio::spawn(read_fut);
    reader_parked.await.expect("reader task must park");

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    let frame = tokio::time::timeout(std::time::Duration::from_secs(1), reader_task)
        .await
        .expect("reader_task must read Close frame")
        .unwrap();
    assert_eq!(frame, [0x88, 0x00]);

    drop(t.read_tx);

    let shutdown_res = tokio::time::timeout(std::time::Duration::from_secs(1), writer_task)
        .await
        .expect("writer_task must re-register on read_rx and complete on subsequent EOF")
        .unwrap();
    shutdown_res.unwrap();
}

#[tokio::test]
async fn split_shutdown_wakes_when_reader_task_is_cancelled() {
    let mut t = H2ConnectStream::for_test(4, 4);
    drop(t.write_tx);
    let (mut reader, writer) = tokio::io::split(t.stream);

    let writer_task = spawn_parked_shutdown(writer, &mut t.write_rx).await;

    let (read_fut, reader_parked) = notify_on_pending(async move {
        let mut buf = [0u8; 2];
        drop(reader.read_exact(&mut buf).await);
    });
    let reader_task = tokio::spawn(read_fut);
    reader_parked.await.expect("reader task must park");

    reader_task.abort();
    assert!(reader_task.await.unwrap_err().is_cancelled());

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    let shutdown_res = tokio::time::timeout(std::time::Duration::from_secs(1), writer_task)
        .await
        .expect("writer_task shutdown must wake even after reader_task is cancelled")
        .unwrap();
    shutdown_res.unwrap();
}

#[tokio::test]
async fn split_reader_wakes_when_shutdown_task_is_cancelled() {
    let mut t = H2ConnectStream::for_test(4, 4);
    drop(t.write_tx);
    let (mut reader, writer) = tokio::io::split(t.stream);

    let (read_fut, reader_parked) = notify_on_pending(async move {
        let mut out = Vec::new();
        reader.read_to_end(&mut out).await.unwrap();
        out
    });
    let reader_task = tokio::spawn(read_fut);
    reader_parked.await.expect("reader task must park");

    let writer_task = spawn_parked_shutdown(writer, &mut t.write_rx).await;

    writer_task.abort();
    assert!(writer_task.await.unwrap_err().is_cancelled());

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    let read_bytes = tokio::time::timeout(std::time::Duration::from_secs(1), reader_task)
        .await
        .expect("reader_task must wake even after writer_task is cancelled")
        .unwrap();
    assert_eq!(read_bytes, &[0x88, 0x00]);
}

#[tokio::test]
async fn split_stream_error_propagates_to_both_reader_and_shutdown() {
    let t1 = H2ConnectStream::for_test(4, 4);
    drop(t1.write_tx);
    let (mut reader1, mut writer1) = tokio::io::split(t1.stream);
    t1.read_tx
        .send(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "h2 reset",
        )))
        .await
        .unwrap();
    drop(t1.read_tx);

    let shutdown_err = writer1
        .shutdown()
        .await
        .expect_err("shutdown must observe stream error");
    assert_eq!(shutdown_err.kind(), std::io::ErrorKind::ConnectionReset);
    let mut buf = [0u8; 8];
    let read_err = reader1
        .read(&mut buf)
        .await
        .expect_err("reader must observe stream error instead of clean EOF");
    assert_eq!(read_err.kind(), std::io::ErrorKind::ConnectionReset);

    let t2 = H2ConnectStream::for_test(4, 4);
    drop(t2.write_tx);
    let (mut reader2, mut writer2) = tokio::io::split(t2.stream);
    t2.read_tx
        .send(Err(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "h2 reset",
        )))
        .await
        .unwrap();
    drop(t2.read_tx);

    let read_err2 = reader2
        .read(&mut buf)
        .await
        .expect_err("reader must observe stream error");
    assert_eq!(read_err2.kind(), std::io::ErrorKind::ConnectionReset);
    let shutdown_err2 = writer2
        .shutdown()
        .await
        .expect_err("shutdown must observe stream error instead of Ok(())");
    assert_eq!(shutdown_err2.kind(), std::io::ErrorKind::ConnectionReset);
}
