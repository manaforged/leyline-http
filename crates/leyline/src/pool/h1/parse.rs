use bytes::{Buf, BytesMut};

use super::*;
use crate::error::BodyLimit;
use crate::wire::{Fields, ResponseState, Seen, has_body};

pub(crate) const READ_SLAB_MIN_SPARE: usize = 16 * 1024;
pub(crate) const READ_SLAB_SIZE: usize = 32 * 1024;

pub(super) async fn read_h1_head<S>(
    stream: &mut S,
    method: &Method,
    mut buf: BytesMut,
    early_hints: Option<&crate::wire::EarlyHints>,
) -> Result<H1Head, H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    let mut state = ResponseState::default();
    let mut head_bytes = 0usize;
    loop {
        let header_end = read_h1_headers_slab(stream, &mut buf).await?;
        let body_start = header_end + 4;
        head_bytes += body_start;
        if head_bytes > MAX_H1_HEADER_BYTES {
            return Err(headers_too_large());
        }
        let (status, minor, scanned) = classify(&buf[..header_end], &mut state)?;
        if state != ResponseState::Final {
            if status == http::StatusCode::EARLY_HINTS.as_u16() && early_hints.is_some() {
                let seen = scanned.seen();
                let headers = Fields::raw(Bytes::copy_from_slice(&buf[..header_end]), seen);
                crate::wire::deliver_early_hints(
                    http::StatusCode::EARLY_HINTS,
                    headers,
                    early_hints,
                );
            }
            buf.advance(body_start);
            continue;
        }
        let (framing, seen) = finish_final_head(status, method, &scanned)?;
        let headers = Fields::raw(buf.split_to(header_end).freeze(), seen);
        buf.advance(4);
        return Ok(H1Head {
            status,
            headers,
            minor,
            framing,
            initial_body: buf,
        });
    }
}

fn finish_final_head(
    status: u16,
    method: &Method,
    scanned: &Scanned<'_>,
) -> Result<(BodyFraming, Seen), Error> {
    scanned.body.validate()?;
    let framing = if has_body(*method == Method::HEAD, status) {
        scanned.body.framing()
    } else {
        BodyFraming::None
    };
    Ok((framing, scanned.seen()))
}

pub(crate) fn final_head(
    head: &[u8],
    method: &Method,
    state: &mut ResponseState,
) -> Result<Option<(u16, u8, BodyFraming, Seen)>, Error> {
    let (status, minor, scanned) = classify(head, state)?;
    if *state != ResponseState::Final {
        return Ok(None);
    }
    let (framing, seen) = finish_final_head(status, method, &scanned)?;
    Ok(Some((status, minor, framing, seen)))
}

pub(super) fn classify<'h>(
    head: &'h [u8],
    state: &mut ResponseState,
) -> Result<(u16, u8, Scanned<'h>), Error> {
    let (status, minor, scanned) = scan_head(head)?;
    let code = http::StatusCode::from_u16(status).map_err(|e| malformed(e.to_string()))?;
    state.head(code).map_err(malformed)?;
    Ok((status, minor, scanned))
}

/// Parses and validates a final HTTP/1.1 response head into its status, fields, and minor version.
#[cfg(feature = "bench-internals")]
pub fn parse_validated_h1_head(head: &[u8]) -> Result<(u16, http::HeaderMap, u8), Error> {
    let mut state = ResponseState::default();
    let Some((status, minor, _, seen)) = final_head(head, &Method::GET, &mut state)? else {
        return Err(malformed("informational response without final head"));
    };
    let headers = Fields::raw(Bytes::copy_from_slice(head), seen).into_map();
    Ok((status, headers, minor))
}

pub(crate) struct Buffered {
    pub(crate) body: Bytes,
    pub(crate) trailers: http::HeaderMap,
    pub(crate) excess: bool,
}

