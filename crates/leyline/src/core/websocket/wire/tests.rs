use super::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

fn server_frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![if fin { 0x80 } else { 0x00 } | (opcode & 0x0f)];
    if payload.len() <= 125 {
        out.push(payload.len() as u8);
    } else {
        out.push(126);
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
    }
    out.extend_from_slice(payload);
    out
}

async fn read_client_frame<S: AsyncRead + Unpin>(io: &mut S) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 2];
    io.read_exact(&mut hdr).await.unwrap();
    assert_ne!(hdr[1] & 0x80, 0, "client frames must be masked");
    let len = (hdr[1] & 0x7f) as usize;
    let mut mask = [0u8; 4];
    io.read_exact(&mut mask).await.unwrap();
    let mut payload = vec![0u8; len];
    io.read_exact(&mut payload).await.unwrap();
    for (i, b) in payload.iter_mut().enumerate() {
        *b ^= mask[i & 3];
    }
    (hdr[0] & 0x0f, payload)
}

#[tokio::test]
async fn split_reader_flushes_auto_pong_without_sink_activity() {
    let (client_io, mut server_io) = duplex(1024);
    let conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (_sink, mut reader) = conn.split();

    server_io
        .write_all(&server_frame(true, OP_PING, b"beat"))
        .await
        .unwrap();
    assert_eq!(
        reader.recv().await.unwrap(),
        Some(Message::Ping(b"beat".to_vec()))
    );
    let (op, payload) = read_client_frame(&mut server_io).await;
    assert_eq!(op, OP_PONG);
    assert_eq!(payload, b"beat");
}

#[tokio::test]
async fn fragmented_text_with_interleaved_ping_reassembles() {
    let (client_io, mut server_io) = duplex(1024);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    server_io
        .write_all(&server_frame(false, OP_TEXT, b"hel"))
        .await
        .unwrap();
    server_io
        .write_all(&server_frame(true, OP_PING, b"p"))
        .await
        .unwrap();
    server_io
        .write_all(&server_frame(true, OP_CONT, b"lo"))
        .await
        .unwrap();

    assert_eq!(
        conn.recv().await.unwrap(),
        Some(Message::Ping(b"p".to_vec()))
    );
    assert_eq!(
        conn.recv().await.unwrap(),
        Some(Message::Text("hello".into()))
    );
}

#[tokio::test]
async fn rejects_protocol_and_capacity_violations() {
    let bad_frames: &[(&str, Vec<u8>)] = &[
        ("non-zero rsv", vec![0x91, 0x00]),
        ("masked server frame", vec![0x81, 0x80, 0, 0, 0, 0]),
        ("non-minimal 16-bit len", vec![0x81, 126, 0, 10]),
        (
            "non-minimal 64-bit len",
            vec![0x81, 127, 0, 0, 0, 0, 0, 0, 0, 200],
        ),
        ("fragmented ping", vec![0x09, 0x00]),
        ("oversized ping", vec![0x89, 126, 0, 126]),
        ("1-byte close", vec![0x88, 0x01, 0x03]),
        ("invalid close code 1005", vec![0x88, 0x02, 0x03, 0xed]),
        ("invalid close code 1006", vec![0x88, 0x02, 0x03, 0xee]),
        ("invalid utf-8 text", vec![0x81, 0x02, 0xff, 0xfe]),
        ("unexpected continuation", vec![0x80, 0x01, b'a']),
        ("unknown opcode", vec![0x83, 0x00]),
    ];
    for (name, bytes) in bad_frames {
        let (client_io, mut server_io) = duplex(256);
        let mut conn = WsConn::new(
            client_io,
            Vec::new(),
            WireConfig::from_options(&WebSocketOptions::default()),
        );
        server_io.write_all(bytes).await.unwrap();
        drop(server_io);
        let err = conn.recv().await.expect_err(name);
        assert_eq!(err.kind(), Kind::Body, "{name}: {err}");
    }
}

#[tokio::test]
async fn rejects_eof_mid_fragment() {
    let (client_io, mut server_io) = duplex(256);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    server_io
        .write_all(&server_frame(false, OP_BINARY, b"abc"))
        .await
        .unwrap();
    drop(server_io);
    let err = conn.recv().await.unwrap_err();
    assert_eq!(err.kind(), Kind::Body);
}

#[tokio::test]
async fn rejects_data_sent_after_close_frame() {
    let (client_io, _server_io) = duplex(1024);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    conn.send(Message::Close(None)).await.unwrap();
    let err = conn.send(Message::Text("after".into())).await.unwrap_err();
    assert_eq!(err.kind(), Kind::Body);
}

