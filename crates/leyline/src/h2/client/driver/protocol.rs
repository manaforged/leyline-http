use std::collections::VecDeque;
#[cfg(feature = "websocket")]
use std::io;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

#[cfg(feature = "websocket")]
use bytes::Bytes;
use tokio::sync::{Notify, mpsc};

use crate::h2::H2Error;
#[cfg(any(test, feature = "bench-internals", feature = "websocket"))]
use crate::h2::connection::PseudoHeaders;
use crate::h2::connection::{PseudoList, build_pseudo_fields};
use crate::header_str::HeaderStr;
use crate::profile::PseudoOrder;
use crate::wire::Body;

use super::ResponseSink;

pub(crate) const MAX_FLOW_WINDOW: i64 = crate::h2::frame::U31_MAX as i64;

pub(crate) fn checked_window_add(current: i64, delta: i64) -> Result<i64, i64> {
    let new_win = current.saturating_add(delta);
    if new_win > MAX_FLOW_WINDOW {
        Err(new_win)
    } else {
        Ok(new_win)
    }
}

enum RequestTarget {
    Url {
        method: HeaderStr,
        url: crate::core::into_url::TargetUrl,
    },
    #[cfg(any(test, feature = "bench-internals", feature = "websocket"))]
    Pseudo(Box<PseudoHeaders>),
}

pub struct Head {
    target: RequestTarget,
    pub(crate) headers: crate::wire::RequestHeaders,
    pub(crate) extra: crate::core::headers::HeaderList,
    pub(crate) body_limit: crate::error::BodyLimit,
    pub(crate) early_hints: Option<crate::wire::EarlyHints>,
}

impl Head {
    #[cfg(any(test, feature = "bench-internals", feature = "websocket"))]
    /// Builds a request head from its pseudo-headers and header fields.
    pub fn new(pseudo: PseudoHeaders, headers: Vec<crate::wire::HeaderPair>) -> Self {
        Self {
            target: RequestTarget::Pseudo(Box::new(pseudo)),
            headers: headers.into(),
            extra: crate::core::headers::HeaderList::new(),
            body_limit: crate::error::BodyLimit::session(crate::wire::DEFAULT_MAX_BODY_SIZE),
            early_hints: None,
        }
    }

    pub(crate) fn from_url(
        method: HeaderStr,
        url: Arc<url::Url>,
        headers: crate::wire::RequestHeaders,
        body_limit: crate::error::BodyLimit,
    ) -> Self {
        Self::from_target(
            method,
            crate::core::into_url::TargetUrl::Full(url),
            headers,
            body_limit,
        )
    }

    pub(crate) fn from_target(
        method: HeaderStr,
        url: crate::core::into_url::TargetUrl,
        headers: crate::wire::RequestHeaders,
        body_limit: crate::error::BodyLimit,
    ) -> Self {
        Self {
            target: RequestTarget::Url { method, url },
            headers,
            extra: crate::core::headers::HeaderList::new(),
            body_limit,
            early_hints: None,
        }
    }

    pub(crate) fn with_extra(mut self, extra: crate::core::headers::HeaderList) -> Self {
        self.extra = extra;
        self
    }

    pub(crate) fn with_early_hints(mut self, hook: Option<&crate::wire::EarlyHints>) -> Self {
        self.early_hints = hook.cloned();
        self
    }

    pub(crate) fn url_target(&self) -> Option<(&HeaderStr, &Arc<url::Url>)> {
        match &self.target {
            RequestTarget::Url { method, url } => url.as_full().map(|u| (method, u)),
            #[cfg(any(test, feature = "bench-internals", feature = "websocket"))]
            RequestTarget::Pseudo(_) => None,
        }
    }

    pub(crate) fn method_is(&self, method: &http::Method) -> bool {
        match &self.target {
            RequestTarget::Url { method: m, .. } => m.eq_ignore_ascii_case(method.as_str()),
            #[cfg(any(test, feature = "bench-internals", feature = "websocket"))]
            RequestTarget::Pseudo(pseudo) => pseudo.method_is(method),
        }
    }

