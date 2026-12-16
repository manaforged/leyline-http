use std::io;
use std::pin::Pin;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};

use bytes::Bytes;
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

use crate::h2::H2Error;
use crate::h2::connection::PseudoHeaders;
use crate::h2::error::ErrorCode;
use crate::util::lock;
use crate::wire::HeaderPair;

use super::driver::{DriverCommand, Head, ResponseSink, STREAM_REQ_BODY_CAPACITY};
use super::handle::{H2Client, Slot};

const READER_SLOT: usize = 0;
const SHUTDOWN_SLOT: usize = 1;

struct RecvFanout {
    wakers: Mutex<[Option<Waker>; 2]>,
}

impl RecvFanout {
    fn new() -> (Arc<Self>, Waker) {
        let fanout = Arc::new(Self {
            wakers: Mutex::new([None, None]),
        });
        let waker = Waker::from(Arc::clone(&fanout));
        (fanout, waker)
    }

    fn register(&self, slot: usize, waker: &Waker) {
        let mut guard = lock(&self.wakers);
        if !guard[slot]
            .as_ref()
            .is_some_and(|existing| existing.will_wake(waker))
        {
            guard[slot] = Some(waker.clone());
        }
    }

    fn clear(&self, slot: usize) {
        lock(&self.wakers)[slot] = None;
    }

    fn wake_slot(&self, slot: usize) {
        let waker = lock(&self.wakers)[slot].take();
        if let Some(w) = waker {
            w.wake();
        }
    }
}

impl Wake for RecvFanout {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let [w0, w1] = {
            let mut guard = lock(&self.wakers);
            [guard[0].take(), guard[1].take()]
        };
        if let Some(w) = w0 {
            w.wake();
        }
        if let Some(w) = w1 {
            w.wake();
        }
    }
}

pub struct H2ConnectStream {
    pub(super) status: u16,
    pub(super) response_headers: Vec<(String, String)>,
    pub(super) write_tx: Option<PollSender<io::Result<Bytes>>>,
    pub(super) read_rx: mpsc::Receiver<io::Result<Bytes>>,
    pub(super) read_leftover: Bytes,
    pub(super) read_eof: bool,
    read_err: Option<(io::ErrorKind, String)>,
    pub(super) shutdown_state: ShutdownState,
    recv_fanout: Arc<RecvFanout>,
    recv_waker: Waker,
}

pub(super) enum ShutdownState {
    Open,
    Draining,
}

impl std::fmt::Debug for H2ConnectStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("H2ConnectStream")
            .field("status", &self.status)
            .field("response_headers_len", &self.response_headers.len())
            .field("write_open", &self.write_tx.is_some())
            .field("read_eof", &self.read_eof)
            .finish()
    }
}

impl H2ConnectStream {
    pub fn status(&self) -> u16 {
        self.status
    }

    pub fn response_headers(&self) -> &[(String, String)] {
        &self.response_headers
    }

    fn record_read_err(&mut self, err: &io::Error) {
        self.read_err = Some((err.kind(), err.to_string()));
        self.read_eof = true;
    }

    fn read_err_clone(&self) -> Option<io::Error> {
        self.read_err
            .as_ref()
            .map(|(kind, msg)| io::Error::new(*kind, msg.clone()))
    }

    fn poll_read_rx(&mut self, slot: usize, cx: &Context<'_>) -> Poll<Option<io::Result<Bytes>>> {
        self.recv_fanout.register(slot, cx.waker());
        let mut fanout_cx = Context::from_waker(&self.recv_waker);
        let res = self.read_rx.poll_recv(&mut fanout_cx);
        if res.is_ready() {
            self.recv_fanout.clear(slot);
        }
        res
    }

    #[cfg(test)]
    pub(crate) fn for_test(write_cap: usize, read_cap: usize) -> TestConnectStream {
        let (write_tx, write_rx) = mpsc::channel::<io::Result<Bytes>>(write_cap);
        let (read_tx, read_rx) = mpsc::channel::<io::Result<Bytes>>(read_cap);
        let (recv_fanout, recv_waker) = RecvFanout::new();
        let stream = Self {
            shutdown_state: ShutdownState::Open,
            status: 200,
            response_headers: Vec::new(),
            write_tx: Some(PollSender::new(write_tx.clone())),
            read_rx,
            read_leftover: Bytes::new(),
            read_eof: false,
            read_err: None,
            recv_fanout,
            recv_waker,
        };
        TestConnectStream {
            stream,
            write_tx,
            write_rx,
            read_tx,
        }
    }
}

#[cfg(test)]
pub(crate) struct TestConnectStream {
    pub(crate) stream: H2ConnectStream,
    pub(crate) write_tx: mpsc::Sender<io::Result<Bytes>>,
    pub(crate) write_rx: mpsc::Receiver<io::Result<Bytes>>,
    pub(crate) read_tx: mpsc::Sender<io::Result<Bytes>>,
}

