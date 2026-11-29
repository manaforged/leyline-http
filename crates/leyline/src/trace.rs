use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Instant;

use futures_util::future::Either;

use crate::error::Error;
use crate::wire::ResponseTiming;

mod body;
mod event;
mod fanout;
mod metrics;
mod notes;
mod summary;

pub(crate) use body::BodyWatch;
pub use event::Event;
pub(crate) use fanout::Fanout;
pub use metrics::Metrics;
pub(crate) use notes::{note_browser, note_label, note_proxy};
pub(crate) use summary::{Answer, Finish, summary};

#[doc = include_str!("../docs/trace.md")]
pub trait Trace: Send + Sync + 'static {
    /// Receives one step of a traced request.
    fn event(&self, event: &Event<'_>);
}

#[derive(Clone)]
pub(crate) struct Ctx {
    hook: Arc<dyn Trace>,
    id: u64,
    start: Instant,
    root: (u64, Instant),
    notes: notes::SharedNotes,
}

tokio::task_local! {
    static CURRENT: Ctx;
}

static NEXT: AtomicU64 = AtomicU64::new(1);
static ACTIVE_TRACES: AtomicUsize = AtomicUsize::new(0);

struct ActiveTraceGuard;

impl Drop for ActiveTraceGuard {
    fn drop(&mut self) {
        ACTIVE_TRACES.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) fn scope<F>(
    hook: Option<&Arc<dyn Trace>>,
    fut: F,
) -> impl Future<Output = F::Output> + use<F>
where
    F: Future,
{
    match hook {
        Some(hook) => {
            ACTIVE_TRACES.fetch_add(1, Ordering::AcqRel);
            let guard = ActiveTraceGuard;
            let id = NEXT.fetch_add(1, Ordering::Relaxed);
            let start = Instant::now();
            let root = CURRENT.try_with(|outer| outer.root).unwrap_or((id, start));
            let ctx = Ctx {
                hook: Arc::clone(hook),
                id,
                start,
                root,
                notes: notes::SharedNotes::default(),
            };
            Either::Left(Box::pin(async move {
                let _guard = guard;
                CURRENT.scope(ctx, fut).await
            }))
        }
        None => Either::Right(fut),
    }
}

pub(crate) fn carry<F>(fut: F) -> impl Future<Output = F::Output> + Send
where
    F: Future + Send,
{
    let ctx = (ACTIVE_TRACES.load(Ordering::Acquire) != 0)
        .then(|| CURRENT.try_with(Clone::clone).ok())
        .flatten();
    async move {
        match ctx {
            Some(ctx) => CURRENT.scope(ctx, fut).await,
            None => fut.await,
        }
    }
}

#[inline]
pub(crate) fn on() -> bool {
    ACTIVE_TRACES.load(Ordering::Acquire) != 0 && CURRENT.try_with(|_| ()).is_ok()
}

#[inline]
fn with(emit: impl FnOnce(&Ctx)) {
    if ACTIVE_TRACES.load(Ordering::Acquire) != 0 {
        CURRENT.try_with(emit).unwrap_or(());
    }
}

pub(crate) fn dns(host: &str, port: u16, addrs: usize) {
    with(|ctx| {
        ctx.hook.event(&Event::Dns {
            id: ctx.id,
            host,
            port,
            addrs,
            elapsed: ctx.start.elapsed(),
        });
    });
}

pub(crate) fn connect(host: &str, port: u16, reused: bool, addr: Option<std::net::SocketAddr>) {
    with(|ctx| {
        ctx.hook.event(&Event::Connect {
            id: ctx.id,
            host,
            port,
            reused,
            addr,
            elapsed: ctx.start.elapsed(),
        });
    });
}

pub(crate) fn tcp_fd(fd: Option<i32>) {
    #[cfg(target_os = "linux")]
    if on()
        && let Some(fd) = fd
        && let Some(metrics) = crate::net::tcp_info(fd)
    {
        with(|ctx| {
            ctx.hook.event(&Event::Tcp {
                id: ctx.id,
                rtt: metrics.rtt,
                rtt_var: metrics.rtt_var,
                cwnd: metrics.cwnd,
                retransmits: metrics.retransmits,
                elapsed: ctx.start.elapsed(),
            });
        });
    }
    #[cfg(not(target_os = "linux"))]
    let _ = fd;
}

pub(crate) fn tls(host: &str, version: Option<&str>, cipher: Option<&str>, alpn: Option<&str>) {
    with(|ctx| {
        ctx.hook.event(&Event::Tls {
            id: ctx.id,
            host,
            version,
            cipher,
            alpn,
            elapsed: ctx.start.elapsed(),
        });
    });
}

pub(crate) fn sent(host: &str, method: &str, path: &str, version: http::Version) {
    with(|ctx| {
        ctx.hook.event(&Event::Sent {
            id: ctx.id,
            host,
            method,
            path,
            version,
            elapsed: ctx.start.elapsed(),
        });
    });
}

pub(crate) fn head(host: &str, status: u16, version: http::Version, headers: &crate::wire::Fields) {
    with(|ctx| {
        ctx.hook.event(&Event::Head {
            id: ctx.id,
            host,
            status: http::StatusCode::from_u16(status).unwrap_or(http::StatusCode::OK),
            version,
            elapsed: ctx.start.elapsed(),
            headers: headers.map(),
        });
    });
}

pub(crate) fn done(outcome: Result<(), &Error>) {
    with(|ctx| {
        ctx.hook.event(&Event::Done {
            id: ctx.id,
            elapsed: ctx.start.elapsed(),
            outcome,
        });
    });
}

/// Writes every event to the `tracing` crate under the `leyline::trace` target.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Log;

impl Trace for Log {
    fn event(&self, event: &Event<'_>) {
        match *event {
            Event::Dns {
                id,
                host,
                port,
                addrs,
                elapsed,
            } => {
                tracing::debug!(target: "leyline::trace", id, host, port, addrs, elapsed_ms = ResponseTiming::span(elapsed), "dns");
            }
            Event::Connect {
                id,
                host,
                port,
                reused,
                addr,
                elapsed,
            } => {
                tracing::debug!(target: "leyline::trace", id, host, port, reused, addr = ?addr, elapsed_ms = ResponseTiming::span(elapsed), "connect");
            }
            Event::Tcp {
                id,
                rtt,
                rtt_var,
                cwnd,
                retransmits,
                elapsed,
            } => {
                tracing::debug!(target: "leyline::trace", id, rtt_us = rtt.as_micros(), rtt_var_us = rtt_var.as_micros(), cwnd, retransmits, elapsed_ms = ResponseTiming::span(elapsed), "tcp");
            }
            Event::Tls {
                id,
                host,
                version,
                cipher,
                alpn,
                elapsed,
            } => {
                tracing::debug!(target: "leyline::trace", id, host, version, cipher, alpn, elapsed_ms = ResponseTiming::span(elapsed), "tls");
            }
            Event::Sent {
                id,
                host,
                method,
                path,
                version,
                elapsed,
            } => {
                tracing::debug!(target: "leyline::trace", id, host, method, path = %crate::util::mask_query(path), version = ?version, elapsed_ms = ResponseTiming::span(elapsed), "sent");
            }
            Event::Head {
                id,
                host,
                status,
                version,
                elapsed,
                ..
            } => {
                tracing::debug!(target: "leyline::trace", id, host, status = status.as_u16(), version = ?version, elapsed_ms = ResponseTiming::span(elapsed), "head");
            }
            Event::Done {
                id,
                elapsed,
                outcome: Ok(()),
            } => {
                tracing::debug!(target: "leyline::trace", id, elapsed_ms = ResponseTiming::span(elapsed), "done");
            }
            Event::Done {
                id,
                elapsed,
                outcome: Err(e),
            } => {
                tracing::debug!(target: "leyline::trace", id, elapsed_ms = ResponseTiming::span(elapsed), kind = ?e.kind(), error = %e, "done");
            }
            Event::Summary { .. } => summary::render(event),
            Event::Body {
                id,
                bytes,
                elapsed,
                outcome,
            } => body::render(id, bytes, elapsed, outcome),
        }
    }
}

impl<T: Trace> Trace for Arc<T> {
    fn event(&self, event: &Event<'_>) {
        T::event(self, event);
    }
}

#[cfg(test)]
mod tests;
