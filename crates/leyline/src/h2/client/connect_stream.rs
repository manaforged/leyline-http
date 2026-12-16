use std::io;
use std::pin::Pin;
use std::sync::atomic::Ordering;

use bytes::Bytes;
use tokio::sync::mpsc;
use tokio_util::sync::PollSender;

use crate::h2::H2Error;
use crate::h2::connection::PseudoHeaders;
use crate::h2::error::ErrorCode;
use crate::wire::HeaderPair;

use super::driver::{DriverCommand, Head, ResponseSink, STREAM_REQ_BODY_CAPACITY};
use super::handle::{H2Client, Slot};

pub struct H2ConnectStream {
    pub(super) status: u16,
    pub(super) response_headers: Vec<(String, String)>,
    pub(super) write_tx: Option<PollSender<io::Result<Bytes>>>,
    pub(super) read_rx: mpsc::Receiver<io::Result<Bytes>>,
    pub(super) read_leftover: Bytes,
    pub(super) read_eof: bool,
    pub(super) shutdown_state: ShutdownState,
    pub(super) read_waker: Option<std::task::Waker>,
    pub(super) shutdown_waker: Option<std::task::Waker>,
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

    fn wake_shutdown(&mut self) {
        if let Some(w) = self.shutdown_waker.take() {
            w.wake();
        }
    }

    fn wake_reader(&mut self) {
        if let Some(w) = self.read_waker.take() {
            w.wake();
        }
    }

    #[cfg(test)]
    pub(crate) fn for_test(write_cap: usize, read_cap: usize) -> TestConnectStream {
        let (write_tx, write_rx) = mpsc::channel::<io::Result<Bytes>>(write_cap);
        let (read_tx, read_rx) = mpsc::channel::<io::Result<Bytes>>(read_cap);
        let stream = Self {
            shutdown_state: ShutdownState::Open,
            status: 200,
            response_headers: Vec::new(),
            write_tx: Some(PollSender::new(write_tx.clone())),
            read_rx,
            read_leftover: Bytes::new(),
            read_eof: false,
            read_waker: None,
            shutdown_waker: None,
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
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        use std::task::Poll;
        if !self.read_leftover.is_empty() {
            let take = self.read_leftover.len().min(buf.remaining());
            let chunk = self.read_leftover.slice(0..take);
            buf.put_slice(&chunk);
            self.read_leftover = self.read_leftover.slice(take..);
            return Poll::Ready(Ok(()));
        }
        if self.read_eof {
            self.wake_shutdown();
            return Poll::Ready(Ok(()));
        }
        match self.read_rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(bytes))) => {
                self.read_waker = None;
                self.wake_shutdown();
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
                self.read_waker = None;
                self.wake_shutdown();
                Poll::Ready(Err(e))
            }
            Poll::Ready(None) => {
                self.read_eof = true;
                self.read_waker = None;
                self.wake_shutdown();
                Poll::Ready(Ok(()))
            }
            Poll::Pending => {
                self.read_waker = Some(cx.waker().clone());
                Poll::Pending
            }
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

        if self.read_eof {
            self.shutdown_waker = None;
            self.wake_reader();
            return Poll::Ready(Ok(()));
        }

        for _ in 0..H2_CONNECT_SHUTDOWN_DRAIN_BUDGET {
            match self.read_rx.poll_recv(cx) {
                Poll::Ready(Some(Ok(bytes))) => {
                    if bytes.is_empty() {
                        continue;
                    }
                    if self.read_leftover.len() >= H2_CONNECT_LEFTOVER_CAP {
                        self.read_eof = true;
                        self.shutdown_waker = None;
                        self.wake_reader();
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
                    self.wake_reader();
                }
                Poll::Ready(Some(Err(e))) => {
                    self.shutdown_waker = None;
                    self.wake_reader();
                    return Poll::Ready(Err(e));
                }
                Poll::Ready(None) => {
                    self.read_eof = true;
                    self.shutdown_waker = None;
                    self.wake_reader();
                    return Poll::Ready(Ok(()));
                }
                Poll::Pending => {
                    self.shutdown_waker = Some(cx.waker().clone());
                    return Poll::Pending;
                }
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

        Ok(H2ConnectStream {
            shutdown_state: ShutdownState::Open,
            status: resp.status.as_u16(),
            response_headers: crate::wire::string_pairs(resp.headers.map()),
            write_tx: Some(PollSender::new(write_tx)),
            read_rx: body_rx,
            read_leftover: Bytes::new(),
            read_eof: false,
            read_waker: None,
            shutdown_waker: None,
        })
    }
}

#[cfg(test)]
mod connect_stream_tests;
