use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::sync::futures::Notified;

const SHARDS: usize = 32;
const WHEEL_SLOTS: usize = 64;
const COARSE_TICK: Duration = Duration::from_millis(250);
const COARSE_TICK_MS: u64 = 250;
const TICKER_IDLE: u8 = 0;
const TICKER_QUIET: u8 = 1;
const TICKER_ACTIVE: u8 = 2;

pub(crate) type Stopped = Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

#[repr(align(64))]
#[derive(Default)]
struct PaddedNotify(Notify);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wake {
    Stopped,
    Tick,
}

pub(crate) struct Shutdown {
    stopped: AtomicBool,
    ticker: AtomicU8,
    coarse_waiters: AtomicUsize,
    wheel_tick: AtomicU64,
    wake: [PaddedNotify; SHARDS],
    wheel: [PaddedNotify; WHEEL_SLOTS],
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            stopped: AtomicBool::new(false),
            ticker: AtomicU8::new(TICKER_IDLE),
            coarse_waiters: AtomicUsize::new(0),
            wheel_tick: AtomicU64::new(0),
            wake: std::array::from_fn(|_| PaddedNotify::default()),
            wheel: std::array::from_fn(|_| PaddedNotify::default()),
        }
    }
}

impl Shutdown {
    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake_all();
    }

    fn wake_all(&self) {
        for slot in &self.wake {
            slot.0.notify_waiters();
        }
        for slot in &self.wheel {
            slot.0.notify_waiters();
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn wait(&self) -> Wait<'_> {
        let idx = shard();
        Wait {
            shutdown: self,
            target: WaitTarget::Stop(idx),
            notified: self.wake[idx].0.notified(),
        }
    }

    pub(crate) fn wait_coarse(&self, at: tokio::time::Instant) -> Wait<'_> {
        self.coarse_waiters.fetch_add(1, Ordering::AcqRel);
        let cur = self.wheel_tick.load(Ordering::Acquire);
        let remaining_ms = at
            .saturating_duration_since(tokio::time::Instant::now())
            .as_millis() as u64;
        let ticks_ahead = remaining_ms.div_ceil(COARSE_TICK_MS).max(1);
        let slot = (cur.wrapping_add(ticks_ahead) as usize) & (WHEEL_SLOTS - 1);
        Wait {
            shutdown: self,
            target: WaitTarget::Wheel(slot),
            notified: self.wheel[slot].0.notified(),
        }
    }

    pub(crate) fn wait_owned(self: &Arc<Self>) -> Stopped {
        let shutdown = Arc::clone(self);
        Box::pin(async move { shutdown.wait().await })
    }

    pub(crate) fn note_coarse(self: &Arc<Self>) {
        match self.ticker.load(Ordering::Relaxed) {
            TICKER_ACTIVE => {}
            TICKER_QUIET => self.mark_active_or_start(),
            _ => self.start_ticker(),
        }
    }

    #[cold]
    fn mark_active_or_start(self: &Arc<Self>) {
        if let Err(TICKER_IDLE) = self.ticker.compare_exchange(
            TICKER_QUIET,
            TICKER_ACTIVE,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            self.start_ticker();
        }
    }

    #[cold]
    fn start_ticker(self: &Arc<Self>) {
        if self.stopped.load(Ordering::Acquire) {
            return;
        }
        if self
            .ticker
            .compare_exchange(
                TICKER_IDLE,
                TICKER_ACTIVE,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_err()
        {
            return;
        }
        let weak: Weak<Self> = Arc::downgrade(self);
        let mut guard = TickerGuard(Some(weak.clone()));
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        handle.spawn(async move {
            let mut idle_ticks = 0u8;
            loop {
                tokio::time::sleep(COARSE_TICK).await;
                let Some(shutdown) = weak.upgrade() else {
                    return;
                };
                if shutdown.is_stopped() {
                    return;
                }
                let prev = shutdown.ticker.swap(TICKER_QUIET, Ordering::AcqRel);
                let tick = shutdown
                    .wheel_tick
                    .fetch_add(1, Ordering::AcqRel)
                    .wrapping_add(1);
                shutdown.wheel[(tick as usize) & (WHEEL_SLOTS - 1)]
                    .0
                    .notify_waiters();
                if prev == TICKER_ACTIVE || shutdown.coarse_waiters.load(Ordering::Acquire) > 0 {
                    idle_ticks = 0;
                    continue;
                }
                idle_ticks += 1;
                if idle_ticks >= 2 {
                    match shutdown.ticker.compare_exchange(
                        TICKER_QUIET,
                        TICKER_IDLE,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => {
                            guard.disarm();
                            return;
                        }
                        Err(TICKER_ACTIVE) => {
                            idle_ticks = 0;
                            continue;
                        }
                        Err(_) => {
                            guard.disarm();
                            return;
                        }
                    }
                }
            }
        });
    }
}

struct TickerGuard(Option<Weak<Shutdown>>);

impl TickerGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for TickerGuard {
    fn drop(&mut self) {
        if let Some(shutdown) = self.0.as_ref().and_then(Weak::upgrade) {
            shutdown.ticker.store(TICKER_IDLE, Ordering::Release);
            shutdown.wake_all();
        }
    }
}

fn shard() -> usize {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    thread_local! {
        static SHARD: usize = NEXT.fetch_add(1, Ordering::Relaxed) & (SHARDS - 1);
    }
    SHARD.with(|shard| *shard)
}

#[derive(Clone, Copy)]
enum WaitTarget {
    Stop(usize),
    Wheel(usize),
}

pin_project_lite::pin_project! {
    pub(crate) struct Wait<'a> {
        shutdown: &'a Shutdown,
        target: WaitTarget,
        #[pin]
        notified: Notified<'a>,
    }

    impl PinnedDrop for Wait<'_> {
        fn drop(this: Pin<&mut Self>) {
            if matches!(this.target, WaitTarget::Wheel(_)) {
                this.shutdown.coarse_waiters.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

impl<'a> Wait<'a> {
    pub(crate) fn shutdown(&self) -> &'a Shutdown {
        self.shutdown
    }

    pub(crate) fn poll_wake(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Wake> {
        let mut this = self.project();
        if this.shutdown.is_stopped() {
            return Poll::Ready(Wake::Stopped);
        }
        match this.notified.as_mut().poll(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(()) => {
                if this.shutdown.is_stopped() {
                    Poll::Ready(Wake::Stopped)
                } else {
                    let shutdown = *this.shutdown;
                    let notify = match *this.target {
                        WaitTarget::Stop(idx) => &shutdown.wake[idx].0,
                        WaitTarget::Wheel(slot) => &shutdown.wheel[slot].0,
                    };
                    this.notified.set(notify.notified());
                    Poll::Ready(Wake::Tick)
                }
            }
        }
    }
}

impl Future for Wait<'_> {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        loop {
            match self.as_mut().poll_wake(cx) {
                Poll::Ready(Wake::Stopped) => return Poll::Ready(()),
                Poll::Ready(Wake::Tick) => continue,
                Poll::Pending => return Poll::Pending,
            }
        }
    }
}

#[cfg(test)]
#[path = "shutdown_tests.rs"]
mod tests;
