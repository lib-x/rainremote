use crate::proto::Code;
use std::io;

/// Local session failures. Peer-visible errors use stable RRP codes, not OS details.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// A malformed or out-of-order protocol message.
    #[error("protocol violation: {0}")]
    Protocol(&'static str),
    /// Incompatible framing or negotiation range.
    #[error("incompatible protocol version")]
    Version,
    /// Invalid protobuf encoding.
    #[error("invalid protobuf payload")]
    Decode(#[from] prost::DecodeError),
    /// A message or aggregate buffer exceeded its limit.
    #[error("message or queue exceeds the size limit")]
    TooLarge,
    /// No more work may be submitted on this endpoint.
    #[error("session closed")]
    Closed,
    /// The requested operation requires a ready desktop.
    #[error("session not ready")]
    NotReady,
    /// The local identity is not authorized for the requested operation.
    #[error("permission denied")]
    Denied,
    /// Local desktop is in use in the opposite direction or already has a controller.
    #[error("local desktop is busy")]
    DesktopBusy,
    /// A local prompt has been consumed, cancelled or belongs to another session.
    #[error("no matching live prompt")]
    StaleConsent,
    /// The local approval window expired. Reconnect to ask again.
    #[error("approval timed out")]
    ApprovalTimeout,
    /// A required feature was not negotiated.
    #[error("feature not negotiated")]
    Unsupported,
    /// Control traffic cannot be delivered safely. The endpoint is closed.
    #[error("control queue full")]
    ControlFull,
    /// Drain existing output before submitting more bulk data.
    #[error("output queue full")]
    Backpressure,
    /// Peer hello or heartbeat was not received in time.
    #[error("peer timed out")]
    Timeout,
    /// A fatal read or write error.
    #[error("transport failed: {0}")]
    Transport(#[source] io::Error),
    /// The platform could not complete the operation.
    #[error("platform operation failed: {0}")]
    Platform(#[from] io::Error),
    /// Desktop cleanup failed and the shared context refuses new admissions.
    #[error("desktop cleanup failed; control disabled")]
    Cleanup,
}

impl Error {
    /// Stable code suitable for reporting to the other endpoint.
    #[must_use]
    pub fn code(&self) -> Code {
        match self {
            Self::TooLarge | Self::ControlFull => Code::TooLarge,
            Self::Version => Code::Version,
            Self::Denied => Code::Denied,
            Self::ApprovalTimeout => Code::ApprovalTimeout,
            Self::Timeout => Code::Timeout,
            Self::Cleanup => Code::InputReleaseFailed,
            Self::Platform(_) | Self::Transport(_) | Self::Backpressure | Self::DesktopBusy => {
                Code::Unavailable
            }
            _ => Code::Protocol,
        }
    }
}
