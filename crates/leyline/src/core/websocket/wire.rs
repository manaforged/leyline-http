use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use bytes::{Buf, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};

use super::Message;
use crate::core::config::WebSocketOptions;
use crate::error::{Error, Kind, Result};
use crate::util::crypto::fill_random;
use crate::util::lock;

const OP_CONT: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xA;

const MAX_CONTROL_LEN: usize = 125;
const DEFAULT_READ_BUF: usize = 128 * 1024;
const DEFAULT_WRITE_BUF: usize = 128 * 1024;
const DEFAULT_MAX_MESSAGE: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_FRAME: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(super) struct WireConfig {
    pub(super) read_buffer_size: usize,
    pub(super) write_buffer_size: usize,
    pub(super) max_write_buffer_size: usize,
    pub(super) max_message_size: Option<usize>,
    pub(super) max_frame_size: Option<usize>,
}

impl WireConfig {
    pub(super) fn from_options(cfg: &WebSocketOptions) -> Self {
        Self {
            read_buffer_size: cfg.read_buffer_size.unwrap_or(DEFAULT_READ_BUF),
            write_buffer_size: cfg.write_buffer_size.unwrap_or(DEFAULT_WRITE_BUF),
            max_write_buffer_size: cfg.max_write_buffer_size.unwrap_or(usize::MAX),
            max_message_size: cfg.max_message_size.or(Some(DEFAULT_MAX_MESSAGE)),
            max_frame_size: cfg.max_frame_size.or(Some(DEFAULT_MAX_FRAME)),
        }
    }
}