#[tokio::test]
async fn abrupt_eof_without_closing_handshake_is_error() {
    let (client_io, server_io) = duplex(256);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    drop(server_io);
    let err = conn.recv().await.unwrap_err();
    assert_eq!(err.kind(), Kind::Body);
}

#[tokio::test]
async fn enforces_max_write_buffer_size_on_direct_and_split_sends() {
    let opts = WebSocketOptions {
        max_write_buffer_size: Some(8),
        ..WebSocketOptions::default()
    };
    let (client_io, _server_io) = duplex(1024);
    let mut conn = WsConn::new(client_io, Vec::new(), WireConfig::from_options(&opts));
    let err = conn.send(Message::Binary(vec![0u8; 16])).await.unwrap_err();
    assert_eq!(err.kind(), Kind::Body);

    let (client_io, _server_io) = duplex(1024);
    let conn = WsConn::new(client_io, Vec::new(), WireConfig::from_options(&opts));
    let (mut writer, _reader) = conn.split();
    let err = writer
        .start_send_sink(Message::Binary(vec![0u8; 16]))
        .unwrap_err();
    assert_eq!(err.kind(), Kind::Body);
}

#[tokio::test]
async fn blocked_write_does_not_stall_available_inbound_message() {
    let (client_io, mut server_io) = duplex(8);
    let conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (mut writer, mut reader) = conn.split();

    writer
        .start_send_sink(Message::Binary(vec![b'x'; 16]))
        .unwrap();
    let mut cx = Context::from_waker(std::task::Waker::noop());
    assert!(matches!(writer.poll_flush_sink(&mut cx), Poll::Pending));

    server_io
        .write_all(&server_frame(true, OP_TEXT, b"hi"))
        .await
        .unwrap();
    let got = tokio::time::timeout(std::time::Duration::from_secs(1), reader.recv())
        .await
        .expect("recv must not stall on a blocked outbound write")
        .unwrap();
    assert_eq!(got, Some(Message::Text("hi".into())));
}

#[tokio::test]
async fn rejected_close_does_not_suppress_subsequent_peer_close_reply() {
    let (client_io, mut server_io) = duplex(1024);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let oversized_reason = "x".repeat(200);
    let err = conn
        .send(Message::Close(Some((1000, oversized_reason))))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), Kind::Request);

    server_io
        .write_all(&server_frame(true, OP_CLOSE, &[]))
        .await
        .unwrap();
    assert_eq!(conn.recv().await.unwrap(), Some(Message::Close(None)));

    let (op, payload) = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        read_client_frame(&mut server_io),
    )
    .await
    .expect("peer Close must still receive a Close reply after a rejected local Close");
    assert_eq!(op, OP_CLOSE);
    assert!(payload.is_empty());
}

#[tokio::test]
async fn partial_auto_pong_finishes_when_peer_drains_small_duplex() {
    let (client_io, mut server_io) = duplex(4);
    let conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (_sink, mut reader) = conn.split();

    server_io
        .write_all(&server_frame(true, OP_PING, &[]))
        .await
        .unwrap();
    assert_eq!(reader.recv().await.unwrap(), Some(Message::Ping(vec![])));

    let mut first = [0u8; 4];
    server_io.read_exact(&mut first).await.unwrap();

    let mut rest = [0u8; 2];
    let recv_fut = reader.recv();
    let read_rest = server_io.read_exact(&mut rest);
    tokio::pin!(recv_fut);
    tokio::pin!(read_rest);
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        tokio::select! {
            res = &mut read_rest => { res.unwrap(); }
            _ = &mut recv_fut => panic!("recv should remain pending while draining pong"),
        }
    })
    .await
    .expect("remaining 2 bytes of auto-Pong must flush once peer drains duplex");
    assert_eq!(first[0] & 0x0f, OP_PONG);
    assert_eq!(first[1] & 0x7f, 0);
}

