//! Embeddable RRP v1 remote desktop sessions. See the [protocol](https://github.com/lib-x/rainremote/blob/main/docs/protocol.md).
//!
//! Share a [`Host`] across connections to one desktop. Bind [`Peer`] to an authenticated
//! channel **before** accepting. On a dual-role desktop create outbound viewers via
//! [`Host::context`] and [`DesktopContext::client`] to prevent input and video loops.
//! Inspect [`DesktopContext::snapshot`] for active controllers and pending relationships.
//! Drive either through [`Endpoint`] (any runtime) or [`Connection`] (nonblocking I/O).
//! Optional [`Authenticator`] login requires a server-authenticated encrypted transport.
//! By default inspect [`HostSession::pending_consent`] and call [`HostSession::respond`]
//! for each open, or install an explicit local policy with [`Host::with_consent`].
//! Use [`HostSession::capture_status`] for pacing decisions and [`HostSession::stream_stats`]
//! for per-stream counters. [`WindowPolicy::Adaptive`] is opt-in and respects [`Limits`].
//! Discovery, encryption and OS consent remain the application’s responsibility.
//! See [features and plugin requirements](https://github.com/lib-x/rainremote/blob/v0.4.0-rc.1/docs/features.md)
//! for optional X11, Windows, macOS, Wayland, video and hardware codec adapters.
//!
//! ```
//! use rainremote::{Access, ConsentMode, ConsentRequest, Host, proto::Capability};
//! let host = Host::new().with_consent(|r: &ConsentRequest| {
//!     match (r.identity.as_str(), r.access()) {
//!         ("preapproved-monitor", Access::View)
//!             if r.capabilities() & !Capability::Adaptive.mask() == 0 => ConsentMode::Unattended,
//!         _ => ConsentMode::default(),
//!     }
//! });
//! assert!(!host.fenced());
//! ```
mod adaptive;
mod auth;
mod client;
mod consent;
mod context;
mod endpoint;
mod error;
mod host;
mod packet;
mod platform;
mod transfer;
mod transport;
mod validation;
mod video;
mod wire;

#[cfg(feature = "jpeg")]
pub mod desktop;

pub use adaptive::{DetailPolicy, Limits, Quality, WindowPolicy};
pub use auth::{Authenticator, BearerToken, Credentials, FixedPassword};
pub use client::{Client, ClientStatus};
pub use consent::{ConsentDecision, ConsentId, ConsentMode, ConsentPolicy, ConsentRequest};
pub use context::{
    DesktopContext, DesktopPhase, DesktopSession, DesktopSnapshot, Direction, SessionId,
};
pub use endpoint::{Endpoint, HeartbeatHealth};
pub use error::Error;
pub use host::{Host, HostSession};
pub use packet::Packet;
pub use platform::{
    Access, Capture, CaptureRequest, ClientPlatform, Frame, HostPlatform, Input, Opening, Peer,
    Presentation,
};
pub use transfer::{FileDecision, FileOffer, validate_path};
pub use transport::Connection;
pub use video::{CaptureOutcome, StreamStats};

const AGENT: &str = concat!("rainremote/", env!("CARGO_PKG_VERSION"));

/// Protobuf types generated from the checked-in Buf descriptor. Use `..Default::default()`
/// to allow new optional fields. Do not log arbitrary peer-supplied data.
pub mod proto {
    include!(concat!(env!("OUT_DIR"), "/rainremote.v1.rs"));
}

// Compile the integration snippets against the same public surface as the package.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
mod readme {}

#[cfg(doctest)]
#[doc = include_str!("../docs/features.md")]
mod features {}
