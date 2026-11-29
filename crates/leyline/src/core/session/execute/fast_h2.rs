use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Instant;

use http::Method;
use url::Url;

use super::journey::Journey;
use super::{FullMode, H2DirectMode};
use crate::core::Protocol;
use crate::core::request::{Draft, DraftBox};
use crate::core::response::Response;
use crate::core::session::Session;
use crate::error::{BodyLimit, Result};
use crate::h2::H2Error;
use crate::h2::client::{H2Client, Head, ResponseRx};
use crate::pool::types::LegKind;
use crate::pool::{Attempt, answered, h2_failure, method_header, try_checkout_warm_h2};
use crate::profile::Carrier;
use crate::trace;
use crate::util::{is_redirect_status, redirect_target};
use crate::wire::{Body, BodyKind, ResponseMode, Scheme, TlsInfo, TransportResponse};

pub(in crate::core::session) enum FastPoll {
    Ready(Result<Response>),
    Fallback(Pin<Box<dyn Future<Output = Result<Response>> + Send>>),
    Pending,
}

pub(in crate::core::session) struct FastH2 {
    attempt: Option<DraftBox>,
    rx: ResponseRx,
    conn: H2Client,
    tls: Option<TlsInfo>,
    started: Instant,
    connect_ms: Option<u32>,
    lane: u8,
    protocol: Protocol,
}

impl FastH2 {
    pub(in crate::core::session) fn poll_step(
        mut self: Pin<&mut Self>,
        session: &Session,
        cx: &mut Context<'_>,
    ) -> FastPoll {
        let res = match Pin::new(&mut self.rx).poll(cx) {
            Poll::Pending => return FastPoll::Pending,
            Poll::Ready(res) => res,
        };
        let attempt = self
            .attempt
            .take()
            .expect("invariant: FastH2 polled after completion");
        let tls = self
            .tls
            .take()
            .expect("invariant: FastH2 polled after completion");
        match res {
            Ok(resp) => self.finish_ok(session, attempt, tls, resp),
            Err(err) => self.finish_err(session, attempt, err),
        }
    }

    #[inline]
    fn finish_ok(
        &self,
        session: &Session,
        attempt: DraftBox,
        tls: TlsInfo,
        resp: TransportResponse,
    ) -> FastPoll {
        if tracing::enabled!(tracing::Level::DEBUG) {
            tracing::Span::current().record("pool.hit", true);
        }
        let url = attempt
            .url
            .as_ref()
            .expect("invariant: send stores the prepared URL before the attempt");
        let host = url.host_str().unwrap_or("");
        let leg = answered(resp, host, tls, self.connect_ms, self.started, self.started);
        session.finish_fast_response(attempt, leg, self.protocol)
    }

    #[cold]
    fn finish_err(&self, session: &Session, mut attempt: DraftBox, err: H2Error) -> FastPoll {
        let url = attempt
            .url
            .as_ref()
            .expect("invariant: send stores the prepared URL before the attempt");
        let Ok((host, port)) = url.host_port() else {
            return FastPoll::Ready(Err(err.into()));
        };
        let mut key = session
            .inner
            .pool
            .key(Scheme::Https, host, port, None, Carrier::Tcp);
        key.lane = self.lane;
        let info = Attempt {
            leg: LegKind::Pooled,
            first: true,
            method: &attempt.method,
            stale_resend: !attempt.carry.retrying,
        };
        match session.inner.pool.resend(
            &key,
            &self.conn,
            h2_failure(&err),
            info,
            Some(Body::default()),
            err,
        ) {
            Ok(_) => {
                attempt.carry.retrying = true;
                FastPoll::Fallback(session.execute_fallback(attempt, self.protocol, None))
            }
            Err(e) => FastPoll::Ready(Err(e)),
        }
    }
}

struct CachedHead {
    header_id: u64,
    url: Arc<Url>,
    is_head: bool,
    preset: Option<crate::profile::RequestKind>,
    max_body_size: usize,
    head: Arc<Head>,
}

#[derive(Default)]
pub(in crate::core::session) struct FastH2HeadCache(std::sync::OnceLock<CachedHead>);

impl Clone for FastH2HeadCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl CachedHead {
    fn matches(
        &self,
        header_id: u64,
        is_head: bool,
        preset: Option<crate::profile::RequestKind>,
        url: &Arc<Url>,
        max_body_size: usize,
    ) -> bool {
        self.header_id == header_id
            && self.is_head == is_head
            && self.preset == preset
            && self.max_body_size == max_body_size
            && (Arc::ptr_eq(&self.url, url) || self.url.as_str() == url.as_str())
    }
}

