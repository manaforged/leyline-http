use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

const SHARDS: usize = 32;
const COARSE_TICK: Duration = Duration::from_millis(250);
const NO_DEADLINE: u64 = u64::MAX;
const TICKER_IDLE: u8 = 0;
const TICKER_QUIET: u8 = 1;
const TICKER_ACTIVE: u8 = 2;
const TLS_WAITER_CAP: usize = 32;

static EPOCH: std::sync::LazyLock<tokio::time::Instant> =
    std::sync::LazyLock::new(tokio::time::Instant::now);

static NEXT_SHUTDOWN_ID: AtomicU64 = AtomicU64::new(1);

pub(crate) type Stopped = Pin<Box<dyn Future<Output = ()> + Send + Sync>>;

#[repr(align(128))]
struct WaiterSlot {
    shutdown_id: u64,
    shard: usize,
    armed: AtomicBool,
    deadline_ms: AtomicU64,
    waker: Mutex<Option<Waker>>,
}

impl WaiterSlot {
    fn new(shutdown_id: u64, shard: usize) -> Self {
        Self {
            shutdown_id,
            shard,
            armed: AtomicBool::new(false),
            deadline_ms: AtomicU64::new(NO_DEADLINE),
            waker: Mutex::new(None),
        }
    }
}

thread_local! {
    static WAITER_SLOTS: RefCell<Vec<Arc<WaiterSlot>>> = const { RefCell::new(Vec::new()) };
}

fn pop_tls_waiter(shutdown_id: u64) -> Option<Arc<WaiterSlot>> {
    WAITER_SLOTS
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            let pos = pool.iter().rposition(|s| s.shutdown_id == shutdown_id)?;
            Some(pool.swap_remove(pos))
        })
        .ok()
        .flatten()
}

fn push_tls_waiter(slot: Arc<WaiterSlot>) {
    if WAITER_SLOTS
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < TLS_WAITER_CAP {
                pool.push(slot);
            }
        })
        .is_err()
    {}
}

#[repr(align(128))]
struct PaddedShard {
    slots: Mutex<Vec<Weak<WaiterSlot>>>,
    next_deadline_ms: AtomicU64,
}

impl Default for PaddedShard {
    fn default() -> Self {
        Self {
            slots: Mutex::new(Vec::new()),
            next_deadline_ms: AtomicU64::new(NO_DEADLINE),
        }
    }
}

pub(crate) struct Shutdown {
    id: u64,
    stopped: AtomicBool,
    ticker: AtomicU8,
    shards: [PaddedShard; SHARDS],
}

impl Default for Shutdown {
    fn default() -> Self {
        Self {
            id: NEXT_SHUTDOWN_ID.fetch_add(1, Ordering::Relaxed),
            stopped: AtomicBool::new(false),
            ticker: AtomicU8::new(TICKER_IDLE),
            shards: std::array::from_fn(|_| PaddedShard::default()),
        }
    }
}

impl Drop for Shutdown {
    fn drop(&mut self) {
        for shard in &self.shards {
            let mut slots = crate::util::lock(&shard.slots);
            for weak in slots.drain(..) {
                if let Some(slot) = weak.upgrade() {
                    *crate::util::lock(&slot.waker) = None;
                }
            }
        }
    }
}

