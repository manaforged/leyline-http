use std::io;
use std::ops::Range;
use std::pin::Pin;
use std::task::{Context, Poll};

use leyline_bssl::error::ErrorStack;
use leyline_bssl::records::{
    next_handshake_frame, parse_post_handshake, PostHandshake, PostHandshakeMessage, Records,
    ALERT, APPLICATION_DATA, CLOSE_NOTIFY, HANDSHAKE, HEADER_LEN, MAX_BODY, MAX_PLAINTEXT, TAG_LEN,
    USER_CANCELED,
};
use leyline_bssl::ssl::Ssl;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

const INBOUND: usize = HEADER_LEN + MAX_BODY;
const INBOUND_START: usize = INBOUND;
const INBOUND_MAX: usize = 256 * 1024;
const RECORDS_PER_WRITE: usize = 4;

/// A TLS 1.3 connection whose records leyline seals and opens after the handshake.
pub struct RecordStream<S> {
    stream: S,
    ssl: Ssl,
    records: Records,
    inbound: Box<[u8]>,
    start: usize,
    end: usize,
    plain: Range<usize>,
    handshake: Vec<u8>,
    outbound: Vec<u8>,
    sent: usize,
    eof: bool,
    failed: bool,
    closing: bool,
    grow_inbound: bool,
}

impl<S> std::fmt::Debug for RecordStream<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RecordStream")
            .field("records", &self.records)
            .finish_non_exhaustive()
    }
}

/// A TLS 1.3 record-layer failure or fatal alert received after the handshake.
#[derive(Debug, Clone)]
pub struct RecordError(pub(crate) String);

impl RecordError {
    /// Creates a record-layer TLS error with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for RecordError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RecordError {}

pub(crate) fn invalid(error: ErrorStack) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, RecordError(error.to_string()))
}

pub(crate) fn protocol(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, RecordError(message.into()))
}

pub(crate) fn failed_error() -> io::Error {
    protocol("TLS connection failed after fatal error")
}

impl<S> RecordStream<S> {
    pub(crate) fn new(stream: S, ssl: Ssl, records: Records, unread: &[u8]) -> Self {
        let mut inbound = vec![0; INBOUND_START.max(unread.len())].into_boxed_slice();
        inbound[..unread.len()].copy_from_slice(unread);
        Self {
            stream,
            ssl,
            records,
            inbound,
            start: 0,
            end: unread.len(),
            plain: 0..0,
            handshake: Vec::new(),
            outbound: Vec::new(),
            sent: 0,
            eof: false,
            failed: false,
            closing: false,
            grow_inbound: false,
        }
    }

    fn fail(&mut self, err: io::Error) -> io::Error {
        self.failed = true;
        err
    }

    /// Returns the SSL whose handshake these records follow.
    #[must_use]
    pub fn ssl(&self) -> &Ssl {
        &self.ssl
    }

    /// Returns the underlying stream.
    #[must_use]
    pub fn get_ref(&self) -> &S {
        &self.stream
    }

    /// Moves the record state onto the stream `f` makes from the current one.
    pub fn try_map_io<T, E>(self, f: impl FnOnce(S) -> Result<T, E>) -> Result<RecordStream<T>, E> {
        Ok(RecordStream {
            stream: f(self.stream)?,
            ssl: self.ssl,
            records: self.records,
            inbound: self.inbound,
            start: self.start,
            end: self.end,
            plain: self.plain,
            handshake: self.handshake,
            outbound: self.outbound,
            sent: self.sent,
            eof: self.eof,
            failed: self.failed,
            closing: self.closing,
            grow_inbound: self.grow_inbound,
        })
    }

