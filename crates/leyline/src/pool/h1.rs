use std::borrow::Cow;
use std::convert::Infallible;
use std::io;
use std::ops::ControlFlow;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::StreamExt;
use http::Method;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

use super::Prepared;
use crate::deadline::within;
use crate::error::BodyLimit;
use crate::error::{Error, Kind};
use crate::h2::H2Config;
use crate::tls::FingerprintConnector;
use crate::wire::Body;
use crate::wire::Failure;
use crate::wire::ResponseTiming;
use crate::wire::{ErrorBudget, ResponseMode};
use crate::wire::{Scheme, check_framing, is_idempotent};
use crate::wire::{TransportBody, TransportResponse};

use crate::pool::send::{
    Attempt, LegTrace, Reopened, Sent, not_resendable, note_stale, resend, resending,
};
use crate::pool::types::{Counter, LegKind, Opened};
use crate::pool::types::{H1_ONLY_LANE, PoolKey};
use crate::pool::{H1Slot, Pool};
use crate::profile::Carrier;
use crate::wire::HeaderPair;
use crate::wire::RequestHeaders;
use crate::wire::TlsInfo;

pub trait H1Io: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T> H1Io for T where T: AsyncRead + AsyncWrite + Send + Unpin + 'static {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum H1Target {
    OriginForm,
    AbsoluteForm,
}

/// A failed HTTP/1.1 exchange, classed where it failed.
#[derive(Debug)]
pub(crate) enum H1Error {
    Connection(Error),
    Request(Error),
}

impl H1Error {
    fn failure(&self) -> Failure {
        match self {
            Self::Connection(_) => Failure::Connection,
            Self::Request(_) => Failure::Request,
        }
    }

    pub(crate) fn into_error(self) -> Error {
        match self {
            Self::Connection(error) | Self::Request(error) => error,
        }
    }
}

impl From<io::Error> for H1Error {
    fn from(e: io::Error) -> Self {
        let error = Error::from(e);
        if error.cause() == Kind::Io
            && error.io().is_some()
            && !error.is_body_limit()
            && !is_malformed(&error)
        {
            Self::Connection(error)
        } else {
            Self::Request(error)
        }
    }
}

impl From<Error> for H1Error {
    fn from(error: Error) -> Self {
        Self::Request(error)
    }
}

pub(crate) fn closed(message: &str) -> H1Error {
    let source = io::Error::new(
        io::ErrorKind::UnexpectedEof,
        format!("connection closed: {message}"),
    );
    H1Error::Connection(Error::new(Kind::Io).with_source(source))
}

pub(crate) fn conn_is_live(io: &mut dyn H1Io, strict: bool) -> bool {
    use std::task::{Context, Poll};
    use tokio::io::ReadBuf;

    let mut probe = [0u8; 1];
    let mut buf = ReadBuf::new(&mut probe);
    let mut cx = Context::from_waker(std::task::Waker::noop());
    match crate::net::probing(strict, || Pin::new(io).poll_read(&mut cx, &mut buf)) {
        Poll::Pending => true,
        Poll::Ready(Ok(())) => false,
        Poll::Ready(Err(_)) => false,
    }
}

pub(crate) const FRESH_PROBE_SKIP: std::time::Duration = std::time::Duration::from_millis(50);

fn checkout_live_h1(
    pool: &Arc<Pool>,
    key: &PoolKey,
    strict: bool,
    now: Instant,
    skip_fresh_probe: bool,
) -> Option<(H1Slot, TlsInfo, Arc<crate::pool::types::H1Entry>)> {
    while let Some((mut slot, tls, idle, entry)) = pool.checkout_h1_aged(key, now) {
        if (skip_fresh_probe && idle < FRESH_PROBE_SKIP)
            || conn_is_live(slot.inner.io.as_mut(), strict)
        {
            return Some((slot, tls, entry));
        }
        pool.note(Counter::StaleProbed);
    }
    None
}

