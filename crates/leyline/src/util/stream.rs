use std::future::{Future, poll_fn};
#[cfg(feature = "multipart")]
use std::marker::PhantomData;
use std::pin::Pin;
use std::task::{Context, Poll, Waker};

use futures_core::Stream;
use pin_project_lite::pin_project;

pin_project! {
    #[project = EitherProj]
    pub(crate) enum Either<L, R> {
        Left { #[pin] inner: L },
        Right { #[pin] inner: R },
    }
}

impl<L, R> Either<L, R> {
    pub(crate) fn left(inner: L) -> Self {
        Self::Left { inner }
    }

    pub(crate) fn right(inner: R) -> Self {
        Self::Right { inner }
    }
}

impl<L, R> Future for Either<L, R>
where
    L: Future,
    R: Future<Output = L::Output>,
{
    type Output = L::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        match self.project() {
            EitherProj::Left { inner } => inner.poll(cx),
            EitherProj::Right { inner } => inner.poll(cx),
        }
    }
}

pin_project! {
    pub(crate) struct Map<F, T> {
        #[pin]
        fut: F,
        f: Option<T>,
    }
}

pub(crate) fn map<F, T, U>(fut: F, f: T) -> Map<F, T>
where
    F: Future,
    T: FnOnce(F::Output) -> U,
{
    Map { fut, f: Some(f) }
}

impl<F, T, U> Future for Map<F, T>
where
    F: Future,
    T: FnOnce(F::Output) -> U,
{
    type Output = U;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<U> {
        let this = self.project();
        match this.fut.poll(cx) {
            Poll::Ready(out) => Poll::Ready(this.f.take().expect("Map polled after ready")(out)),
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(crate) fn now_or_never<F: Future>(fut: F) -> Option<F::Output> {
    let mut cx = Context::from_waker(Waker::noop());
    let fut = std::pin::pin!(fut);
    match fut.poll(&mut cx) {
        Poll::Ready(out) => Some(out),
        Poll::Pending => None,
    }
}

pub(crate) fn next<S: Stream + Unpin + ?Sized>(
    stream: &mut S,
) -> impl Future<Output = Option<S::Item>> + '_ {
    poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx))
}

#[cfg(feature = "multipart")]
pub(crate) struct Empty<T>(PhantomData<fn() -> T>);

#[cfg(feature = "multipart")]
pub(crate) fn empty<T>() -> Empty<T> {
    Empty(PhantomData)
}

#[cfg(feature = "multipart")]
impl<T> Stream for Empty<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<T>> {
        Poll::Ready(None)
    }
}

#[cfg(feature = "multipart")]
pin_project! {
    pub(crate) struct Once<F> {
        #[pin]
        fut: Option<F>,
    }
}

#[cfg(feature = "multipart")]
pub(crate) fn once<F: Future>(fut: F) -> Once<F> {
    Once { fut: Some(fut) }
}

#[cfg(feature = "multipart")]
impl<F: Future> Stream for Once<F> {
    type Item = F::Output;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<F::Output>> {
        let mut this = self.project();
        let Some(fut) = this.fut.as_mut().as_pin_mut() else {
            return Poll::Ready(None);
        };
        match fut.poll(cx) {
            Poll::Ready(item) => {
                this.fut.set(None);
                Poll::Ready(Some(item))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

#[cfg(feature = "websocket")]
pin_project! {
    pub(crate) struct Unfold<T, F, Fut> {
        f: F,
        state: Option<T>,
        #[pin]
        fut: Option<Fut>,
    }
}

#[cfg(feature = "websocket")]
pub(crate) fn unfold<T, F, Fut, Item>(seed: T, f: F) -> Unfold<T, F, Fut>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Option<(Item, T)>>,
{
    Unfold {
        f,
        state: Some(seed),
        fut: None,
    }
}

#[cfg(feature = "websocket")]
impl<T, F, Fut, Item> Stream for Unfold<T, F, Fut>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Option<(Item, T)>>,
{
    type Item = Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Item>> {
        let mut this = self.project();
        if this.fut.is_none() {
            let Some(state) = this.state.take() else {
                return Poll::Ready(None);
            };
            this.fut.set(Some((this.f)(state)));
        }
        let Some(fut) = this.fut.as_mut().as_pin_mut() else {
            return Poll::Ready(None);
        };
        match fut.poll(cx) {
            Poll::Ready(Some((item, next))) => {
                this.fut.set(None);
                *this.state = Some(next);
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                this.fut.set(None);
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

pub(crate) struct FutureSet<Fut> {
    items: Vec<Fut>,
    cursor: usize,
}

impl<Fut> Default for FutureSet<Fut> {
    fn default() -> Self {
        Self {
            items: Vec::new(),
            cursor: 0,
        }
    }
}

impl<Fut: Future + Unpin> FutureSet<Fut> {
    pub(crate) fn push(&mut self, fut: Fut) {
        self.items.push(fut);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl<Fut: Future + Unpin> Stream for FutureSet<Fut> {
    type Item = Fut::Output;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let len = this.items.len();
        if len == 0 {
            return Poll::Ready(None);
        }
        let start = this.cursor % len;
        for step in 0..len {
            let idx = (start + step) % len;
            if let Poll::Ready(out) = Pin::new(&mut this.items[idx]).poll(cx) {
                this.items.swap_remove(idx);
                this.cursor = idx;
                return Poll::Ready(Some(out));
            }
        }
        this.cursor = (start + 1) % len;
        Poll::Pending
    }
}

#[cfg(test)]
pub(crate) struct Iter<I>(I);

#[cfg(test)]
pub(crate) fn iter<I: IntoIterator>(iter: I) -> Iter<I::IntoIter> {
    Iter(iter.into_iter())
}

#[cfg(test)]
impl<I: Iterator + Unpin> Stream for Iter<I> {
    type Item = I::Item;

    fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<I::Item>> {
        Poll::Ready(self.get_mut().0.next())
    }
}