#[tokio::test]
async fn control_frames_and_rejected_sends_obey_write_buffer_cap() {
    let opts = WebSocketOptions {
        write_buffer_size: Some(8),
        max_write_buffer_size: Some(8),
        ..WebSocketOptions::default()
    };
    let (client_io, _server_io) = duplex(1024);
    let mut conn = WsConn::new(client_io, Vec::new(), WireConfig::from_options(&opts));
    let cap_before = lock(&conn.writer.state).buf.capacity();
    let err = conn
        .send(Message::Binary(vec![0u8; 1024 * 1024]))
        .await
        .unwrap_err();
    assert_eq!(err.kind(), Kind::Body);
    assert_eq!(
        lock(&conn.writer.state).buf.capacity(),
        cap_before,
        "rejected oversized send must not allocate into write buffer"
    );

    let tiny = WebSocketOptions {
        write_buffer_size: Some(5),
        max_write_buffer_size: Some(5),
        ..WebSocketOptions::default()
    };
    let (c1, _s1) = duplex(1024);
    let mut direct = WsConn::new(c1, Vec::new(), WireConfig::from_options(&tiny));
    assert_eq!(direct.close().await.unwrap_err().kind(), Kind::Body);

    let (c2, _s2) = duplex(1024);
    let (mut split_w, _split_r) =
        WsConn::new(c2, Vec::new(), WireConfig::from_options(&tiny)).split();
    let mut cx = Context::from_waker(std::task::Waker::noop());
    let Poll::Ready(Err(err)) = split_w.poll_close_sink(&mut cx) else {
        panic!("split close must enforce max_write_buffer_size identically to direct close");
    };
    assert_eq!(err.kind(), Kind::Body);

    let (c3, mut s3) = duplex(4);
    let mut cap8 = WsConn::new(c3, Vec::new(), WireConfig::from_options(&opts));
    s3.write_all(&server_frame(true, OP_PING, b"ab"))
        .await
        .unwrap();
    assert_eq!(
        cap8.recv().await.unwrap(),
        Some(Message::Ping(b"ab".to_vec()))
    );
    s3.write_all(&server_frame(true, OP_PING, b"cd"))
        .await
        .unwrap();
    assert_eq!(cap8.recv().await.unwrap_err().kind(), Kind::Body);
}

#[tokio::test]
async fn local_close_followed_by_unanswered_eof_is_error() {
    let (client_io, server_io) = duplex(1024);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    conn.send(Message::Close(None)).await.unwrap();
    drop(server_io);
    let err = conn.recv().await.unwrap_err();
    assert_eq!(err.kind(), Kind::Body);
}

#[tokio::test]
async fn rejects_reserved_outgoing_close_status_codes() {
    let (client_io, _server_io) = duplex(1024);
    let mut conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    for code in [1005u16, 1006, 1015] {
        let err = conn
            .send(Message::Close(Some((code, String::new()))))
            .await
            .unwrap_err();
        assert_eq!(err.kind(), Kind::Request, "code {code} must be rejected");
    }
}

#[tokio::test]
async fn partial_auto_close_reply_flushes_on_subsequent_recv() {
    let (client_io, mut server_io) = duplex(4);
    let conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (_sink, mut reader) = conn.split();

    server_io
        .write_all(&server_frame(true, OP_CLOSE, &[]))
        .await
        .unwrap();
    assert_eq!(reader.recv().await.unwrap(), Some(Message::Close(None)));

    let mut first = [0u8; 4];
    server_io.read_exact(&mut first).await.unwrap();

    let mut rest = [0u8; 2];
    let (recv_res, read_res) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        tokio::join!(reader.recv(), server_io.read_exact(&mut rest))
    })
    .await
    .expect("remaining 2 bytes of Close echo must flush on subsequent recv");
    assert_eq!(recv_res.unwrap(), None);
    read_res.unwrap();
    assert_eq!(first[0] & 0x0f, OP_CLOSE);
    assert_eq!(first[1] & 0x7f, 0);
}

#[tokio::test]
async fn reader_reply_flush_wakes_parked_sink_on_completion() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Wake, Waker};

    struct FlagWaker(AtomicBool);
    impl Wake for FlagWaker {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    let (client_io, mut server_io) = duplex(4);
    let conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (mut writer, mut reader) = conn.split();

    server_io
        .write_all(&server_frame(true, OP_PING, &[]))
        .await
        .unwrap();
    assert_eq!(reader.recv().await.unwrap(), Some(Message::Ping(vec![])));

    let flag = Arc::new(FlagWaker(AtomicBool::new(false)));
    let waker = Waker::from(Arc::clone(&flag));
    let mut sink_cx = Context::from_waker(&waker);
    assert!(matches!(
        writer.poll_flush_sink(&mut sink_cx),
        Poll::Pending
    ));

    let mut first = [0u8; 4];
    server_io.read_exact(&mut first).await.unwrap();
    assert!(
        flag.0.load(Ordering::SeqCst),
        "WakerFanout must wake parked sink when duplex drains"
    );

    let mut cx = Context::from_waker(Waker::noop());
    reader.writer.poll_flush_reply(&mut cx).unwrap();
}