pub(crate) async fn read_h1_body<S>(
    stream: &mut S,
    head: &mut H1Head,
    limit: BodyLimit,
) -> Result<Buffered, H1Error>
where
    S: AsyncRead + Unpin + Send + ?Sized,
{
    let excess = has_excess(head.framing, head.initial_body.len());
    if let Some(body) = buffered_body(head, limit) {
        return Ok(Buffered {
            body,
            trailers: http::HeaderMap::new(),
            excess,
        });
    }
    Box::pin(read_h1_body_slow(stream, head, limit, excess)).await
}

#[cold]
async fn read_h1_body_slow<S>(
    stream: &mut S,
    head: &mut H1Head,
    limit: BodyLimit,
    mut excess: bool,
) -> Result<Buffered, H1Error>
where
    S: AsyncRead + Unpin + Send + ?Sized,
{
    let mut trailers = http::HeaderMap::new();
    let buf = std::mem::take(&mut head.initial_body);
    let body = match head.framing {
        BodyFraming::None => Bytes::new(),
        BodyFraming::Chunked => {
            let (body, sent, trailing) = read_chunked(stream, buf.to_vec(), limit).await?;
            trailers = sent;
            excess |= trailing;
            Bytes::from(body)
        }
        BodyFraming::Fixed(len) => {
            let len = usize::try_from(len).map_err(|e| oversized(&e, limit))?;
            Bytes::from(read_fixed_body(stream, &buf, len, limit).await?)
        }
        BodyFraming::ToClose => Bytes::from(read_to_close(stream, buf.to_vec(), limit).await?),
    };
    Ok(Buffered {
        body,
        trailers,
        excess,
    })
}

pub(crate) fn buffered_body(head: &mut H1Head, limit: BodyLimit) -> Option<Bytes> {
    let len = match head.framing {
        BodyFraming::None => 0,
        BodyFraming::Fixed(len) => usize::try_from(len)
            .ok()
            .filter(|len| limit.admit(0, *len).is_ok())?,
        BodyFraming::Chunked | BodyFraming::ToClose => return None,
    };
    if head.initial_body.len() < len {
        return None;
    }
    let body = if len == 0 {
        Bytes::new()
    } else {
        head.initial_body.split_to(len).freeze()
    };
    head.initial_body.clear();
    Some(body)
}

pub(crate) fn has_excess(framing: BodyFraming, buffered: usize) -> bool {
    match framing {
        BodyFraming::None => buffered > 0,
        BodyFraming::Fixed(len) => buffered as u64 > len,
        BodyFraming::Chunked | BodyFraming::ToClose => false,
    }
}

async fn read_h1_headers_slab<S>(stream: &mut S, buf: &mut BytesMut) -> Result<usize, H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    loop {
        match crate::wire::h1::scan_header_end(buf) {
            crate::wire::h1::HeaderEnd::Found(header_end) => {
                if header_end + 4 > MAX_H1_HEADER_BYTES {
                    return Err(headers_too_large());
                }
                return Ok(header_end);
            }
            crate::wire::h1::HeaderEnd::BareLf => {
                return Err(malformed("HTTP/1.1 head has a bare LF line ending").into());
            }
            crate::wire::h1::HeaderEnd::Incomplete => {}
        }
        if buf.len() > MAX_H1_HEADER_BYTES {
            return Err(headers_too_large());
        }
        if buf.capacity() - buf.len() < READ_SLAB_MIN_SPARE {
            buf.reserve(READ_SLAB_SIZE);
        }
        if read::read_limit(stream, buf, READ_SLAB_MIN_SPARE).await? == 0 {
            return Err(closed("before HTTP/1.1 headers"));
        }
    }
}