    fn next_record_into(&mut self, buf: &mut ReadBuf<'_>) -> io::Result<bool> {
        let buffered = &self.inbound[self.start..self.end];
        if buffered.len() < HEADER_LEN {
            return Ok(false);
        }
        if buffered[0] != APPLICATION_DATA {
            return Err(self.fail(protocol(
                "TLS 1.3 record has an outer type other than application data",
            )));
        }
        let body = usize::from(u16::from_be_bytes([buffered[3], buffered[4]]));
        if body > MAX_BODY {
            return Err(self.fail(protocol("TLS record exceeds the maximum length")));
        }
        let end = self.start + HEADER_LEN + body;
        if end > self.end {
            return Ok(false);
        }
        if body > TAG_LEN && buf.remaining() >= body - TAG_LEN {
            let record = &self.inbound[self.start..end];
            // SAFETY: `open_into` only writes initialized bytes into `unfilled_mut` and never de-initializes it.
            let (kind, plain_len) = {
                let out = unsafe { buf.unfilled_mut() };
                match self.records.open_into(record, out) {
                    Ok(pair) => pair,
                    Err(err) => return Err(self.fail(invalid(err))),
                }
            };
            self.start = end;
            if kind == APPLICATION_DATA {
                if !self.handshake.is_empty() {
                    return Err(self.fail(protocol(
                        "TLS application data interleaved with fragmented handshake",
                    )));
                }
                // SAFETY: `open_into` initialized the first `plain_len` bytes of `buf.unfilled_mut()`.
                unsafe {
                    buf.assume_init(plain_len);
                }
                buf.advance(plain_len);
                return Ok(true);
            }
            // SAFETY: `open_into` initialized the first `plain_len` bytes of `buf.unfilled_mut()`.
            let payload = unsafe {
                let out = buf.unfilled_mut();
                std::slice::from_raw_parts(out.as_ptr().cast::<u8>(), plain_len)
            };
            if let Err(err) = self.handle_control_record(kind, payload) {
                return Err(self.fail(err));
            }
            return Ok(true);
        }
        let record = &mut self.inbound[self.start..end];
        let (kind, range) = match self.records.open(record) {
            Ok(pair) => pair,
            Err(err) => return Err(self.fail(invalid(err))),
        };
        let plain = self.start + range.start..self.start + range.end;
        self.start = end;
        if kind == APPLICATION_DATA {
            if !self.handshake.is_empty() {
                return Err(self.fail(protocol(
                    "TLS application data interleaved with fragmented handshake",
                )));
            }
            self.plain = plain;
        } else {
            let mut copy = Vec::with_capacity(plain.len());
            copy.extend_from_slice(&self.inbound[plain]);
            if let Err(err) = self.handle_control_record(kind, &copy) {
                return Err(self.fail(err));
            }
        }
        Ok(true)
    }

    fn handle_control_record(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        match kind {
            HANDSHAKE => {
                self.handshake.extend_from_slice(payload);
                self.post_handshake()?;
            }
            ALERT => {
                if !self.handshake.is_empty() {
                    return Err(protocol("TLS alert interleaved with fragmented handshake"));
                }
                match payload {
                    [_, 0] => self.eof = true,
                    [_, USER_CANCELED] => {}
                    [_, code] => {
                        return Err(protocol(format!("TLS peer sent fatal alert {code}")));
                    }
                    _ => return Err(protocol("TLS alert record has the wrong length")),
                }
            }
            _ => return Err(protocol("TLS record has an unknown content type")),
        }
        Ok(())
    }

