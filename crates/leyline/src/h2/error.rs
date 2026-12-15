use crate::error::BodyLimit;
use crate::error::{Cause, Error, Kind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
#[non_exhaustive]
pub enum ErrorCode {
    NoError = 0x0,
    ProtocolError = 0x1,
    InternalError = 0x2,
    FlowControlError = 0x3,
    SettingsTimeout = 0x4,
    StreamClosed = 0x5,
    FrameSizeError = 0x6,
    RefusedStream = 0x7,
    Cancel = 0x8,
    CompressionError = 0x9,
    ConnectError = 0xa,
    EnhanceYourCalm = 0xb,
    InadequateSecurity = 0xc,
    Http11Required = 0xd,
}

impl ErrorCode {
    pub fn from_u32(val: u32) -> Self {
        match val {
            0x0 => Self::NoError,
            0x1 => Self::ProtocolError,
            0x2 => Self::InternalError,
            0x3 => Self::FlowControlError,
            0x4 => Self::SettingsTimeout,
            0x5 => Self::StreamClosed,
            0x6 => Self::FrameSizeError,
            0x7 => Self::RefusedStream,
            0x8 => Self::Cancel,
            0x9 => Self::CompressionError,
            0xa => Self::ConnectError,
            0xb => Self::EnhanceYourCalm,
            0xc => Self::InadequateSecurity,
            0xd => Self::Http11Required,
            _ => Self::InternalError,
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum H2Error {
    Connection { code: ErrorCode, reason: String },
    Stream { stream_id: u32, code: ErrorCode },
    NotSent,
    Io(std::io::Error),
    Hpack(String),
    FrameTooLarge { size: u32, max: u32 },
    RequestBody(std::io::Error),
    BodyLimit(BodyLimit),
    NoExtendedConnect,
    InvalidRequest(String),
}

impl std::fmt::Display for H2Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connection { code, reason } => write!(f, "connection error: {code:?} - {reason}"),
            Self::Stream { stream_id, code } => write!(f, "stream {stream_id} error: {code:?}"),
            Self::NotSent => f.write_str("request not sent: the connection is closing"),
            Self::Io(err) => write!(f, "io: {err}"),
            Self::Hpack(msg) => write!(f, "hpack: {msg}"),
            Self::FrameTooLarge { size, max } => write!(f, "frame size {size} exceeds max {max}"),
            Self::RequestBody(_) => f.write_str("request body stream failed"),
            Self::BodyLimit(limit) => write!(f, "{limit}"),
            Self::NoExtendedConnect => {
                f.write_str("peer did not advertise SETTINGS_ENABLE_CONNECT_PROTOCOL=1")
            }
            Self::InvalidRequest(msg) => write!(f, "invalid request: {msg}"),
        }
    }
}

impl std::error::Error for H2Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) | Self::RequestBody(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for H2Error {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

fn copy_io(io: &std::io::Error) -> std::io::Error {
    crate::error::copy_io(io)
}

impl H2Error {
    pub(crate) fn duplicate(&self) -> Self {
        match self {
            Self::Connection { code, reason } => Self::Connection {
                code: *code,
                reason: reason.clone(),
            },
            Self::Stream { stream_id, code } => Self::Stream {
                stream_id: *stream_id,
                code: *code,
            },
            Self::NotSent => Self::NotSent,
            Self::Io(io) => Self::Io(copy_io(io)),
            Self::Hpack(message) => Self::Hpack(message.clone()),
            Self::FrameTooLarge { size, max } => Self::FrameTooLarge {
                size: *size,
                max: *max,
            },
            Self::RequestBody(io) => Self::RequestBody(copy_io(io)),
            Self::BodyLimit(limit) => Self::BodyLimit(*limit),
            Self::NoExtendedConnect => Self::NoExtendedConnect,
            Self::InvalidRequest(message) => Self::InvalidRequest(message.clone()),
        }
    }

    /// Returns true when the error ends the whole connection, not one stream.
    pub(crate) fn connection_failed(&self) -> bool {
        match self {
            Self::Io(io) => !crate::error::is_tls_record_error(io),
            Self::Connection { .. }
            | Self::NotSent
            | Self::Hpack(_)
            | Self::FrameTooLarge { .. } => true,
            _ => false,
        }
    }

    /// Returns true when the peer never processed the request, so it is safe to send again.
    pub(crate) fn refused(&self) -> bool {
        matches!(
            self,
            Self::NotSent
                | Self::Stream {
                    code: ErrorCode::RefusedStream,
                    ..
                }
        )
    }

    /// Returns the RFC 9113 error code the error carries.
    pub(crate) fn code(&self) -> Option<ErrorCode> {
        match self {
            Self::Connection { code, .. } | Self::Stream { code, .. } => Some(*code),
            Self::NotSent => Some(ErrorCode::RefusedStream),
            _ => None,
        }
    }
}

impl From<H2Error> for Error {
    fn from(e: H2Error) -> Self {
        match e {
            H2Error::BodyLimit(limit) => limit.error(),
            H2Error::RequestBody(io) => Error::from_request_body(io),
            H2Error::Io(io) if crate::error::is_tls_record_error(&io) => {
                Error::new(Kind::Tls).with_source(io)
            }
            other => Error::new(Kind::Http2).with_cause(other),
        }
    }
}

impl Cause for H2Error {
    fn is_closed(&self) -> bool {
        matches!(
            self,
            Self::Io(io) if !crate::error::is_tls_record_error(io)
        ) || matches!(
            self,
            Self::Connection {
                code: ErrorCode::NoError,
                ..
            }
        )
    }

    fn refused(&self) -> bool {
        H2Error::refused(self)
    }

    fn h2_code(&self) -> Option<u32> {
        self.code().map(|code| code as u32)
    }

    fn duplicate(&self) -> Option<Box<dyn Cause>> {
        Some(Box::new(H2Error::duplicate(self)))
    }
}

#[cfg(test)]
impl Error {
    pub(crate) fn h2(&self) -> Option<&H2Error> {
        self.source_as()
    }
}