#[cfg(feature = "bench-internals")]
#[expect(
    clippy::too_many_arguments,
    reason = "flat per-request wire fields across one internal call path"
)]
pub async fn send_request_h1_pooled(
    pool: &Arc<Pool>,
    connector: &FingerprintConnector,
    method: &str,
    url: &url::Url,
    headers: Vec<(String, String)>,
    body: Body,
    proxy: Option<&crate::net::ProxyUrl>,
    stream: bool,
) -> Result<TransportResponse, Error> {
    let method = Method::from_bytes(method.as_bytes())
        .ok()
        .ok_or_else(|| invalid_method(method))?;
    let url = Arc::new(url.clone());
    let req = Prepared {
        method: &method,
        url: &url,
        headers: headers
            .into_iter()
            .map(|(name, value)| (name.into(), value.into()))
            .collect::<Vec<_>>()
            .into(),
        body,
        proxy,
        response: ResponseMode::from(stream),
        body_limit: BodyLimit::session(crate::wire::DEFAULT_MAX_BODY_SIZE),
        stale_resend: true,
        early_hints: None,
    };
    send_http1(pool, connector, req).await
}

struct H1Request<'a> {
    scheme: Scheme,
    host: &'a str,
    port: u16,
    method: &'a Method,
    url: &'a url::Url,
    headers: RequestHeaders,
    proxy: Option<&'a crate::net::ProxyUrl>,
    target: H1Target,
    response: ResponseMode,
    body_limit: BodyLimit,
    stale_resend: bool,
    early_hints: Option<&'a crate::wire::EarlyHints>,
}

impl<'a> H1Request<'a> {
    fn new(req: Prepared<'a>) -> Result<(Self, Body), Error> {
        let Prepared {
            method,
            url,
            headers,
            body,
            proxy,
            response,
            body_limit,
            stale_resend,
            early_hints,
        } = req;
        check_framing(&headers)?;
        let (host, port) = crate::wire::host_port(url)?;
        let scheme = Scheme::of(url).ok_or_else(|| {
            Error::config(format!(
                "unsupported URL scheme for HTTP/1.1: {}",
                url.scheme()
            ))
        })?;
        let (target, headers) = h1_target(scheme, proxy, headers);
        let request = Self {
            scheme,
            host,
            port,
            method,
            url,
            headers,
            proxy,
            target,
            response,
            body_limit,
            stale_resend,
            early_hints,
        };
        Ok((request, body))
    }
}

fn h1_target(
    scheme: Scheme,
    proxy: Option<&crate::net::ProxyUrl>,
    mut headers: RequestHeaders,
) -> (H1Target, RequestHeaders) {
    let (target, extra) = proxy_target(scheme, proxy);
    if target == H1Target::OriginForm && headers.h1_lines().is_some() {
        return (target, headers);
    }
    let pairs = headers.to_mut();
    pairs.retain(|(k, v)| crate::wire::sent_on(http::Version::HTTP_11, k, v));
    for (name, value) in extra {
        pairs.push((
            std::borrow::Cow::Owned(name),
            crate::header_str::HeaderStr::from(value),
        ));
    }
    (target, headers)
}

fn proxy_target(
    scheme: Scheme,
    proxy: Option<&crate::net::ProxyUrl>,
) -> (H1Target, Vec<(String, String)>) {
    let Some(proxy_url) = proxy.filter(|_| scheme == Scheme::Http) else {
        return (H1Target::OriginForm, Vec::new());
    };
    if proxy_url.scheme().is_socks() {
        return (H1Target::OriginForm, Vec::new());
    }
    let mut extra = Vec::new();
    if let Some(credentials) = proxy_url.basic_auth_header() {
        extra.push(("Proxy-Authorization".to_owned(), credentials));
    }
    extra.extend(proxy_url.headers().iter().cloned());
    (H1Target::AbsoluteForm, extra)
}

