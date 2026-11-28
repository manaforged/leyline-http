use std::collections::VecDeque;

use bytes::Bytes;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::h2::stream_state::StreamEvent;
use crate::wire::{Body, BodyKind, BoxedStream};

use super::lifecycle::Admit;
use super::send::DataEnd;
use super::*;

pub(super) enum Upload {
    None,
    Bytes(Bytes),
    Stream(BoxedStream),
}

impl From<Body> for Upload {
    fn from(body: Body) -> Self {
        match body.0 {
            BodyKind::Empty => Self::None,
            BodyKind::Bytes(bytes) if bytes.is_empty() => Self::None,
            BodyKind::Bytes(bytes) => Self::Bytes(bytes),
            BodyKind::Stream { stream, .. } => Self::Stream(stream),
        }
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Driver<T> {
    pub(super) fn on_command(&mut self, cmd: DriverCommand) {
        if cmd.is_cancelled() {
            return;
        }
        if !self.peer_greeted {
            self.pending.push_back(cmd);
            return;
        }
        match cmd {
            DriverCommand::Ping(ping) => self.send_ping(ping),
            #[cfg(feature = "websocket")]
            DriverCommand::OpenConnect(connect) if self.peer_settings.enable_connect_protocol => {
                match self.admit() {
                    Admit::Open => {
                        let protocol::OpenConnect {
                            head,
                            write_rx,
                            sink,
                            slot,
                        } = *connect;
                        let upload = Upload::Stream(Box::pin(futures_util::stream::unfold(
                            write_rx,
                            |mut rx| async move { rx.recv().await.map(|item| (item, rx)) },
                        )));
                        self.open_stream(&head, upload, sink);
                        drop(slot);
                    }
                    Admit::Defer => self.pending.push_back(DriverCommand::OpenConnect(connect)),
                    Admit::Refuse(e) => connect.sink.fail(e),
                }
            }
            #[cfg(feature = "websocket")]
            DriverCommand::OpenConnect(connect) => connect.sink.fail(H2Error::NoExtendedConnect),
            DriverCommand::SendRequest {
                head,
                body,
                sink,
                slot,
            } => match self.admit() {
                Admit::Open => {
                    self.open_stream(&head, Upload::from(body), sink);
                    drop(slot);
                }
                Admit::Defer => self.pending.push_back(DriverCommand::SendRequest {
                    head,
                    body,
                    sink,
                    slot,
                }),
                Admit::Refuse(e) => sink.fail(e),
            },
        }
    }

    pub(super) fn drain_pending(&mut self) {
        while !self.pending.is_empty() && self.peer_greeted {
            if matches!(self.admit(), Admit::Defer) {
                break;
            }
            let Some(cmd) = self.pending.pop_front() else {
                break;
            };
            self.on_command(cmd);
        }
    }

    fn start_upload(&mut self, stream_id: u32, body: BoxedStream) {
        let Some(actor) = self.streams.get_mut(stream_id) else {
            return;
        };
        let (tx, _) = self
            .body_chunks
            .get_or_insert_with(|| tokio::sync::mpsc::channel(STREAM_REQ_BODY_CAPACITY * 4));
        actor.upload = Some(crate::wire::Upload::start(stream_id, body, tx.clone()));
    }

    fn open_stream(&mut self, head: &Head, upload: Upload, sink: ResponseSink) {
        let stream_id = self.alloc_stream_id();
        let limit = self.header_list_limit();
        let cached_hit = head.url_target().is_some_and(|(method, url)| {
            self.encoder
                .try_cached_request(method, url, &head.headers, limit)
                .is_some()
        });
        let (pseudo_list, pseudo_len, list_size) = if cached_hit {
            (Default::default(), 0, 0)
        } else {
            let (pseudo_list, pseudo_len) = match head.build_pseudo_list(&self.config.pseudo_order)
            {
                Ok(list) => list,
                Err(e) => {
                    sink.fail(e);
                    return;
                }
            };
            let list_size = match self.check_header_list(&pseudo_list[..pseudo_len], &head.headers)
            {
                Ok(size) => size,
                Err(e) => {
                    sink.fail(e);
                    return;
                }
            };
            (pseudo_list, pseudo_len, list_size)
        };

        let end_stream = matches!(upload, Upload::None);
        let initial_send = self.peer_settings.initial_window_size as i64;
        let initial_recv = self.config.advertised_initial_window_size() as i64;
        let is_head = head.method_is(&http::Method::HEAD);
        let mut actor =
            StreamActor::new(initial_send, initial_recv, sink, is_head, head.body_limit);
        if matches!(upload, Upload::Stream(_)) {
            actor.send_body_input = SendBodyInput::Streaming {
                pending_buf: VecDeque::new(),
                closed: false,
                error: None,
            };
        }
        if let Err(e) = actor
            .state
            .transition(StreamEvent::SendHeaders { end_stream })
        {
            actor.deliver_err(map_state_err(stream_id, e));
            return;
        }

        self.streams.insert(stream_id, actor);
        if cached_hit {
            let (method, url) = head.url_target().expect("checked cached_hit above");
            let max_frame = self.peer_settings.max_frame_size as usize;
            let priority = self.config.default_priority;
            let prio_overhead = if priority.is_some() {
                crate::h2::frame::PRIORITY_LEN
            } else {
                0
            };
            let fragment = self
                .encoder
                .try_cached_request(method, url, &head.headers, limit)
                .expect("checked cached_hit above");
            if fragment.len() + prio_overhead <= max_frame {
                HeadersFrame {
                    stream_id,
                    end_stream,
                    end_headers: true,
                    priority,
                    fragment,
                }
                .encode(self.writer.out());
            } else {
                let owned = fragment.to_vec();
                self.write_encoded_headers(stream_id, end_stream, &owned);
            }
        } else {
            let before = self.encoder.dynamic_inserted();
            let pseudo = &pseudo_list[..pseudo_len];
            let fragment = crate::h2::connection::encode_request_pseudos(
                &mut self.encoder,
                pseudo,
                &head.headers,
            );
            let max_frame = self.peer_settings.max_frame_size as usize;
            let priority = self.config.default_priority;
            let prio_overhead = if priority.is_some() {
                crate::h2::frame::PRIORITY_LEN
            } else {
                0
            };
            if fragment.len() + prio_overhead <= max_frame {
                HeadersFrame {
                    stream_id,
                    end_stream,
                    end_headers: true,
                    priority,
                    fragment,
                }
                .encode(self.writer.out());
            } else {
                let owned = fragment.to_vec();
                self.write_encoded_headers(stream_id, end_stream, &owned);
            }
            if self.encoder.dynamic_inserted() == before
                && let Some((method, url)) = head.url_target()
            {
                self.encoder
                    .cache_last_request(method, url, &head.headers, list_size);
            }
        }

        match upload {
            Upload::None => {}
            Upload::Bytes(body) => {
                if let Err(e) = self.write_data_frames(stream_id, body, DataEnd::Buffered) {
                    self.fail_stream(stream_id, e);
                }
            }
            Upload::Stream(body) => self.start_upload(stream_id, body),
        }
    }
}