#[tokio::test]
async fn close_propagates_transport_shutdown_error() {
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct FailShutdownIo(tokio::io::DuplexStream);
    impl AsyncRead for FailShutdownIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for FailShutdownIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            Pin::new(&mut self.0).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.0).poll_flush(cx)
        }
        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "injected shutdown error",
            )))
        }
    }

    let (client_direct, _server_direct) = duplex(64);
    let mut conn = WsConn::new(
        FailShutdownIo(client_direct),
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let direct_err = conn
        .close()
        .await
        .expect_err("direct close() must propagate transport shutdown error");
    assert_eq!(direct_err.kind(), Kind::Io);

    let (client_split, _server_split) = duplex(64);
    let (mut writer, _reader) = WsConn::new(
        FailShutdownIo(client_split),
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    )
    .split();
    let split_err = std::future::poll_fn(|cx| writer.poll_close_sink(cx))
        .await
        .expect_err("split poll_close_sink() must propagate transport shutdown error");
    assert_eq!(split_err.kind(), Kind::Io);
}

#[tokio::test]
async fn ping_after_local_close_still_sends_pong() {
    let (client_io, mut server_io) = duplex(128);
    let conn = WsConn::new(
        client_io,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (mut writer, mut reader) = conn.split();

    writer.send(Message::Close(None)).await.unwrap();
    let mut close_frame = [0u8; 6];
    server_io.read_exact(&mut close_frame).await.unwrap();
    assert_eq!(close_frame[0] & 0x0f, OP_CLOSE);

    let ping_payload = b"still-here";
    server_io
        .write_all(&server_frame(true, OP_PING, ping_payload))
        .await
        .unwrap();
    assert_eq!(
        reader.recv().await.unwrap(),
        Some(Message::Ping(ping_payload.to_vec()))
    );

    let (op, payload) = tokio::time::timeout(
        std::time::Duration::from_secs(1),
        read_client_frame(&mut server_io),
    )
    .await
    .expect("Pong must be sent in response to Ping after local Close");
    assert_eq!(op, OP_PONG);
    assert_eq!(payload, ping_payload);
}

#[tokio::test]
async fn ping_during_pending_transport_shutdown_does_not_write_or_fail() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::Waker;
    use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

    struct PendingShutdownIo {
        inner: tokio::io::DuplexStream,
        write_closed: bool,
        finish_shutdown: Arc<AtomicBool>,
    }
    impl AsyncRead for PendingShutdownIo {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_read(cx, buf)
        }
    }
    impl AsyncWrite for PendingShutdownIo {
        fn poll_write(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &[u8],
        ) -> Poll<io::Result<usize>> {
            if self.write_closed {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "write half closed",
                )));
            }
            Pin::new(&mut self.inner).poll_write(cx, buf)
        }
        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.inner).poll_flush(cx)
        }
        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            self.write_closed = true;
            if !self.finish_shutdown.load(Ordering::SeqCst) {
                return Poll::Pending;
            }
            Pin::new(&mut self.inner).poll_shutdown(cx)
        }
    }

    let (client_io, mut server_io) = duplex(128);
    let finish_shutdown = Arc::new(AtomicBool::new(false));
    let conn = WsConn::new(
        PendingShutdownIo {
            inner: client_io,
            write_closed: false,
            finish_shutdown: Arc::clone(&finish_shutdown),
        },
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (mut writer, mut reader) = conn.split();

    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(writer.poll_close_sink(&mut cx), Poll::Pending));
    let (close_op, _) = read_client_frame(&mut server_io).await;
    assert_eq!(close_op, OP_CLOSE);

    server_io
        .write_all(&server_frame(true, OP_PING, b"hb"))
        .await
        .unwrap();
    assert_eq!(
        reader.recv().await.unwrap(),
        Some(Message::Ping(b"hb".to_vec()))
    );

    finish_shutdown.store(true, Ordering::SeqCst);
    assert!(matches!(
        writer.poll_close_sink(&mut cx),
        Poll::Ready(Ok(()))
    ));
}

