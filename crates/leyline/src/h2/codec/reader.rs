#[cfg(any(test, feature = "bench-internals"))]
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Buf, BytesMut};
use tokio::io::AsyncRead;

use crate::h2::H2Error;
use crate::h2::frame::{DEFAULT_MAX_FRAME_SIZE, FRAME_HEADER_LEN, Frame, FrameHeader};

const SLACK: usize = 2 * 1024;
const MIN_SPARE: usize = 512;
pub(super) const BULK_SLACK: usize = 64 * 1024;

pub struct FrameReader {
    max_frame_size: u32,
    buf: BytesMut,
    spare: BytesMut,
    header: Option<FrameHeader>,
}

impl Default for FrameReader {
    fn default() -> Self {
        Self::new()
    }
}

impl FrameReader {
    pub fn new() -> Self {
        Self {
            max_frame_size: DEFAULT_MAX_FRAME_SIZE,
            buf: BytesMut::with_capacity(SLACK),
            spare: BytesMut::new(),
            header: None,
        }
    }

    pub fn set_max_frame_size(&mut self, size: u32) {
        self.max_frame_size = size;
    }

    #[cfg(test)]
    pub(super) fn read_capacity(&self) -> usize {
        self.buf.capacity()
    }

    fn poll_fill<R: AsyncRead + Unpin + ?Sized>(
        &mut self,
        mut io: &mut R,
        cx: &mut Context<'_>,
        want: usize,
    ) -> Poll<Result<bool, H2Error>> {
        while self.buf.len() < want {
            let need = (want - self.buf.len()).max(MIN_SPARE);
            if self.buf.capacity() - self.buf.len() < need {
                if self.buf.is_empty() && self.spare.try_reclaim(need) {
                    std::mem::swap(&mut self.buf, &mut self.spare);
                } else if !self.buf.is_empty() && self.spare.try_reclaim(self.buf.len() + need) {
                    self.spare.extend_from_slice(&self.buf);
                    std::mem::swap(&mut self.buf, &mut self.spare);
                    self.spare.clear();
                } else {
                    let target = (want - self.buf.len())
                        .saturating_add(BULK_SLACK)
                        .max(BULK_SLACK);
                    if self.buf.is_empty() {
                        let mut next = BytesMut::with_capacity(target);
                        std::mem::swap(&mut self.buf, &mut next);
                        self.spare = next;
                    } else {
                        self.buf.reserve(target);
                    }
                }
            }
            let n = ready!(tokio_util::io::poll_read_buf(
                Pin::new(&mut io),
                cx,
                &mut self.buf
            ))
            .map_err(H2Error::Io)?;
            if n == 0 {
                return Poll::Ready(Ok(false));
            }
        }
        Poll::Ready(Ok(true))
    }

    fn parse_buffered_header(&mut self) -> Result<FrameHeader, H2Error> {
        let mut raw = [0u8; FRAME_HEADER_LEN];
        raw.copy_from_slice(&self.buf[..FRAME_HEADER_LEN]);
        let header = FrameHeader::parse(&raw);
        self.buf.advance(FRAME_HEADER_LEN);
        if header.length > self.max_frame_size {
            return Err(H2Error::FrameTooLarge {
                size: header.length,
                max: self.max_frame_size,
            });
        }
        Ok(header)
    }

    pub(crate) fn try_next_buffered_header(&mut self) -> Option<Result<FrameHeader, H2Error>> {
        if self.header.is_none() {
            if self.buf.len() < FRAME_HEADER_LEN {
                return None;
            }
            match self.parse_buffered_header() {
                Ok(header) => self.header = Some(header),
                Err(err) => return Some(Err(err)),
            }
        }
        let len = self.header.as_ref().map_or(0, |h| h.length) as usize;
        if self.buf.len() < len {
            return None;
        }
        Some(Ok(self.header.take()?))
    }

    pub(crate) fn consume_inline_payload(&mut self, dst: &mut [u8], len: usize) {
        dst[..len].copy_from_slice(&self.buf[..len]);
        self.buf.advance(len);
    }

    pub(crate) fn parse_buffered_payload(&mut self, header: FrameHeader) -> Result<Frame, H2Error> {
        let payload = self.buf.split_to(header.length as usize).freeze();
        Frame::parse(header, payload)
    }

    pub(crate) fn poll_next_header<R: AsyncRead + Unpin + ?Sized>(
        &mut self,
        io: &mut R,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<FrameHeader>, H2Error>> {
        if self.header.is_none() {
            if self.buf.len() < FRAME_HEADER_LEN
                && !ready!(self.poll_fill(io, cx, FRAME_HEADER_LEN))?
            {
                if self.buf.is_empty() {
                    return Poll::Ready(Ok(None));
                }
                return Poll::Ready(Err(H2Error::Io(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    "peer closed mid-frame-header",
                ))));
            }
            self.header = Some(self.parse_buffered_header()?);
        }

        let len = self.header.as_ref().map_or(0, |h| h.length) as usize;
        if self.buf.len() < len && !ready!(self.poll_fill(io, cx, len))? {
            return Poll::Ready(Err(H2Error::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "peer closed mid-frame-payload",
            ))));
        }

        Poll::Ready(Ok(self.header.take()))
    }

    #[cfg(any(test, feature = "bench-internals"))]
    pub fn poll_next<R: AsyncRead + Unpin + ?Sized>(
        &mut self,
        io: &mut R,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Frame>, H2Error>> {
        match ready!(self.poll_next_header(io, cx))? {
            Some(header) => Poll::Ready(self.parse_buffered_payload(header).map(Some)),
            None => Poll::Ready(Ok(None)),
        }
    }

    #[cfg(any(test, feature = "bench-internals"))]
    pub fn next<R: AsyncRead + Unpin + ?Sized>(
        &mut self,
        io: &mut R,
    ) -> impl Future<Output = Result<Option<Frame>, H2Error>> {
        poll_fn(move |cx| self.poll_next(io, cx))
    }
}
