use std::fmt;
use std::sync::{Arc, OnceLock};

use http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use url::Url;

use crate::core::body_stream::BodyStream;
use crate::error::{Error, Kind};
use crate::util::masked;
use crate::util::redact;
use crate::wire::ResponseTiming;
use crate::wire::is_error_status;

mod body;
mod download;
mod link;
mod prefix;
mod relay;

pub use link::Link;
#[cfg(feature = "bench-internals")]
pub(crate) use link::parse_links;
pub(crate) use prefix::StopReason;

pub(crate) enum ResponseBody {
    Buffered(bytes::Bytes),
    Streaming(Box<BodyStream>),
    Taken,
}

#[doc = include_str!("../../docs/response.md")]
pub struct Response {
    pub(crate) parts: crate::util::SlabBox<Parts>,
}

impl crate::util::SlabItem for Parts {
    fn slab() -> &'static std::thread::LocalKey<std::cell::RefCell<crate::util::SlabPool<Self>>> {
        thread_local! {
            static PARTS_SLAB: std::cell::RefCell<crate::util::SlabPool<Parts>> =
                const { std::cell::RefCell::new(crate::util::SlabPool::new()) };
        }
        &PARTS_SLAB
    }
}

#[derive(Default)]
pub(crate) struct ResponseExtras {
    pub(crate) trailers: Option<Box<HeaderMap>>,
    pub(crate) redirect_chain: Vec<Url>,
    pub(crate) request_headers: Vec<(String, String)>,
    #[cfg(feature = "scrape")]
    pub(crate) request_method: Option<http::Method>,
    #[cfg(feature = "scrape")]
    pub(crate) audit_tls: Option<Arc<crate::audit::AuditTlsCache>>,
    #[cfg(feature = "scrape")]
    pub(crate) audit_cache: OnceLock<Box<crate::audit::Fingerprint>>,
    pub(crate) proxy: Option<Box<Url>>,
    #[cfg(feature = "scrape")]
    pub(crate) block: Option<Box<crate::core::block::Block>>,
}

pub(crate) struct Parts {
    pub(crate) status: StatusCode,
    pub(crate) version: http::Version,
    pub(crate) headers: crate::wire::Fields,
    pub(crate) body: ResponseBody,
    pub(crate) url: crate::core::into_url::TargetUrl,
    pub(crate) url_cache: OnceLock<Arc<Url>>,
    pub(crate) tls: Option<crate::wire::TlsInfo>,
    pub(crate) timing: ResponseTiming,
    pub(crate) compression: crate::core::BodyRules,
    pub(crate) attempts: u32,
    pub(crate) extras: Option<Box<ResponseExtras>>,
}

impl Parts {
    #[inline]
    pub(crate) fn extras_mut(&mut self) -> &mut ResponseExtras {
        self.extras
            .get_or_insert_with(|| Box::new(ResponseExtras::default()))
    }
}

impl Response {
    #[inline]
    pub(crate) fn from_parts(parts: Parts) -> Self {
        Self {
            parts: crate::util::SlabBox::new(parts),
        }
    }

    /// Returns the response status.
    pub fn status(&self) -> StatusCode {
        self.parts.status
    }

    /// Returns the HTTP version of the response.
    pub fn version(&self) -> http::Version {
        self.parts.version
    }

    /// Returns whether every attempt reused a pooled connection.
    pub fn reused(&self) -> bool {
        self.parts.timing.reused
    }

    /// Returns the time spent opening new connections, or `None` when every attempt reused one.
    pub fn connect_time(&self) -> Option<std::time::Duration> {
        self.parts
            .timing
            .connect_ms
            .map(|ms| std::time::Duration::from_millis(u64::from(ms)))
    }

