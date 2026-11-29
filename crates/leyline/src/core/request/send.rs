use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use futures_util::Stream;

use super::route::Route;
use super::{Draft, RequestBuilder};
use crate::core::response::Response;
use crate::core::retry::{Retry, RetryPlan};
use crate::core::session::Session;
use crate::deadline::Deadline;
use crate::error::Result;
use crate::error::{Error, Kind};
use crate::wire::ResponseMode;
use crate::wire::Scheme;
use crate::wire::{Body, BodyKind, BoxedStream};

pin_project_lite::pin_project! {
    #[project = SendFutureProj]
    enum SendFuture {
        Pending {
            session: Option<Session>,
            attempt: Option<super::DraftBox>,
        },
        Direct {
            #[pin]
            fut: crate::core::session::Guarded,
        },
        Slow {
            #[pin]
            fut: Pin<Box<dyn Future<Output = Result<Response>> + Send>>,
        },
        Done {
            out: Option<Result<Response>>,
        },
    }
}

impl Future for SendFuture {
    type Output = Result<Response>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        loop {
            match self.as_mut().project() {
                SendFutureProj::Pending { session, attempt } => {
                    let session = session
                        .take()
                        .expect("SendFuture polled after Pending consumed");
                    let attempt = attempt
                        .take()
                        .expect("SendFuture polled after Pending consumed");
                    if session.is_shut_down() {
                        return Poll::Ready(Err(Error::shut_down()));
                    }
                    self.set(SendFuture::Direct {
                        fut: session.attempt_owned(attempt),
                    });
                }
                SendFutureProj::Direct { mut fut } => {
                    let result = match fut.as_mut().poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(res) => res,
                    };
                    if let Ok(response) = &result {
                        let session = fut.session();
                        if !session.has_no_host_limits() {
                            session.observe_host(response.url(), response.status(), || {
                                session.default_retry().server_wait(response)
                            });
                        }
                    }
                    return Poll::Ready(counted(result, 1));
                }
                SendFutureProj::Slow { fut } => return fut.poll(cx),
                SendFutureProj::Done { out } => {
                    return Poll::Ready(out.take().expect("SendFuture polled after completion"));
                }
            }
        }
    }
}

