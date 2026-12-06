use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use tokio::sync::Notify;

#[repr(align(128))]
struct CounterLine {
    available: AtomicUsize,
}

#[repr(align(128))]
struct WaitLine {
    waiters: AtomicUsize,
    notify: Notify,
}

pub(crate) struct H1Permits {
    counter: CounterLine,
    wait: WaitLine,
}

impl H1Permits {
    pub(crate) fn new(max: usize) -> Self {
        Self {
            counter: CounterLine {
                available: AtomicUsize::new(max),
            },
            wait: WaitLine {
                waiters: AtomicUsize::new(0),
                notify: Notify::new(),
            },
        }
    }

    #[inline]
    pub(crate) fn try_acquire(&self) -> bool {
        let mut cur = self.counter.available.load(Ordering::Relaxed);
        while cur > 0 {
            match self.counter.available.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::Acquire,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
        false
    }

    #[inline]
    fn try_acquire_strict(&self) -> bool {
        let mut cur = self.counter.available.load(Ordering::SeqCst);
        while cur > 0 {
            match self.counter.available.compare_exchange_weak(
                cur,
                cur - 1,
                Ordering::SeqCst,
                Ordering::Relaxed,
            ) {
                Ok(_) => return true,
                Err(next) => cur = next,
            }
        }
        false
    }

    #[inline]
    pub(crate) fn release(&self) {
        self.counter.available.fetch_add(1, Ordering::SeqCst);
        if self.wait.waiters.load(Ordering::Acquire) != 0 {
            self.wait.notify.notify_one();
        }
    }

    #[inline]
    pub(crate) fn available_permits(&self) -> usize {
        self.counter.available.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn try_acquire_owned(self: &Arc<Self>) -> Option<H1OwnedPermit> {
        self.try_acquire().then(|| H1OwnedPermit(Arc::clone(self)))
    }

    #[cold]
    pub(crate) async fn acquire_owned(self: Arc<Self>) -> H1OwnedPermit {
        if self.try_acquire() {
            return H1OwnedPermit(self);
        }
        loop {
            let notified = self.wait.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let _guard = WaiterGuard::new(&self.wait.waiters);
            if self.try_acquire_strict() {
                break;
            }
            notified.await;
        }
        H1OwnedPermit(self)
    }
}

struct WaiterGuard<'a>(&'a AtomicUsize);

impl<'a> WaiterGuard<'a> {
    fn new(waiters: &'a AtomicUsize) -> Self {
        waiters.fetch_add(1, Ordering::SeqCst);
        Self(waiters)
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Release);
    }
}

pub(crate) struct H1OwnedPermit(Arc<H1Permits>);

impl Drop for H1OwnedPermit {
    fn drop(&mut self) {
        self.0.release();
    }
}
