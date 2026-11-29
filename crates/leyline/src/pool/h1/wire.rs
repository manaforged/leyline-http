use super::*;
use crate::wire::BoxedStream;

use std::collections::VecDeque;

use crate::trace;

mod body;
#[cfg(feature = "bench-internals")]
pub mod floor;
mod head;
mod upload;

use upload::{Sent, Upload};

#[cfg(feature = "bench-internals")]
pub(super) use head::invalid_method;
pub(super) use head::validate;

#[derive(Clone, Copy)]
pub(super) struct Fields<'a> {
    pub(super) pairs: &'a [HeaderPair],
    pub(super) lines: Option<&'a [u8]>,
}

enum Framing {
    None,
    Buffered(Bytes),
    Fixed { stream: BoxedStream },
    Chunked { stream: BoxedStream },
}

const MAX_MERGED_HEAD_AND_BODY: usize = 1400;

async fn send_h1_request(
    stream: &mut dyn H1Io,
    method: &Method,
    url: &url::Url,
    fields: Fields<'_>,
    body: Body,
    target: H1Target,
    mut buf: bytes::BytesMut,
) -> Result<(bool, Upload), H1Error> {
    let Fields {
        pairs: headers,
        lines,
    } = fields;
    let (coalesced, framing) = {
        let (request_target, authority) = head::target(url, target)?;
        let (framing, length) = head::frame(method, headers, body);
        head::Head {
            method: method.as_str(),
            target: &request_target,
            host: (!contains_header(headers, "host")).then_some(&*authority),
            headers,
            lines,
            extra: None,
            length,
            keep_alive: !contains_header(headers, "connection"),
        }
        .encode(&mut buf);

        match framing {
            Framing::Buffered(b)
                if buf.len().saturating_add(b.len()) <= MAX_MERGED_HEAD_AND_BODY
                    && !header_contains_token(headers, "expect", "100-continue") =>
            {
                buf.extend_from_slice(&b);
                (true, Framing::None)
            }
            other => (false, other),
        }
    };
    let write_res = stream.write_all(&buf).await;
    if let Err(err) = write_res {
        if coalesced
            && matches!(
                err.kind(),
                std::io::ErrorKind::BrokenPipe
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::ConnectionAborted
            )
        {
            buf.clear();
            return Ok((
                header_contains_token(headers, "connection", "close"),
                Upload {
                    sent: Sent::Broken(err),
                    received: buf,
                },
            ));
        }
        return Err(err.into());
    }

    let sent = match framing {
        Framing::None => {
            stream.flush().await?;
            Upload::idle(buf)
        }
        other => {
            let (initial, tail) = match other {
                Framing::None => unreachable!(),
                Framing::Buffered(b) => (VecDeque::from([b]), None),
                Framing::Fixed { stream: chunks } => {
                    (VecDeque::new(), Some((chunks, body::Encoder::Fixed)))
                }
                Framing::Chunked { stream: chunks } => {
                    (VecDeque::new(), Some((chunks, body::Encoder::Chunked)))
                }
            };
            Box::pin(upload::upload(stream, initial, tail, buf)).await?
        }
    };

    Ok((header_contains_token(headers, "connection", "close"), sent))
}
async fn response_head(
    stream: &mut dyn H1Io,
    method: &Method,
    sent: Upload,
    early_hints: Option<&crate::wire::EarlyHints>,
) -> Result<(H1Head, bool), H1Error> {
    let head = read_h1_head(stream, method, sent.received, early_hints).await;
    match sent.sent {
        Sent::Complete => Ok((head?, true)),
        Sent::Answered => Ok((head?, false)),
        Sent::Broken(write) => match head {
            Ok(head) => Ok((head, false)),
            Err(read) => {
                drop(read);
                Err(H1Error::from(write))
            }
        },
    }
}
pub(crate) fn encode_bare_h1_request(
    buf: &mut bytes::BytesMut,
    method: &Method,
    url: &crate::core::into_url::TargetUrl,
    headers: &RequestHeaders,
    extra: Option<&crate::core::headers::HeaderList>,
) -> Result<Option<bool>, Error> {
    crate::wire::check_framing(headers)?;
    let lines = headers.h1_lines();
    if lines.is_none() && !crate::wire::h1::valid_fields(headers) {
        return Ok(None);
    }
    let mut extra_host = false;
    let mut extra_conn = false;
    if let Some(extra) = extra {
        for (name, value) in extra.iter() {
            let Ok(v) = value.to_str() else {
                return Ok(None);
            };
            if *name == http::header::CONTENT_LENGTH
                || *name == http::header::TRANSFER_ENCODING
                || !crate::wire::h1::is_valid_header_value(v)
            {
                return Ok(None);
            }
            extra_host |= *name == http::header::HOST;
            extra_conn |= *name == http::header::CONNECTION;
        }
    }
    let (request_target, authority) = match url.as_full() {
        Some(full) => head::target(full, H1Target::OriginForm)?,
        None => (
            std::borrow::Cow::Borrowed(url.request_target()),
            std::borrow::Cow::Borrowed(url.authority()),
        ),
    };
    let has_host = extra_host || contains_header(headers, "host");
    let has_conn = extra_conn || contains_header(headers, "connection");
    head::Head {
        method: method.as_str(),
        target: &request_target,
        host: (!has_host).then_some(&*authority),
        headers,
        lines,
        extra,
        length: head::Length::None,
        keep_alive: !has_conn,
    }
    .encode(buf);
    let extra_close = extra.is_some_and(|e| {
        e.iter().any(|(k, v)| {
            k.as_str().eq_ignore_ascii_case("connection")
                && v.to_str()
                    .is_ok_and(|s| crate::util::has_token(s, "close"))
        })
    });
    Ok(Some(
        extra_close || header_contains_token(headers, "connection", "close"),
    ))
}

