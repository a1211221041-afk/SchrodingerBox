use std::fmt;
use std::io;

/// Unified error type for `workbench-relay` library and server operations.
#[derive(Debug)]
pub enum RelayError {
    Io(io::Error),
    Tls(String),
    WebSocket(String),
    Protocol(String),
    Auth(String),
    Config(String),
    Limit(String),
}

impl fmt::Display for RelayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::Tls(msg) => write!(f, "TLS error: {msg}"),
            Self::WebSocket(msg) => write!(f, "WebSocket error: {msg}"),
            Self::Protocol(msg) => write!(f, "protocol error: {msg}"),
            Self::Auth(msg) => write!(f, "authentication error: {msg}"),
            Self::Config(msg) => write!(f, "configuration error: {msg}"),
            Self::Limit(msg) => write!(f, "capacity limit error: {msg}"),
        }
    }
}

impl std::error::Error for RelayError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for RelayError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}
