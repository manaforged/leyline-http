use super::Session;
use crate::core::BodyRules;
use crate::core::request::DraftBox;
use crate::core::response::Response;
use crate::core::shutdown::WaitSlot;
use crate::deadline::{Deadline, Timeout, Timer};
use crate::error::{Error, Kind, Result};
use crate::trace;
use crate::util::redact;
use crate::wire::ErrorBudget;

impl Session {
    pub(crate) fn deadline(&self, request: Option<&Timeout>) -> Deadline {
        Deadline::new(&self.inner.inputs.timeouts, request)
    }

    pub(crate) fn error_budget(deadline: &Deadline, rules: &BodyRules) -> ErrorBudget {
        ErrorBudget::new(
            deadline.error_body_wait(),
            rules.max_error_body.min(rules.max_body_size),
        )
    }

    pub(crate) fn attempt_owned(self, attempt: DraftBox) -> Guarded {
        let timer = attempt.deadline().timer();
        let std_now = std::time::Instant::now();
        let span = if tracing::enabled!(tracing::Level::DEBUG) {
            let url_arc = attempt.url();
            tracing::debug_span!(
                "session.execute",
                http.method = attempt.method().as_str(),
                http.url = redact(url_arc.as_deref().map_or("", url::Url::as_str)),
                pool.hit = tracing::field::Empty,
            )
        } else {
            tracing::Span::none()
        };
        let effective_protocol = attempt
            .carry
            .protocol
            .unwrap_or(self.inner.inputs.protocol_policy);
        let fut = match self.try_fast_h2(attempt, effective_protocol, std_now) {
            Ok(fast) => AttemptInner::FastH2 { fut: fast },
            Err(attempt) => match self.try_fast_h1(attempt, effective_protocol, std_now) {
                Ok(fast) => AttemptInner::FastH1 { fut: fast },
                Err(attempt) => AttemptInner::Slow {
                    fut: self.execute_fallback(attempt, effective_protocol, None),
                },
            },
        };
        let stop = match &timer {
            Some(Timer::Coarse(at)) => WaitSlot::coarse(*at),
            _ => WaitSlot::new(),
        };
        Guarded {
            session: self,
            stop,
            fut,
            timer,
            span,
        }
    }

    pub(crate) fn attempt(
        &self,
        attempt: DraftBox,
    ) -> impl std::future::Future<Output = Result<Response>> + '_ {
        trace::scope(
            self.inner.inputs.trace.as_ref(),
            self.clone().attempt_owned(attempt),
        )
    }

    pub(crate) fn unless_shut_down<T, F>(&self, fut: F) -> UnlessShutDown<'_, F>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        UnlessShutDown {
            stop: self.inner.shutdown.wait(),
            fut,
        }
    }

    /// Shuts the session down so that pending and new requests fail; await it to wait for the last autosave.
    pub fn shutdown(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.inner.shutdown.stop();
        let writers = std::mem::take(&mut *self.writers());
        async move {
            for (_cancel, writer) in writers {
                drop(writer.await);
            }
        }
    }

    pub(crate) fn replace_writer(
        &self,
        cancel: tokio::sync::watch::Sender<bool>,
        writer: tokio::task::JoinHandle<()>,
    ) {
        let mut writers = self.writers();
        for (old_cancel, _) in writers.iter() {
            old_cancel.send_replace(true);
        }
        writers.retain(|(_, running)| !running.is_finished());
        writers.push((cancel, writer));
    }

    fn writers(&self) -> std::sync::MutexGuard<'_, Vec<super::AutosaveWriter>> {
        crate::util::lock(&self.inner.writers)
    }

    pub(crate) fn stopped(&self) -> crate::core::shutdown::Stopped {
        self.inner.shutdown.wait_owned()
    }

    /// Returns whether `shutdown` has been called on this session.
    pub fn is_shut_down(&self) -> bool {
        self.inner.shutdown.is_stopped()
    }

    pub(crate) fn traces(&self) -> bool {
        self.inner.inputs.trace.is_some()
    }

    pub(crate) fn traced<'a, F>(
        &'a self,
        method: &'a str,
        original_url: &'a str,
        streamed: bool,
        request: F,
    ) -> impl std::future::Future<Output = Result<Response>> + 'a
    where
        F: std::future::Future<Output = (Result<Response>, u32)> + 'a,
    {
        use futures_util::FutureExt;
        let hook = self.inner.inputs.trace.as_ref();
        trace::scope(
            hook,
            request.map(move |(out, attempts)| {
                if hook.is_some() {
                    let finish = trace::Finish {
                        method,
                        original_url,
                        attempts,
                        streamed,
                    };
                    let answer = out.as_ref().map(|response| trace::Answer {
                        url: response.url(),
                        redirects: response.redirect_chain().len(),
                        status: response.status(),
                        version: response.version(),
                    });
                    trace::summary(&finish, answer);
                }
                out
            }),
        )
    }
}

pin_project_lite::pin_project! {
    pub(crate) struct UnlessShutDown<'a, F> {
        #[pin]
        stop: crate::core::shutdown::Wait<'a>,
        #[pin]
        fut: F,
    }
}