impl RequestBuilder {
    /// Sends the request with retries and waits for the response headers.
    pub fn send(self) -> impl Future<Output = Result<Response>> + Send + 'static {
        match self.respond() {
            Ok(fut) => fut,
            Err(err) => SendFuture::Done {
                out: Some(Err(err)),
            },
        }
    }

    /// Sends the request and decodes the response body as text.
    pub async fn text(self) -> Result<String> {
        self.send().await?.text().await
    }

    /// Sends the request and reads the decoded response body into bytes.
    pub async fn bytes(self) -> Result<Bytes> {
        self.send().await?.bytes().await
    }

    pub(super) fn send_prepared(
        mut self,
    ) -> Pin<Box<dyn Future<Output = Result<Response>> + Send>> {
        let Some(url) = self.draft.url.take() else {
            return Box::pin(std::future::ready(Err(Error::from(
                url::ParseError::EmptyHost,
            ))));
        };
        Box::pin(self.respond_prepared(url))
    }

    fn run(self) -> Pin<Box<dyn Future<Output = Result<Response>> + Send>> {
        match self.respond() {
            Ok(respond) => Box::pin(respond),
            Err(error) => Box::pin(std::future::ready(Err(error))),
        }
    }

    fn respond(mut self) -> Result<SendFuture> {
        self.reject_download_options()?;
        let url = self.prepare()?;
        Ok(self.respond_prepared(url))
    }

    pub(super) fn reject_download_options(&self) -> Result<()> {
        if self
            .draft
            .build
            .as_deref()
            .and_then(|b| b.download.as_ref())
            .is_some()
        {
            return Err(Error::config(
                "sha256, progress, and resume only apply to download_to",
            ));
        }
        Ok(())
    }

    fn respond_prepared(mut self, url: crate::core::into_url::TargetUrl) -> SendFuture {
        let label = self
            .draft
            .carry
            .overrides
            .as_deref_mut()
            .and_then(|o| o.label.take());
        let status_errors = self.draft.carry.status_errors;
        let streamed = self.draft.carry.stream_response;
        let deadline = self.session.deadline(self.draft.carry.timeouts());
        let direct_fast = !self.session.traces()
            && self
                .draft
                .carry
                .overrides()
                .and_then(|o| o.retry_policy.as_ref())
                .is_none()
            && self.session.default_retry().is_none()
            && !status_errors
            && label.is_none()
            && self.session.before_send().is_none()
            && self.draft.carry.proxy().is_none()
            && self.session.has_no_proxy_rules();
        if direct_fast {
            let (session, attempt) = self.into_attempt(deadline, url);
            return SendFuture::Pending {
                session: Some(session),
                attempt: Some(attempt),
            };
        }
        let retry_policy = self.draft.carry.take_retry_policy(&self.session);
        let full_url = url.into_url();
        let (session, attempt) = self.into_attempt(
            deadline,
            crate::core::into_url::TargetUrl::Full(Arc::clone(&full_url)),
        );
        let url = full_url;
        SendFuture::Slow {
            fut: Box::pin(async move {
                let mut exhausted = false;
                let response = if session.traces() {
                    Box::pin(run_attempts_traced(
                        &session,
                        attempt,
                        &retry_policy,
                        &deadline,
                        label,
                        &mut exhausted,
                        &url,
                        streamed,
                    ))
                    .await?
                } else {
                    run_attempts(
                        &session,
                        attempt,
                        &retry_policy,
                        &deadline,
                        label,
                        &mut exhausted,
                    )
                    .await
                    .0?
                };
                if !status_errors {
                    return Ok(response);
                }
                let policy_wait = retry_policy.server_wait(&response);
                Box::pin(response.error_for_status_with_body(&deadline))
                    .await
                    .map_err(|mut error| {
                        error.set_retry_outcome(policy_wait, exhausted);
                        error
                    })
            }),
        }
    }

    fn into_attempt(
        self,
        deadline: Deadline,
        url: crate::core::into_url::TargetUrl,
    ) -> (Session, super::DraftBox) {
        let Self { session, mut draft } = self;
        let carry = &draft.carry;
        draft.response = ResponseMode::new(
            carry.stream_response,
            carry
                .status_errors
                .then(|| Session::error_budget(&deadline, &carry.body_rules)),
        );
        draft.url = Some(url);
        draft.deadline = deadline;
        (session, draft)
    }

    pub(super) fn resolve(&mut self) -> Result<crate::core::into_url::TargetUrl> {
        if let Some(build) = self.draft.build.as_deref_mut()
            && let Some(err) = build.builder_error.take()
        {
            return Err(err);
        }
        let Some(url) = self.draft.url.take() else {
            return Err(Error::from(url::ParseError::EmptyHost));
        };
        if let Some(build) = self.draft.build.as_deref_mut() {
            let params = std::mem::take(&mut build.query_params);
            if !params.is_empty() {
                let mut full = url.into_url();
                Arc::make_mut(&mut full)
                    .query_pairs_mut()
                    .extend_pairs(&params);
                return Ok(crate::core::into_url::TargetUrl::Full(full));
            }
        }
        Ok(url)
    }

    pub(super) fn prepare_in_place(&mut self) -> Result<()> {
        let url = self.prepare()?;
        self.draft.url = Some(url);
        Ok(())
    }

    pub(super) fn prepare(&mut self) -> Result<crate::core::into_url::TargetUrl> {
        let url = self.resolve()?;
        if !url.is_http_or_https() {
            http_scheme(url.origin_url())?;
        }
        self.infer_from_content_type();

        if let Some(encoding) = self
            .draft
            .build
            .as_deref_mut()
            .and_then(|b| b.compress.take())
        {
            match &self.draft.body.0 {
                BodyKind::Bytes(b) => {
                    let compressed = super::compress::encode(encoding, b)?;
                    self.draft
                        .headers
                        .set("content-encoding", encoding.token())?;
                    self.draft.body = Body::from(compressed);
                }
                BodyKind::Empty => {}
                BodyKind::Stream { .. } => {
                    return Err(Error::new(Kind::Body).with_message(
                        "request-body compression is not supported for streaming bodies; \
                         buffer the body into bytes before calling `.compress_body(..)`",
                    ));
                }
            }
        }
        Ok(url)
    }
}

impl std::future::IntoFuture for RequestBuilder {
    type Output = Result<Response>;
    type IntoFuture = Pin<Box<dyn Future<Output = Result<Response>> + Send>>;

    fn into_future(self) -> Self::IntoFuture {
        self.run()
    }
}

pub(super) fn http_scheme(url: &url::Url) -> Result<()> {
    if Scheme::of(url).is_none() {
        return Err(Error::config(format!(
            "unsupported URL scheme `{}`: requests need http or https",
            url.scheme()
        )));
    }
    Ok(())
}

#[cold]
#[expect(
    clippy::too_many_arguments,
    reason = "cold tracing wrapper keeps traced future out of respond_prepared layout"
)]
async fn run_attempts_traced(
    session: &crate::core::session::Session,
    attempt: super::DraftBox,
    retry_policy: &Retry,
    deadline: &Deadline,
    label: Option<String>,
    exhausted: &mut bool,
    url: &url::Url,
    streamed: bool,
) -> Result<Response> {
    let method = attempt.method.clone();
    let attempts = run_attempts(session, attempt, retry_policy, deadline, label, exhausted);
    session
        .traced(method.as_str(), url.as_str(), streamed, attempts)
        .await
}