pub(crate) fn compute_reusable(
    client_asked_close: bool,
    seen: crate::wire::Seen,
    minor: u8,
) -> bool {
    if client_asked_close || seen.close {
        false
    } else if minor >= 1 {
        true
    } else {
        seen.keep_alive
    }
}
#[expect(
    clippy::too_many_arguments,
    reason = "internal H1 head exchange threads wire request fields flat"
)]
pub(super) async fn exchange_head_on_stream(
    stream: &mut dyn H1Io,
    method: &Method,
    url: &url::Url,
    fields: Fields<'_>,
    body: Body,
    target: H1Target,
    buf: bytes::BytesMut,
    early_hints: Option<&crate::wire::EarlyHints>,
) -> Result<(H1Head, bool), H1Error> {
    let host = url.host_str().unwrap_or("");
    let (client_asked_close, sent) =
        send_h1_request(stream, method, url, fields, body, target, buf).await?;
    let (head, complete) = response_head(stream, method, sent, early_hints).await?;
    trace::head(host, head.status, http::Version::HTTP_11, &head.headers);
    let reusable = compute_reusable(client_asked_close, head.headers.seen(), head.minor)
        && !matches!(head.framing, BodyFraming::ToClose)
        && complete;
    Ok((head, reusable))
}
#[cfg(feature = "websocket")]
pub(crate) async fn upgrade_on_stream(
    stream: &mut dyn H1Io,
    url: &url::Url,
    headers: &[HeaderPair],
) -> Result<((u16, http::HeaderMap, u8), Vec<u8>), Error> {
    head::validate(&Method::GET, headers)?;
    let (_, sent) = send_h1_request(
        stream,
        &Method::GET,
        url,
        Fields {
            pairs: headers,
            lines: None,
        },
        Body::default(),
        H1Target::OriginForm,
        bytes::BytesMut::new(),
    )
    .await
    .map_err(H1Error::into_error)?;
    let mut buf = sent.received.to_vec();
    let header_end = read_h1_headers(stream, &mut buf)
        .await
        .map_err(H1Error::into_error)?;
    let head = parse_h1_head(&buf[..header_end])?;
    buf.drain(..header_end + 4);
    Ok((head, buf))
}
