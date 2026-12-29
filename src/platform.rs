use crate::{
    Packet, Quality,
    proto::{Codec, OpenSession, SessionReady, SessionState, Size, VideoConfig, VideoFrame},
};
use std::{io, time::Duration};

/// Authority issued by the embedding application's authentication layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// May observe but not mutate the desktop.
    View,
    /// May request the exclusive input lease.
    Control,
}
impl Access {
    pub(crate) fn for_request(read_only: bool) -> Self {
        if read_only { Self::View } else { Self::Control }
    }
}

/// A verified principal and its local policy. Never constructed from peer Hello data.
#[derive(Clone, PartialEq, Eq)]
pub struct Peer {
    identity: String,
    pub(crate) access: Access,
    pub(crate) allowed: u64,
    pub(crate) lifetime: Option<Duration>,
}

impl std::fmt::Debug for Peer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Peer")
            .field("access", &self.access)
            .finish_non_exhaustive()
    }
}

impl Peer {
    /// Bind a transport-authenticated identity. Optional device/data capabilities default off.
    ///
    /// # Errors
    /// Rejects empty, oversized and control-character-containing identifiers.
    pub fn new(identity: impl Into<String>, access: Access) -> Result<Self, crate::Error> {
        let identity = identity.into();
        crate::validation::identity(&identity)?;
        Ok(Self {
            identity,
            access,
            allowed: 0,
            lifetime: None,
        })
    }
    /// Permit a mask of optional capabilities in addition to core video and feedback.
    /// The final set is intersected with the platform and client offers.
    #[must_use]
    pub fn with_capabilities(mut self, mask: u64) -> Self {
        self.allowed = mask;
        self
    }
    /// Restrict this grant to a remaining lifetime, measured from acceptance using
    /// the endpoint's monotonic clock. Zero refuses the session. Never extended by traffic.
    #[must_use]
    pub fn valid_for(mut self, lifetime: Duration) -> Self {
        self.lifetime = Some(lifetime);
        self
    }
    /// Authenticated application identifier for consent prompts and policy checks.
    #[must_use]
    pub fn identity(&self) -> &str {
        &self.identity
    }
    /// Maximum access, not necessarily what the session requested.
    #[must_use]
    pub fn access(&self) -> Access {
        self.access
    }
}

/// The result of initial or resumed OS authorization.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum Opening {
    /// Consent or initialization is still pending. No capture or input is allowed yet.
    Pending(SessionState),
    /// Selected display and encoder offer. The host assigns the epoch and enforces access.
    Ready(SessionReady),
}

/// An encoding opportunity issued only when pacing and the ACK window permit it.
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub struct CaptureRequest {
    /// Index of the selected display stream.
    pub stream_id: u32,
    /// Selected codec common to both endpoints.
    pub codec: Codec,
    /// A random access frame is required, even on a static desktop.
    pub keyframe: bool,
    /// Current connection budget.
    pub quality: Quality,
    /// Optional client-specified resolution ceiling.
    pub max_size: Option<Size>,
}

/// A single encoded access unit. Use an independent frame whenever dimensions change.
#[derive(Debug, PartialEq)]
pub struct Frame {
    /// Actual encoded dimensions, not the source monitor dimensions.
    pub size: Size,
    /// Whether this frame is independently decodable.
    pub key: bool,
    /// Complete access unit, without transport headers.
    pub data: Vec<u8>,
}

/// OS capture and codec boundary. Called on the embedding application's thread.
pub trait Capture {
    /// Return the latest image, or `None` if no new image is available.
    ///
    /// # Errors
    /// Fail closed if permission was lost or the backend cannot encode this stream.
    fn capture(&mut self, request: CaptureRequest) -> io::Result<Option<Frame>>;

    /// Optionally re-encode the last unchanged JPEG picture at the supplied higher
    /// quality. Called only after [`Self::capture`] returned `None`, at most once
    /// per picture after 350 ms without a new frame and with no outstanding ACKs.
    /// The default does not retain or refresh images. Return `None` when unsure
    /// whether the source is unchanged. Never reuse pixels across sessions.
    ///
    /// # Errors
    /// Fail closed on loss of permission or an encoding error, as for [`Self::capture`].
    fn refresh_jpeg(&mut self, _request: CaptureRequest) -> io::Result<Option<Frame>> {
        Ok(None)
    }
}