async fn run_attempts(
    session: &crate::core::session::Session,
    attempt: super::DraftBox,
    retry_policy: &Retry,
    deadline: &Deadline,
    label: Option<String>,
    exhausted: &mut bool,
) -> (Result<Response>, u32) {
    crate::trace::note_label(label);
    let mut route = Route::new(session, &attempt, retry_policy);
    if retry_policy.is_none() {
        return (counted(route.send(attempt).await, 1), 1);
    }
    Box::pin(run_attempts_retry(
        session,
        attempt,
        retry_policy,
        deadline,
        exhausted,
        route,
    ))
    .await
}

#[cold]
async fn run_attempts_retry(
    session: &crate::core::session::Session,
    mut attempt: super::DraftBox,
    retry_policy: &Retry,
    deadline: &Deadline,
    exhausted: &mut bool,
    mut route: Route<'_>,
) -> (Result<Response>, u32) {
    let replay = attempt.body.try_clone();
    let mut rewind = Rewind::wrap(&mut attempt.body);
    let base_headers = attempt.headers.clone();

    let mut n: u32 = 0;
    loop {
        if let Err(err) = deadline.check() {
            return (Err(err), n);
        }
        let attempt_body = std::mem::take(&mut attempt.body);
        let mut this = attempt.again(attempt_body, base_headers.clone());
        this.carry.retrying = n > 0;
        let (result, method_override, deposit) = if n == 0
            && let Some(delay) = retry_policy.hedge_delay()
            && retry_policy.allows(&attempt.method)
            && let Some(replay_body) = replay.as_ref()
            && delay < deadline.remaining()
        {
            let ctx = HedgeContext {
                session,
                attempt: &attempt,
                replay: replay_body,
                base_headers: &base_headers,
                retry_policy,
                deadline,
                delay,
            };
            match Box::pin(run_hedged(&ctx, &mut route, this)).await {
                HedgeOutcome::Primary { result, deposited } => (result, None, !deposited),
                HedgeOutcome::Settled(result) => return (counted(result, 2), 2),
                HedgeOutcome::Continue { result, method } => {
                    n = 1;
                    (result, method, false)
                }
            }
        } else {
            (route.send(this).await, None, n == 0)
        };

        let last_method = method_override
            .as_ref()
            .or_else(|| route.last_method())
            .unwrap_or(&attempt.method);
        let retryable_method = retry_policy.allows(last_method);
        let body_retryable = || replay.is_some() || rewind.as_mut().is_some_and(Rewind::reclaim);
        let sleep = match retry_policy.plan_resend_with_deposit(
            &result,
            n,
            retryable_method,
            body_retryable,
            deposit,
        ) {
            RetryPlan::Backoff(sleep) if sleep < deadline.remaining() => sleep,
            plan => {
                *exhausted = matches!(
                    plan,
                    RetryPlan::Exhausted | RetryPlan::Declined | RetryPlan::Backoff(_)
                );
                return (counted(result, n + 1), n + 1);
            }
        };
        drop(result);

        if let Err(err) = sleep_backoff(session, deadline, sleep).await {
            return (counted(Err(err), n + 1), n + 1);
        }
        n += 1;
        attempt.body = replay
            .as_ref()
            .and_then(Body::try_clone)
            .or_else(|| rewind.as_mut().and_then(Rewind::again))
            .unwrap_or_default();
    }
}

enum HedgeOutcome {
    Primary {
        result: Result<Response>,
        deposited: bool,
    },
    Settled(Result<Response>),
    Continue {
        result: Result<Response>,
        method: Option<http::Method>,
    },
}

struct HedgeContext<'a> {
    session: &'a Session,
    attempt: &'a Draft,
    replay: &'a Body,
    base_headers: &'a super::HeaderList,
    retry_policy: &'a Retry,
    deadline: &'a Deadline,
    delay: std::time::Duration,
}

