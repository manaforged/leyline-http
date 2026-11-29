use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use bytes::{Buf, BufMut, Bytes};

use super::FastPoll;
use crate::core::Protocol;
use crate::core::request::DraftBox;
use crate::core::response::Response;
use crate::core::session::Session;
use crate::error::{BodyLimit, Result};
use crate::pool::H1Slot;
use crate::pool::h1::parse::{
    Buffered, READ_SLAB_MIN_SPARE, READ_SLAB_SIZE, buffered_body, final_head, has_excess,
    headers_too_large, read_h1_body,
};
use crate::pool::h1::{
    FRESH_PROBE_SKIP, H1Error, H1Head, closed, compute_reusable, conn_is_live,
    encode_bare_h1_request, h1_key,
};
use crate::pool::types::{Counter, H1Permit};
use crate::trace;
use crate::wire::h1::{BodyFraming, HeaderEnd, MAX_H1_HEADER_BYTES, malformed, scan_header_end};
use crate::wire::{
    Fields, ResponseState, ResponseTiming, Scheme, TlsInfo, TransportBody, TransportResponse,
};

const MAX_CACHED_H1_HEAD_BYTES: usize = 2048;

fn head_fingerprint(raw: &[u8], is_head: bool) -> u64 {
    use std::hash::BuildHasher;
    foldhash::fast::FixedState::default().hash_one((is_head, raw)) | 1
}

#[derive(Clone, Copy)]
enum Phase {
    Writing,
    Flushing,
    Reading,
}

pub(in crate::core::session) struct FastH1 {
    attempt: Option<DraftBox>,
    permit: Option<H1Permit>,
    slot: Option<H1Slot>,
    tls: Option<TlsInfo>,
    started: Instant,
    written: usize,
    head_bytes: usize,
    response_state: ResponseState,
    phase: Phase,
    client_asked_close: bool,
    protocol: Protocol,
    scheme: Scheme,
}

