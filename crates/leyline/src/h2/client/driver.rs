use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use bytes::{Bytes, BytesMut};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

use crate::error::BodyLimit;
use crate::h2::H2Config;
use crate::h2::H2Error;
use crate::h2::codec::{FrameReader, FrameWriter};
use crate::h2::connection::{FloodGuard, PeerSettings};
use crate::h2::error::ErrorCode;
use crate::h2::frame::*;
use crate::h2::hpack;
use crate::h2::stream_state::{StreamState, StreamStateError};
use crate::wire::ResponseMode;

use crate::wire::{ResponseState, TransportBody, TransportResponse, Upload};

mod bootstrap;
mod command;
mod event;
mod lifecycle;
mod output;
mod protocol;
mod recv;
mod send;
mod stream_map;

pub use self::bootstrap::start;
pub(super) use protocol::CommandSendError;
pub use protocol::Head;
#[cfg(feature = "websocket")]
pub(crate) use protocol::OpenConnect;
pub(crate) use protocol::{CommandTx, DriverCommand, RequestHead, checked_window_add};

const COMMAND_CHANNEL_CAPACITY: usize = 1024;

const PING_CHANNEL_CAPACITY: usize = 16;

/// A PING's ACK sender and the time by which the ACK must arrive.
pub(crate) type Ping = (oneshot::Sender<()>, std::time::Instant);

const SWEEP_PERIOD: std::time::Duration = std::time::Duration::from_millis(100);

const FLUSH_PERIOD: std::time::Duration = std::time::Duration::from_millis(1);

pub(super) const STREAM_REQ_BODY_CAPACITY: usize = 32;

struct PendingSend {
    remaining: Bytes,
}

use super::slot::ResponseTx;

pub(crate) struct StreamingSink {
    pub(super) headers_tx: Option<ResponseTx>,
    pub(super) body_tx: mpsc::Sender<io::Result<Bytes>>,
    pub(super) terminal: mpsc::OwnedPermit<io::Result<Bytes>>,
}

pub(crate) struct AdaptiveSink {
    pub(super) tx: ResponseTx,
    pub(super) body_tx: mpsc::Sender<io::Result<Bytes>>,
    pub(super) terminal: mpsc::OwnedPermit<io::Result<Bytes>>,
    pub(super) mode: ResponseMode,
}

pub(crate) enum ResponseSink {
    Buffered(ResponseTx),
    StreamingEx(Box<StreamingSink>),
    Adaptive(Box<AdaptiveSink>),
}

impl ResponseSink {
    pub(super) fn is_cancelled(&self) -> bool {
        match self {
            Self::Buffered(tx) => tx.is_closed(),
            Self::Adaptive(sink) => sink.tx.is_closed(),
            Self::StreamingEx(sink) => {
                sink.headers_tx.as_ref().is_none_or(ResponseTx::is_closed)
                    && sink.body_tx.is_closed()
            }
        }
    }

    pub(super) fn streaming(headers_tx: ResponseTx) -> (Self, mpsc::Receiver<io::Result<Bytes>>) {
        let (sink, body_rx) = Self::adaptive(headers_tx, ResponseMode::Streamed);
        (sink.settle(http::StatusCode::OK), body_rx)
    }

    pub(super) fn adaptive(
        tx: ResponseTx,
        mode: ResponseMode,
    ) -> (Self, mpsc::Receiver<io::Result<Bytes>>) {
        let (body_tx, terminal, body_rx) = crate::wire::body_channel();
        (
            Self::Adaptive(Box::new(AdaptiveSink {
                tx,
                body_tx,
                terminal,
                mode,
            })),
            body_rx,
        )
    }

    pub(super) fn fail(self, err: H2Error) {
        match self {
            Self::Buffered(tx) => {
                tx.send(Err(err));
            }
            Self::Adaptive(sink) => {
                sink.tx.send(Err(err));
            }
            Self::StreamingEx(sink) => match sink.headers_tx {
                Some(tx) => {
                    tx.send(Err(err));
                }
                None => drop(
                    sink.terminal
                        .send(Err(io::Error::other(format!("h2 stream failed: {err}")))),
                ),
            },
        }
    }

