use core::fmt;
use std::io;

use ironrdp_core::{DecodeError, EncodeError};
use ironrdp_pdu::PduError;

/// Result type returned by `rdp-server` operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Errors produced by the TLS-only RDP server.
#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Decode(DecodeError),
    Encode(EncodeError),
    Pdu(PduError),
    Protocol(String),
    Custom(Box<dyn std::error::Error + Send + Sync>),
}

impl Error {
    /// Construct a protocol state/negotiation error.
    pub fn protocol(msg: impl Into<String>) -> Self {
        Self::Protocol(msg.into())
    }

    /// Wrap a backend or caller error.
    pub fn custom<E>(err: E) -> Self
    where
        E: Into<Box<dyn std::error::Error + Send + Sync>>,
    {
        Self::Custom(err.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "RDP I/O error: {err}"),
            Self::Decode(err) => write!(f, "RDP decode error: {err}"),
            Self::Encode(err) => write!(f, "RDP encode error: {err}"),
            Self::Pdu(err) => write!(f, "RDP PDU error: {err}"),
            Self::Protocol(msg) => write!(f, "RDP protocol error: {msg}"),
            Self::Custom(err) => write!(f, "RDP server error: {err}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Decode(err) => Some(err),
            Self::Encode(err) => Some(err),
            Self::Pdu(err) => Some(err),
            Self::Protocol(_) => None,
            Self::Custom(err) => Some(err.as_ref()),
        }
    }
}

impl From<io::Error> for Error {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<DecodeError> for Error {
    fn from(err: DecodeError) -> Self {
        Self::Decode(err)
    }
}

impl From<EncodeError> for Error {
    fn from(err: EncodeError) -> Self {
        Self::Encode(err)
    }
}

impl From<PduError> for Error {
    fn from(err: PduError) -> Self {
        Self::Pdu(err)
    }
}