impl FastH1 {
    pub(in crate::core::session) fn poll_step(
        self: Pin<&mut Self>,
        session: &Session,
        cx: &mut Context<'_>,
    ) -> FastPoll {
        let this = self.get_mut();
        loop {
            match this.phase {
                Phase::Writing => {
                    let slot = &mut *this
                        .slot
                        .as_mut()
                        .expect("invariant: FastH1 polled after completion")
                        .inner;
                    let written = this.written;
                    match Pin::new(slot.io.as_mut()).poll_write(cx, &slot.buf[written..]) {
                        Poll::Pending => return FastPoll::Pending,
                        Poll::Ready(Ok(0)) => {
                            return this.fail_io(
                                session,
                                std::io::Error::from(std::io::ErrorKind::WriteZero),
                            );
                        }
                        Poll::Ready(Ok(n)) => {
                            this.written += n;
                            if this.written >= slot.buf.len() {
                                this.phase = Phase::Flushing;
                            }
                        }
                        Poll::Ready(Err(err)) => return this.fail_io(session, err),
                    }
                }
                Phase::Flushing => {
                    let slot = &mut *this
                        .slot
                        .as_mut()
                        .expect("invariant: FastH1 polled after completion")
                        .inner;
                    match Pin::new(slot.io.as_mut()).poll_flush(cx) {
                        Poll::Pending => return FastPoll::Pending,
                        Poll::Ready(Ok(())) => {
                            slot.buf.clear();
                            this.phase = Phase::Reading;
                        }
                        Poll::Ready(Err(err)) => return this.fail_io(session, err),
                    }
                }
                Phase::Reading => {
                    let slot = &mut *this
                        .slot
                        .as_mut()
                        .expect("invariant: FastH1 polled after completion")
                        .inner;
                    if !slot.buf.is_empty() {
                        match scan_header_end(&slot.buf) {
                            HeaderEnd::Found(header_end) => {
                                let body_start = header_end + 4;
                                this.head_bytes += body_start;
                                if this.head_bytes > MAX_H1_HEADER_BYTES {
                                    return this.fail_h1(session, headers_too_large());
                                }
                                let method = &this
                                    .attempt
                                    .as_ref()
                                    .expect("invariant: FastH1 has attempt")
                                    .method;
                                let is_head = *method == http::Method::HEAD;
                                if this.head_bytes == body_start
                                    && let Some(cached) = &slot.last_resp
                                    && cached.is_head == is_head
                                    && cached.fields.raw_bytes() == Some(&slot.buf[..header_end])
                                {
                                    let headers = Fields::shared(Arc::clone(&cached.fields));
                                    let status = cached.status;
                                    let minor = cached.minor;
                                    let framing = cached.framing;
                                    slot.buf.advance(body_start);
                                    let initial_body = std::mem::take(&mut slot.buf);
                                    let head = H1Head {
                                        status,
                                        headers,
                                        minor,
                                        framing,
                                        initial_body,
                                    };
                                    return this.finish_head(session, head);
                                }
                                match final_head(
                                    &slot.buf[..header_end],
                                    method,
                                    &mut this.response_state,
                                ) {
                                    Ok(Some((status, minor, framing, seen))) => {
                                        let cached_shared = if this.head_bytes == body_start
                                            && header_end <= MAX_CACHED_H1_HEAD_BYTES
                                        {
                                            let fp =
                                                head_fingerprint(&slot.buf[..header_end], is_head);
                                            if slot.last_resp_hash == fp {
                                                let shared = crate::wire::SharedFields::from_raw(
                                                    &slot.buf[..header_end],
                                                    seen,
                                                );
                                                slot.buf.advance(body_start);
                                                slot.last_resp =
                                                    Some(crate::pool::types::CachedH1Resp {
                                                        fields: Arc::clone(&shared),
                                                        is_head,
                                                        status,
                                                        minor,
                                                        framing,
                                                    });
                                                Some(shared)
                                            } else {
                                                slot.last_resp_hash = fp;
                                                None
                                            }
                                        } else {
                                            None
                                        };
                                        let headers = match cached_shared {
                                            Some(shared) => Fields::shared(shared),
                                            None => {
                                                let raw = slot.buf.split_to(header_end).freeze();
                                                slot.buf.advance(4);
                                                Fields::raw(raw, seen)
                                            }
                                        };
                                        let initial_body = std::mem::take(&mut slot.buf);
                                        let head = H1Head {
                                            status,
                                            headers,
                                            minor,
                                            framing,
                                            initial_body,
                                        };
                                        return this.finish_head(session, head);
                                    }
                                    Ok(None) => {
                                        slot.buf.advance(body_start);
                                        continue;
                                    }
                                    Err(err) => {
                                        return this.fail_h1(session, H1Error::Request(err));
                                    }
                                }
                            }
                            HeaderEnd::BareLf => {
                                return this.fail_h1(
                                    session,
                                    H1Error::Request(malformed(
                                        "HTTP/1.1 head has a bare LF line ending",
                                    )),
                                );
                            }
                            HeaderEnd::Incomplete => {}
                        }
                        if slot.buf.len() > MAX_H1_HEADER_BYTES {
                            return this.fail_h1(session, headers_too_large());
                        }
                    }
                    if slot.buf.capacity() - slot.buf.len() < READ_SLAB_MIN_SPARE {
                        slot.buf.reserve(READ_SLAB_SIZE);
                    }
                    let mut limited = (&mut slot.buf).limit(READ_SLAB_MIN_SPARE);
                    match tokio_util::io::poll_read_buf(
                        Pin::new(slot.io.as_mut()),
                        cx,
                        &mut limited,
                    ) {
                        Poll::Pending => return FastPoll::Pending,
                        Poll::Ready(Ok(0)) => {
                            return this.fail_h1(session, closed("before HTTP/1.1 headers"));
                        }
                        Poll::Ready(Ok(_)) => {}
                        Poll::Ready(Err(err)) => return this.fail_io(session, err),
                    }
                }
            }
        }
    }