#[derive(Debug)]
pub(super) enum WireError {
    Capacity(String),
    Protocol(String),
    Utf8,
    Io(io::Error),
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Capacity(msg) => write!(f, "capacity: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol: {msg}"),
            Self::Utf8 => f.write_str("invalid utf-8"),
            Self::Io(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for WireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for WireError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

pub(super) fn wire_error(op: &'static str, err: WireError) -> Error {
    let kind = match &err {
        WireError::Capacity(_) | WireError::Protocol(_) | WireError::Utf8 => Kind::Body,
        WireError::Io(io) if crate::error::is_tls_record_error(io) => Kind::Tls,
        WireError::Io(io) if io.kind() == io::ErrorKind::TimedOut => Kind::Timeout,
        WireError::Io(_) => Kind::Io,
    };
    let out = Error::new(kind).with_message(format!("{op}: {err}"));
    match err {
        WireError::Io(io) => out.with_source(io),
        other => out.with_source(other),
    }
}

fn validate_close_code(code: u16) -> bool {
    matches!(code, 1000..=1003 | 1007..=1014 | 3000..=4999)
}

fn encoded_frame_len(payload_len: usize) -> usize {
    let ext = if payload_len <= 125 {
        0
    } else if payload_len <= u16::MAX as usize {
        2
    } else {
        8
    };
    2usize
        .saturating_add(ext)
        .saturating_add(4)
        .saturating_add(payload_len)
}

fn encode_frame(opcode: u8, payload: &[u8], out: &mut BytesMut) {
    out.reserve(encoded_frame_len(payload.len()));
    out.extend_from_slice(&[0x80 | (opcode & 0x0f)]);
    let len = payload.len();
    if len <= 125 {
        out.extend_from_slice(&[0x80 | (len as u8)]);
    } else if len <= u16::MAX as usize {
        out.extend_from_slice(&[0x80 | 126]);
        out.extend_from_slice(&(len as u16).to_be_bytes());
    } else {
        out.extend_from_slice(&[0x80 | 127]);
        out.extend_from_slice(&(len as u64).to_be_bytes());
    }
    let mut mask = [0u8; 4];
    fill_random(&mut mask);
    out.extend_from_slice(&mask);
    let start = out.len();
    out.extend_from_slice(payload);
    for (i, byte) in out[start..].iter_mut().enumerate() {
        *byte ^= mask[i & 3];
    }
}

fn validate_outgoing(msg: &Message) -> Result<usize> {
    match msg {
        Message::Text(text) => Ok(text.len()),
        Message::Binary(data) => Ok(data.len()),
        Message::Ping(data) => {
            check_control("ping", data)?;
            Ok(data.len())
        }
        Message::Pong(data) => {
            check_control("pong", data)?;
            Ok(data.len())
        }
        Message::Close(Some((code, reason))) => {
            if !validate_close_code(*code) {
                return Err(Error::new(Kind::Request).with_message(format!(
                    "ws send: reserved or invalid close status code {code}"
                )));
            }
            if 2 + reason.len() > MAX_CONTROL_LEN {
                return Err(Error::new(Kind::Request).with_message(
                    "ws send: close payload passes the 125-byte limit of a control frame",
                ));
            }
            Ok(2 + reason.len())
        }
        Message::Close(None) => Ok(0),
    }
}

fn encode_validated_message(msg: Message, out: &mut BytesMut) {
    match msg {
        Message::Text(text) => encode_frame(OP_TEXT, text.as_bytes(), out),
        Message::Binary(data) => encode_frame(OP_BINARY, &data, out),
        Message::Ping(data) => encode_frame(OP_PING, &data, out),
        Message::Pong(data) => encode_frame(OP_PONG, &data, out),
        Message::Close(Some((code, reason))) => {
            let mut buf = Vec::with_capacity(2 + reason.len());
            buf.extend_from_slice(&code.to_be_bytes());
            buf.extend_from_slice(reason.as_bytes());
            encode_frame(OP_CLOSE, &buf, out);
        }
        Message::Close(None) => encode_frame(OP_CLOSE, &[], out),
    }
}

fn check_control(frame: &str, payload: &[u8]) -> Result<()> {
    if payload.len() > MAX_CONTROL_LEN {
        return Err(Error::new(Kind::Request).with_message(format!(
            "ws send: a {frame} payload of {} bytes passes the {MAX_CONTROL_LEN}-byte \
             limit of a control frame",
            payload.len()
        )));
    }
    Ok(())
}

struct WriteState<S> {
    io: WriteHalf<S>,
    buf: BytesMut,
    cfg: WireConfig,
    close_sent: bool,
    shutdown_started: bool,
    reply_pending: bool,
    sink_waker: Option<Waker>,
    reply_waker: Option<Waker>,
}

fn wake_opt(waker: Option<Waker>) {
    if let Some(w) = waker {
        w.wake();
    }
}

impl<S: AsyncWrite + Unpin> WriteState<S> {
    fn check_capacity_wire(&self, payload_len: usize) -> std::result::Result<(), WireError> {
        let needed = self
            .buf
            .len()
            .saturating_add(encoded_frame_len(payload_len));
        if needed > self.cfg.max_write_buffer_size {
            return Err(WireError::Capacity("write buffer full".into()));
        }
        Ok(())
    }

    fn check_capacity(&self, payload_len: usize, op: &'static str) -> Result<()> {
        self.check_capacity_wire(payload_len)
            .map_err(|e| wire_error(op, e))
    }

    fn enqueue(&mut self, msg: Message) -> Result<()> {
        if self.close_sent {
            return Err(wire_error(
                "ws send",
                WireError::Protocol("cannot send after Close frame".into()),
            ));
        }
        let payload_len = validate_outgoing(&msg)?;
        self.check_capacity(payload_len, "ws send")?;
        let is_close = matches!(msg, Message::Close(_));
        encode_validated_message(msg, &mut self.buf);
        if is_close {
            self.close_sent = true;
        }
        Ok(())
    }

    fn enqueue_reply(&mut self, opcode: u8, payload: &[u8]) -> std::result::Result<(), WireError> {
        self.check_capacity_wire(payload.len())?;
        encode_frame(opcode, payload, &mut self.buf);
        self.reply_pending = true;
        Ok(())
    }

    fn enqueue_close_if_unsent(
        &mut self,
        payload: &[u8],
        as_reply: bool,
    ) -> std::result::Result<(), WireError> {
        if self.close_sent {
            return Ok(());
        }
        if as_reply {
            self.enqueue_reply(OP_CLOSE, payload)?;
        } else {
            self.check_capacity_wire(payload.len())?;
            encode_frame(OP_CLOSE, payload, &mut self.buf);
        }
        self.close_sent = true;
        Ok(())
    }

    fn poll_write_buf(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), WireError>> {
        while !self.buf.is_empty() {
            match Pin::new(&mut self.io).poll_write(cx, &self.buf) {
                Poll::Ready(Ok(0)) => {
                    return Poll::Ready(Err(WireError::Io(io::Error::from(
                        io::ErrorKind::WriteZero,
                    ))));
                }
                Poll::Ready(Ok(n)) => self.buf.advance(n),
                Poll::Ready(Err(e)) => return Poll::Ready(Err(WireError::Io(e))),
                Poll::Pending => return Poll::Pending,
            }
        }
        Poll::Ready(Ok(()))
    }

    fn poll_flush_all(&mut self, cx: &mut Context<'_>) -> Poll<std::result::Result<(), WireError>> {
        match self.poll_write_buf(cx) {
            Poll::Ready(Ok(())) => match Pin::new(&mut self.io).poll_flush(cx) {
                Poll::Ready(Ok(())) => {
                    self.reply_pending = false;
                    Poll::Ready(Ok(()))
                }
                Poll::Ready(Err(e)) => Poll::Ready(Err(WireError::Io(e))),
                Poll::Pending => Poll::Pending,
            },
            other => other,
        }
    }

    fn poll_close(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        if !self.shutdown_started {
            if let Err(e) = self.enqueue_close_if_unsent(&[], false) {
                return Poll::Ready(Err(wire_error("ws close", e)));
            }
            match self.poll_flush_all(cx) {
                Poll::Ready(Ok(())) => self.shutdown_started = true,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(wire_error("ws close", e))),
                Poll::Pending => return Poll::Pending,
            }
        }
        Pin::new(&mut self.io)
            .poll_shutdown(cx)
            .map_err(|e| wire_error("ws close", WireError::Io(e)))
    }

    fn take_reply_waker_if_done(&mut self, ready: bool) -> Option<Waker> {
        (ready || !self.reply_pending)
            .then(|| self.reply_waker.take())
            .flatten()
    }
}

pub(super) struct WsWriter<S> {
    state: Arc<Mutex<WriteState<S>>>,
}

impl<S> Clone for WsWriter<S> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<S: AsyncWrite + Unpin> WsWriter<S> {
    pub(super) async fn send(&mut self, msg: Message) -> Result<()> {
        lock(&self.state).enqueue(msg)?;
        self.flush_async("ws send").await
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        std::future::poll_fn(|cx| {
            let (res, reply_waker) = {
                let mut st = lock(&self.state);
                let res = st.poll_close(cx);
                let reply_waker = st.take_reply_waker_if_done(res.is_ready());
                (res, reply_waker)
            };
            wake_opt(reply_waker);
            res
        })
        .await
    }

