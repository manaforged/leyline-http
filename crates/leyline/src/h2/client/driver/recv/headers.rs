use bytes::Bytes;

use crate::deadline::{Elapsed, within};
use crate::wire::{BODY_RESERVE_CAP, BlockReader, ResponseBlock};

use super::*;

impl StreamActor {
    fn reserve_body(&mut self) {
        let cap = self.body_limit.room(0);
        if !self.has_body {
            return;
        }
        if matches!(self.response_tx, Some(ResponseSink::StreamingEx(_))) {
            return;
        }
        if let Some(len) = self.declared_len {
            let len = usize::try_from(len).unwrap_or(usize::MAX);
            self.body.reserve(len.min(cap).min(BODY_RESERVE_CAP));
        }
    }

    fn apply_response_head(
        &mut self,
        status: http::StatusCode,
        headers: crate::wire::Fields,
        length: Option<u64>,
    ) {
        self.status = status;
        self.resp_headers = headers;
        self.declared_len = length;
        self.response_tx = self.response_tx.take().map(|sink| sink.settle(status));
        self.has_body = crate::wire::has_body(self.head_request, status.as_u16());
        self.reserve_body();
        if matches!(self.response_tx, Some(ResponseSink::StreamingEx(_))) {
            self.deliver_headers_streaming();
        }
    }
}

fn header_list_limit_error(max: usize) -> H2Error {
    H2Error::Connection {
        code: ErrorCode::CompressionError,
        reason: format!("header block exceeds the header list limit ({max})"),
    }
}

