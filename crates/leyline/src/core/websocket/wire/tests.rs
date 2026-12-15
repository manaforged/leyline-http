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
