//! Process-local admission and UI state for a single input/capture surface.
use crate::{
    Access, Client, ClientPlatform, Credentials, Error,
    proto::{OpenSession, SessionReady},
};
use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex, MutexGuard},
};

/// A UI correlation key, unique only within one [`DesktopContext`]. Not a grant or wire ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(u64);

/// Direction relative to the local desktop, not to the network connection initiator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// A peer is asking to see or control this desktop.
    Incoming,
    /// This desktop is the viewer of a remote desktop.
    Outgoing,
}

/// Local progress. Only `Ready` means access has been granted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DesktopPhase {
    /// Incoming local prompt. Does not reserve the desktop.
    AwaitingConsent,
    /// Outgoing negotiation (including remote approval), or incoming OS initialization.
    Opening,
    /// Effective scope and epoch on this connection. Not a remote delivery receipt.
    Ready {
        /// Epoch assigned by the host; not unique across hosts.
        desktop_epoch: u64,
    },
    /// An outgoing request was refused as busy. Retry requires fresh admission.
    Busy,
    /// No longer active. Still excludes the opposite direction until cleanup finishes.
    Closing,
}
impl DesktopPhase {
    fn reserved(self) -> bool {
        !matches!(self, Self::AwaitingConsent | Self::Busy)
    }
}

/// One authenticated relationship. Treat the identity as private plain text, never markup.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DesktopSession {
    /// Compare with `session_id()` on a local endpoint, not with a remote epoch.
    pub id: SessionId,
    /// Which side of the relationship this desktop occupies.
    pub direction: Direction,
    /// Incoming verified principal, or outgoing verified target supplied by the application.
    pub identity: Arc<str>,
    /// Requested upper bound while opening; actual negotiated access once ready.
    pub access: Access,
    /// This is a snapshot, not permission to inject input.
    pub phase: DesktopPhase,
}
impl fmt::Debug for DesktopSession {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopSession")
            .field("id", &self.id)
            .field("direction", &self.direction)
            .field("access", &self.access)
            .field("phase", &self.phase)
            .finish_non_exhaustive()
    }
}

/// A consistent local view. Refresh after driving either endpoint. Never authorize from a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DesktopSnapshot {
    /// Pending, active and releasing relationships, in local registration order.
    pub sessions: Vec<DesktopSession>,
    /// Unconfirmed cleanup disables new admissions until operator recovery.
    pub fenced: bool,
}
impl DesktopSnapshot {
    /// Who can currently inject input here? Excludes viewers, pending and closing sessions.
    #[must_use]
    pub fn controlled_by(&self) -> Option<&str> {
        self.controllers(Direction::Incoming).next()
    }
    /// Which targets can this desktop control? One entry per active control connection.
    pub fn controlling(&self) -> impl Iterator<Item = &str> {
        self.controllers(Direction::Outgoing)
    }
    fn controllers(&self, direction: Direction) -> impl Iterator<Item = &str> {
        self.sessions.iter().filter_map(move |s| {
            (s.direction == direction
                && s.access == Access::Control
                && matches!(s.phase, DesktopPhase::Ready { .. }))
            .then_some(s.identity.as_ref())
        })
    }
}

#[derive(Default)]
struct State {
    next: u64,
    epoch: u64,
    sessions: BTreeMap<SessionId, DesktopSession>,
    fenced: bool,
}
impl State {
    // Check and reserve under the SAME lock. A local approval prompt or remote Busy
    // has no platform effects and cannot prevent the owner from choosing a direction.
    fn check(&self, direction: Direction, access: Access) -> Result<(), Error> {
        if self.fenced {
            return Err(Error::Cleanup);
        }
        let exclusive = direction == Direction::Incoming && access == Access::Control;
        if self.sessions.values().any(|s| {
            s.phase.reserved()
                && (s.direction != direction || (exclusive && s.access == Access::Control))
        }) {
            return Err(Error::DesktopBusy);
        }
        Ok(())
    }
}

/// One process-local desktop authority. Obtain it from [`crate::Host::context`].
/// All local viewers sharing the captured surface must use [`Self::client`] or
/// [`Self::client_with_login`]. Standalone clients and other processes cannot be observed.
///
/// Until cleanup, this desktop can either display outgoing sessions or serve incoming
/// sessions, even for read-only requests. This prevents both input and screen feedback;
/// it deliberately disallows using the same surface as a jump host.
#[derive(Clone)]
pub struct DesktopContext(Arc<Mutex<State>>);
impl fmt::Debug for DesktopContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DesktopContext").finish_non_exhaustive()
    }
}
impl DesktopContext {
    pub(crate) fn new() -> Self {
        Self(Arc::default())
    }
    /// Create a viewer bound to this desktop, before sending any bytes. `verified_target`
    /// must come from the authenticated channel, never a Hello, address or display name.
    ///
    /// # Errors
    /// As for [`Client::new`], plus invalid identity, [`Error::DesktopBusy`] or a fenced desktop.
    pub fn client<P: ClientPlatform>(
        &self,
        verified_target: &str,
        platform: P,
        request: OpenSession,
    ) -> Result<Client<P>, Error> {
        Client::start(platform, request, None, Some((self, verified_target)))
    }