    pub(crate) fn build_pseudo_list<'a>(
        &'a self,
        pseudo_order: &[PseudoOrder; 4],
    ) -> Result<PseudoList<'a>, H2Error> {
        match &self.target {
            RequestTarget::Url { method, url } => build_pseudo_fields(
                method.as_str(),
                "https",
                url.authority(),
                url.request_target(),
                None,
                pseudo_order,
            ),
            #[cfg(any(test, feature = "bench-internals", feature = "websocket"))]
            RequestTarget::Pseudo(pseudo) => pseudo.build_pseudo_list(pseudo_order),
        }
    }
}

#[cfg(feature = "websocket")]
pub(crate) struct OpenConnect {
    pub(crate) head: Box<Head>,
    pub(crate) write_rx: mpsc::Receiver<io::Result<Bytes>>,
    pub(crate) sink: ResponseSink,
    pub(crate) slot: Option<super::super::handle::Slot>,
}

impl crate::util::SlabItem for Head {
    fn slab() -> &'static std::thread::LocalKey<std::cell::RefCell<crate::util::SlabPool<Self>>> {
        thread_local! {
            static HEAD_SLAB: std::cell::RefCell<crate::util::SlabPool<Head>> =
                const { std::cell::RefCell::new(crate::util::SlabPool::new()) };
        }
        &HEAD_SLAB
    }
}

pub(crate) enum RequestHead {
    Shared(Arc<Head>),
    Pooled(crate::util::SlabBox<Head>),
}

impl RequestHead {
    #[inline]
    pub(crate) fn pooled(head: Head) -> Self {
        Self::Pooled(crate::util::SlabBox::new(head))
    }
}

impl std::ops::Deref for RequestHead {
    type Target = Head;

    #[inline]
    fn deref(&self) -> &Head {
        match self {
            Self::Shared(h) => h,
            Self::Pooled(h) => h,
        }
    }
}

impl From<Arc<Head>> for RequestHead {
    #[inline]
    fn from(head: Arc<Head>) -> Self {
        Self::Shared(head)
    }
}

pub(crate) enum DriverCommand {
    SendRequest {
        head: RequestHead,
        body: Body,
        sink: ResponseSink,
        slot: Option<super::super::handle::Slot>,
    },
    #[cfg(feature = "websocket")]
    OpenConnect(Box<OpenConnect>),
    Ping(super::Ping),
}

const _: () = assert!(
    size_of::<DriverCommand>() <= 80,
    "DriverCommand is stored inline in the unbounded channel without per-request boxing"
);

pub(super) type CommandSlot = DriverCommand;

struct CommandQueueInner {
    items: VecDeque<CommandSlot>,
    rx_closed: bool,
    tx_closed: bool,
    waker: Option<Waker>,
}

#[repr(align(128))]
struct Waiters {
    waiting: AtomicUsize,
    space: Notify,
}

struct Queue {
    inner: Mutex<CommandQueueInner>,
    queued: AtomicUsize,
    has_items: AtomicBool,
    tx_closed: AtomicBool,
    tx_count: AtomicUsize,
    capacity: usize,
    waiters: Waiters,
}

pub(crate) struct CommandTx {
    queue: Arc<Queue>,
}

impl Clone for CommandTx {
    fn clone(&self) -> Self {
        self.queue.tx_count.fetch_add(1, Ordering::Relaxed);
        Self {
            queue: Arc::clone(&self.queue),
        }
    }
}

impl Drop for CommandTx {
    fn drop(&mut self) {
        if self.queue.tx_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            let waker = {
                let mut inner = crate::util::lock(&self.queue.inner);
                inner.tx_closed = true;
                self.queue.tx_closed.store(true, Ordering::Release);
                inner.waker.take()
            };
            if let Some(waker) = waker {
                waker.wake();
            }
        }
    }
}

pub(super) struct CommandRx {
    queue: Arc<Queue>,
    local: VecDeque<CommandSlot>,
    pending_sub: usize,
    last_waker: Option<Waker>,
}