impl tokio::io::AsyncRead for H2ConnectStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if !self.read_leftover.is_empty() {
            let take = self.read_leftover.len().min(buf.remaining());
            let chunk = self.read_leftover.slice(0..take);
            buf.put_slice(&chunk);
            self.read_leftover = self.read_leftover.slice(take..);
            return Poll::Ready(Ok(()));
        }
        if let Some(err) = self.read_err_clone() {
            self.recv_fanout.wake_slot(SHUTDOWN_SLOT);
            return Poll::Ready(Err(err));
        }
        if self.read_eof {
            self.recv_fanout.wake_slot(SHUTDOWN_SLOT);
            return Poll::Ready(Ok(()));
        }
        match self.poll_read_rx(READER_SLOT, cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                self.recv_fanout.wake_slot(SHUTDOWN_SLOT);
                if bytes.is_empty() {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                let take = bytes.len().min(buf.remaining());
                buf.put_slice(&bytes[..take]);
                if take < bytes.len() {
                    self.read_leftover = bytes.slice(take..);
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Some(Err(e))) => {
                self.record_read_err(&e);
                self.recv_fanout.wake_slot(SHUTDOWN_SLOT);
                Poll::Ready(Err(e))
            }
            Poll::Ready(None) => {
                self.read_eof = true;
                self.recv_fanout.wake_slot(SHUTDOWN_SLOT);
                Poll::Ready(Ok(()))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl tokio::io::AsyncWrite for H2ConnectStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        use std::task::Poll;
        let this = self.get_mut();
        let tx = match this.write_tx.as_mut() {
            Some(t) => t,
            None => {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    "H2ConnectStream write half closed",
                )));
            }
        };
        match tx.poll_reserve(cx) {
            Poll::Ready(Ok(())) => {
                let n = buf.len();
                if tx.send_item(Ok(Bytes::copy_from_slice(buf))).is_err() {
                    return Poll::Ready(Err(io::Error::new(
                        io::ErrorKind::BrokenPipe,
                        "H2 driver dropped the CONNECT stream",
                    )));
                }
                Poll::Ready(Ok(n))
            }
            Poll::Ready(Err(_closed)) => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "H2 driver dropped the CONNECT stream",
            ))),
            Poll::Pending => Poll::Pending,
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        if matches!(self.shutdown_state, ShutdownState::Open) {
            self.write_tx = None;
            self.shutdown_state = ShutdownState::Draining;
        }

        if let Some(err) = self.read_err_clone() {
            self.recv_fanout.clear(SHUTDOWN_SLOT);
            self.recv_fanout.wake_slot(READER_SLOT);
            return Poll::Ready(Err(err));
        }
        if self.read_eof {
            self.recv_fanout.clear(SHUTDOWN_SLOT);
            self.recv_fanout.wake_slot(READER_SLOT);
            return Poll::Ready(Ok(()));
        }

        for _ in 0..H2_CONNECT_SHUTDOWN_DRAIN_BUDGET {
            match self.poll_read_rx(SHUTDOWN_SLOT, cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    if self.read_leftover.len() >= H2_CONNECT_LEFTOVER_CAP {
                        self.read_eof = true;
                        self.recv_fanout.wake_slot(READER_SLOT);
                        return Poll::Ready(Err(io::Error::other(
                            "H2ConnectStream shutdown drain exceeded \
                             H2_CONNECT_LEFTOVER_CAP; peer streamed past \
                             shutdown faster than the caller drained",
                        )));
                    }
                    if self.read_leftover.is_empty() {
                        self.read_leftover = bytes;
                    } else {
                        let mut buf =
                            bytes::BytesMut::with_capacity(self.read_leftover.len() + bytes.len());
                        buf.extend_from_slice(&self.read_leftover);
                        buf.extend_from_slice(&bytes);
                        self.read_leftover = buf.freeze();
                    }
                    self.recv_fanout.wake_slot(READER_SLOT);
                }
                Poll::Ready(Some(Err(e))) => {
                    self.record_read_err(&e);
                    self.recv_fanout.wake_slot(READER_SLOT);
                    return Poll::Ready(Err(e));
                }
                Poll::Ready(None) => {
                    self.read_eof = true;
                    self.recv_fanout.wake_slot(READER_SLOT);
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => return Poll::Pending,
            }
        }
        cx.waker().wake_by_ref();
        Poll::Pending
    }
}

const H2_CONNECT_LEFTOVER_CAP: usize = 1 << 20;
const H2_CONNECT_SHUTDOWN_DRAIN_BUDGET: usize = 64;

impl Drop for H2ConnectStream {
    fn drop(&mut self) {
        self.write_tx = None;
    }
}

impl H2Client {
    /// Opens an RFC 8441 stream once the peer's SETTINGS allow one, or returns `H2Error::NoExtendedConnect`.
    pub async fn open_extended_connect(
        &self,
        pseudo: PseudoHeaders,
        headers: Vec<HeaderPair>,
        slot: Option<Slot>,
    ) -> Result<H2ConnectStream, H2Error> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(H2Error::NotSent);
        }
        if !pseudo.method_is(&http::Method::CONNECT) || pseudo.protocol.is_none() {
            return Err(H2Error::Connection {
                code: ErrorCode::ProtocolError,
                reason: "extended CONNECT requires :method=CONNECT and :protocol".into(),
            });
        }

        let (write_tx, write_rx) = mpsc::channel::<io::Result<Bytes>>(STREAM_REQ_BODY_CAPACITY);
        let (headers_tx, headers_rx) = super::slot::response_slot();
        let (sink, body_rx) = ResponseSink::streaming(headers_tx);

        let cmd = DriverCommand::OpenConnect(Box::new(super::driver::OpenConnect {
            head: Box::new(Head::new(pseudo, headers)),
            write_rx,
            sink,
            slot,
        }));
        self.shared.tx.send(cmd).await.map_err(|e| {
            tracing::debug!(error = %e, "h2 driver command channel closed");
            H2Error::NotSent
        })?;

        let resp = headers_rx.await?;

        let (recv_fanout, recv_waker) = RecvFanout::new();
        Ok(H2ConnectStream {
            shutdown_state: ShutdownState::Open,
            status: resp.status.as_u16(),
            response_headers: crate::wire::string_pairs(resp.headers.map()),
            write_tx: Some(PollSender::new(write_tx)),
            read_rx: body_rx,
            read_leftover: Bytes::new(),
            read_eof: false,
            read_err: None,
            recv_fanout,
            recv_waker,
        })
    }
}

#[cfg(test)]
mod connect_stream_tests;