    /// As [`Self::client`], using login on a server-authenticated encrypted channel.
    /// The target is the verified **server**, not the account in the credentials.
    ///
    /// # Errors
    /// As for [`Self::client`] and [`Client::with_login`].
    pub fn client_with_login<P: ClientPlatform>(
        &self,
        verified_target: &str,
        platform: P,
        request: OpenSession,
        credentials: Credentials,
    ) -> Result<Client<P>, Error> {
        Client::start(
            platform,
            request,
            Some(credentials),
            Some((self, verified_target)),
        )
    }

    /// Read all relationships at one point in time, without calling into the platform.
    #[must_use]
    pub fn snapshot(&self) -> DesktopSnapshot {
        let state = self.lock();
        DesktopSnapshot {
            sessions: state.sessions.values().cloned().collect(),
            fenced: state.fenced,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(|poison| {
            let mut state = poison.into_inner();
            state.fenced = true;
            state
        })
    }
    pub(crate) fn fenced(&self) -> bool {
        self.lock().fenced
    }
    pub(crate) fn fence(&self) {
        self.lock().fenced = true;
    }
    pub(crate) fn epoch(&self) -> Result<u64, Error> {
        let mut state = self.lock();
        state.epoch = state
            .epoch
            .checked_add(1)
            .ok_or(Error::Protocol("desktop epoch exhausted"))?;
        Ok(state.epoch)
    }
    pub(crate) fn register(
        &self,
        direction: Direction,
        identity: &str,
        access: Access,
        phase: DesktopPhase,
    ) -> Result<Registration, Error> {
        crate::validation::identity(identity)?;
        let mut state = self.lock();
        state.check(direction, access)?;
        state.next = state
            .next
            .checked_add(1)
            .ok_or(Error::Protocol("session id exhausted"))?;
        let id = SessionId(state.next);
        state.sessions.insert(
            id,
            DesktopSession {
                id,
                direction,
                identity: Arc::from(identity),
                access,
                phase,
            },
        );
        Ok(Registration {
            desktop: self.clone(),
            id,
            cleaned: false,
        })
    }
}

/// Only the endpoint owns this registration. No platform callbacks run under the lock.
pub(crate) struct Registration {
    desktop: DesktopContext,
    pub id: SessionId,
    cleaned: bool,
}
impl Registration {
    /// Compete again after approval or Busy. No check-then-act gap across threads.
    pub fn reserve(&self, access: Access) -> Result<(), Error> {
        let mut state = self.desktop.lock();
        let session = state.sessions.get(&self.id).ok_or(Error::Closed)?;
        if session.phase.reserved() {
            return Err(Error::NotReady);
        }
        state.check(session.direction, access)?;
        let session = state.sessions.get_mut(&self.id).ok_or(Error::Closed)?;
        session.access = access;
        session.phase = DesktopPhase::Opening;
        Ok(())
    }
    pub fn busy(&self) {
        if let Some(s) = self.desktop.lock().sessions.get_mut(&self.id) {
            s.phase = DesktopPhase::Busy;
        }
    }
    pub fn ready(&self, ready: &SessionReady) {
        if let Some(s) = self.desktop.lock().sessions.get_mut(&self.id) {
            s.access = Access::for_request(ready.read_only);
            s.phase = DesktopPhase::Ready {
                desktop_epoch: ready.desktop_epoch,
            };
        }
    }
    pub fn closing(&self) {
        if let Some(s) = self.desktop.lock().sessions.get_mut(&self.id)
            && s.phase.reserved()
        {
            s.phase = DesktopPhase::Closing;
        }
    }
    pub fn released(mut self) {
        self.cleaned = true;
    }
}
impl Drop for Registration {
    fn drop(&mut self) {
        let mut state = self.desktop.lock();
        if let Some(session) = state.sessions.remove(&self.id)
            && session.phase == DesktopPhase::Closing
            && !self.cleaned
        {
            // A failure or an unwind during cleanup is not a confirmed release.
            state.fenced = true;
        }
    }
}