    fn finish_head(&mut self, session: &Session, mut head: H1Head) -> FastPoll {
        let attempt = self
            .attempt
            .take()
            .expect("invariant: FastH1 polled after completion");
        let mut slot = self
            .slot
            .take()
            .expect("invariant: FastH1 polled after completion");
        let tls = self
            .tls
            .take()
            .expect("invariant: FastH1 polled after completion");
        let permit = self.permit.take();

        let url = attempt
            .url
            .as_ref()
            .expect("invariant: send stores the prepared URL before the attempt");
        let host = url.host_str().unwrap_or("");
        trace::head(host, head.status, http::Version::HTTP_11, &head.headers);

        let reusable = compute_reusable(self.client_asked_close, head.headers.seen(), head.minor)
            && !matches!(head.framing, BodyFraming::ToClose);
        let body_limit = BodyLimit::session(attempt.carry.body_rules.max_body_size);
        let excess = has_excess(head.framing, head.initial_body.len());

        let Some(body) = buffered_body(&mut head, body_limit) else {
            let owned = session.clone();
            let started = self.started;
            let protocol = self.protocol;
            let scheme = self.scheme;
            return FastPoll::Fallback(Box::pin(async move {
                owned
                    .finish_fast_h1_body(
                        attempt, slot, head, tls, permit, reusable, started, protocol, scheme,
                    )
                    .await
            }));
        };

        let now = Instant::now();
        if reusable && !excess {
            slot.inner.buf = head.initial_body;
            if let Some(entry) = permit
                .as_ref()
                .map(H1Permit::entry)
                .filter(|e| !e.is_detached())
            {
                session
                    .inner
                    .pool
                    .return_h1_entry(entry, slot, tls.clone(), now);
            } else if let Ok((h, port)) = url.host_port() {
                let key = h1_key(
                    &session.inner.pool,
                    self.scheme,
                    h,
                    port,
                    None,
                    self.protocol == Protocol::Http1,
                );
                session
                    .inner
                    .pool
                    .return_h1_direct(None, &key, slot, tls.clone());
            }
        }
        drop(permit);

        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::Span::current().record("pool.hit", true);
        }

        let status = match crate::wire::status(head.status) {
            Ok(s) => s,
            Err(e) => return FastPoll::Ready(Err(e)),
        };
        let elapsed = now.saturating_duration_since(self.started);
        let mut leg = TransportResponse::new(
            http::Version::HTTP_11,
            status,
            head.headers,
            http::HeaderMap::new(),
            TransportBody::Buffered(body),
        );
        leg.tls = Some(tls);
        leg.timing = ResponseTiming::measured(
            None,
            ResponseTiming::span(elapsed),
            ResponseTiming::span(elapsed),
        );
        session.finish_fast_response(attempt, leg, self.protocol)
    }

    #[cold]
    fn fail_io(&mut self, session: &Session, err: std::io::Error) -> FastPoll {
        self.fail_h1(session, H1Error::from(err))
    }

    #[cold]
    fn fail_h1(&mut self, session: &Session, err: H1Error) -> FastPoll {
        self.slot = None;
        self.tls = None;
        self.permit = None;
        let attempt = self
            .attempt
            .take()
            .expect("invariant: FastH1 polled after completion");
        match session.handle_fast_h1_error(attempt, err, self.protocol, self.scheme) {
            Ok(fallback) => FastPoll::Fallback(fallback),
            Err(error) => FastPoll::Ready(Err(error)),
        }
    }
}

impl Session {
    #[cold]
    fn handle_fast_h1_error(
        &self,
        mut attempt: DraftBox,
        err: H1Error,
        protocol: Protocol,
        scheme: Scheme,
    ) -> std::result::Result<
        Pin<Box<dyn std::future::Future<Output = Result<Response>> + Send>>,
        crate::error::Error,
    > {
        let is_conn = matches!(err, H1Error::Connection(_));
        let error = err.into_error();
        if is_conn {
            if let Some(url) = attempt.url.as_ref()
                && let Ok((host, port)) = url.host_port()
            {
                let key = h1_key(
                    &self.inner.pool,
                    scheme,
                    host,
                    port,
                    None,
                    protocol == Protocol::Http1,
                );
                self.inner
                    .pool
                    .stale_hit(&key, http::Version::HTTP_11, &error);
            }
            self.inner.pool.note(Counter::EvictionsDead);
            if !attempt.carry.retrying {
                attempt.carry.retrying = true;
                return Ok(self.execute_fallback(attempt, protocol, None));
            }
        }
        Err(error)
    }
}

struct CachedH1Head {
    header_id: u64,
    url: Arc<url::Url>,
    is_head: bool,
    preset: Option<crate::profile::RequestKind>,
    wire: Bytes,
    client_asked_close: bool,
}

#[derive(Default)]
pub(in crate::core::session) struct FastH1HeadCache(std::sync::OnceLock<CachedH1Head>);

