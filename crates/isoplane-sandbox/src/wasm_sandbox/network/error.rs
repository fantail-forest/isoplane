use super::{DenyReason, DnsError};
use isoplane_contracts::guest::native_io::Error;
use std::io;
use std::net::SocketAddr;

/// Failure before guest encoding. DNS preserves all four resolver causes.
/// A refused peer, exhausted capacity and a mismatched peer remain distinct.
#[derive(Debug, thiserror::Error)]
pub enum NetworkError {
    #[error("{0}")]
    Denied(DenyReason),
    #[error("{0}")]
    Quota(DenyReason),
    #[error("{0}")]
    Dns(#[from] DnsError),
    #[error("{0}")]
    Refused(io::Error),
    #[error("{0}")]
    Io(io::Error),
    #[error("connection factory opened {actual} instead of checked destination {expected}")]
    PeerMismatch {
        expected: SocketAddr,
        actual: SocketAddr,
    },
    #[error("network operation cancelled")]
    Cancelled,
    #[error("network deadline expired")]
    Timeout,
}

impl From<DenyReason> for NetworkError {
    fn from(reason: DenyReason) -> Self {
        match reason {
            DenyReason::OpenConnectionLimit { .. } => Self::Quota(reason),
            _ => Self::Denied(reason),
        }
    }
}
impl From<io::Error> for NetworkError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::ConnectionRefused => Self::Refused(error),
            io::ErrorKind::TimedOut => Self::Timeout,
            _ => Self::Io(error),
        }
    }
}

impl From<NetworkError> for Error {
    fn from(error: NetworkError) -> Self {
        match error {
            NetworkError::Denied(reason) | NetworkError::Quota(reason) => {
                Self::Denied(reason.to_string())
            }
            NetworkError::Dns(error) => Self::Dns {
                kind: error.kind(),
                message: error.to_string(),
            },
            NetworkError::Io(error) | NetworkError::Refused(error) => Self::from(error),
            mismatch @ NetworkError::PeerMismatch { .. } => Self::Connection {
                kind: io::ErrorKind::PermissionDenied,
                message: mismatch.to_string(),
            },
            NetworkError::Timeout => Self::Connection {
                kind: io::ErrorKind::TimedOut,
                message: error.to_string(),
            },
            NetworkError::Cancelled => Self::Connection {
                kind: io::ErrorKind::ConnectionAborted,
                message: error.to_string(),
            },
        }
    }
}