#[tokio::test]
async fn split_websocket_over_h2_connect_stream_shutdown_completes_across_tasks() {
    use bytes::Bytes;

    let mut t = crate::h2::client::H2ConnectStream::for_test(4, 4);
    drop(t.write_tx);
    let (mut writer, mut reader) = WsConn::new(
        t.stream,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    )
    .split();

    let (writer_fut, writer_parked) = crate::util::notify_on_pending(async move {
        std::future::poll_fn(|cx| writer.poll_close_sink(cx)).await
    });
    let writer_task = tokio::spawn(writer_fut);
    let close_frame = t
        .write_rx
        .recv()
        .await
        .expect("client Close frame")
        .expect("valid write");
    assert_eq!(close_frame[0] & 0x0f, OP_CLOSE);
    assert!(t.write_rx.recv().await.is_none());
    writer_parked.await.expect("writer task must park");

    let (reader_fut, reader_parked) = crate::util::notify_on_pending(async move {
        let msg = reader.recv().await.unwrap();
        let eof = reader.recv().await.unwrap();
        (msg, eof)
    });
    let reader_task = tokio::spawn(reader_fut);
    reader_parked.await.expect("reader task must park");

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    let (msg, eof) = tokio::time::timeout(std::time::Duration::from_secs(1), reader_task)
        .await
        .expect("reader_task must receive peer Close and EOF")
        .unwrap();
    assert_eq!(msg, Some(Message::Close(None)));
    assert_eq!(eof, None);

    let close_res = tokio::time::timeout(std::time::Duration::from_secs(1), writer_task)
        .await
        .expect("sink.close() must wake and finish after peer Close and EOF")
        .unwrap();
    close_res.unwrap();
}

#[tokio::test]
async fn split_reader_flush_pending_replies_wakes_after_backpressured_sink_close() {
    use bytes::Bytes;

    let mut t = crate::h2::client::H2ConnectStream::for_test(1, 4);
    t.write_tx
        .try_send(Ok(Bytes::from_static(b"fill")))
        .unwrap();
    drop(t.write_tx);
    let (mut writer, mut reader) = WsConn::new(
        t.stream,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    )
    .split();

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    assert_eq!(reader.recv().await.unwrap(), Some(Message::Close(None)));

    let (reader_fut, reader_parked) =
        crate::util::notify_on_pending(async move { reader.recv().await });
    let reader_task = tokio::spawn(reader_fut);
    reader_parked
        .await
        .expect("reader flush_pending_replies must park on full write_tx");

    let (writer_fut, writer_parked) = crate::util::notify_on_pending(async move {
        std::future::poll_fn(|cx| writer.poll_close_sink(cx)).await
    });
    let writer_task = tokio::spawn(writer_fut);
    writer_parked
        .await
        .expect("writer poll_close_sink must park on full write_tx");

    assert_eq!(
        t.write_rx.recv().await.unwrap().unwrap(),
        Bytes::from_static(b"fill")
    );
    let close_echo = tokio::time::timeout(std::time::Duration::from_secs(1), t.write_rx.recv())
        .await
        .expect("Close echo must flush after cancelled reader")
        .expect("Close echo frame")
        .expect("valid write");
    assert_eq!(close_echo[0] & 0x0f, OP_CLOSE);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), t.write_rx.recv())
            .await
            .expect("write_tx must close after shutdown")
            .is_none()
    );

    tokio::time::timeout(std::time::Duration::from_secs(1), writer_task)
        .await
        .expect("writer_task must finish close")
        .unwrap()
        .unwrap();
    let eof = tokio::time::timeout(std::time::Duration::from_secs(1), reader_task)
        .await
        .expect("reader_task flush_pending_replies must wake and return Ok(None)")
        .unwrap()
        .unwrap();
    assert_eq!(eof, None);
}

