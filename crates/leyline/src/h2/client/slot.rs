use std::cell::RefCell;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use crate::h2::H2Error;
use crate::h2::error::ErrorCode;
use crate::wire::TransportResponse;

const TLS_POOL_CAP: usize = 64;

type Payload = Result<TransportResponse, H2Error>;

fn driver_dropped_error() -> H2Error {
    H2Error::Connection {
        code: ErrorCode::NoError,
        reason: "driver dropped response sender".into(),
    }
}

#[derive(Default)]
struct SlotInner {
    waker: Option<Waker>,
    value: Option<Payload>,
    closed: bool,
}

struct ResponseSlot {
    closed: AtomicBool,
    inner: Mutex<SlotInner>,
}

impl ResponseSlot {
    fn new() -> Self {
        Self {
            closed: AtomicBool::new(false),
            inner: Mutex::new(SlotInner::default()),
        }
    }
}

thread_local! {
    static SLOTS: RefCell<Vec<Arc<ResponseSlot>>> = const { RefCell::new(Vec::new()) };
}

fn acquire_slot() -> Arc<ResponseSlot> {
    let recycled = SLOTS
        .try_with(|pool| pool.borrow_mut().pop())
        .ok()
        .flatten();
    recycled.unwrap_or_else(|| Arc::new(ResponseSlot::new()))
}

fn recycle(mut slot: Arc<ResponseSlot>) {
    let Some(outer) = Arc::get_mut(&mut slot) else {
        return;
    };
    *outer.closed.get_mut() = false;
    if let Ok(inner) = outer.inner.get_mut() {
        inner.value = None;
        inner.waker = None;
        inner.closed = false;
    } else {
        return;
    }
    if SLOTS
        .try_with(|pool| {
            let mut pool = pool.borrow_mut();
            if pool.len() < TLS_POOL_CAP {
                pool.push(slot);
            }
        })
        .is_err()
    {}
}

pub(crate) struct ResponseTx {
    slot: Option<Arc<ResponseSlot>>,
}

pub(crate) struct ResponseRx {
    slot: Option<Arc<ResponseSlot>>,
}

const _: () = assert!(
    size_of::<ResponseTx>() == size_of::<usize>(),
    "ResponseTx stays one pointer so DriverCommand remains compact"
);

pub(crate) fn response_slot() -> (ResponseTx, ResponseRx) {
    let slot = acquire_slot();
    let tx = ResponseTx {
        slot: Some(Arc::clone(&slot)),
    };
    let rx = ResponseRx { slot: Some(slot) };
    (tx, rx)
}

impl ResponseTx {
    pub(crate) fn is_closed(&self) -> bool {
        self.slot
            .as_ref()
            .is_none_or(|s| s.closed.load(Ordering::Acquire))
    }

    pub(crate) fn send(mut self, val: Payload) -> bool {
        let Some(slot) = self.slot.take() else {
            return false;
        };
        if slot.closed.load(Ordering::Acquire) {
            recycle(slot);
            return false;
        }
        let (delivered, waker) = {
            let mut inner = crate::util::lock(&slot.inner);
            if inner.closed {
                (false, None)
            } else {
                inner.value = Some(val);
                (true, inner.waker.take())
            }
        };
        recycle(slot);
        if let Some(waker) = waker {
            waker.wake();
        }
        delivered
    }
}

fn close_slot(slot: Arc<ResponseSlot>, wake: bool) {
    slot.closed.store(true, Ordering::Release);
    let waker = {
        let mut inner = crate::util::lock(&slot.inner);
        inner.closed = true;
        if wake {
            inner.waker.take()
        } else {
            inner.waker = None;
            None
        }
    };
    recycle(slot);
    if let Some(waker) = waker {
        waker.wake();
    }
}

impl Drop for ResponseTx {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            close_slot(slot, true);
        }
    }
}

impl Future for ResponseRx {
    type Output = Payload;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let slot = this
            .slot
            .as_ref()
            .expect("invariant: ResponseRx polled after completion");
        let ready = {
            let mut inner = crate::util::lock(&slot.inner);
            if let Some(val) = inner.value.take() {
                Some(val)
            } else if inner.closed {
                Some(Err(driver_dropped_error()))
            } else {
                crate::util::set_waker(&mut inner.waker, cx.waker());
                None
            }
        };
        match ready {
            Some(out) => {
                if let Some(slot) = this.slot.take() {
                    recycle(slot);
                }
                Poll::Ready(out)
            }
            None => Poll::Pending,
        }
    }
}

impl Drop for ResponseRx {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            close_slot(slot, false);
        }
    }
}