impl Shutdown {
    fn instant_ms(at: tokio::time::Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(*EPOCH).as_millis()).unwrap_or(NO_DEADLINE - 1)
    }

    pub(crate) fn stop(&self) {
        self.stopped.store(true, Ordering::Release);
        self.wake_all();
    }

    fn wake_all(&self) {
        let mut wakers = Vec::new();
        for shard in &self.shards {
            let mut slots = crate::util::lock(&shard.slots);
            slots.retain(|weak| {
                let Some(slot) = weak.upgrade() else {
                    return false;
                };
                if let Some(waker) = crate::util::lock(&slot.waker).take()
                    && slot.armed.load(Ordering::Acquire)
                {
                    wakers.push(waker);
                }
                true
            });
        }
        for waker in wakers {
            waker.wake();
        }
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn wait(&self) -> Wait<'_> {
        Wait {
            shutdown: self,
            slot: WaitSlot::new(),
        }
    }

    pub(crate) fn wait_owned(self: &Arc<Self>) -> Stopped {
        let shutdown = Arc::clone(self);
        Box::pin(async move { shutdown.wait().await })
    }

    fn acquire_slot(&self) -> Arc<WaiterSlot> {
        if let Some(slot) = pop_tls_waiter(self.id) {
            return slot;
        }
        let idx = shard();
        let slot = Arc::new(WaiterSlot::new(self.id, idx));
        let mut slots = crate::util::lock(&self.shards[idx].slots);
        slots.retain(|weak| weak.strong_count() > 0);
        slots.push(Arc::downgrade(&slot));
        slot
    }

    pub(crate) fn note_coarse(self: &Arc<Self>, idx: usize, deadline_ms: u64) {
        if deadline_ms != NO_DEADLINE {
            let shard = &self.shards[idx];
            if deadline_ms < shard.next_deadline_ms.load(Ordering::Relaxed) {
                shard
                    .next_deadline_ms
                    .fetch_min(deadline_ms, Ordering::Release);
            }
        }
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
            let mut wakers = Vec::new();
            loop {
                tokio::time::sleep(COARSE_TICK).await;
                let Some(shutdown) = weak.upgrade() else {
                    return;
                };
                if shutdown.is_stopped() {
                    return;
                }
                let prev = shutdown.ticker.swap(TICKER_QUIET, Ordering::AcqRel);
                let now_ms = Self::instant_ms(tokio::time::Instant::now());
                let mut any_pending = false;
                for shard in &shutdown.shards {
                    let due = shard.next_deadline_ms.load(Ordering::Acquire);
                    if due == NO_DEADLINE {
                        continue;
                    }
                    if due <= now_ms {
                        shard.next_deadline_ms.store(NO_DEADLINE, Ordering::Release);
                        let mut min_remaining = NO_DEADLINE;
                        let mut slots = crate::util::lock(&shard.slots);
                        slots.retain(|weak| {
                            let Some(slot) = weak.upgrade() else {
                                return false;
                            };
                            if !slot.armed.load(Ordering::Acquire) {
                                *crate::util::lock(&slot.waker) = None;
                                return true;
                            }
                            let dl = slot.deadline_ms.load(Ordering::Acquire);
                            if dl <= now_ms {
                                if let Some(waker) = crate::util::lock(&slot.waker).take() {
                                    wakers.push(waker);
                                }
                            } else if dl < min_remaining {
                                min_remaining = dl;
                            }
                            true
                        });
                        drop(slots);
                        if min_remaining != NO_DEADLINE {
                            shard
                                .next_deadline_ms
                                .fetch_min(min_remaining, Ordering::Release);
                            any_pending = true;
                        }
                    } else {
                        any_pending = true;
                    }
                }
                for waker in wakers.drain(..) {
                    waker.wake();
                }
                if prev == TICKER_ACTIVE || any_pending {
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
    crate::util::thread_ticket() & (SHARDS - 1)
}

pub(crate) struct WaitSlot {
    shard: usize,
    deadline_ms: u64,
    slot: Option<Arc<WaiterSlot>>,
}

impl WaitSlot {
    pub(crate) fn new() -> Self {
        Self::with_deadline(NO_DEADLINE)
    }

    pub(crate) fn coarse(at: tokio::time::Instant) -> Self {
        Self::with_deadline(Shutdown::instant_ms(at))
    }

    fn with_deadline(deadline_ms: u64) -> Self {
        Self {
            shard: shard(),
            deadline_ms,
            slot: None,
        }
    }

    pub(crate) fn shard(&self) -> usize {
        self.slot.as_ref().map_or(self.shard, |s| s.shard)
    }

    pub(crate) fn deadline_ms(&self) -> u64 {
        self.deadline_ms
    }

    pub(crate) fn poll_wake(&mut self, shutdown: &Shutdown, cx: &mut Context<'_>) -> Poll<()> {
        if shutdown.is_stopped() {
            return Poll::Ready(());
        }
        let slot = self.slot.get_or_insert_with(|| shutdown.acquire_slot());
        let mut waker = crate::util::lock(&slot.waker);
        if shutdown.is_stopped() {
            return Poll::Ready(());
        }
        crate::util::set_waker(&mut waker, cx.waker());
        slot.deadline_ms.store(self.deadline_ms, Ordering::Release);
        slot.armed.store(true, Ordering::Release);
        Poll::Pending
    }
}

impl Drop for WaitSlot {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            slot.armed.store(false, Ordering::Release);
            push_tls_waiter(slot);
        }
    }
}

pub(crate) struct Wait<'a> {
    shutdown: &'a Shutdown,
    slot: WaitSlot,
}

impl Future for Wait<'_> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        this.slot.poll_wake(this.shutdown, cx)
    }
}

#[cfg(test)]
#[path = "shutdown_tests.rs"]
mod tests;