    fn poll_flush_pending_replies(
        &self,
        cx: &mut Context<'_>,
    ) -> Poll<std::result::Result<(), WireError>> {
        let (res, sink_waker) = {
            let mut st = lock(&self.state);
            if !st.reply_pending {
                st.reply_waker = None;
                return Poll::Ready(Ok(()));
            }
            let res = st.poll_flush_all(cx);
            if res.is_pending() {
                st.reply_waker = Some(cx.waker().clone());
            } else {
                st.reply_waker = None;
            }
            (res, st.sink_waker.take())
        };
        wake_opt(sink_waker);
        res
    }

    fn poll_flush_reply(&self, cx: &mut Context<'_>) -> std::result::Result<(), WireError> {
        match self.poll_flush_pending_replies(cx) {
            Poll::Ready(res) => res,
            Poll::Pending => Ok(()),
        }
    }

    async fn flush_pending_replies(&self) -> Result<()> {
        std::future::poll_fn(|cx| {
            self.poll_flush_pending_replies(cx)
                .map_err(|e| wire_error("ws close", e))
        })
        .await
    }

    pub(super) fn try_flush_replies(&self) -> Result<()> {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        self.poll_flush_reply(&mut cx)
            .map_err(|e| wire_error("ws send", e))
    }

    async fn flush_async(&self, op: &'static str) -> Result<()> {
        std::future::poll_fn(|cx| {
            let (res, reply_waker) = {
                let mut st = lock(&self.state);
                let res = st.poll_flush_all(cx).map_err(|e| wire_error(op, e));
                let reply_waker = st.take_reply_waker_if_done(res.is_ready());
                (res, reply_waker)
            };
            wake_opt(reply_waker);
            res
        })
        .await
    }