    pub(super) fn settle(self, status: http::StatusCode) -> Self {
        match self {
            Self::Adaptive(sink) if sink.mode.keeps_stream(status.as_u16()) => {
                Self::StreamingEx(Box::new(StreamingSink {
                    headers_tx: Some(sink.tx),
                    body_tx: sink.body_tx,
                    terminal: sink.terminal,
                }))
            }
            Self::Adaptive(sink) => Self::Buffered(sink.tx),
            settled => settled,
        }
    }
}

#[derive(Default)]
enum SendBodyInput {
    #[default]
    None,
    Streaming {
        pending_buf: VecDeque<Bytes>,
        closed: bool,
        error: Option<io::Error>,
    },
}

#[derive(Default)]
struct StreamExtras {
    trailers: http::HeaderMap,
    pending_send: Option<PendingSend>,
    send_body_input: SendBodyInput,
    upload: Option<Upload>,
    stalled: VecDeque<Bytes>,
    early_hints: Option<crate::wire::EarlyHints>,
}

#[derive(Default)]
enum BufferedBody {
    #[default]
    Empty,
    One(Bytes),
    Many(BytesMut),
}

impl BufferedBody {
    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::One(b) => b.len(),
            Self::Many(m) => m.len(),
        }
    }

    fn reserve(&mut self, additional: usize) {
        if additional <= DEFAULT_MAX_FRAME_SIZE as usize {
            return;
        }
        match self {
            Self::Empty => *self = Self::Many(BytesMut::with_capacity(additional)),
            Self::One(b) => {
                let mut m = BytesMut::with_capacity(b.len() + additional);
                m.extend_from_slice(b);
                *self = Self::Many(m);
            }
            Self::Many(m) => m.reserve(additional),
        }
    }

    fn push(&mut self, chunk: Bytes) {
        if chunk.is_empty() {
            return;
        }
        match self {
            Self::Empty => *self = Self::One(chunk),
            Self::One(first) => {
                let mut m = BytesMut::with_capacity(first.len() + chunk.len());
                m.extend_from_slice(first);
                m.extend_from_slice(&chunk);
                *self = Self::Many(m);
            }
            Self::Many(m) => m.extend_from_slice(&chunk),
        }
    }

    fn take(&mut self) -> Bytes {
        match std::mem::take(self) {
            Self::Empty => Bytes::new(),
            Self::One(b) => b,
            Self::Many(m) => m.freeze(),
        }
    }
}

struct StreamActor {
    state: StreamState,
    send_window: i64,
    recv_window: i64,
    response_tx: Option<ResponseSink>,
    status: http::StatusCode,
    response: ResponseState,
    resp_headers: crate::wire::Fields,
    body: BufferedBody,
    head_request: bool,
    has_body: bool,
    body_limit: BodyLimit,
    remote_done: bool,
    declared_len: Option<u64>,
    recv_len: u64,
    extras: Option<Box<StreamExtras>>,
}

impl StreamActor {
    fn new(
        send_window: i64,
        recv_window: i64,
        sink: ResponseSink,
        head_request: bool,
        body_limit: BodyLimit,
    ) -> Self {
        Self {
            state: StreamState::Idle,
            send_window,
            recv_window,
            response_tx: Some(sink),
            status: http::StatusCode::OK,
            response: ResponseState::default(),
            resp_headers: crate::wire::Fields::default(),
            body: BufferedBody::Empty,
            head_request,
            has_body: !head_request,
            body_limit,
            remote_done: false,
            declared_len: None,
            recv_len: 0,
            extras: None,
        }
    }

    fn extras_mut(&mut self) -> &mut StreamExtras {
        self.extras.get_or_insert_with(Box::default)
    }

    fn stalled_len(&self) -> usize {
        self.extras.as_ref().map_or(0, |e| e.stalled.len())
    }

    fn has_stalled(&self) -> bool {
        self.stalled_len() > 0
    }

