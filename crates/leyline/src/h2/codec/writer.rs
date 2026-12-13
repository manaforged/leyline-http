use std::collections::VecDeque;
use std::io::IoSlice;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes, BytesMut};
use tokio::io::{AsyncWrite, AsyncWriteExt};

use crate::h2::H2Error;
use crate::h2::frame::{FrameHeader, FrameType, flags};

const CAP: usize = 64 * 1024;
const CEILING: usize = 4 * CAP;
const START: usize = 1024;
const ZERO_COPY_THRESHOLD: usize = 256;

pub struct FrameWriter {
    buf: BytesMut,
    queue: VecDeque<Bytes>,
    queued_bytes: usize,
    unflushed: bool,
}

impl Default for FrameWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameWriter {
    pub fn new() -> Self {
        Self {
            buf: BytesMut::with_capacity(START),
            queue: VecDeque::new(),
            queued_bytes: 0,
            unflushed: false,
        }
    }

    fn buffered_len(&self) -> usize {
        self.queued_bytes + self.buf.len()
    }

    pub fn congested(&self) -> bool {
        self.buffered_len() >= CAP
    }

    pub fn allowance(&self) -> usize {
        CAP.saturating_sub(self.buffered_len())
    }

    pub fn saturated(&self) -> bool {
        self.buffered_len() >= CEILING
    }

    pub fn has_output(&self) -> bool {
        self.buffered_len() > 0 || self.unflushed
    }

    pub fn write_data(&mut self, stream_id: u32, end_stream: bool, data: Bytes) {
        let f = if end_stream { flags::END_STREAM } else { 0 };
        let header = FrameHeader {
            length: data.len() as u32,
            frame_type: FrameType::Data as u8,
            flags: f,
            stream_id,
        };
        header.encode(&mut self.buf);
        if data.is_empty() {
            return;
        }
        if data.len() < ZERO_COPY_THRESHOLD && self.queue.is_empty() {
            self.buf.extend_from_slice(&data);
            return;
        }
        let head = self.buf.split().freeze();
        self.queued_bytes += head.len() + data.len();
        self.queue.push_back(head);
        self.queue.push_back(data);
    }

    pub fn poll_write_some<W: AsyncWrite + Unpin + ?Sized>(
        &mut self,
        io: &mut W,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), H2Error>> {
        if self.buffered_len() == 0 {
            ready!(Pin::new(&mut *io).poll_flush(cx))?;
            self.unflushed = false;
            return Poll::Ready(Ok(()));
        }
        let n = if self.queue.is_empty() {
            ready!(Pin::new(&mut *io).poll_write(cx, &self.buf))?
        } else if io.is_write_vectored() {
            let mut slices = [IoSlice::new(&[]); 8];
            let mut count = 0;
            for chunk in self.queue.iter().take(slices.len()) {
                slices[count] = IoSlice::new(chunk);
                count += 1;
            }
            if count < slices.len() && !self.buf.is_empty() {
                slices[count] = IoSlice::new(&self.buf);
                count += 1;
            }
            ready!(Pin::new(&mut *io).poll_write_vectored(cx, &slices[..count]))?
        } else {
            ready!(Pin::new(&mut *io).poll_write(cx, &self.queue[0]))?
        };
        if n == 0 {
            return Poll::Ready(Err(
                std::io::Error::from(std::io::ErrorKind::WriteZero).into()
            ));
        }
        let mut left = n;
        while left > 0 {
            if let Some(front) = self.queue.front_mut() {
                if left >= front.len() {
                    let len = front.len();
                    left -= len;
                    self.queued_bytes -= len;
                    drop(self.queue.pop_front());
                } else {
                    front.advance(left);
                    self.queued_bytes -= left;
                    left = 0;
                }
            } else {
                self.buf.advance(left);
                left = 0;
            }
        }
        self.unflushed = true;
        if self.buffered_len() == 0 && Pin::new(&mut *io).poll_flush(cx)?.is_ready() {
            self.unflushed = false;
        }
        Poll::Ready(Ok(()))
    }

    pub fn write_preface(&mut self) {
        self.buf
            .extend_from_slice(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");
    }

    pub(crate) fn out(&mut self) -> &mut BytesMut {
        &mut self.buf
    }

    pub async fn flush<W: AsyncWrite + Unpin + ?Sized>(
        &mut self,
        io: &mut W,
    ) -> Result<(), H2Error> {
        while let Some(chunk) = self.queue.pop_front() {
            self.queued_bytes -= chunk.len();
            io.write_all(&chunk).await?;
        }
        if !self.buf.is_empty() {
            io.write_all(&self.buf).await?;
            self.buf.clear();
        }
        io.flush().await?;
        self.unflushed = false;
        Ok(())
    }
}