    fn queue_pong(&self, payload: &[u8]) -> std::result::Result<(), WireError> {
        let mut st = lock(&self.state);
        if st.shutdown_started {
            return Ok(());
        }
        st.enqueue_reply(OP_PONG, payload)
    }

    fn queue_close_if_unsent(&self, payload: &[u8]) -> std::result::Result<(), WireError> {
        lock(&self.state).enqueue_close_if_unsent(payload, true)
    }

    pub(super) fn poll_ready_sink(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let mut st = lock(&self.state);
        if st.buf.len() >= st.cfg.write_buffer_size || st.buf.len() >= st.cfg.max_write_buffer_size
        {
            match st.poll_write_buf(cx) {
                Poll::Ready(Ok(())) => {}
                Poll::Ready(Err(e)) => return Poll::Ready(Err(wire_error("ws send", e))),
                Poll::Pending => {
                    st.sink_waker = Some(cx.waker().clone());
                    if st.buf.len() >= st.cfg.max_write_buffer_size {
                        return Poll::Pending;
                    }
                }
            }
        }
        Poll::Ready(Ok(()))
    }

    pub(super) fn start_send_sink(&mut self, item: Message) -> Result<()> {
        lock(&self.state).enqueue(item)
    }

    pub(super) fn poll_flush_sink(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let (res, reply_waker) = {
            let mut st = lock(&self.state);
            let res = match st.poll_flush_all(cx) {
                Poll::Ready(res) => Poll::Ready(res.map_err(|e| wire_error("ws send", e))),
                Poll::Pending => {
                    st.sink_waker = Some(cx.waker().clone());
                    Poll::Pending
                }
            };
            let reply_waker = st.take_reply_waker_if_done(res.is_ready());
            (res, reply_waker)
        };
        wake_opt(reply_waker);
        res
    }