/// A session-owned input injector. Never use it to bypass an OS secure desktop.
pub trait Input {
    /// Apply one validated input message to this desktop, without replaying it later.
    ///
    /// # Errors
    /// Reject unsupported keys or devices rather than remapping them silently.
    fn apply(&mut self, packet: &Packet) -> io::Result<()>;
    /// Release **only** this session's pressed keys, buttons, touch contacts and devices.
    /// Must be idempotent and safe during shutdown.
    ///
    /// # Errors
    /// Return an error when cleanup cannot be confirmed. This fences future controllers.
    fn release_all(&mut self) -> io::Result<()>;
}

/// Per-connection desktop backend. Only advertise extensions implemented by this instance.
pub trait HostPlatform: Capture {
    /// Supported optional RRP features; use `Capability::mask` to combine them.
    fn capabilities(&self) -> u64 {
        0
    }
    /// Authorize and initialize a desktop, or poll a previously pending operation.
    /// Use `request.read_only` and `request.capabilities` (the final, narrowed scope),
    /// not the peer's potentially wider grant. A read-only result guarantees no side effects
    /// on shared desktop state. The SDK may immediately admit a separate controller.
    ///
    /// # Errors
    /// Refuse unavailable or unauthorized desktops. Never switch desktop on a read-only open.
    fn open(&mut self, peer: &Peer, request: &OpenSession) -> io::Result<Opening>;
    /// Cheap local consent/privacy check while opening (including a pending system prompt)
    /// or active. An outstanding prompt alone is not a revocation. Revoke explicitly on lock,
    /// permission loss or desktop switch. Also check at the actual OS side-effect boundary.
    fn authorized(&self) -> bool {
        true
    }
    /// Return the same injector for the lifetime of a control session. None means view only.
    fn input(&mut self) -> Option<&mut dyn Input> {
        None
    }
    /// Handle validated optional services (audio, display, clipboard, files, statistics).
    /// Return a synchronous response or send it later via `HostSession::send`.
    ///
    /// # Errors
    /// An unhandled platform error terminates the session; use protocol results for expected errors.
    fn event(&mut self, _packet: Packet) -> io::Result<Option<Packet>> {
        Ok(None)
    }
    /// Restore display settings, discard unfinished files and release resources.
    /// Also called on cancellation during open. Must not panic or wait for network I/O.
    ///
    /// # Errors
    /// Any cleanup failure fences new sessions on the same desktop context.
    fn close(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Result of submitting one complete access unit to the viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Presentation {
    /// Presented now. Include queue, decode and render time; use zero when unknown.
    Presented(Duration),
    /// Asynchronous decode. Call [`crate::Client::presented`] after actual presentation.
    Deferred,
    /// Reset the decoder and discard dependent frames up to the next random access point.
    NeedKeyframe,
}

/// Per-connection viewer backend. No `Send` bound: GUI resources may be thread-affine.
pub trait ClientPlatform {
    /// Optional services implemented by the viewer.
    fn capabilities(&self) -> u64 {
        0
    }
    /// Decode in sequence. A bounded asynchronous backend can take ownership without copying.
    /// The library only acknowledges successful presentation.
    ///
    /// # Errors
    /// Fail on invalid bitstreams, unexpected decoded dimensions or presentation failure.
    fn present(&mut self, config: &VideoConfig, frame: VideoFrame) -> io::Result<Presentation>;
    /// Observe session notifications and optional services. Responses can be sent later.
    ///
    /// # Errors
    /// An unhandled platform error terminates the session.
    fn event(&mut self, _packet: Packet) -> io::Result<()> {
        Ok(())
    }
    /// Discard unfinished transfers and viewer state on any normal or abnormal close.
    /// Stop forwarding input and invalidate queued presentation work before returning:
    /// the same surface may be captured immediately afterwards. Do not panic or block on I/O.
    fn close(&mut self) {}
}
