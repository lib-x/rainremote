//! Local decisions only. No incoming packet can contain a valid prompt handle.
use crate::{
    Access,
    proto::{LoginMethod, OpenSession},
};
use std::{fmt, sync::Arc, time::Duration};

/// How to process a verified request on this host. Never selected by the remote party.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConsentMode {
    /// Ask locally once. Valid range 1 ms–5 minutes. Invalid timeouts fail closed.
    Ask(Duration),
    /// The local owner has pre-authorized this scope. Still enforce authentication,
    /// exclusive control, grant lifetime, platform permission and live revocation.
    Unattended,
    /// Close without opening the desktop or prompting a user.
    Deny,
}
impl Default for ConsentMode {
    fn default() -> Self {
        Self::Ask(Duration::from_secs(30))
    }
}

/// An opaque local handle. Clone it into a UI event. It cannot be serialized or recycled
/// while a stale event exists, even across multiple independent hosts.
#[derive(Clone, Debug)]
pub struct ConsentId(Arc<()>);
impl ConsentId {
    pub(crate) fn fresh() -> Self {
        Self(Arc::new(()))
    }
}
impl PartialEq for ConsentId {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}
impl Eq for ConsentId {}

/// Local prompt snapshot. Display the verified principal, requested scope and target.
/// Treat target/output names as untrusted text, not markup or authority.
#[derive(Clone)]
#[non_exhaustive]
pub struct ConsentRequest {
    /// Pass this exact handle to [`crate::HostSession::respond`].
    pub id: ConsentId,
    /// Verified application identity, not a self-reported device name.
    pub identity: String,
    /// `Unspecified` means already authenticated by the transport/application.
    pub method: LoginMethod,
    /// Request after applying the local grant. `capabilities` contains the upper bound.
    pub session: OpenSession,
}
impl fmt::Debug for ConsentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConsentRequest")
            .field("method", &self.method)
            .field("access", &self.access())
            .field("capabilities", &self.capabilities())
            .finish_non_exhaustive()
    }
}
impl ConsentRequest {
    /// Maximum access available to this request, never the peer's unfiltered claim.
    #[must_use]
    pub fn access(&self) -> Access {
        if self.session.read_only {
            Access::View
        } else {
            Access::Control
        }
    }
    /// Maximum optional capability mask. Show sensitive services explicitly in the UI.
    #[must_use]
    pub fn capabilities(&self) -> u64 {
        self.session.capabilities.unwrap_or_default()
    }
}

/// Decide locally whether a particular authenticated open needs user interaction.
/// This runs synchronously. Return `Ask` rather than blocking for UI or network I/O.
pub trait ConsentPolicy: Send + Sync {
    /// Called on every open attempt, including retries. No implicit remembered grants.
    fn decide(&self, request: &ConsentRequest) -> ConsentMode;
}
impl ConsentPolicy for ConsentMode {
    fn decide(&self, _: &ConsentRequest) -> ConsentMode {
        *self
    }
}
impl<F: Fn(&ConsentRequest) -> ConsentMode + Send + Sync> ConsentPolicy for F {
    fn decide(&self, request: &ConsentRequest) -> ConsentMode {
        self(request)
    }
}

/// A single response from the local owner, only valid for the current prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConsentDecision {
    /// Approve the displayed scope once, not future connections.
    Allow,
    /// Only video and adaptive feedback. No input, audio, clipboard, files or other services.
    ViewOnly,
    /// Intersect the displayed scope with a smaller grant. Cannot elevate privileges.
    Restrict {
        /// Upper bound on input access.
        access: Access,
        /// Optional capabilities to retain, using [`crate::proto::Capability::mask`].
        capabilities: u64,
    },
    /// End the connection without accessing the platform.
    Deny,
}
