#[cfg(feature = "charset")]
use std::future::Future;

use bytes::Bytes;
use futures_core::Stream;

use crate::util::stream::next;
use tokio::io::{AsyncWrite, AsyncWriteExt};

use super::prefix::stop_reason;
use super::{Response, ResponseBody, StopReason};
use crate::core::body_stream::BodyStream;
use crate::core::config::Codings;
use crate::core::decompress::{DECODED_HEADERS, Decoder, buffer_decoded};
use crate::deadline::{Deadline, within};
use crate::error::BodyLimit;
use crate::error::{Error, Kind, Result};
use crate::wire::Body;

impl Response {
    /// Reads the body as text in the charset from `content-type`, defaulting to UTF-8.
    #[cfg(feature = "charset")]
    pub fn text(self) -> impl Future<Output = Result<String>> + Send {
        self.text_with_charset("utf-8")
    }

    /// Reads the body as UTF-8 text and replaces invalid bytes.
    #[cfg(not(feature = "charset"))]
    pub async fn text(self) -> crate::error::Result<String> {
        Ok(String::from_utf8_lossy(&self.bytes().await?).into_owned())
    }

    /// Reads the body as text in the charset from `content-type`, defaulting to `default_encoding`.
    #[cfg(feature = "charset")]
    pub async fn text_with_charset(self, default_encoding: &str) -> crate::error::Result<String> {
        let label = self.charset_label().map(str::to_owned);
        let bytes = self.bytes().await?;
        let encoding = encoding_rs::Encoding::for_label(
            label.as_deref().unwrap_or(default_encoding).as_bytes(),
        )
        .unwrap_or(encoding_rs::UTF_8);
        Ok(encoding.decode(&bytes).0.into_owned())
    }

    fn content_type(&self) -> Option<(&str, &str)> {
        let ct = self.header("content-type")?;
        let (media, params) = ct.split_once(';').unwrap_or((ct, ""));
        Some((media.trim(), params))
    }

    pub(crate) fn media_type(&self) -> Option<&str> {
        self.content_type().map(|(media, _)| media)
    }

    #[cfg(feature = "charset")]
    fn charset_label(&self) -> Option<&str> {
        let (_, params) = self.content_type()?;
        params.split(';').find_map(|param| {
            let (k, v) = param.split_once('=')?;
            k.trim()
                .eq_ignore_ascii_case("charset")
                .then(|| v.trim().trim_matches('"'))
        })
    }

    /// Reads the whole decoded body and fails when it exceeds the size limit.
    pub async fn bytes(mut self) -> crate::error::Result<Bytes> {
        let stream = match std::mem::replace(&mut self.parts.body, ResponseBody::Taken) {
            ResponseBody::Buffered(b) => return Ok(b),
            ResponseBody::Taken => {
                return Err(Error::new(Kind::Body).with_message(
                    "response body stream was taken by `bytes_stream`; read the bytes from that stream",
                ));
            }
            ResponseBody::Streaming(s) => *s,
        };
        let codings = coding(&self.parts.headers);
        let (buf, _) = buffer_decoded(stream, &codings, &self.parts.compression).await?;
        Ok(Bytes::from(buf))
    }

    /// Reads the body and deserializes it from JSON.
    pub async fn json<T: serde::de::DeserializeOwned>(self) -> crate::error::Result<T> {
        serde_json::from_slice(&self.bytes().await?).map_err(Error::from_json)
    }

    fn take_stream(mut self) -> Result<BodyStream> {
        match std::mem::replace(&mut self.parts.body, ResponseBody::Taken) {
            ResponseBody::Streaming(s) => Ok(*s),
            ResponseBody::Buffered(b) => Ok(BodyStream::from_bytes(b)),
            ResponseBody::Taken => Err(Error::new(Kind::Body)
                .with_message("response body has already been taken as a stream")),
        }
    }

    pub(crate) fn content_coding(&self) -> Codings {
        coding(&self.parts.headers)
    }

    /// Returns the decoded body as a stream, or `Err` before any read when the declared `content-length` exceeds `max_body_size` or the `content-encoding` cannot be decoded.
    pub fn bytes_stream(self) -> Result<Body> {
        Ok(Body::shared(self.body_stream()?))
    }

    /// Converts the response into an `http::Response` that streams the decoded body, with the final `url::Url` in its extensions and without the headers that describe a decoded encoding.
    pub fn into_http(self) -> Result<http::Response<Body>> {
        let decoded = self.decodes_body();
        let mut builder = http::Response::builder()
            .status(self.status())
            .version(self.version())
            .extension(self.url().clone());
        for (name, value) in self.headers() {
            if decoded && DECODED_HEADERS.contains(name) {
                continue;
            }
            builder = builder.header(name, value);
        }
        let body = self.bytes_stream()?;
        builder.body(body).map_err(Error::from)
    }

    pub(crate) fn body_stream(self) -> Result<BodyStream> {
        let codings = self.content_coding();
        if codings == Codings::Absent || !self.parts.compression.decode {
            self.refuse_declared_overflow()?;
        }
        let decoder = Decoder::capped(&codings, &self.parts.compression)?;
        Ok(BodyStream::decoded(self.take_stream()?, decoder))
    }