pub(crate) fn h1_key(
    pool: &Pool,
    scheme: Scheme,
    host: &str,
    port: u16,
    proxy: Option<&crate::net::ProxyUrl>,
    h1_only_lane: bool,
) -> PoolKey {
    let mut key = pool.key(scheme, host, port, proxy, Carrier::Tcp);
    if h1_only_lane && scheme.is_secure() {
        key.lane = H1_ONLY_LANE;
    }
    key
}

pub(super) async fn send_h1<W: Copy + Send>(
    pool: &Arc<Pool>,
    connector: &FingerprintConnector,
    offer: Option<(&H2Config, W)>,
    req: Prepared<'_>,
    opened: Option<Opened<H1Slot>>,
) -> Result<H1Outcome<W>, Error> {
    let (req, body) = H1Request::new(req)?;
    let checked: &[HeaderPair] = match req.headers.h1_lines() {
        Some(_) => &[],
        None => &req.headers,
    };
    validate(req.method, checked)?;
    let key = h1_key(
        pool,
        req.scheme,
        req.host,
        req.port,
        req.proxy,
        offer.is_none(),
    );
    let resendable = req.stale_resend && !body.is_stream() && is_idempotent(req.method);
    let now = Instant::now();
    pool.evict_idle(now);
    let (permit, started, first, h1_entry) = if opened.is_none()
        && let Some((permit, mut slot, tls, idle)) = pool.checkout_h1_with_permit(&key, now)
    {
        if (resendable && idle < FRESH_PROBE_SKIP)
            || conn_is_live(slot.inner.io.as_mut(), !resendable)
        {
            pool.note_checkout(crate::pool::types::Proto::H1, true);
            let entry = Arc::clone(permit.entry());
            (
                crate::pool::types::H1LegPermit::Fast(permit),
                now,
                Some(Opened {
                    started: now,
                    ..Opened::pooled((slot, tls))
                }),
                Some(entry),
            )
        } else {
            pool.note(Counter::StaleProbed);
            let (started, first, h1_entry) = first_leg(pool, &key, None, !resendable, now);
            (
                crate::pool::types::H1LegPermit::Fast(permit),
                started,
                first,
                h1_entry,
            )
        }
    } else {
        let permit = match pool.try_acquire_h1_permit_fast(&key) {
            Some(permit) => permit,
            None => Box::pin(pool.acquire_h1_permit_slow(&key)).await?,
        };
        let now = Instant::now();
        pool.evict_idle(now);
        let (started, first, h1_entry) = first_leg(pool, &key, opened, !resendable, now);
        (
            crate::pool::types::H1LegPermit::Owned(permit),
            started,
            first,
            h1_entry,
        )
    };
    let exchange = &Exchange {
        pool,
        key: &key,
        h1_entry: h1_entry.as_ref(),
        req: &req,
        started,
        parked: first.as_ref().is_some_and(|o| o.leg() == LegKind::Fresh),
    };
    let trace = LegTrace {
        host: req.host,
        port: req.port,
        method: req.method,
        path: crate::util::request_target(req.url),
        version: http::Version::HTTP_11,
    };
    let key = &key;
    let reply = resending(
        &trace,
        first,
        body,
        move |opened, body, first| exchange.send(opened, body, first),
        move |body| Box::pin(reopen(pool, key, connector, offer, body)),
    )
    .await?;
    match reply {
        Reply::Answered(delivered) => Ok(H1Outcome::Response(delivered.respond(permit))),
        Reply::Upgraded(upgrade) => {
            let Upgrade {
                opened,
                body,
                offered,
            } = *upgrade;
            Ok(H1Outcome::Upgraded {
                opened,
                body,
                _offered: offered,
            })
        }
    }
}