#[tokio::test]
async fn split_reader_flush_pending_replies_wakes_when_backpressured_writer_is_cancelled() {
    use bytes::Bytes;

    let mut t = crate::h2::client::H2ConnectStream::for_test(1, 4);
    t.write_tx
        .try_send(Ok(Bytes::from_static(b"fill")))
        .unwrap();
    drop(t.write_tx);
    let (mut writer, mut reader) = WsConn::new(
        t.stream,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    )
    .split();

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    assert_eq!(reader.recv().await.unwrap(), Some(Message::Close(None)));

    let (reader_fut, reader_parked) =
        crate::util::notify_on_pending(async move { reader.recv().await });
    let reader_task = tokio::spawn(reader_fut);
    reader_parked
        .await
        .expect("reader flush_pending_replies must park on full write_tx");

    let (writer_fut, writer_parked) = crate::util::notify_on_pending(async move {
        std::future::poll_fn(|cx| writer.poll_close_sink(cx)).await
    });
    let writer_task = tokio::spawn(writer_fut);
    writer_parked
        .await
        .expect("writer poll_close_sink must park on full write_tx");

    writer_task.abort();
    assert!(writer_task.await.unwrap_err().is_cancelled());

    assert_eq!(
        t.write_rx.recv().await.unwrap().unwrap(),
        Bytes::from_static(b"fill")
    );
    let close_echo = tokio::time::timeout(std::time::Duration::from_secs(1), t.write_rx.recv())
        .await
        .expect("Close echo must flush after cancelled writer")
        .expect("Close echo frame")
        .expect("valid write");
    assert_eq!(close_echo[0] & 0x0f, OP_CLOSE);

    let eof = tokio::time::timeout(std::time::Duration::from_secs(1), reader_task)
        .await
        .expect("reader_task must wake after backpressured writer_task is cancelled")
        .unwrap()
        .unwrap();
    assert_eq!(eof, None);
}

#[tokio::test]
async fn split_writer_close_wakes_when_backpressured_reader_is_cancelled() {
    use bytes::Bytes;

    let mut t = crate::h2::client::H2ConnectStream::for_test(1, 4);
    t.write_tx
        .try_send(Ok(Bytes::from_static(b"fill")))
        .unwrap();
    drop(t.write_tx);
    let (mut writer, mut reader) = WsConn::new(
        t.stream,
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    )
    .split();

    t.read_tx
        .send(Ok(Bytes::from_static(&[0x88, 0x00])))
        .await
        .unwrap();
    drop(t.read_tx);

    assert_eq!(reader.recv().await.unwrap(), Some(Message::Close(None)));

    let (writer_fut, writer_parked) = crate::util::notify_on_pending(async move {
        std::future::poll_fn(|cx| writer.poll_close_sink(cx)).await
    });
    let writer_task = tokio::spawn(writer_fut);
    writer_parked
        .await
        .expect("writer poll_close_sink must park on full write_tx");

    let (reader_fut, reader_parked) =
        crate::util::notify_on_pending(async move { reader.recv().await });
    let reader_task = tokio::spawn(reader_fut);
    reader_parked
        .await
        .expect("reader flush_pending_replies must park on full write_tx");

    reader_task.abort();
    assert!(reader_task.await.unwrap_err().is_cancelled());

    assert_eq!(
        t.write_rx.recv().await.unwrap().unwrap(),
        Bytes::from_static(b"fill")
    );
    let close_echo = tokio::time::timeout(std::time::Duration::from_secs(1), t.write_rx.recv())
        .await
        .expect("Close echo must flush after cancelled reader")
        .expect("Close echo frame")
        .expect("valid write");
    assert_eq!(close_echo[0] & 0x0f, OP_CLOSE);
    assert!(
        tokio::time::timeout(std::time::Duration::from_secs(1), t.write_rx.recv())
            .await
            .expect("write_tx must close after shutdown")
            .is_none()
    );

    tokio::time::timeout(std::time::Duration::from_secs(1), writer_task)
        .await
        .expect("writer_task must wake after backpressured reader_task is cancelled")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn buffered_transport_flushes_pending_pong_after_backpressure() {
    let (client_io, mut server_io) = duplex(4);
    let conn = WsConn::new(
        tokio::io::BufWriter::with_capacity(64, client_io),
        Vec::new(),
        WireConfig::from_options(&WebSocketOptions::default()),
    );
    let (_writer, mut reader) = conn.split();

    server_io
        .write_all(&server_frame(true, OP_PING, &[]))
        .await
        .unwrap();
    assert_eq!(reader.recv().await.unwrap(), Some(Message::Ping(vec![])));

    let mut first = [0u8; 4];
    server_io.read_exact(&mut first).await.unwrap();

    server_io
        .write_all(&server_frame(true, OP_TEXT, b"ok"))
        .await
        .unwrap();
    let mut rest = [0u8; 2];
    let (recv_res, read_res) = tokio::time::timeout(std::time::Duration::from_secs(1), async {
        tokio::join!(reader.recv(), server_io.read_exact(&mut rest))
    })
    .await
    .expect("buffered transport must flush remaining Pong bytes after drain");
    assert_eq!(recv_res.unwrap(), Some(Message::Text("ok".into())));
    read_res.unwrap();
    assert_eq!(first[0] & 0x0f, OP_PONG);
}