    fn post_handshake(&mut self) -> io::Result<()> {
        while let Some(message) = next_handshake_frame(&mut self.handshake).map_err(protocol)? {
            let is_key_update = matches!(
                parse_post_handshake(&message),
                Ok(PostHandshakeMessage::KeyUpdate { .. })
            );
            if is_key_update && !self.handshake.is_empty() {
                return Err(protocol("TLS KeyUpdate must end at a record boundary"));
            }
            if self
                .records
                .post_handshake(&mut self.ssl, &message)
                .map_err(invalid)?
                == PostHandshake::UpdateRequested
            {
                self.records
                    .update_write(&mut self.outbound)
                    .map_err(invalid)?;
            }
        }
        Ok(())
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> RecordStream<S> {
    fn poll_send(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.sent < self.outbound.len() {
            let n = std::task::ready!(
                Pin::new(&mut self.stream).poll_write(cx, &self.outbound[self.sent..])
            )?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.sent += n;
        }
        self.outbound.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }

    fn poll_fill(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<usize>> {
        if self.start > 0 {
            self.inbound.copy_within(self.start..self.end, 0);
            self.end -= self.start;
            self.start = 0;
        }
        if self.end == self.inbound.len() || self.grow_inbound {
            self.grow_inbound = false;
            let next = if self.end == self.inbound.len() {
                INBOUND.max(2 * self.inbound.len())
            } else {
                (2 * self.inbound.len()).clamp(INBOUND, INBOUND_MAX)
            };
            if next > self.inbound.len() {
                let mut grown = vec![0; next].into_boxed_slice();
                grown[..self.end].copy_from_slice(&self.inbound[..self.end]);
                self.inbound = grown;
            }
        }
        let avail = self.inbound.len() - self.end;
        let mut buf = ReadBuf::new(&mut self.inbound[self.end..]);
        std::task::ready!(Pin::new(&mut self.stream).poll_read(cx, &mut buf))?;
        let n = buf.filled().len();
        self.end += n;
        if n == avail && self.inbound.len() < INBOUND_MAX {
            self.grow_inbound = true;
        }
        Poll::Ready(Ok(n))
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncRead for RecordStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        if !this.outbound.is_empty() {
            if let Poll::Ready(result) = this.poll_send(cx) {
                result?;
            }
        }
        let before = buf.filled().len();
        loop {
            if !this.plain.is_empty() {
                let n = this.plain.len().min(buf.remaining());
                buf.put_slice(&this.inbound[this.plain.start..this.plain.start + n]);
                this.plain.start += n;
                if buf.remaining() == 0 {
                    return Poll::Ready(Ok(()));
                }
                continue;
            }
            if this.eof {
                return Poll::Ready(Ok(()));
            }
            if this.next_record_into(buf)? {
                if !this.outbound.is_empty() {
                    if let Poll::Ready(result) = this.poll_send(cx) {
                        result?;
                    }
                }
                if buf.remaining() == 0 {
                    return Poll::Ready(Ok(()));
                }
                continue;
            }
            if buf.filled().len() > before {
                return Poll::Ready(Ok(()));
            }
            match this.poll_fill(cx)? {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(0) if this.start == this.end => {
                    this.failed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        leyline_bssl::records::UNCLEAN_EOF_MESSAGE,
                    )));
                }
                Poll::Ready(0) => {
                    this.failed = true;
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "TLS connection closed inside a record",
                    )));
                }
                Poll::Ready(_) => {}
            }
        }
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin> AsyncWrite for RecordStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        if this.poll_send(cx)?.is_pending() {
            return Poll::Pending;
        }
        let take = buf.len().min(MAX_PLAINTEXT * RECORDS_PER_WRITE);
        for chunk in buf[..take].chunks(MAX_PLAINTEXT) {
            this.records
                .seal(APPLICATION_DATA, chunk, &mut this.outbound)
                .map_err(invalid)?;
        }
        if let Poll::Ready(result) = this.poll_send(cx) {
            result?;
        }
        Poll::Ready(Ok(take))
    }

    fn is_write_vectored(&self) -> bool {
        true
    }

    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.failed {
            return Poll::Ready(Err(failed_error()));
        }
        if this.poll_send(cx)?.is_pending() {
            return Poll::Pending;
        }
        let budget = MAX_PLAINTEXT * RECORDS_PER_WRITE;
        let mut written = 0;
        let mut scratch = Vec::new();
        for slice in bufs {
            if written >= budget {
                break;
            }
            let bytes = &**slice;
            if bytes.is_empty() {
                continue;
            }
            let take = bytes.len().min(budget - written);
            let mut rest = &bytes[..take];
            if !scratch.is_empty() {
                let fill = (MAX_PLAINTEXT - scratch.len()).min(rest.len());
                scratch.extend_from_slice(&rest[..fill]);
                rest = &rest[fill..];
                if scratch.len() == MAX_PLAINTEXT {
                    this.records
                        .seal(APPLICATION_DATA, &scratch, &mut this.outbound)
                        .map_err(invalid)?;
                    scratch.clear();
                }
            }
            while rest.len() >= MAX_PLAINTEXT {
                let (chunk, tail) = rest.split_at(MAX_PLAINTEXT);
                this.records
                    .seal(APPLICATION_DATA, chunk, &mut this.outbound)
                    .map_err(invalid)?;
                rest = tail;
            }
            if !rest.is_empty() {
                if scratch.is_empty() && bufs.len() == 1 {
                    this.records
                        .seal(APPLICATION_DATA, rest, &mut this.outbound)
                        .map_err(invalid)?;
                } else {
                    scratch.extend_from_slice(rest);
                }
            }
            written += take;
        }
        if !scratch.is_empty() {
            this.records
                .seal(APPLICATION_DATA, &scratch, &mut this.outbound)
                .map_err(invalid)?;
        }
        if let Poll::Ready(result) = this.poll_send(cx) {
            result?;
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        std::task::ready!(this.poll_send(cx))?;
        Pin::new(&mut this.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.closing && !this.failed {
            this.closing = true;
            this.records
                .seal(ALERT, &CLOSE_NOTIFY, &mut this.outbound)
                .map_err(invalid)?;
        }
        if !this.failed {
            std::task::ready!(this.poll_send(cx))?;
        }
        Pin::new(&mut this.stream).poll_shutdown(cx)
    }
}