    fn refuse_declared_overflow(&self) -> Result<()> {
        let cap = BodyLimit::session(self.parts.compression.max_body_size);
        match self.content_length() {
            Some(declared) => cap
                .admit(0, usize::try_from(declared).unwrap_or(usize::MAX))
                .map_err(BodyLimit::error),
            None => Ok(()),
        }
    }

    /// Writes the decoded body to `writer` and returns the number of bytes written.
    pub async fn write_to<W>(self, writer: &mut W) -> Result<u64>
    where
        W: AsyncWrite + Unpin,
    {
        write_stream(self.body_stream()?, writer, Error::from).await
    }

    pub(crate) async fn error_for_status_with_body(self, deadline: &Deadline) -> Result<Self> {
        let Some(err) = self.status_error() else {
            return Ok(self);
        };
        let limit = self.parts.compression.max_error_body;
        let declared = self.content_length();
        let mut body = Vec::new();
        let mut decodes = false;
        let read = within(
            Some(deadline.error_body_wait()),
            self.read_prefix_into(limit, |_, _| false, &mut body, &mut decodes),
        )
        .await;
        if !matches!(read, Ok(Ok(_))) && body.is_empty() {
            return Err(err);
        }
        let complete = declared == Some(body.len() as u64);
        let err = err.with_body(body);
        Err(match (decodes, complete) {
            (true, _) => err.without_content_coding(),
            (false, false) => err.without_content_length(),
            (false, true) => err,
        })
    }

    /// Reads the body until `done` returns `true` or `limit` bytes arrive, and returns the bytes with `true` when `done` matched.
    pub async fn read_until<F>(self, limit: usize, done: F) -> Result<(Vec<u8>, bool)>
    where
        F: FnMut(&[u8], usize) -> bool,
    {
        let mut bytes = Vec::new();
        let stopped_by = self
            .read_prefix_into(limit, done, &mut bytes, &mut false)
            .await?;
        Ok((bytes, stopped_by == StopReason::PredicateMatched))
    }

    #[cfg(feature = "html")]
    pub(crate) async fn read_sniffed(
        mut self,
        sniff_bytes: usize,
        accept: fn(&[u8]) -> bool,
    ) -> Result<Option<Vec<u8>>> {
        let max_body = self.parts.compression.max_body_size;
        let uncompressed =
            self.content_coding() == Codings::Absent || !self.parts.compression.decode;
        let declared = uncompressed.then(|| self.content_length()).flatten();
        let declared_exceeds =
            declared.is_some_and(|len| usize::try_from(len).unwrap_or(usize::MAX) > max_body);
        let limit = max_body.saturating_add(1).max(sniff_bytes);
        self.parts.compression.max_body_size = limit;
        let mut out = Vec::new();
        self.read_prefix_into(
            limit,
            |buf, _| {
                buf.len() >= sniff_bytes
                    && (!accept(&buf[..sniff_bytes]) || declared_exceeds || buf.len() > max_body)
            },
            &mut out,
            &mut false,
        )
        .await?;
        if !accept(&out[..out.len().min(sniff_bytes)]) {
            return Ok(None);
        }
        let cap = BodyLimit::session(max_body);
        if let Some(len) = declared {
            cap.admit(0, usize::try_from(len).unwrap_or(usize::MAX))
                .map_err(BodyLimit::error)?;
        }
        cap.admit(0, out.len()).map_err(BodyLimit::error)?;
        Ok(Some(out))
    }

    async fn read_prefix_into<F>(
        self,
        limit: usize,
        mut done: F,
        out: &mut Vec<u8>,
        decodes: &mut bool,
    ) -> Result<StopReason>
    where
        F: FnMut(&[u8], usize) -> bool,
    {
        let limit = limit.min(self.parts.compression.max_body_size);
        if limit == 0 {
            return Ok(StopReason::LimitReached);
        }
        let codings = self.content_coding();
        let mut decoder = Decoder::truncated(&codings, &self.parts.compression, limit)?;
        *decodes = decoder.is_some();
        let mut stream = self.take_stream()?;
        while let Some(chunk) = next(&mut stream).await {
            let chunk = chunk.map_err(Error::from)?;
            let from = out.len();
            match decoder.as_mut() {
                Some(decoder) => decoder.feed(&chunk, out)?,
                None => out.extend_from_slice(&chunk),
            }
            out.truncate(limit);
            if let Some(reason) = stop_reason(out, from, limit, &mut done) {
                return Ok(reason);
            }
        }
        let from = out.len();
        if let Some(decoder) = decoder.as_mut() {
            decoder.finish(out)?;
            out.truncate(limit);
        }
        Ok(stop_reason(out, from, limit, &mut done).unwrap_or(StopReason::EndOfBody))
    }
}

async fn write_stream<S, W>(
    mut stream: S,
    writer: &mut W,
    map: fn(std::io::Error) -> Error,
) -> Result<u64>
where
    S: Stream<Item = std::io::Result<Bytes>> + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut total: u64 = 0;
    while let Some(chunk) = next(&mut stream).await {
        let chunk = chunk.map_err(map)?;
        writer.write_all(&chunk).await.map_err(Error::from)?;
        total += chunk.len() as u64;
    }
    writer.flush().await.map_err(Error::from)?;
    Ok(total)
}

fn coding(headers: &crate::wire::Fields) -> Codings {
    if !headers.seen().encoded {
        return Codings::Absent;
    }
    Codings::of(headers.map().get_all(http::header::CONTENT_ENCODING))
}