    /// Returns the time spent sending the request and waiting for the response.
    pub fn send_time(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.parts.timing.send_ms))
    }

    /// Returns the total time from the start of the request to the response headers.
    pub fn elapsed(&self) -> std::time::Duration {
        std::time::Duration::from_millis(u64::from(self.parts.timing.total_ms))
    }

    /// Returns the socket address the connection for this response was opened to, which is the resolved server address when direct and the proxy's address through a proxy, or `None` when `from_cache` is true.
    #[must_use]
    pub fn remote_addr(&self) -> Option<std::net::SocketAddr> {
        if self.parts.timing.from_cache {
            return None;
        }
        self.parts.tls.as_ref().and_then(|tls| tls.remote_addr)
    }

    /// Returns whether the body came from the session's HTTP cache: a fresh stored response answered with no request, or a stale one was confirmed by a `304` and its stored body returned.
    #[must_use]
    pub fn from_cache(&self) -> bool {
        self.parts.timing.from_cache
    }

    /// Returns whether the TLS handshake for this response succeeded with Encrypted Client Hello (ECH).
    #[must_use]
    pub fn ech_accepted(&self) -> bool {
        self.parts.tls.as_ref().is_some_and(|tls| tls.ech_accepted)
    }

    /// Returns the number of attempts made, including retries.
    pub fn attempts(&self) -> u32 {
        self.parts.attempts
    }

    pub(crate) fn set_attempts(&mut self, attempts: u32) {
        self.parts.attempts = attempts.max(1);
    }

    /// Returns the redacted proxy URL the response came through.
    pub fn proxy(&self) -> Option<&Url> {
        self.parts
            .extras
            .as_deref()
            .and_then(|e| e.proxy.as_deref())
    }

    pub(crate) fn set_proxy(&mut self, proxy: Option<&str>) {
        if let Some(url) = proxy.and_then(crate::util::parse_redacted_url) {
            self.parts.extras_mut().proxy = Some(Box::new(url));
        } else if let Some(extras) = self.parts.extras.as_deref_mut() {
            extras.proxy = None;
        }
    }

    #[cfg(feature = "scrape")]
    pub(crate) fn set_block(&mut self, block: crate::core::block::Block) {
        self.parts.extras_mut().block = Some(Box::new(block));
    }

    /// Returns the block detected in the response, if any.
    #[cfg(feature = "scrape")]
    pub fn block(&self) -> Option<&crate::core::block::Block> {
        self.parts
            .extras
            .as_deref()
            .and_then(|e| e.block.as_deref())
    }

    pub(crate) fn is_blocked(&self) -> bool {
        #[cfg(feature = "scrape")]
        {
            self.block().is_some()
        }
        #[cfg(not(feature = "scrape"))]
        {
            false
        }
    }

    /// Returns the final URL after redirects.
    pub fn url(&self) -> &Url {
        match &self.parts.url {
            crate::core::into_url::TargetUrl::Full(u) => u,
            fast => self.parts.url_cache.get_or_init(|| fast.to_url()),
        }
    }

    /// Returns the URLs of each redirect followed, in order.
    pub fn redirect_chain(&self) -> &[Url] {
        self.parts
            .extras
            .as_deref()
            .map_or(&[], |e| e.redirect_chain.as_slice())
    }

    /// Returns the response headers.
    pub fn headers(&self) -> &HeaderMap {
        self.parts.headers.map()
    }

    /// Returns the response trailers received with a buffered response.
    pub fn trailers(&self) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
        self.parts
            .extras
            .as_deref()
            .and_then(|e| e.trailers.as_deref())
            .into_iter()
            .flat_map(|trailers| trailers.iter())
    }

    /// Parses each `Set-Cookie` header of the response into a cookie.
    pub fn cookies(&self) -> impl Iterator<Item = crate::cookie::Cookie> + '_ {
        let url = self.url();
        self.parts
            .headers
            .map()
            .get_all(http::header::SET_COOKIE)
            .iter()
            .filter_map(move |value| {
                crate::cookie::parse::parse_set_cookie(value.to_str().ok()?, url)
            })
    }

    /// Returns the negotiated TLS version.
    #[must_use]
    pub fn tls_version(&self) -> Option<&str> {
        self.parts
            .tls
            .as_ref()
            .and_then(|tls| tls.version.as_deref())
    }

    /// Returns the negotiated TLS cipher suite.
    #[must_use]
    pub fn tls_cipher(&self) -> Option<&str> {
        self.parts
            .tls
            .as_ref()
            .and_then(|tls| tls.cipher.as_deref())
    }

    /// Returns the DER bytes of the server certificate.
    #[must_use]
    pub fn peer_certificate(&self) -> Option<&[u8]> {
        self.parts
            .tls
            .as_ref()
            .and_then(|tls| tls.peer_cert_der.as_deref())
    }

    fn request_headers_slice(&self) -> &[(String, String)] {
        self.parts
            .extras
            .as_deref()
            .map_or(&[], |e| e.request_headers.as_slice())
    }

    /// Returns the headers that were sent with the request when auditing is enabled (empty without the `scrape` feature).
    pub fn request_headers(&self) -> impl Iterator<Item = (&str, &str)> {
        self.request_headers_slice()
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// Returns the `content-length` header value as a number.
    pub fn content_length(&self) -> Option<u64> {
        self.header("content-length")
            .and_then(crate::util::content_length)
    }

    /// Returns the response, or an error of kind `Kind::Status` when the status is an error.
    pub fn error_for_status(&self) -> crate::error::Result<&Self> {
        match self.status_error() {
            Some(err) => Err(err),
            None => Ok(self),
        }
    }

    fn status_error(&self) -> Option<Error> {
        if !is_error_status(self.parts.status.as_u16()) {
            return None;
        }
        Some(
            Error::new(Kind::Status)
                .with_status(self.parts.status)
                .with_url(self.url().clone())
                .with_headers(self.parts.headers.map().clone())
                .with_trail(self.parts.attempts, self.proxy().cloned()),
        )
    }

    /// Returns the request fingerprints, or `None` when auditing is off.
    #[cfg(feature = "scrape")]
    pub fn fingerprint(&self) -> Option<&crate::audit::Fingerprint> {
        let extras = self.parts.extras.as_deref()?;
        let tls = extras.audit_tls.as_ref()?;
        Some(extras.audit_cache.get_or_init(|| {
            Box::new(
                tls.for_request(
                    extras
                        .request_method
                        .as_ref()
                        .map_or("", http::Method::as_str),
                    self.parts.version,
                    &extras.request_headers,
                ),
            )
        }))
    }

    /// Returns the named header value as text, or `None` when it is absent or not visible ASCII.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.parts.headers.get_str(name)
    }
}

impl fmt::Debug for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let chain: Vec<String> = self
            .redirect_chain()
            .iter()
            .map(|url| redact(url.as_str()))
            .collect();
        let req_headers = self.request_headers_slice();
        f.debug_struct("Response")
            .field("status", &self.parts.status)
            .field("version", &self.parts.version)
            .field("url", &redact(self.url().as_str()))
            .field("redirect_chain", &chain)
            .field(
                "headers",
                &masked(
                    self.parts
                        .headers
                        .map()
                        .iter()
                        .map(|(k, v)| (k.as_str(), v.as_bytes())),
                ),
            )
            .field(
                "trailers",
                &masked(self.trailers().map(|(k, v)| (k.as_str(), v.as_bytes()))),
            )
            .field(
                "request_headers",
                &masked(req_headers.iter().map(|(k, v)| (k.as_str(), v.as_bytes()))),
            )
            .field("timing", &self.parts.timing)
            .field("attempts", &self.parts.attempts)
            .field("proxy", &self.proxy().map(Url::as_str))
            .finish_non_exhaustive()
    }
}

#[cfg(all(test, feature = "scrape"))]
mod tests;
