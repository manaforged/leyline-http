use std::io;

use leyline_bssl::ssl::ErrorCode;

use crate::error::{Cause, Error, Kind};
use crate::net::NetError;

#[derive(Debug)]
#[non_exhaustive]
pub enum TlsError {
    SslConfig(String),
    Profile(String),
    TrustStore(String),
    Handshake(String),
    Rejected(io::Error),
    HandshakeIo(io::Error),
    Certificate {
        verify_code: Option<i32>,
        reason: Option<&'static str>,
        detail: String,
    },
    Hostname(String),
    Pinning(String),
    Net(NetError),
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::SslConfig(msg) => write!(f, "ssl config: {msg}"),
            Self::Profile(msg) => write!(f, "tls profile: {msg}"),
            Self::TrustStore(msg) => write!(f, "trust store: {msg}"),
            Self::Handshake(msg) => write!(f, "tls handshake: {msg}"),
            Self::Rejected(_) => f.write_str("tls handshake closed or reset by peer"),
            Self::HandshakeIo(_) => f.write_str("tls handshake io"),
            Self::Certificate { detail, .. } => {
                write!(f, "certificate verification failed: {detail}")
            }
            Self::Hostname(msg) => write!(f, "hostname: {msg}"),
            Self::Pinning(msg) => write!(f, "certificate pin: {msg}"),
            Self::Net(net) => write!(f, "{net}"),
        }
    }
}

impl std::error::Error for TlsError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Rejected(err) | Self::HandshakeIo(err) => Some(err),
            Self::Net(net) => net.source(),
            _ => None,
        }
    }
}

impl From<NetError> for TlsError {
    fn from(err: NetError) -> Self {
        Self::Net(err)
    }
}

impl TlsError {
    pub(crate) fn kind(&self) -> Kind {
        match self {
            Self::Net(net) => net.kind(),
            Self::SslConfig(_) | Self::Profile(_) | Self::TrustStore(_) => Kind::Config,
            Self::Handshake(_)
            | Self::Rejected(_)
            | Self::HandshakeIo(_)
            | Self::Certificate { .. }
            | Self::Hostname(_)
            | Self::Pinning(_) => Kind::Tls,
        }
    }

    pub(crate) fn from_handshake<S>(e: &leyline_bssl_tokio::HandshakeError<S>) -> Self {
        if let Some(io) = e.as_io_error() {
            let copy = crate::error::copy_io(io);
            if crate::error::is_peer_closed(io.kind()) {
                return Self::Rejected(copy);
            }
            return Self::HandshakeIo(copy);
        }
        let msg = e.to_string();
        if e.code() == Some(ErrorCode::SYSCALL) {
            Self::Rejected(io::Error::new(io::ErrorKind::UnexpectedEof, msg))
        } else {
            Self::Handshake(msg)
        }
    }

    pub(crate) fn from_stack(e: leyline_bssl::error::ErrorStack) -> Self {
        Self::SslConfig(e.to_string())
    }

    fn net(&self) -> Option<&NetError> {
        match self {
            Self::Net(e) => Some(e),
            _ => None,
        }
    }

    pub(crate) fn into_proxy(self) -> Self {
        match self {
            Self::Net(e) => Self::Net(e.into_proxy()),
            Self::HandshakeIo(e) | Self::Rejected(e) => Self::Net(NetError::proxy_io(e)),
            other => Self::Net(NetError::proxy(other.to_string())),
        }
    }

    fn copy(&self) -> Self {
        let io = crate::error::copy_io;
        match self {
            Self::SslConfig(m) => Self::SslConfig(m.clone()),
            Self::Profile(m) => Self::Profile(m.clone()),
            Self::TrustStore(m) => Self::TrustStore(m.clone()),
            Self::Handshake(m) => Self::Handshake(m.clone()),
            Self::Rejected(e) => Self::Rejected(io(e)),
            Self::HandshakeIo(e) => Self::HandshakeIo(io(e)),
            Self::Certificate {
                verify_code,
                reason,
                detail,
            } => Self::Certificate {
                verify_code: *verify_code,
                reason: *reason,
                detail: detail.clone(),
            },
            Self::Hostname(m) => Self::Hostname(m.clone()),
            Self::Pinning(m) => Self::Pinning(m.clone()),
            Self::Net(e) => Self::Net(e.copy()),
        }
    }
}

impl Cause for TlsError {
    fn kind(&self) -> Option<Kind> {
        Some(TlsError::kind(self))
    }

    fn is_connect_phase(&self) -> bool {
        self.net().is_some_and(Cause::is_connect_phase) || self.is_handshake()
    }

    fn is_handshake(&self) -> bool {
        matches!(
            self,
            Self::Handshake(_) | Self::HandshakeIo(_) | Self::Rejected(_)
        )
    }

    fn is_proxy(&self) -> bool {
        self.net().is_some_and(Cause::is_proxy)
    }

    fn proxy_status(&self) -> Option<u16> {
        self.net()?.proxy_status()
    }

    fn is_transient(&self) -> bool {
        self.net().is_some_and(Cause::is_transient)
    }

    fn io_source(&self) -> Option<&io::Error> {
        match self {
            Self::HandshakeIo(e) | Self::Rejected(e) => Some(e),
            Self::Net(e) => e.io_source(),
            _ => None,
        }
    }

    fn duplicate(&self) -> Option<Box<dyn Cause>> {
        Some(Box::new(self.copy()))
    }
}

impl From<TlsError> for Error {
    fn from(e: TlsError) -> Self {
        Error::new(e.kind()).with_cause(e)
    }
}

impl From<NetError> for Error {
    fn from(e: NetError) -> Self {
        Error::from(TlsError::from(e))
    }
}

#[cfg(test)]
impl Error {
    pub(crate) fn tls(&self) -> Option<&TlsError> {
        self.source_as()
    }
}
