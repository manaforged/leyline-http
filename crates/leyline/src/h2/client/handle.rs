use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use tokio::sync::{mpsc, oneshot};

use crate::h2::error::ErrorCode;

use crate::h2::H2Error;

use super::driver::{CommandTx, DriverCommand, Head, ResponseSink};
use crate::wire::Body;
use crate::wire::ResponseMode;
use crate::wire::TransportResponse;

#[derive(Clone)]
pub struct H2Client {
    pub(super) shared: Arc<Shared>,
}

#[derive(Clone)]
pub(crate) struct WeakH2Client {
    shared: std::sync::Weak<Shared>,
}

impl WeakH2Client {
    pub(crate) fn upgrade(&self) -> Option<H2Client> {
        self.shared.upgrade().map(|shared| H2Client { shared })
    }
}

const _: () = assert!(
    size_of::<H2Client>() == size_of::<usize>(),
    "the pool clones H2Client for every request; keep it one shared pointer"
);

pub(super) struct Shared {
    pub(super) tx: CommandTx,
    pub(super) ping_tx: mpsc::Sender<super::driver::Ping>,
    pub(super) closed: Arc<AtomicBool>,
    pub(super) unanswered_timeout: Arc<AtomicBool>,
    pub(super) streams: Arc<Streams>,
}

impl H2Client {
    /// Returns whether both handles drive the same connection.
    pub(crate) fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    pub(crate) fn downgrade(&self) -> WeakH2Client {
        WeakH2Client {
            shared: Arc::downgrade(&self.shared),
        }
    }

    /// Returns the streams open or reserved on this connection.
    pub fn load(&self) -> usize {
        self.shared.streams.open.load(Ordering::Relaxed)
            + self.shared.streams.reserved.load(Ordering::Relaxed)
    }

    /// Reserves a stream slot while the connection is under its capacity.
    pub fn reserve(&self) -> Option<Slot> {
        let capacity = self.shared.streams.capacity.load(Ordering::Relaxed);
        let open = self.shared.streams.open.load(Ordering::Relaxed);
        self.shared
            .streams
            .reserved
            .fetch_update(Ordering::AcqRel, Ordering::Relaxed, |reserved| {
                (open + reserved < capacity).then_some(reserved + 1)
            })
            .ok()
            .map(|_| Slot(Arc::clone(&self.shared.streams)))
    }

    pub fn open_streams(&self) -> usize {
        self.shared.streams.open.load(Ordering::Relaxed)
    }

    pub(crate) fn last_idle(&self) -> std::time::Instant {
        self.shared.streams.last_idle.get()
    }

    #[cfg(feature = "bench-internals")]
    pub fn send_shared(
        &self,
        head: Arc<Head>,
        body: Body,
        mode: impl Into<ResponseMode>,
    ) -> impl std::future::Future<Output = Result<TransportResponse, H2Error>> {
        self.send_reserved(head, body, mode.into(), None)
    }

    pub(crate) fn try_send_buffered(
        &self,
        head: Arc<Head>,
        body: Body,
        slot: Option<Slot>,
    ) -> std::result::Result<oneshot::Receiver<Result<TransportResponse, H2Error>>, Body> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(body);
        }
        let (response_tx, response_rx) = oneshot::channel::<Result<TransportResponse, H2Error>>();
        let cmd = DriverCommand::SendRequest {
            head,
            body,
            sink: ResponseSink::Buffered(response_tx),
            slot,
        };
        match self.shared.tx.try_send(cmd) {
            Ok(()) => Ok(response_rx),
            Err(
                super::driver::CommandSendError::Closed(DriverCommand::SendRequest {
                    body, ..
                })
                | super::driver::CommandSendError::Full(DriverCommand::SendRequest {
                    body, ..
                }),
            ) => Err(body),
            Err(_) => unreachable!("only SendRequest was sent"),
        }
    }

    pub(crate) async fn send_reserved(
        &self,
        head: Arc<Head>,
        body: Body,
        mode: ResponseMode,
        slot: Option<Slot>,
    ) -> Result<TransportResponse, H2Error> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(H2Error::NotSent);
        }

        let (response_tx, response_rx) = oneshot::channel::<Result<TransportResponse, H2Error>>();
        let (sink, stream_body_rx) = match mode {
            ResponseMode::Buffered => (ResponseSink::Buffered(response_tx), None),
            ResponseMode::Streamed => {
                let (sink, receiver) = ResponseSink::streaming(response_tx);
                (sink, Some(receiver))
            }
            ResponseMode::ErrorPrefix(_) => {
                let (sink, receiver) = ResponseSink::adaptive(response_tx, mode);
                (sink, Some(receiver))
            }
        };

        let cmd = DriverCommand::SendRequest {
            head,
            body,
            sink,
            slot,
        };
        match self.shared.tx.try_send(cmd) {
            Ok(()) => {}
            Err(super::driver::CommandSendError::Closed(_)) => {
                tracing::debug!("h2 driver command channel closed");
                return Err(H2Error::NotSent);
            }
            Err(super::driver::CommandSendError::Full(cmd)) => {
                Box::pin(self.shared.tx.send_slow(cmd)).await.map_err(|e| {
                    tracing::debug!(error = %e, "h2 driver command channel closed");
                    H2Error::NotSent
                })?;
            }
        }

        match response_rx.await {
            Ok(Ok(resp)) => Ok(resp.streamed(mode, stream_body_rx)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(H2Error::Connection {
                code: ErrorCode::NoError,
                reason: "driver dropped response sender".into(),
            }),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Acquire)
    }

    /// Sends a PING ahead of later requests and fails the connection if no ACK arrives by `timeout`.
    pub async fn probe(
        &self,
        timeout: std::time::Duration,
    ) -> Result<oneshot::Receiver<()>, H2Error> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(H2Error::Connection {
                code: ErrorCode::NoError,
                reason: "connection closed".into(),
            });
        }
        let (ack_tx, ack_rx) = oneshot::channel();
        let deadline = crate::util::saturating_after(std::time::Instant::now(), timeout);
        self.shared
            .ping_tx
            .send((ack_tx, deadline))
            .await
            .map_err(|e| H2Error::Connection {
                code: ErrorCode::NoError,
                reason: format!("driver task has exited: {e}"),
            })?;
        Ok(ack_rx)
    }

    pub(crate) fn take_unanswered_timeout(&self) -> bool {
        self.shared.unanswered_timeout.swap(false, Ordering::AcqRel)
    }
}

/// A stream slot reserved on an [`H2Client`] until its request opens a stream.
pub struct Slot(Arc<Streams>);

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.reserved.fetch_sub(1, Ordering::AcqRel);
    }
}

pub(crate) const PRE_SETTINGS_STREAM_CAPACITY: usize = 100;
pub(crate) const UNLIMITED_STREAM_CAPACITY: usize = 1000;

pub(crate) struct Streams {
    pub(super) open: AtomicUsize,
    pub(super) reserved: AtomicUsize,
    pub(super) capacity: AtomicUsize,
    pub(super) last_idle: crate::pool::types::Stamp,
}

impl Streams {
    pub(super) fn new(capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            open: AtomicUsize::new(0),
            reserved: AtomicUsize::new(0),
            capacity: AtomicUsize::new(capacity),
            last_idle: crate::pool::types::Stamp::now(),
        })
    }
}