fn cached_head_lookup(
    primary: &FastH2HeadCache,
    header_id: u64,
    is_head: bool,
    preset: Option<crate::profile::RequestKind>,
    url: &Arc<Url>,
    max_body_size: usize,
) -> Option<Arc<Head>> {
    let c = primary.0.get()?;
    if c.matches(header_id, is_head, preset, url, max_body_size) {
        return Some(Arc::clone(&c.head));
    }
    LAST_HEAD.with_borrow(|slots| {
        for c in slots.iter().flatten() {
            if c.matches(header_id, is_head, preset, url, max_body_size) {
                return Some(Arc::clone(&c.head));
            }
        }
        None
    })
}

fn cached_head_store(
    primary: &FastH2HeadCache,
    header_id: u64,
    is_head: bool,
    preset: Option<crate::profile::RequestKind>,
    url: &Arc<Url>,
    max_body_size: usize,
    head: &Arc<Head>,
) {
    let entry = CachedHead {
        header_id,
        url: Arc::clone(url),
        is_head,
        preset,
        max_body_size,
        head: Arc::clone(head),
    };
    if let Err(entry) = primary.0.set(entry) {
        LAST_HEAD.with_borrow_mut(|slots| {
            slots.rotate_right(1);
            slots[0] = Some(entry);
        });
    }
}

thread_local! {
    static LAST_HEAD: std::cell::RefCell<[Option<CachedHead>; 8]> =
        const { std::cell::RefCell::new([const { None }; 8]) };
}

impl Session {
    pub(super) fn can_use_fast_path(&self, attempt: &Draft) -> bool {
        self.inner.cache.is_none()
            && self.proxy_pool().is_none()
            && attempt.carry.proxy().is_none()
            && self.inner.inputs.credential.is_none()
            && self.has_no_host_limits()
            && self.inner.audit_tls.is_none()
            && attempt.carry.overrides.is_none()
            && matches!(attempt.body.0, BodyKind::Empty)
            && matches!(attempt.response, ResponseMode::Buffered)
            && matches!(attempt.method, Method::GET | Method::HEAD)
            && attempt.carry.header_order().is_none()
            && !(self.stores_cookies() && !self.inner.inputs.jar().is_empty())
            && self.session_referer().is_none()
            && !attempt.deadline.has_response_header()
    }

    pub(in crate::core::session) fn try_fast_h2(
        &self,
        mut attempt: DraftBox,
        protocol: Protocol,
        now: Instant,
    ) -> std::result::Result<FastH2, DraftBox> {
        if !matches!(protocol, Protocol::Http2 | Protocol::Auto)
            || !self.can_use_fast_path(&attempt)
        {
            return Err(attempt);
        }
        let Some(url) = attempt.url.as_ref().cloned() else {
            return Err(attempt);
        };
        let url = &url;
        if url.scheme() != Some(Scheme::Https)
            || (!self.has_no_proxy_rules()
                && !matches!(self.proxy_for(&url.to_url(), None), Ok(None)))
        {
            return Err(attempt);
        }
        let Ok((host, port)) = url.host_port() else {
            return Err(attempt);
        };
        let mut key = self
            .inner
            .pool
            .key(Scheme::Https, host, port, None, Carrier::Tcp);
        let Some(opened) = try_checkout_warm_h2(&self.inner.pool, &mut key, now) else {
            return Err(attempt);
        };
        let header_id = self.inner.header_id.get();
        let is_head = attempt.method == Method::HEAD;
        let max_body_size = attempt.carry.body_rules.max_body_size;
        let head: crate::h2::client::RequestHead = if attempt.headers.is_empty()
            && let Some(full) = url.as_full()
            && let Some(hit) = cached_head_lookup(
                &self.inner.fast_h2_head,
                header_id,
                is_head,
                attempt.carry.preset,
                full,
                max_body_size,
            )
        {
            hit.into()
        } else {
            let base = self.fast_headers_for_target(
                url,
                &attempt.method,
                &attempt.body,
                attempt.carry.preset,
            );
            if !attempt.headers.is_empty()
                && base.is_h2_ready()
                && self.can_append_extra(&base, &attempt.headers)
                && attempt.headers.iter().all(|(k, v)| {
                    *k != http::header::CONTENT_LENGTH
                        && *k != http::header::TRANSFER_ENCODING
                        && v.to_str()
                            .is_ok_and(|s| crate::wire::sent_on(http::Version::HTTP_2, k.as_str(), s))
                })
            {
                let method = method_header(&attempt.method);
                let extra = std::mem::take(&mut attempt.headers);
                crate::h2::client::RequestHead::pooled(
                    Head::from_target(
                        method,
                        url.clone(),
                        base,
                        BodyLimit::session(max_body_size),
                    )
                    .with_extra(extra),
                )
            } else {
                let Some(headers) = self.fast_headers_with_extra(
                    url.origin_url(),
                    &attempt.method,
                    &attempt.body,
                    attempt.carry.preset,
                    &attempt.headers,
                ) else {
                    return Err(attempt);
                };
                if !headers.is_h2_ready() {
                    return Err(attempt);
                }
                let can_cache = attempt.headers.is_empty() && headers.shared_block().is_some();
                if can_cache && let Some(full) = url.as_full() {
                    let head = Arc::new(Head::from_url(
                        method_header(&attempt.method),
                        Arc::clone(full),
                        headers,
                        BodyLimit::session(max_body_size),
                    ));
                    cached_head_store(
                        &self.inner.fast_h2_head,
                        header_id,
                        is_head,
                        attempt.carry.preset,
                        full,
                        max_body_size,
                        &head,
                    );
                    head.into()
                } else {
                    crate::h2::client::RequestHead::pooled(Head::from_target(
                        method_header(&attempt.method),
                        url.clone(),
                        headers,
                        BodyLimit::session(max_body_size),
                    ))
                }
            }
        };
        let rx = match opened
            .conn
            .try_send_buffered(head, Body::default(), opened.slot)
        {
            Ok(rx) => rx,
            Err((head, _)) => {
                if attempt.headers.is_empty()
                    && let crate::h2::client::RequestHead::Pooled(pooled) = head
                {
                    attempt.headers = pooled.into_inner().extra;
                }
                return Err(attempt);
            }
        };
        self.inner
            .pool
            .note_checkout(crate::pool::types::Proto::H2, true);
        if self.traces() {
            trace::connect(host, port, true, opened.tls.remote_addr);
            trace::sent(
                host,
                attempt.method.as_str(),
                url.request_target(),
                http::Version::HTTP_2,
            );
        }
        Ok(FastH2 {
            attempt: Some(attempt),
            rx,
            conn: opened.conn,
            tls: Some(opened.tls),
            started: now,
            connect_ms: opened.connect_ms,
            lane: opened.lane,
            protocol,
        })
    }