    fn has_pending_send(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|e| e.pending_send.is_some())
    }

    fn is_streaming_upload(&self) -> bool {
        self.extras
            .as_ref()
            .is_some_and(|e| matches!(e.send_body_input, SendBodyInput::Streaming { .. }))
    }

    fn length_mismatch(&self) -> bool {
        crate::wire::length_mismatch(self.has_body, self.declared_len, self.recv_len)
    }

    fn response(&mut self, body: Bytes) -> TransportResponse {
        let trailers = self
            .extras
            .as_mut()
            .map_or_else(http::HeaderMap::new, |e| std::mem::take(&mut e.trailers));
        TransportResponse::new(
            http::Version::HTTP_2,
            self.status,
            std::mem::take(&mut self.resp_headers),
            trailers,
            TransportBody::Buffered(body),
        )
    }

    fn deliver_headers_streaming(&mut self) {
        if let Some(ResponseSink::StreamingEx(sink)) = self.response_tx.as_mut()
            && let Some(tx) = sink.headers_tx.take()
        {
            tx.send(Ok(self.response(Bytes::new())));
        }
    }

    fn deliver_ok(&mut self) {
        match self.response_tx.take() {
            Some(ResponseSink::Buffered(tx)) => {
                let body = self.body.take();
                tx.send(Ok(self.response(body)));
            }
            Some(ResponseSink::StreamingEx(sink))
                if self.has_stalled() && !sink.body_tx.is_closed() =>
            {
                let stalled = &mut self.extras_mut().stalled;
                let mut tail = BytesMut::with_capacity(stalled.iter().map(Bytes::len).sum());
                for chunk in stalled.drain(..) {
                    tail.extend_from_slice(&chunk);
                }
                drop(sink.terminal.send(Ok(tail.freeze())));
            }
            None | Some(ResponseSink::StreamingEx(_) | ResponseSink::Adaptive(_)) => {}
        }
    }

    fn deliver_err(&mut self, err: H2Error) {
        if let Some(sink) = self.response_tx.take() {
            sink.fail(err);
        }
    }
}

impl StreamActor {
    fn cancel_upload(&mut self) {
        if let Some(extras) = self.extras.as_deref_mut() {
            extras.upload = None;
            extras.pending_send = None;
            extras.send_body_input = SendBodyInput::None;
        }
    }
}

impl Drop for StreamActor {
    fn drop(&mut self) {
        self.cancel_upload();
        if self.response_tx.is_some() {
            self.deliver_err(H2Error::Connection {
                code: ErrorCode::InternalError,
                reason: "connection driver stopped before response completion".into(),
            });
        }
    }
}

type BodyChunkIn = crate::util::upload::BodyChunk<u32>;

struct CachedResponse {
    fragment: Bytes,
    mutations: u64,
    status: http::StatusCode,
    fields: Arc<crate::wire::SharedFields>,
    length: Option<u64>,
}

struct Driver<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> {
    io: T,
    reader: FrameReader,
    writer: FrameWriter,
    encoder: hpack::Encoder,
    decoder: hpack::Decoder,
    header_slab: BytesMut,
    header_spare: BytesMut,
    cached_response: Option<CachedResponse>,
    peer_settings: PeerSettings,
    peer_greeted: bool,
    local_settings_acked: bool,
    conn_send_window: i64,
    conn_recv_window: i64,
    streams: stream_map::StreamMap,
    next_stream_id: u32,
    rst_flood: FloodGuard,
    settings_flood: FloodGuard,
    control_flood: FloodGuard,
    config: H2Config,
    command_rx: protocol::CommandRx,
    ping_rx: mpsc::Receiver<Ping>,
    ping_armed: bool,
    closed: Arc<AtomicBool>,
    unanswered_timeout: Arc<AtomicBool>,
    peer_goaway_last_stream: Option<u32>,
    pending: VecDeque<DriverCommand>,
    shutdown_started: bool,
    body_chunks: Option<(mpsc::Sender<BodyChunkIn>, mpsc::Receiver<BodyChunkIn>)>,
    output: output::OutputState,
    ping_seq: u64,
    pings: VecDeque<([u8; 8], oneshot::Sender<()>, std::time::Instant)>,
}

pub(super) fn map_state_err(stream_id: u32, e: StreamStateError) -> H2Error {
    let StreamStateError::InvalidTransition { from, event } = e;
    tracing::debug!(
        stream_id,
        from,
        event,
        "stream state machine rejected transition"
    );
    H2Error::Stream {
        stream_id,
        code: ErrorCode::ProtocolError,
    }
}