    pub(super) fn poll_close_sink(&mut self, cx: &mut Context<'_>) -> Poll<Result<()>> {
        let (res, reply_waker) = {
            let mut st = lock(&self.state);
            let res = st.poll_close(cx);
            if res.is_pending() {
                st.sink_waker = Some(cx.waker().clone());
            }
            let reply_waker = st.take_reply_waker_if_done(res.is_ready());
            (res, reply_waker)
        };
        wake_opt(reply_waker);
        res
    }
}

pub(super) struct WsReader<S> {
    io: ReadHalf<S>,
    buf: BytesMut,
    cfg: WireConfig,
    writer: WsWriter<S>,
    frag_opcode: Option<u8>,
    frag_buf: Vec<u8>,
    closed: bool,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsReader<S> {
    pub(super) async fn recv(&mut self) -> Result<Option<Message>> {
        if self.closed {
            self.writer.flush_pending_replies().await?;
            return Ok(None);
        }
        loop {
            let Some((fin, opcode, payload)) = self
                .read_frame()
                .await
                .map_err(|e| wire_error("ws recv", e))?
            else {
                self.closed = true;
                if self.frag_opcode.is_some() {
                    return Err(wire_error(
                        "ws recv",
                        WireError::Protocol("unexpected EOF mid-fragment".into()),
                    ));
                }
                return Err(wire_error(
                    "ws recv",
                    WireError::Protocol("connection reset without closing handshake".into()),
                ));
            };
            if let Some(msg) = self
                .handle_frame(fin, opcode, payload)
                .map_err(|e| wire_error("ws recv", e))?
            {
                if matches!(msg, Message::Ping(_) | Message::Close(_)) {
                    self.writer.try_flush_replies()?;
                }
                return Ok(Some(msg));
            }
        }
    }

    async fn read_frame(&mut self) -> std::result::Result<Option<(bool, u8, Vec<u8>)>, WireError> {
        if !self.fill_at_least(2).await? {
            if self.buf.is_empty() {
                return Ok(None);
            }
            return Err(WireError::Protocol("unexpected EOF mid-frame".into()));
        }
        let b0 = self.buf[0];
        let b1 = self.buf[1];
        if (b0 & 0x70) != 0 {
            return Err(WireError::Protocol("non-zero RSV bits".into()));
        }
        let fin = (b0 & 0x80) != 0;
        let opcode = b0 & 0x0f;
        if (b1 & 0x80) != 0 {
            return Err(WireError::Protocol(
                "server frame must not be masked".into(),
            ));
        }
        let (header_len, payload_len) = self.read_payload_len(b1 & 0x7f).await?;
        if opcode >= 0x8 && (!fin || payload_len > MAX_CONTROL_LEN) {
            return Err(WireError::Protocol("invalid control frame".into()));
        }
        if let Some(max) = self.cfg.max_frame_size
            && payload_len > max
        {
            return Err(WireError::Capacity(format!(
                "frame size {payload_len} exceeds limit {max}"
            )));
        }
        self.buf.advance(header_len);
        if !self.fill_at_least(payload_len).await? {
            return Err(WireError::Protocol("unexpected EOF in payload".into()));
        }
        let payload = self.buf.split_to(payload_len).to_vec();
        Ok(Some((fin, opcode, payload)))
    }

    async fn read_payload_len(
        &mut self,
        len7: u8,
    ) -> std::result::Result<(usize, usize), WireError> {
        match len7 {
            0..=125 => Ok((2, len7 as usize)),
            126 => {
                if !self.fill_at_least(4).await? {
                    return Err(WireError::Protocol("unexpected EOF in length".into()));
                }
                let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                if len < 126 {
                    return Err(WireError::Protocol("non-minimal 16-bit length".into()));
                }
                Ok((4, len))
            }
            127 => {
                if !self.fill_at_least(10).await? {
                    return Err(WireError::Protocol("unexpected EOF in length".into()));
                }
                let raw = u64::from_be_bytes([
                    self.buf[2],
                    self.buf[3],
                    self.buf[4],
                    self.buf[5],
                    self.buf[6],
                    self.buf[7],
                    self.buf[8],
                    self.buf[9],
                ]);
                if (raw & (1u64 << 63)) != 0 {
                    return Err(WireError::Protocol("64-bit length has MSB set".into()));
                }
                if raw < 65536 {
                    return Err(WireError::Protocol("non-minimal 64-bit length".into()));
                }
                let len = usize::try_from(raw)
                    .ok()
                    .ok_or_else(|| WireError::Capacity("frame length overflows usize".into()))?;
                Ok((10, len))
            }
            _ => unreachable!(),
        }
    }

    fn handle_frame(
        &mut self,
        fin: bool,
        opcode: u8,
        payload: Vec<u8>,
    ) -> std::result::Result<Option<Message>, WireError> {
        match opcode {
            OP_PING => {
                self.writer.queue_pong(&payload)?;
                Ok(Some(Message::Ping(payload)))
            }
            OP_PONG => Ok(Some(Message::Pong(payload))),
            OP_CLOSE => {
                self.closed = true;
                let parsed = parse_close(&payload)?;
                self.writer.queue_close_if_unsent(&payload)?;
                Ok(Some(Message::Close(parsed)))
            }
            OP_TEXT | OP_BINARY => {
                if self.frag_opcode.is_some() {
                    return Err(WireError::Protocol(
                        "new data frame during fragmentation".into(),
                    ));
                }
                self.check_message_len(payload.len())?;
                if fin {
                    finish_data(opcode, payload).map(Some)
                } else {
                    self.frag_opcode = Some(opcode);
                    self.frag_buf = payload;
                    Ok(None)
                }
            }
            OP_CONT => {
                let Some(op) = self.frag_opcode else {
                    return Err(WireError::Protocol("unexpected continuation frame".into()));
                };
                self.check_message_len(self.frag_buf.len() + payload.len())?;
                self.frag_buf.extend_from_slice(&payload);
                if fin {
                    self.frag_opcode = None;
                    let data = std::mem::take(&mut self.frag_buf);
                    finish_data(op, data).map(Some)
                } else {
                    Ok(None)
                }
            }
            _ => Err(WireError::Protocol(format!("unknown opcode {opcode}"))),
        }
    }

    fn check_message_len(&self, len: usize) -> std::result::Result<(), WireError> {
        if let Some(max) = self.cfg.max_message_size
            && len > max
        {
            return Err(WireError::Capacity(format!(
                "message size {len} exceeds limit {max}"
            )));
        }
        Ok(())
    }

    async fn fill_at_least(&mut self, want: usize) -> std::result::Result<bool, WireError> {
        while self.buf.len() < want {
            let chunk = self.cfg.read_buffer_size.max(4096);
            self.buf.reserve(chunk);
            let n = std::future::poll_fn(|cx| {
                if let Err(err) = self.writer.poll_flush_reply(cx) {
                    return Poll::Ready(Err(err));
                }
                match tokio_util::io::poll_read_buf(Pin::new(&mut self.io), cx, &mut self.buf) {
                    Poll::Ready(Ok(n)) => Poll::Ready(Ok(n)),
                    Poll::Ready(Err(e)) => Poll::Ready(Err(WireError::Io(e))),
                    Poll::Pending => Poll::Pending,
                }
            })
            .await?;
            if n == 0 {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

fn finish_data(opcode: u8, data: Vec<u8>) -> std::result::Result<Message, WireError> {
    if opcode == OP_TEXT {
        let text = String::from_utf8(data).ok().ok_or(WireError::Utf8)?;
        Ok(Message::Text(text))
    } else {
        Ok(Message::Binary(data))
    }
}

fn parse_close(payload: &[u8]) -> std::result::Result<Option<(u16, String)>, WireError> {
    if payload.is_empty() {
        return Ok(None);
    }
    if payload.len() == 1 {
        return Err(WireError::Protocol("1-byte close payload".into()));
    }
    let code = u16::from_be_bytes([payload[0], payload[1]]);
    if !validate_close_code(code) {
        return Err(WireError::Protocol(format!("invalid close code {code}")));
    }
    let reason = std::str::from_utf8(&payload[2..])
        .ok()
        .ok_or(WireError::Utf8)?
        .to_owned();
    Ok(Some((code, reason)))
}

pub(super) struct WsConn<S> {
    reader: WsReader<S>,
    writer: WsWriter<S>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> WsConn<S> {
    pub(super) fn new(io: S, leftover: Vec<u8>, cfg: WireConfig) -> Self {
        let (rh, wh) = tokio::io::split(io);
        let writer = WsWriter {
            state: Arc::new(Mutex::new(WriteState {
                io: wh,
                buf: BytesMut::with_capacity(cfg.write_buffer_size.min(64 * 1024)),
                cfg,
                close_sent: false,
                shutdown_started: false,
                reply_pending: false,
                sink_waker: None,
                reply_waker: None,
            })),
        };
        let mut buf =
            BytesMut::with_capacity(cfg.read_buffer_size.min(64 * 1024).max(leftover.len()));
        buf.extend_from_slice(&leftover);
        Self {
            reader: WsReader {
                io: rh,
                buf,
                cfg,
                writer: writer.clone(),
                frag_opcode: None,
                frag_buf: Vec::new(),
                closed: false,
            },
            writer,
        }
    }

    pub(super) async fn send(&mut self, msg: Message) -> Result<()> {
        self.writer.send(msg).await
    }

    pub(super) async fn recv(&mut self) -> Result<Option<Message>> {
        self.reader.recv().await
    }

    pub(super) async fn close(&mut self) -> Result<()> {
        self.writer.close().await
    }

    pub(super) fn split(self) -> (WsWriter<S>, WsReader<S>) {
        (self.writer, self.reader)
    }
}

#[cfg(test)]
mod tests;