impl<T, F> std::future::Future for UnlessShutDown<'_, F>
where
    F: std::future::Future<Output = Result<T>>,
{
    type Output = Result<T>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<T>> {
        let this = self.project();
        if this.stop.poll(cx).is_ready() {
            return std::task::Poll::Ready(Err(Error::shut_down()));
        }
        this.fut.poll(cx)
    }
}

pin_project_lite::pin_project! {
    #[project = AttemptInnerProj]
    enum AttemptInner {
        FastH2 {
            #[pin]
            fut: super::execute::FastH2,
        },
        FastH1 {
            #[pin]
            fut: super::execute::FastH1,
        },
        Slow {
            #[pin]
            fut: std::pin::Pin<Box<dyn std::future::Future<Output = Result<Response>> + Send>>,
        },
    }
}

impl AttemptInner {
    fn poll_with_expiry(
        mut self: std::pin::Pin<&mut Self>,
        session: &Session,
        cx: &mut std::task::Context<'_>,
        at: Option<tokio::time::Instant>,
    ) -> std::task::Poll<Result<Response>> {
        loop {
            match self.as_mut().project() {
                AttemptInnerProj::FastH2 { fut } => match fut.poll_step(session, cx) {
                    super::execute::FastPoll::Ready(out) => return std::task::Poll::Ready(out),
                    super::execute::FastPoll::Pending => return std::task::Poll::Pending,
                    super::execute::FastPoll::Fallback(fallback) => {
                        self.set(AttemptInner::Slow { fut: fallback });
                    }
                },
                AttemptInnerProj::FastH1 { fut } => match fut.poll_step(session, cx) {
                    super::execute::FastPoll::Ready(out) => return std::task::Poll::Ready(out),
                    super::execute::FastPoll::Pending => return std::task::Poll::Pending,
                    super::execute::FastPoll::Fallback(fallback) => {
                        self.set(AttemptInner::Slow { fut: fallback });
                    }
                },
                AttemptInnerProj::Slow { fut } => {
                    return crate::deadline::expiring(at, || fut.poll(cx));
                }
            }
        }
    }
}

pin_project_lite::pin_project! {
    pub(crate) struct Guarded {
        session: Session,
        stop: WaitSlot,
        #[pin]
        fut: AttemptInner,
        timer: Option<Timer>,
        span: tracing::Span,
    }
}

impl Guarded {
    #[inline]
    pub(crate) fn session(&self) -> &Session {
        &self.session
    }
}

impl std::future::Future for Guarded {
    type Output = Result<Response>;

    fn poll(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<Response>> {
        let this = self.project();
        let shutdown = &this.session.inner.shutdown;
        let at = this.timer.as_ref().map(Timer::deadline);
        let out = if shutdown.is_stopped() {
            Err(Error::shut_down())
        } else if let std::task::Poll::Ready(out) = if this.span.is_disabled() {
            this.fut.poll_with_expiry(this.session, cx, at)
        } else {
            this.span
                .in_scope(|| this.fut.poll_with_expiry(this.session, cx, at))
        } {
            out
        } else {
            let timed_out = match this.timer.as_mut() {
                Some(Timer::Exact(sleep)) => sleep.as_mut().poll(cx).is_ready(),
                Some(Timer::Coarse(at)) => tokio::time::Instant::now() >= *at,
                None => false,
            };
            if timed_out {
                Err(Error::new(Kind::Timeout))
            } else {
                match this.stop.poll_wake(shutdown, cx) {
                    std::task::Poll::Ready(()) => Err(Error::shut_down()),
                    std::task::Poll::Pending => {
                        if matches!(this.timer.as_ref(), Some(Timer::Coarse(_))) {
                            shutdown.note_coarse(this.stop.shard(), this.stop.deadline_ms());
                        }
                        return std::task::Poll::Pending;
                    }
                }
            }
        };
        if this.session.traces() {
            trace::done(out.as_ref().map(|_| ()));
        }
        std::task::Poll::Ready(out)
    }
}

#[cfg(test)]
mod tests {
    use std::task::Poll;
    use std::time::Duration;

    use super::*;

    #[tokio::test(start_paused = true)]
    async fn expired_coarse_timer_fails_on_first_poll() {
        let session = Session::builder().build().unwrap();
        let timeout = Timeout::new().total(Duration::from_secs(5));
        let deadline = session.deadline(Some(&timeout));
        let Some(Timer::Coarse(at)) = deadline.timer() else {
            panic!("expected coarse timer for 5s deadline");
        };
        tokio::time::advance(Duration::from_secs(10)).await;
        let mut guarded = std::pin::pin!(Guarded {
            session: session.clone(),
            stop: WaitSlot::coarse(at),
            fut: AttemptInner::Slow {
                fut: Box::pin(std::future::pending()),
            },
            timer: Some(Timer::Coarse(at)),
            span: tracing::Span::none(),
        });
        match futures_util::poll!(guarded.as_mut()) {
            Poll::Ready(Err(err)) => assert_eq!(err.kind(), Kind::Timeout),
            Poll::Ready(Ok(_)) => panic!("expected timeout, got Ok"),
            Poll::Pending => panic!("expected first poll to fail with timeout, got Pending"),
        }
    }
}