pub(super) fn command_channel(capacity: usize) -> (CommandTx, CommandRx) {
    let queue = Arc::new(Queue {
        inner: Mutex::new(CommandQueueInner {
            items: VecDeque::new(),
            rx_closed: false,
            tx_closed: false,
            waker: None,
        }),
        queued: AtomicUsize::new(0),
        has_items: AtomicBool::new(false),
        tx_closed: AtomicBool::new(false),
        tx_count: AtomicUsize::new(1),
        capacity,
        waiters: Waiters {
            waiting: AtomicUsize::new(0),
            space: Notify::new(),
        },
    });
    (
        CommandTx {
            queue: Arc::clone(&queue),
        },
        CommandRx {
            queue,
            local: VecDeque::new(),
            pending_sub: 0,
            last_waker: None,
        },
    )
}

pub(crate) enum CommandSendError {
    Full(DriverCommand),
    Closed(DriverCommand),
}

struct WaitingGuard<'a>(&'a AtomicUsize);

impl Drop for WaitingGuard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl CommandTx {
    pub(crate) fn try_send(&self, cmd: DriverCommand) -> Result<(), CommandSendError> {
        let waker = {
            let mut inner = crate::util::lock(&self.queue.inner);
            if inner.rx_closed {
                return Err(CommandSendError::Closed(cmd));
            }
            if self.queue.queued.load(Ordering::Acquire) >= self.queue.capacity {
                return Err(CommandSendError::Full(cmd));
            }
            inner.items.push_back(cmd);
            if inner.items.len() == 1 {
                self.queue.has_items.store(true, Ordering::Release);
            }
            self.queue.queued.fetch_add(1, Ordering::AcqRel);
            inner.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
        Ok(())
    }

    #[cold]
    pub(crate) async fn send_slow(
        &self,
        mut cmd: DriverCommand,
    ) -> Result<(), mpsc::error::SendError<DriverCommand>> {
        self.queue.waiters.waiting.fetch_add(1, Ordering::AcqRel);
        let _guard = WaitingGuard(&self.queue.waiters.waiting);
        let mut waited = false;
        loop {
            let space = self.queue.waiters.space.notified();
            tokio::pin!(space);
            space.as_mut().enable();
            match self.try_send(cmd) {
                Ok(()) => {
                    if waited && self.queue.queued.load(Ordering::Acquire) < self.queue.capacity {
                        self.queue.waiters.space.notify_one();
                    }
                    return Ok(());
                }
                Err(CommandSendError::Closed(cmd)) => return Err(mpsc::error::SendError(cmd)),
                Err(CommandSendError::Full(returned)) => {
                    cmd = returned;
                    space.await;
                    waited = true;
                }
            }
        }
    }

    pub(crate) async fn send(
        &self,
        cmd: DriverCommand,
    ) -> Result<(), mpsc::error::SendError<DriverCommand>> {
        match self.try_send(cmd) {
            Ok(()) => Ok(()),
            Err(CommandSendError::Closed(cmd)) => Err(mpsc::error::SendError(cmd)),
            Err(CommandSendError::Full(cmd)) => Box::pin(self.send_slow(cmd)).await,
        }
    }
}

impl Drop for CommandRx {
    fn drop(&mut self) {
        self.local.clear();
        self.pending_sub = 0;
        let drained = {
            let mut inner = crate::util::lock(&self.queue.inner);
            inner.rx_closed = true;
            let drained = std::mem::take(&mut inner.items);
            self.queue.queued.store(0, Ordering::Release);
            self.queue.has_items.store(false, Ordering::Release);
            drained
        };
        drop(drained);
        self.queue.waiters.space.notify_waiters();
    }
}

const COMMAND_SUB_BATCH: usize = 32;

impl CommandRx {
    pub(super) fn flush_taken(&mut self) {
        let n = std::mem::take(&mut self.pending_sub);
        if n == 0 {
            return;
        }
        if self.queue.queued.fetch_sub(n, Ordering::AcqRel) >= self.queue.capacity {
            if n == 1 {
                self.queue.waiters.space.notify_one();
            } else {
                self.queue.waiters.space.notify_waiters();
            }
        }
    }