async fn run_hedged(
    ctx: &HedgeContext<'_>,
    route: &mut Route<'_>,
    mut this: super::DraftBox,
) -> HedgeOutcome {
    if let Err(err) = route.hook(&mut this) {
        return HedgeOutcome::Primary {
            result: Err(err),
            deposited: false,
        };
    }
    if !ctx
        .retry_policy
        .allows(route.last_method().unwrap_or(&ctx.attempt.method))
    {
        return HedgeOutcome::Primary {
            result: route.send_hooked(this).await,
            deposited: false,
        };
    }
    let mut primary = std::pin::pin!(route.send_hooked(this));
    let mut timer = std::pin::pin!(sleep_backoff(ctx.session, ctx.deadline, ctx.delay));
    tokio::select! {
        result = &mut primary => return HedgeOutcome::Primary { result, deposited: false },
        wait = &mut timer => {
            if let Err(err) = wait {
                return HedgeOutcome::Primary {
                    result: Err(err),
                    deposited: false,
                };
            }
        }
    }

    if ctx.deadline.check().is_err() {
        return HedgeOutcome::Primary {
            result: primary.await,
            deposited: false,
        };
    }
    ctx.retry_policy.count_initial_request();
    if !ctx.retry_policy.spend_hedge() {
        return HedgeOutcome::Primary {
            result: primary.await,
            deposited: true,
        };
    }

    let backup_body = ctx.replay.try_clone().unwrap_or_default();
    let mut backup_draft = ctx.attempt.again(backup_body, ctx.base_headers.clone());
    backup_draft.carry.retrying = true;
    let mut backup_route = Route::new(ctx.session, ctx.attempt, ctx.retry_policy);
    if backup_route.hook(&mut backup_draft).is_err()
        || !ctx
            .retry_policy
            .allows(backup_route.last_method().unwrap_or(&ctx.attempt.method))
    {
        return HedgeOutcome::Primary {
            result: primary.await,
            deposited: true,
        };
    }

    enum Race {
        Settled(Result<Response>),
        ContinueBackup(Result<Response>),
        ContinuePrimary(Result<Response>),
    }
    let race = {
        let mut backup = std::pin::pin!(backup_route.send_hooked(backup_draft));
        tokio::select! {
            res1 = &mut primary => {
                if !ctx.retry_policy.wants_retry(&res1) {
                    Race::Settled(res1)
                } else {
                    let res2 = backup.await;
                    if !ctx.retry_policy.wants_retry(&res2) {
                        Race::Settled(res2)
                    } else {
                        Race::ContinueBackup(res2)
                    }
                }
            }
            res2 = &mut backup => {
                if !ctx.retry_policy.wants_retry(&res2) {
                    Race::Settled(res2)
                } else {
                    let res1 = primary.await;
                    if !ctx.retry_policy.wants_retry(&res1) {
                        Race::Settled(res1)
                    } else {
                        Race::ContinuePrimary(res1)
                    }
                }
            }
        }
    };
    match race {
        Race::Settled(res) => HedgeOutcome::Settled(res),
        Race::ContinueBackup(result) => HedgeOutcome::Continue {
            result,
            method: backup_route.last_method().cloned(),
        },
        Race::ContinuePrimary(result) => HedgeOutcome::Continue {
            result,
            method: None,
        },
    }
}

pub(super) async fn sleep_backoff(
    session: &Session,
    deadline: &Deadline,
    wait: std::time::Duration,
) -> Result<()> {
    session
        .unless_shut_down(async {
            deadline.sleep(wait).await;
            Ok(())
        })
        .await
}

fn counted(result: Result<Response>, attempts: u32) -> Result<Response> {
    result
        .map(|mut response| {
            response.set_attempts(attempts);
            response
        })
        .map_err(|mut error| {
            error.set_attempts(attempts);
            error
        })
}

struct Slot {
    stream: Option<BoxedStream>,
    polled: bool,
}

type SharedSlot = Arc<Mutex<Slot>>;

struct Rewind {
    slot: SharedSlot,
    length_hint: Option<crate::wire::Length>,
    held: Option<BoxedStream>,
}

impl Rewind {
    fn wrap(body: &mut Body) -> Option<Self> {
        if !matches!(body.0, BodyKind::Stream { .. }) {
            return None;
        }
        let BodyKind::Stream {
            stream,
            length_hint,
        } = std::mem::take(&mut body.0)
        else {
            return None;
        };
        let rewind = Self {
            slot: Arc::new(Mutex::new(Slot {
                stream: Some(stream),
                polled: false,
            })),
            length_hint,
            held: None,
        };
        *body = rewind.body();
        Some(rewind)
    }

    fn body(&self) -> Body {
        Body(BodyKind::Stream {
            stream: Box::pin(Reclaim(Arc::clone(&self.slot))),
            length_hint: self.length_hint,
        })
    }

    fn reclaim(&mut self) -> bool {
        let mut slot = crate::util::lock(&self.slot);
        if slot.polled {
            return false;
        }
        self.held = slot.stream.take();
        self.held.is_some()
    }

    fn again(&mut self) -> Option<Body> {
        let stream = self.held.take()?;
        self.slot = Arc::new(Mutex::new(Slot {
            stream: Some(stream),
            polled: false,
        }));
        Some(self.body())
    }
}

struct Reclaim(SharedSlot);

impl Stream for Reclaim {
    type Item = std::io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut slot = crate::util::lock(&self.0);
        slot.polled = true;
        match slot.stream.as_mut() {
            Some(stream) => stream.as_mut().poll_next(cx),
            None => Poll::Ready(None),
        }
    }
}

#[cfg(test)]
#[path = "send_tests.rs"]
mod tests;