    #[inline]
    pub(super) fn finish_fast_response(
        &self,
        mut attempt: DraftBox,
        leg: TransportResponse,
        protocol: Protocol,
    ) -> FastPoll {
        let url = attempt
            .url
            .as_ref()
            .expect("invariant: send stores the prepared URL before the attempt");
        self.record_response_headers_target(&leg, url);
        let code = leg.status.as_u16();
        if is_redirect_status(code)
            && let Some(location) = redirect_target(code, leg.headers.map())
            && let Some(hop) = attempt
                .carry
                .redirect()
                .unwrap_or(&self.inner.inputs.redirect_policy)
                .approved_hop(code, &url.to_url(), &location, &[])
        {
            let location = location.into_owned();
            let session = self.clone();
            return FastPoll::Fallback(Box::pin(async move {
                session
                    .finish_fast_redirect(attempt, leg, hop, location, protocol)
                    .await
            }));
        }
        let url = attempt
            .url
            .take()
            .expect("invariant: send stores the prepared URL before the attempt");
        FastPoll::Ready(self.assemble_fast_response(
            leg,
            url,
            attempt.carry.body_rules,
            &attempt.deadline,
        ))
    }

    #[cold]
    pub(super) async fn finish_fast_redirect(
        &self,
        attempt: DraftBox,
        leg: TransportResponse,
        hop: Url,
        location: String,
        protocol: Protocol,
    ) -> Result<Response> {
        let url = attempt
            .url
            .as_ref()
            .expect("invariant: send stores the prepared URL before the attempt")
            .to_url();
        let code = leg.status.as_u16();
        let mut journey = Journey::begin(
            url,
            attempt.method.clone(),
            Body::default(),
            None,
            None,
            None,
        );
        journey.timing.add_leg(&leg.timing);
        drop(leg.body);
        journey.follow(hop, code, &location, Some(Body::default()), |u| {
            self.hsts_upgrade(u)
        })?;
        let redirect_policy = attempt
            .carry
            .redirect()
            .unwrap_or(&self.inner.inputs.redirect_policy);
        redirect_policy.check_hops(journey.chain.len())?;
        self.execute_fallback(attempt, protocol, Some(Box::new(journey)))
            .await
    }

    pub(in crate::core::session) fn execute_fallback(
        &self,
        attempt: DraftBox,
        protocol: Protocol,
        pre: Option<Box<Journey>>,
    ) -> Pin<Box<dyn Future<Output = Result<Response>> + Send>> {
        let session = self.clone();
        let direct = self.inner.cache.is_none() && self.proxy_pool().is_none();
        if direct && protocol == Protocol::Http2 {
            Box::pin(async move { session.execute_inner::<H2DirectMode>(attempt, pre).await })
        } else if direct && protocol == Protocol::Http1 {
            Box::pin(async move {
                session
                    .execute_inner::<super::H1DirectMode>(attempt, pre)
                    .await
            })
        } else {
            Box::pin(async move { session.execute_inner::<FullMode>(attempt, pre).await })
        }
    }
}