impl Clone for FastH1HeadCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl CachedH1Head {
    fn matches(
        &self,
        header_id: u64,
        is_head: bool,
        preset: Option<crate::profile::RequestKind>,
        url: &Arc<url::Url>,
    ) -> bool {
        self.header_id == header_id
            && self.is_head == is_head
            && self.preset == preset
            && (Arc::ptr_eq(&self.url, url) || self.url.as_str() == url.as_str())
    }
}

thread_local! {
    static LAST_H1_HEAD: std::cell::RefCell<[Option<CachedH1Head>; 8]> =
        const { std::cell::RefCell::new([const { None }; 8]) };
}

fn cached_h1_head_lookup(
    primary: &FastH1HeadCache,
    header_id: u64,
    is_head: bool,
    preset: Option<crate::profile::RequestKind>,
    url: &Arc<url::Url>,
    dst: &mut bytes::BytesMut,
) -> Option<bool> {
    let c = primary.0.get()?;
    if c.matches(header_id, is_head, preset, url) {
        dst.extend_from_slice(&c.wire);
        return Some(c.client_asked_close);
    }
    LAST_H1_HEAD.with_borrow(|slots| {
        for c in slots.iter().flatten() {
            if c.matches(header_id, is_head, preset, url) {
                dst.extend_from_slice(&c.wire);
                return Some(c.client_asked_close);
            }
        }
        None
    })
}

fn cached_h1_head_store(
    primary: &FastH1HeadCache,
    header_id: u64,
    is_head: bool,
    preset: Option<crate::profile::RequestKind>,
    url: &Arc<url::Url>,
    wire: &[u8],
    client_asked_close: bool,
) {
    let entry = CachedH1Head {
        header_id,
        url: Arc::clone(url),
        is_head,
        preset,
        wire: Bytes::copy_from_slice(wire),
        client_asked_close,
    };
    if let Err(entry) = primary.0.set(entry) {
        LAST_H1_HEAD.with_borrow_mut(|slots| {
            slots.rotate_right(1);
            slots[0] = Some(entry);
        });
    }
}

impl Session {
    pub(in crate::core::session) fn try_fast_h1(
        &self,
        attempt: DraftBox,
        protocol: Protocol,
        now: Instant,
    ) -> std::result::Result<FastH1, DraftBox> {
        if !matches!(protocol, Protocol::Http1 | Protocol::Auto)
            || !self.can_use_fast_path(&attempt)
        {
            return Err(attempt);
        }
        let Some(url) = attempt.url.as_ref() else {
            return Err(attempt);
        };
        if self.check_https_only(url.origin_url()).is_err() {
            return Err(attempt);
        }
        let Some(scheme) = url.scheme() else {
            return Err(attempt);
        };
        if scheme == Scheme::Http && self.hsts_upgrade(&url.to_url()).scheme() != "http" {
            return Err(attempt);
        }
        if !self.has_no_proxy_rules()
            && !matches!(self.proxy_for(&url.to_url(), None), Ok(None))
        {
            return Err(attempt);
        }
        let Ok((host, port)) = url.host_port() else {
            return Err(attempt);
        };
        let key = h1_key(
            &self.inner.pool,
            scheme,
            host,
            port,
            None,
            protocol == Protocol::Http1,
        );
        self.inner.pool.evict_idle(now);
        let Some((permit, mut slot, tls, idle)) =
            self.inner.pool.checkout_h1_with_permit(&key, now)
        else {
            return Err(attempt);
        };
        let fresh_ok = !attempt.carry.retrying && idle < FRESH_PROBE_SKIP;
        if !(fresh_ok || conn_is_live(slot.inner.io.as_mut(), attempt.carry.retrying)) {
            self.inner.pool.note(Counter::StaleProbed);
            drop(slot);
            drop(permit);
            return Err(attempt);
        }
        let header_id = self.inner.header_id.get();
        let is_head = attempt.method == http::Method::HEAD;
        let client_asked_close = if attempt.headers.is_empty()
            && let Some(full) = url.as_full()
            && let Some(close) = cached_h1_head_lookup(
                &self.inner.fast_h1_head,
                header_id,
                is_head,
                attempt.carry.preset,
                full,
                &mut slot.inner.buf,
            )
        {
            close
        } else {
            let base = self.fast_headers_for_target(
                url,
                &attempt.method,
                &attempt.body,
                attempt.carry.preset,
            );
            let start = slot.inner.buf.len();
            let encoded = if !attempt.headers.is_empty() && self.can_append_extra(&base, &attempt.headers) {
                encode_bare_h1_request(
                    &mut slot.inner.buf,
                    &attempt.method,
                    url,
                    &base,
                    Some(&attempt.headers),
                )
            } else {
                let Some(headers) = self.fast_headers_with_extra(
                    url.origin_url(),
                    &attempt.method,
                    &attempt.body,
                    attempt.carry.preset,
                    &attempt.headers,
                ) else {
                    self.inner
                        .pool
                        .return_h1_direct(Some(permit.entry()), &key, slot, tls);
                    drop(permit);
                    return Err(attempt);
                };
                encode_bare_h1_request(&mut slot.inner.buf, &attempt.method, url, &headers, None)
            };
            let Ok(Some(client_asked_close)) = encoded else {
                slot.inner.buf.truncate(start);
                self.inner
                    .pool
                    .return_h1_direct(Some(permit.entry()), &key, slot, tls);
                drop(permit);
                return Err(attempt);
            };
            let can_cache = attempt.headers.is_empty() && base.shared_block().is_some();
            if can_cache && let Some(full) = url.as_full() {
                cached_h1_head_store(
                    &self.inner.fast_h1_head,
                    header_id,
                    is_head,
                    attempt.carry.preset,
                    full,
                    &slot.inner.buf[start..],
                    client_asked_close,
                );
            }
            client_asked_close
        };
        self.inner
            .pool
            .note_checkout(crate::pool::types::Proto::H1, true);
        if self.traces() {
            trace::connect(host, port, true, tls.remote_addr);
            trace::sent(
                host,
                attempt.method.as_str(),
                url.request_target(),
                http::Version::HTTP_11,
            );
        }
        Ok(FastH1 {
            attempt: Some(attempt),
            permit: Some(permit),
            slot: Some(slot),
            tls: Some(tls),
            started: now,
            written: 0,
            head_bytes: 0,
            response_state: ResponseState::default(),
            phase: Phase::Writing,
            client_asked_close,
            protocol,
            scheme,
        })
    }

