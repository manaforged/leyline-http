use std::task::Poll;
use std::time::Duration;

use super::*;

#[tokio::test(start_paused = true)]
async fn expired_coarse_timer_fails_on_first_poll() {
    let session = Session::builder().build().expect("default session builds");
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
    match std::future::poll_fn(|cx| {
        std::task::Poll::Ready(std::future::Future::poll(guarded.as_mut(), cx))
    })
    .await
    {
        Poll::Ready(Err(err)) => assert_eq!(err.kind(), Kind::Timeout),
        Poll::Ready(Ok(_)) => panic!("expected timeout, got Ok"),
        Poll::Pending => panic!("expected first poll to fail with timeout, got Pending"),
    }
}