/// Opens one HTTP/1.1 connection and parks it in `pool` when none is already idle.
pub(crate) async fn warm_h1(
    pool: &Arc<Pool>,
    connector: &FingerprintConnector,
    scheme: Scheme,
    host: &str,
    port: u16,
    proxy: Option<&crate::net::ProxyUrl>,
    h2_offer: Option<&H2Config>,
) -> Result<(), Error> {
    let key = h1_key(pool, scheme, host, port, proxy, h2_offer.is_none());
    let Some(_permit) = pool.try_acquire_h1_permit(&key) else {
        return Ok(());
    };
    let now = Instant::now();
    pool.evict_idle(now);
    if let Some((slot, tls, entry)) = checkout_live_h1(pool, &key, false, now, false) {
        pool.return_h1_direct(Some(&entry), &key, slot, tls);
        return Ok(());
    }
    match dial::open_new(pool, &key, connector, h2_offer.map(|cfg| (cfg, ()))).await? {
        dial::Dialed::H1(io, tls) => {
            pool.install_h1(&key, H1Slot::new(io), tls);
            Ok(())
        }
        dial::Dialed::H2(_, _, ()) => Ok(()),
    }
}

/// Sends one request over HTTP/1.1 on a dial that never offers h2.
pub(crate) async fn send_http1(
    pool: &Arc<Pool>,
    connector: &FingerprintConnector,
    req: Prepared<'_>,
) -> Result<TransportResponse, Error> {
    let H1Outcome::Response(response) =
        send_h1(pool, connector, None::<(&H2Config, Infallible)>, req, None).await?;
    Ok(response)
}

async fn reopen<W: Copy + Send>(
    pool: &Pool,
    key: &PoolKey,
    connector: &FingerprintConnector,
    offer: Option<(&H2Config, W)>,
    body: Body,
) -> Result<Reopened<H1Slot, Reply<W>>, Error> {
    let started = Instant::now();
    Ok(match open_new(pool, key, connector, offer).await? {
        Dialed::H1(io, tls) => {
            ControlFlow::Continue((Opened::fresh((H1Slot::new(io), tls), started), body))
        }
        Dialed::H2(conn, tls, offered) => ControlFlow::Break(Reply::Upgraded(Box::new(Upgrade {
            opened: Opened::fresh((conn, tls), started),
            body,
            offered,
        }))),
    })
}

fn resend_after_failure(
    pool: &Pool,
    key: &PoolKey,
    attempt: Attempt<'_>,
    replay: Option<Body>,
    error: H1Error,
) -> Result<Body, Error> {
    let failure = error.failure();
    let error = error.into_error();
    if note_stale(
        pool,
        key,
        http::Version::HTTP_11,
        failure,
        attempt.leg,
        &error,
    ) {
        pool.note(Counter::EvictionsDead);
    }
    resend(
        failure,
        attempt,
        replay,
        error,
        |error| not_resendable(error.into_io()),
        |error| error,
    )
}

pub(crate) struct H1Head {
    pub(crate) status: u16,
    pub(crate) headers: crate::wire::Fields,
    pub(crate) minor: u8,
    pub(crate) framing: BodyFraming,
    pub(crate) initial_body: bytes::BytesMut,
}

struct H1StreamPump {
    opened_at: Instant,
    io: Box<dyn H1Io>,
    permit: Option<crate::pool::types::H1LegPermit>,
    pool: Arc<Pool>,
    key: PoolKey,
    tls: TlsInfo,
    framing: BodyFraming,
    initial_body: Vec<u8>,
    reusable: bool,
    count_install: bool,
    drain_limit: u64,
    tx: mpsc::Sender<io::Result<Bytes>>,
}

mod dial;

mod legs;
pub(crate) mod parse;
mod read;
mod streaming;
mod wire;
use crate::util::header_contains_token;
#[cfg(feature = "bench-internals")]
pub use wire::floor;

use crate::wire::h1::*;
use dial::{Dialed, open_new};
pub(super) use legs::H1Outcome;
use legs::{Reply, Upgrade, first_leg};
use parse::*;
use read::*;
use streaming::*;
use wire::*;

#[cfg(feature = "websocket")]
pub(crate) use wire::upgrade_on_stream;
pub(crate) use wire::{compute_reusable, encode_bare_h1_request};

#[cfg(test)]
mod tests;