    #[cold]
    #[expect(
        clippy::too_many_arguments,
        reason = "cold body continuation transfers owned FastH1 state off the inline future"
    )]
    async fn finish_fast_h1_body(
        &self,
        attempt: DraftBox,
        mut slot: H1Slot,
        mut head: H1Head,
        tls: TlsInfo,
        permit: Option<H1Permit>,
        reusable: bool,
        started: Instant,
        protocol: Protocol,
        scheme: Scheme,
    ) -> Result<Response> {
        let body_limit = BodyLimit::session(attempt.carry.body_rules.max_body_size);
        let Buffered {
            body,
            trailers,
            excess,
        } = match read_h1_body(slot.inner.io.as_mut(), &mut head, body_limit).await {
            Ok(buffered) => buffered,
            Err(err) => {
                drop(slot);
                drop(permit);
                return match self.handle_fast_h1_error(attempt, err, protocol, scheme) {
                    Ok(fallback) => fallback.await,
                    Err(error) => Err(error),
                };
            }
        };
        let url = attempt
            .url
            .as_ref()
            .expect("invariant: send stores the prepared URL before the attempt");
        if reusable
            && !excess
            && let Ok((h, port)) = url.host_port()
        {
            let key = h1_key(
                &self.inner.pool,
                scheme,
                h,
                port,
                None,
                protocol == Protocol::Http1,
            );
            slot.inner.buf = head.initial_body;
            self.inner.pool.return_h1_direct(
                permit.as_ref().map(H1Permit::entry),
                &key,
                slot,
                tls.clone(),
            );
        }
        drop(permit);
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::Span::current().record("pool.hit", true);
        }
        let status = crate::wire::status(head.status)?;
        let elapsed = Instant::now().saturating_duration_since(started);
        let mut leg = TransportResponse::new(
            http::Version::HTTP_11,
            status,
            head.headers,
            trailers,
            TransportBody::Buffered(body),
        );
        leg.tls = Some(tls);
        leg.timing = ResponseTiming::measured(
            None,
            ResponseTiming::span(elapsed),
            ResponseTiming::span(elapsed),
        );
        match self.finish_fast_response(attempt, leg, protocol) {
            FastPoll::Ready(res) => res,
            FastPoll::Fallback(fut) => fut.await,
            FastPoll::Pending => unreachable!("finish_fast_response never returns Pending"),
        }
    }
}