#[cfg(feature = "websocket")]
pub(super) async fn read_h1_headers<S>(stream: &mut S, buf: &mut Vec<u8>) -> Result<usize, H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    loop {
        match crate::wire::h1::scan_header_end(buf) {
            crate::wire::h1::HeaderEnd::Found(header_end) => {
                if header_end + 4 > MAX_H1_HEADER_BYTES {
                    return Err(headers_too_large());
                }
                return Ok(header_end);
            }
            crate::wire::h1::HeaderEnd::BareLf => {
                return Err(malformed("HTTP/1.1 head has a bare LF line ending").into());
            }
            crate::wire::h1::HeaderEnd::Incomplete => {}
        }
        if buf.len() > MAX_H1_HEADER_BYTES {
            return Err(headers_too_large());
        }
        if read::read_into(stream, buf, 8192).await? == 0 {
            return Err(closed("before HTTP/1.1 headers"));
        }
    }
}
const FIXED_READ_CHUNK: usize = 256 * 1024;

pub(super) async fn read_fixed_body<S>(
    stream: &mut S,
    initial: &[u8],
    len: usize,
    limit: BodyLimit,
) -> Result<Vec<u8>, H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    limit.admit(0, len).map_err(BodyLimit::error)?;
    let take = initial.len().min(len);
    let cap = len.min(crate::wire::BODY_RESERVE_CAP).max(take);
    let mut body = Vec::with_capacity(cap);
    body.extend_from_slice(&initial[..take]);
    read_fixed_into(stream, &mut body, len).await?;
    Ok(body)
}

pub(super) async fn read_fixed_into<S>(
    stream: &mut S,
    body: &mut Vec<u8>,
    len: usize,
) -> Result<(), H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    while body.len() < len {
        let remaining = len - body.len();
        if read::read_into(stream, body, remaining.min(FIXED_READ_CHUNK)).await? == 0 {
            return Err(cut_short());
        }
    }
    Ok(())
}
pub(super) async fn read_to_close<S>(
    stream: &mut S,
    mut body: Vec<u8>,
    limit: BodyLimit,
) -> Result<Vec<u8>, H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    loop {
        if read::read_into(stream, &mut body, READ_CHUNK).await? == 0 {
            return Ok(body);
        }
        limit.admit(body.len(), 0).map_err(BodyLimit::error)?;
    }
}

#[cfg(feature = "bench-internals")]
/// Reads a chunked body from `stream` after the `buf` bytes already read, up to `limit` bytes.
pub async fn read_chunked_body<S>(
    stream: &mut S,
    buf: Vec<u8>,
    limit: usize,
) -> Result<Vec<u8>, Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    read_chunked(stream, buf, BodyLimit::session(limit))
        .await
        .map(|(body, _, _)| body)
        .map_err(H1Error::into_error)
}

async fn read_chunked<S>(
    stream: &mut S,
    buf: Vec<u8>,
    limit: BodyLimit,
) -> Result<(Vec<u8>, http::HeaderMap, bool), H1Error>
where
    S: AsyncRead + Unpin + ?Sized,
{
    use bytes::{Buf, BytesMut};

    let mut buf = BytesMut::from(buf.as_slice());
    let mut out = Vec::new();
    let mut chunked = Chunked::new();
    loop {
        match chunked.next(stream, &mut buf).await? {
            Step::Size(size) => {
                let size = usize::try_from(size).map_err(|e| oversized(&e, limit))?;
                limit.admit(out.len(), size).map_err(BodyLimit::error)?;
            }
            Step::Data(n) => {
                out.extend_from_slice(&buf[..n]);
                buf.advance(n);
            }
            Step::Done => return Ok((out, chunked.into_trailers(), !buf.is_empty())),
        }
    }
}

pub(crate) fn headers_too_large() -> H1Error {
    malformed(format!(
        "HTTP/1.1 headers exceed {MAX_H1_HEADER_BYTES} bytes"
    ))
    .into()
}

fn oversized(e: &std::num::TryFromIntError, limit: BodyLimit) -> Error {
    tracing::debug!(error = %e, "h1 body length does not fit in usize");
    limit.error()
}

#[cfg(test)]
#[path = "parse_tests.rs"]
mod tests;
