use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use crate::net::BlockingTcp;

pub(crate) enum TlsIo {
    Boring(leyline_bssl_tokio::SslStream<TcpStream>),
    Records(Box<leyline_bssl_tokio::RecordStream<TcpStream>>),
    #[cfg(target_os = "linux")]
    Ktls(Box<leyline_bssl_tokio::KtlsStream>),
    Blocking(Box<leyline_bssl_tokio::RecordStream<BlockingTcp>>),
    Nested(Box<leyline_bssl_tokio::SslStream<TlsIo>>),
    #[cfg(unix)]
    Unix(Box<leyline_bssl_tokio::SslStream<tokio::net::UnixStream>>),
}

impl TlsIo {
    /// Moves a TLS 1.3 record connection onto a blocking socket; other connections stay as they are.
    pub(crate) fn blocking(self, wait: Option<std::time::Duration>) -> io::Result<Self> {
        match self {
            TlsIo::Records(records) => Ok(TlsIo::Blocking(Box::new(
                records.try_map_io(|tcp| BlockingTcp::new(tcp, wait))?,
            ))),
            other => Ok(other),
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn raw_fd(&self) -> Option<std::os::fd::RawFd> {
        use std::os::fd::AsRawFd;
        match self {
            TlsIo::Boring(s) => Some(s.get_ref().as_raw_fd()),
            TlsIo::Records(s) => Some(s.get_ref().as_raw_fd()),
            TlsIo::Ktls(s) => Some(s.get_ref().as_raw_fd()),
            TlsIo::Blocking(s) => Some(s.get_ref().raw_fd()),
            TlsIo::Nested(s) => s.get_ref().raw_fd(),
            TlsIo::Unix(_) => None,
        }
    }
}

impl AsyncRead for TlsIo {
    #[inline]
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TlsIo::Boring(s) => Pin::new(s).poll_read(cx, buf),
            TlsIo::Records(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            #[cfg(target_os = "linux")]
            TlsIo::Ktls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            TlsIo::Blocking(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            TlsIo::Nested(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
            #[cfg(unix)]
            TlsIo::Unix(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for TlsIo {
    #[inline]
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TlsIo::Boring(s) => Pin::new(s).poll_write(cx, buf),
            TlsIo::Records(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            #[cfg(target_os = "linux")]
            TlsIo::Ktls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            TlsIo::Blocking(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            TlsIo::Nested(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
            #[cfg(unix)]
            TlsIo::Unix(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn is_write_vectored(&self) -> bool {
        match self {
            TlsIo::Records(s) => s.is_write_vectored(),
            #[cfg(target_os = "linux")]
            TlsIo::Ktls(s) => s.is_write_vectored(),
            TlsIo::Blocking(s) => s.is_write_vectored(),
            _ => false,
        }
    }

    #[inline]
    fn poll_write_vectored(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            TlsIo::Records(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
            #[cfg(target_os = "linux")]
            TlsIo::Ktls(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
            TlsIo::Blocking(s) => Pin::new(s.as_mut()).poll_write_vectored(cx, bufs),
            other => {
                let first = bufs.iter().find(|b| !b.is_empty()).map_or(&[][..], |b| b);
                Pin::new(other).poll_write(cx, first)
            }
        }
    }

    #[inline]
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TlsIo::Boring(s) => Pin::new(s).poll_flush(cx),
            TlsIo::Records(s) => Pin::new(s.as_mut()).poll_flush(cx),
            #[cfg(target_os = "linux")]
            TlsIo::Ktls(s) => Pin::new(s.as_mut()).poll_flush(cx),
            TlsIo::Blocking(s) => Pin::new(s.as_mut()).poll_flush(cx),
            TlsIo::Nested(s) => Pin::new(s.as_mut()).poll_flush(cx),
            #[cfg(unix)]
            TlsIo::Unix(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    #[inline]
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            TlsIo::Boring(s) => Pin::new(s).poll_shutdown(cx),
            TlsIo::Records(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            #[cfg(target_os = "linux")]
            TlsIo::Ktls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            TlsIo::Blocking(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            TlsIo::Nested(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
            #[cfg(unix)]
            TlsIo::Unix(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

pub struct TlsStream {
    pub(crate) stream: TlsIo,
    pub alpn: Option<Vec<u8>>,
    pub peer_cert_der: Option<Vec<u8>>,
    pub tls_version: Option<String>,
    pub tls_cipher: Option<String>,
    pub ech_accepted: bool,
}

impl TlsStream {
    pub(crate) fn is_h2(&self) -> bool {
        self.alpn.as_deref() == Some(super::alpn::H2)
    }
}