impl<T: AsyncRead + AsyncWrite + Unpin + Send + 'static> Driver<T> {
    fn reset_state_err(
        &mut self,
        stream_id: u32,
        error: crate::h2::stream_state::StreamStateError,
    ) -> Result<(), H2Error> {
        self.reset_stream(
            stream_id,
            map_state_err(stream_id, error),
            ErrorCode::StreamClosed,
        )
    }

    fn check_header_block_len(&self, len: usize) -> Result<(), H2Error> {
        let max = self.decoder.max_header_list_size();
        if len > max {
            return Err(header_list_limit_error(max));
        }
        Ok(())
    }

    pub(in super::super) fn on_headers_inline(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        fragment: &[u8],
    ) -> Result<(), H2Error> {
        self.check_header_block_len(fragment.len())?;
        self.on_headers_fragment(stream_id, end_stream, fragment)
    }

    pub(super) fn on_headers_sync(&mut self, h: HeadersFrame) -> Result<(), H2Error> {
        self.check_header_block_len(h.fragment.len())?;
        self.on_headers_fragment(h.stream_id, h.end_stream, &h.fragment)
    }

    #[cold]
    pub(super) async fn on_headers_continued(&mut self, h: HeadersFrame) -> Result<(), H2Error> {
        let full_fragment = self
            .reassemble_fragment(h.stream_id, false, &h.fragment)
            .await?;
        self.on_headers_fragment(h.stream_id, h.end_stream, &full_fragment)
    }

    fn on_headers_fragment(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        full_fragment: &[u8],
    ) -> Result<(), H2Error> {
        let Some(actor) = self
            .streams
            .get_mut(stream_id)
            .filter(|actor| !actor.state.is_reset_local())
        else {
            return self
                .decoder
                .decode_block(full_fragment, |_, _, _| {})
                .map_err(H2Error::Hpack);
        };
        let response = actor.response;
        if response == crate::wire::ResponseState::Initial(0)
            && let Some(cached) = &self.cached_response
            && cached.mutations == self.decoder.dynamic_mutations()
            && cached.fragment.as_ref() == full_fragment
        {
            actor.response = crate::wire::ResponseState::Final;
            if let Err(error) = actor
                .state
                .transition(StreamEvent::RecvHeaders { end_stream })
            {
                return self.reset_state_err(stream_id, error);
            }
            actor.apply_response_head(
                cached.status,
                crate::wire::Fields::shared(Arc::clone(&cached.fields)),
                cached.length,
            );
            if end_stream {
                self.finish_remote(stream_id)?;
            }
            return Ok(());
        }
        let before_mutations = self.decoder.dynamic_mutations();
        const HEADER_SLAB_SIZE: usize = 16 * 1024;
        const HEADER_SLAB_MIN: usize = 512;
        if self.header_slab.capacity() < HEADER_SLAB_MIN
            && !self.header_slab.try_reclaim(HEADER_SLAB_SIZE)
        {
            if self.header_spare.try_reclaim(HEADER_SLAB_SIZE) {
                std::mem::swap(&mut self.header_slab, &mut self.header_spare);
            } else {
                let mut next = BytesMut::with_capacity(HEADER_SLAB_SIZE);
                std::mem::swap(&mut self.header_slab, &mut next);
                self.header_spare = next;
            }
        }
        let mut block = BlockReader::new(response, &mut self.header_slab);
        let decoded = self
            .decoder
            .decode_block(full_fragment, |name, value, valid| {
                block.field(name, value, valid);
            })
            .map_err(H2Error::Hpack);
        if let Err(err) = decoded {
            drop(block);
            self.header_slab.clear();
            return Err(err);
        }
        let finished = {
            let Some(actor) = self.streams.get_mut(stream_id) else {
                drop(block);
                self.header_slab.clear();
                return Ok(());
            };
            block.finish(&mut actor.response)
        };
        let cacheable = response == crate::wire::ResponseState::Initial(0)
            && full_fragment.len() <= super::INLINE_HEADERS_MAX
            && self.decoder.dynamic_mutations() == before_mutations;
        let cache_fragment = cacheable.then(|| Bytes::copy_from_slice(full_fragment));
        self.on_block(stream_id, end_stream, finished, cache_fragment)
    }

    fn on_block(
        &mut self,
        stream_id: u32,
        end_stream: bool,
        finished: Result<ResponseBlock, &'static str>,
        cache_fragment: Option<Bytes>,
    ) -> Result<(), H2Error> {
        let Some(actor) = self.streams.get_mut(stream_id) else {
            return Ok(());
        };
        match finished {
            Ok(ResponseBlock::Informational) if !end_stream => {
                if let Err(error) = actor
                    .state
                    .transition(StreamEvent::RecvHeaders { end_stream: false })
                {
                    return self.reset_state_err(stream_id, error);
                }
                Ok(())
            }
            Ok(ResponseBlock::Final {
                status,
                headers,
                length,
            }) => {
                if let Err(error) = actor
                    .state
                    .transition(StreamEvent::RecvHeaders { end_stream })
                {
                    return self.reset_state_err(stream_id, error);
                }
                let headers = if let Some(fragment) = cache_fragment {
                    match headers.into_shared() {
                        Ok(shared) => {
                            self.cached_response = Some(CachedResponse {
                                fragment,
                                mutations: self.decoder.dynamic_mutations(),
                                status,
                                fields: Arc::clone(&shared),
                                length,
                            });
                            crate::wire::Fields::shared(shared)
                        }
                        Err(headers) => headers,
                    }
                } else {
                    headers
                };
                actor.apply_response_head(status, headers, length);
                if end_stream {
                    self.finish_remote(stream_id)?;
                }
                Ok(())
            }
            Ok(ResponseBlock::Trailers(trailers)) if end_stream => {
                if let Err(error) = actor.state.transition(StreamEvent::RecvTrailers) {
                    return self.reset_state_err(stream_id, error);
                }
                if !trailers.is_empty() {
                    actor.extras_mut().trailers = trailers;
                }
                self.finish_remote(stream_id)
            }
            _ => self.reset_protocol(stream_id),
        }
    }

    pub(super) async fn reassemble_fragment(
        &mut self,
        expected_stream_id: u32,
        end_headers: bool,
        fragment: &Bytes,
    ) -> Result<Bytes, H2Error> {
        let max_header_block = self.decoder.max_header_list_size();
        let oversized = || header_list_limit_error(max_header_block);
        if fragment.len() > max_header_block {
            return Err(oversized());
        }
        if end_headers {
            return Ok(fragment.clone());
        }
        let reassembly_timeout = self.config.limits().header_block_reassembly_timeout;
        let started = tokio::time::Instant::now();
        let mut assembled = fragment.to_vec();
        loop {
            let remaining = reassembly_timeout.saturating_sub(started.elapsed());
            match self
                .next_continuation(remaining, reassembly_timeout)
                .await?
            {
                Frame::Continuation {
                    stream_id,
                    end_headers,
                    fragment,
                } if stream_id == expected_stream_id => {
                    if fragment.is_empty() && !end_headers {
                        self.control_flood.record(std::time::Instant::now())?;
                    }
                    if fragment.len() > max_header_block - assembled.len() {
                        return Err(oversized());
                    }
                    assembled.extend_from_slice(&fragment);
                    if end_headers {
                        break;
                    }
                }
                _ => {
                    return Err(H2Error::Connection {
                        code: ErrorCode::ProtocolError,
                        reason: "expected CONTINUATION frame".into(),
                    });
                }
            }
        }
        Ok(Bytes::from(assembled))
    }

    async fn next_continuation(
        &mut self,
        remaining: std::time::Duration,
        limit: std::time::Duration,
    ) -> Result<Frame, H2Error> {
        let io = &mut self.io;
        let reader = &mut self.reader;
        let writer = &mut self.writer;
        let output = &mut self.output;
        let read_while_writing = async {
            loop {
                let event = std::future::poll_fn(|cx| {
                    let (writing, reading) = (writer.has_output(), !writer.saturated());
                    super::super::event::poll_io(io, writer, reader, writing, reading, cx)
                })
                .await;
                match event {
                    super::super::event::Io::Written(written) => output.wrote(written)?,
                    super::super::event::Io::Read(frame) => return frame,
                }
            }
        };
        let next = within(Some(remaining), read_while_writing)
            .await
            .map_err(|Elapsed| H2Error::Connection {
                code: ErrorCode::ProtocolError,
                reason: format!("CONTINUATION reassembly exceeded {limit:?}"),
            })??;
        let header = next.ok_or_else(|| H2Error::Connection {
            code: ErrorCode::ProtocolError,
            reason: "connection closed during CONTINUATION".into(),
        })?;
        self.reader.parse_buffered_payload(header)
    }
}