    fn taken(&mut self, cmd: DriverCommand) -> DriverCommand {
        self.pending_sub += 1;
        if self.local.is_empty()
            || self.pending_sub >= COMMAND_SUB_BATCH
            || self.queue.waiters.waiting.load(Ordering::Acquire) > 0
        {
            self.flush_taken();
        }
        cmd
    }

    fn swap_batch_locked(
        queue: &Queue,
        local: &mut VecDeque<CommandSlot>,
        last_waker: &mut Option<Waker>,
        inner: &mut CommandQueueInner,
    ) {
        std::mem::swap(&mut inner.items, local);
        queue.has_items.store(false, Ordering::Release);
        *last_waker = None;
    }

    pub(super) fn poll_recv(&mut self, cx: &mut Context<'_>) -> Poll<Option<DriverCommand>> {
        if let Some(cmd) = self.local.pop_front() {
            return Poll::Ready(Some(self.taken(cmd)));
        }
        self.flush_taken();
        if self
            .last_waker
            .as_ref()
            .is_some_and(|w| w.will_wake(cx.waker()))
            && !self.queue.has_items.load(Ordering::Acquire)
            && !self.queue.tx_closed.load(Ordering::Acquire)
        {
            return Poll::Pending;
        }
        let popped = {
            let mut inner = crate::util::lock(&self.queue.inner);
            if !inner.items.is_empty() {
                Self::swap_batch_locked(
                    &self.queue,
                    &mut self.local,
                    &mut self.last_waker,
                    &mut inner,
                );
                Poll::Ready(self.local.pop_front())
            } else if inner.tx_closed {
                self.last_waker = None;
                Poll::Ready(None)
            } else {
                crate::util::set_waker(&mut inner.waker, cx.waker());
                crate::util::set_waker(&mut self.last_waker, cx.waker());
                Poll::Pending
            }
        };
        popped.map(|opt| opt.map(|cmd| self.taken(cmd)))
    }

    pub(super) fn try_recv(&mut self) -> Result<DriverCommand, mpsc::error::TryRecvError> {
        if let Some(cmd) = self.local.pop_front() {
            return Ok(self.taken(cmd));
        }
        self.flush_taken();
        if !self.queue.has_items.load(Ordering::Acquire)
            && !self.queue.tx_closed.load(Ordering::Acquire)
        {
            return Err(mpsc::error::TryRecvError::Empty);
        }
        let popped = {
            let mut inner = crate::util::lock(&self.queue.inner);
            if !inner.items.is_empty() {
                Self::swap_batch_locked(
                    &self.queue,
                    &mut self.local,
                    &mut self.last_waker,
                    &mut inner,
                );
                Ok(self.local.pop_front().expect("checked non-empty"))
            } else if inner.tx_closed {
                self.last_waker = None;
                Err(mpsc::error::TryRecvError::Disconnected)
            } else {
                Err(mpsc::error::TryRecvError::Empty)
            }
        };
        popped.map(|cmd| self.taken(cmd))
    }

    pub(super) fn len(&self) -> usize {
        self.queue
            .queued
            .load(Ordering::Acquire)
            .saturating_sub(self.pending_sub)
    }
}

impl DriverCommand {
    pub(crate) fn is_cancelled(&self) -> bool {
        match self {
            DriverCommand::SendRequest { sink, .. } => sink.is_cancelled(),
            #[cfg(feature = "websocket")]
            DriverCommand::OpenConnect(connect) => connect.sink.is_cancelled(),
            DriverCommand::Ping(_) => false,
        }
    }

    pub(crate) fn into_sink(self) -> Option<ResponseSink> {
        match self {
            DriverCommand::SendRequest { sink, .. } => Some(sink),
            #[cfg(feature = "websocket")]
            DriverCommand::OpenConnect(connect) => Some(connect.sink),
            DriverCommand::Ping(_) => None,
        }
    }
}

#[cfg(test)]
mod command_channel_tests;
#[cfg(kani)]
mod flow_control_proofs;
#[cfg(test)]
mod flow_control_tests;
