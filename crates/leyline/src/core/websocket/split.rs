use std::pin::Pin;
use std::task::{Context, Poll};

use futures_sink::Sink;

use super::wire::{WsReader, WsWriter};
use super::{Message, WsIo};
use crate::error::{Error, Result};

pub(super) struct WsSink {
    pub(super) inner: WsWriter<WsIo>,
    pub(super) version: http::Version,
}

impl Sink<Message> for WsSink {
    type Error = Error;

    fn poll_ready(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_ready_sink(cx)
    }

    fn start_send(mut self: Pin<&mut Self>, item: Message) -> Result<()> {
        self.inner.start_send_sink(item)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_flush_sink(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.inner.poll_close_sink(cx)
    }
}

pub(super) struct WsStream {
    pub(super) inner: WsReader<WsIo>,
    pub(super) version: http::Version,
}

impl WsStream {
    pub(super) async fn recv(&mut self) -> Result<Option<Message>> {
        self.inner.recv().await
    }
}
