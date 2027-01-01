use crate::{
    Access, Authenticator, ConsentDecision, ConsentId, ConsentMode, ConsentPolicy, ConsentRequest,
    Credentials, DesktopContext, DesktopPhase, DetailPolicy, Direction, Endpoint, Error,
    HostPlatform, Limits, Opening, Packet, Peer, Quality, SessionId, WindowPolicy,
    adaptive::Adaptive,
    context::Registration,
    endpoint::{self, Link, Side},
    proto::{self, Capability, Code, LoginMethod, OpenSession, SessionReady},
    transfer::Transfers,
    validation,
    video::{CaptureOutcome, StreamStats, Video},
    wire::SentFrame,
};
use std::{fmt, io, sync::Arc, time::Duration};

/// An authority for a single desktop. Share clones for all connections to that desktop.
///
/// The exclusive control lease is process-local. Multiple processes require an external
/// arbiter at the actual input device. New controllers cannot preempt cleanup.
#[derive(Clone)]
pub struct Host {
    context: DesktopContext,
    limits: Limits,
    window_policy: WindowPolicy,
    detail_policy: DetailPolicy,
    consent: Option<Arc<dyn ConsentPolicy>>,
}
impl Default for Host {
    fn default() -> Self {
        Self {
            context: DesktopContext::new(),
            limits: Limits::default(),
            window_policy: WindowPolicy::default(),
            detail_policy: DetailPolicy::default(),
            consent: None,
        }
    }
}
impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Host")
            .field("limits", &self.limits)
            .field("window_policy", &self.window_policy)
            .field("detail_policy", &self.detail_policy)
            .field("fenced", &self.fenced())
            .finish_non_exhaustive()
    }
}

impl Host {
    /// Create an independent desktop authority with default encoder ceilings and a 30-second local prompt.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Shared local context for UI snapshots and **all** outgoing viewers on this desktop.
    /// Clone it freely. Independent `Host` instances cannot see each other's sessions.
    #[must_use]
    pub fn context(&self) -> &DesktopContext {
        &self.context
    }
    /// Create an authority with local limits for each connection.
    ///
    /// # Errors
    /// Rejects zero bitrate, rates outside 1–480 fps and windows outside 1–64.
    pub fn with_limits(limits: Limits) -> Result<Self, Error> {
        if limits.bitrate_bps == 0
            || !(1..=480).contains(&limits.fps)
            || !(1..=64).contains(&limits.window)
        {
            return Err(Error::Protocol("invalid host limits"));
        }
        Ok(Self {
            limits,
            ..Self::default()
        })
    }
    /// Choose how much of the negotiated ACK window to use. This does not raise the
    /// hard ceiling; use [`Self::with_limits`] to allow more than four frames.
    #[must_use]
    pub fn with_window_policy(mut self, policy: WindowPolicy) -> Self {
        self.window_policy = policy;
        self
    }

    /// Choose whether to trade frame rate for readable text under congestion.
    /// Defaults to [`DetailPolicy::Adaptive`].
    #[must_use]
    pub fn with_detail_policy(mut self, policy: DetailPolicy) -> Self {
        self.detail_policy = policy;
        self
    }

    /// Configure a fixed [`ConsentMode`] or a per-request policy before cloning the host.
    /// Without an explicit policy, every open (including read-only) requires confirmation.
    #[must_use]
    pub fn with_consent(mut self, policy: impl ConsentPolicy + 'static) -> Self {
        self.consent = Some(Arc::new(policy));
        self
    }
    /// Begin a fresh connection with an authenticated grant and a per-session platform.
    /// No capture or input is performed until the handshake and local approval finish.
    pub fn accept<P: HostPlatform>(&self, peer: Peer, platform: P) -> HostSession<P> {
        self.start(Some(peer), None, platform)
    }
    /// Require an explicit login on an encrypted channel with authenticated server identity.
    /// Do not accept early data. Rate-limit connections and expensive verifiers externally.
    pub fn require_login<P: HostPlatform>(
        &self,
        auth: impl Authenticator + Send + 'static,
        platform: P,
    ) -> HostSession<P> {
        self.start(None, Some(Box::new(auth)), platform)
    }
    fn start<P: HostPlatform>(
        &self,
        peer: Option<Peer>,
        auth: Option<Box<dyn Authenticator + Send>>,
        platform: P,
    ) -> HostSession<P> {
        HostSession {
            host: self.clone(),
            peer,
            auth,
            challenge: None,
            granted: Duration::ZERO,
            platform,
            link: Link::default(),
            phase: Phase::Hello,
            method: LoginMethod::Unspecified,
            registration: None,
            next_stream: 0,
            decoders: Vec::new(),
            policy: Adaptive::new(self.limits, self.window_policy, self.detail_policy),
            video: Video::default(),
            transfers: Transfers::default(),
            last_stats: None,
            audio: false,
            microphone: false,
            mirror: false,
        }
    }
    /// True after an unconfirmed release or restoration. Requires operator recovery.
    #[must_use]
    pub fn fenced(&self) -> bool {
        self.context.fenced()
    }
}

enum Phase {
    Hello,
    Idle(Duration),
    Approving {
        request: ConsentRequest,
        expires: Duration,
    },
    Opening {
        request: OpenSession,
        expires: Duration,
    },
    Ready(SessionReady),
    Closed,
}
impl Phase {
    fn ready(&self) -> Option<&SessionReady> {
        match self {
            Self::Ready(ready) => Some(ready),
            _ => None,
        }
    }
}

/// Server endpoint for one authenticated connection. Call [`Endpoint::close`] explicitly.
pub struct HostSession<P: HostPlatform> {
    host: Host,
    peer: Option<Peer>,
    auth: Option<Box<dyn Authenticator + Send>>,
    challenge: Option<proto::ClientHello>,
    granted: Duration,
    platform: P,
    link: Link,
    phase: Phase,
    method: LoginMethod,
    registration: Option<Registration>,
    next_stream: u32,
    decoders: Vec<i32>,
    policy: Adaptive,
    video: Video,
    transfers: Transfers,
    last_stats: Option<Duration>,
    audio: bool,
    microphone: bool,
    mirror: bool,
}
impl<P: HostPlatform> fmt::Debug for HostSession<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostSession")
            .field("ready", &self.phase.ready().is_some())
            .field("closed", &self.closed())
            .finish_non_exhaustive()
    }
}

impl<P: HostPlatform> HostSession<P> {
    /// Local snapshot key while awaiting approval, opening, or active. Not a consent handle.
    pub fn session_id(&self) -> Option<SessionId> {
        self.registration.as_ref().map(|r| r.id)
    }
    /// Negotiated desktop snapshot, only while active.
    pub fn ready(&self) -> Option<&SessionReady> {
        self.phase.ready()
    }
    /// Effective bitrate, window, resolution and encoder quality targets.
    pub fn quality(&self) -> Quality {
        self.policy.quality()
    }
    /// Inspect backend state, for example to drain application-specific events.
    pub fn platform(&self) -> &P {
        &self.platform
    }
    /// Access the local backend, not the remote peer's permissions.
    pub fn platform_mut(&mut self) -> &mut P {
        &mut self.platform
    }

    /// The authenticated peer, if available. Never use Hello text for identification.
    pub fn peer(&self) -> Option<&Peer> {
        self.peer.as_ref()
    }

    /// Snapshot for a nonblocking host UI. A missing request dismisses any previous prompt.
    pub fn pending_consent(&self) -> Option<&ConsentRequest> {
        match &self.phase {
            Phase::Approving { request, .. } => Some(request),
            _ => None,
        }
    }
    /// Time until the host withdraws the current prompt, according to [`Endpoint::advance`].
    pub fn consent_remaining(&self) -> Option<Duration> {
        match &self.phase {
            Phase::Approving { expires, .. } => Some(expires.saturating_sub(self.link.now)),
            _ => None,
        }
    }
    /// Respond once, after advancing the clock and processing pending cancellation events.
    /// An approval can still lead to Busy, a platform prompt or a denial. Check [`Self::ready`].
    ///
    /// # Errors
    /// A stale handle cannot affect another request. Permission or platform failures close the connection.
    pub fn respond(&mut self, id: &ConsentId, decision: ConsentDecision) -> Result<(), Error> {
        if self.pending_consent().is_none_or(|r| r.id != *id) {
            return Err(Error::StaleConsent);
        }
        self.check().or_else(|e| self.fail(e))?;
        let Phase::Approving { request, .. } =
            std::mem::replace(&mut self.phase, Phase::Idle(self.link.now))
        else {
            return Err(Error::StaleConsent);
        };
        self.authorize(request.session, decision)
            .or_else(|e| self.fail(e))
    }

    /// Whether a platform (not SDK consent) prompt is pending. Resume after the OS responds.
    pub fn platform_pending(&self) -> bool {
        matches!(self.phase, Phase::Opening { .. })
    }

    /// Resume an OS permission prompt after `Opening::Pending`.
    ///
    /// # Errors
    /// Returns `NotReady` without a pending OS operation. Platform failures close the session.
    pub fn resume(&mut self) -> Result<(), Error> {
        if !self.platform_pending() {
            return Err(Error::NotReady);
        }
        self.check().or_else(|e| self.fail(e))?;
        self.initialize().or_else(|e| self.fail(e))
    }

    /// End a session at a privacy boundary, before switching desktops or granting control elsewhere.
    ///
    /// # Errors
    /// An input cleanup failure permanently fences this host.
    pub fn revoke(&mut self) -> Result<(), Error> {
        self.finish(Code::Replaced, true)
    }

    /// Return per-stream counters without polling the platform or sending statistics.
    ///
    /// # Errors
    /// Rejects inactive or unnegotiated streams.
    pub fn stream_stats(&self, stream_id: u32) -> Result<StreamStats, Error> {
        self.ready().ok_or(Error::NotReady)?;
        let stream = validation::stream(stream_id, self.capabilities())?;
        Ok(self.video.stats(stream))
    }

    /// Try capturing one frame. See [`Self::capture_status`] for why a frame was skipped.
    ///
    /// # Errors
    /// Rejects inactive/unknown streams. Capture or encoding failure ends the session.
    pub fn capture(&mut self, stream_id: u32) -> Result<bool, Error> {
        Ok(self.capture_status(stream_id)? == CaptureOutcome::Queued)
    }

    /// Try to queue one frame. Empty polls respect the stream's frame rate too.
    /// Continue driving the endpoint clock and draining the outbox for all outcomes.
    ///
    /// # Errors
    /// Rejects inactive/unknown streams. Capture or encoding failure ends the session.
    pub fn capture_status(&mut self, stream_id: u32) -> Result<CaptureOutcome, Error> {
        if self.phase.ready().is_none() {
            return Err(Error::NotReady);
        }
        let stream = validation::stream(stream_id, self.capabilities())?;
        self.check().or_else(|e| self.fail(e))?;
        let captured = self
            .video
            .capture(stream, &mut self.platform, &mut self.link, &self.policy)
            .or_else(|e| self.fail(e))?;
        self.check().or_else(|e| self.fail(e))?;
        Ok(captured)
    }

    /// Fairly share a single pacing budget across `count` active display streams.
    /// Returns the stream queued, if any. Call again when the transport can send.
    ///
    /// # Errors
    /// Rejects invalid counts or unnegotiated multi-stream. See [`Self::capture`].
    pub fn capture_next(&mut self, count: u32) -> Result<Option<u32>, Error> {
        validation::stream(
            count.checked_sub(1).ok_or(Error::Protocol("no streams"))?,
            self.capabilities(),
        )?;
        for _ in 0..count {
            let stream = self.next_stream % count;
            self.next_stream = (stream + 1) % count;
            if self.capture(stream)? {
                return Ok(Some(stream));
            }
        }
        Ok(None)
    }

    /// Pending inbound file prompt. The sender must wait for acceptance before sending paths or data.
    pub fn pending_file(&self) -> Option<&crate::FileOffer> {
        self.ready()?;
        self.transfers.offer.as_ref()
    }
    /// Accept or decline a file offer without blocking the event loop. Only accept after preparing storage.
    ///
    /// # Errors
    /// Stale UI handles, revoked grants and full control queues cannot authorize a transfer.
    pub fn respond_file(
        &mut self,
        id: &crate::ConsentId,
        decision: crate::FileDecision,
    ) -> Result<(), Error> {
        if self.pending_file().is_none() {
            return Err(Error::StaleConsent);
        }
        self.send(self.transfers.response(id, decision)?)
    }

    /// Queue an optional server event. Core handshake, video and ACK packets are internal.
    ///
    /// # Errors
    /// Refuses unsupported, out-of-order or malformed events. On `Backpressure`, drain and retry.
    pub fn send(&mut self, packet: impl Into<Packet>) -> Result<(), Error> {
        if self.phase.ready().is_none() {
            return Err(Error::NotReady);
        }
        self.check().or_else(|e| self.fail(e))?;
        let mut p = packet.into();
        validation::from_host(&p, self.capabilities())?;
        if matches!(&p, Packet::Clipboard(v) if v.response_to == 0 && !self.mirror) {
            return Err(Error::Denied);
        }
        if matches!(p, Packet::AudioPacket(_)) && !self.audio {
            return Err(Error::Denied);
        }
        if let Packet::HostStats(stats) = &mut p {
            if self
                .last_stats
                .is_some_and(|at| self.link.now.saturating_sub(at) < Duration::from_secs(1))
            {
                return Err(Error::Backpressure);
            }
            let q = self.quality();
            stats.fps_limit = q.fps;
            stats.frame_window = q.window;
            stats.target_bitrate_bps = q.bitrate_bps;
            self.last_stats = Some(self.link.now);
        }
        self.capacity(&p)?;
        self.transfers.send(&p)?;
        self.link.send(p)
    }

    fn hello(&mut self, hello: proto::ClientHello) -> Result<(), Error> {
        if hello.min_version != 1 || hello.max_version < 1 {
            return Err(Error::Version);
        }
        let method = LoginMethod::try_from(hello.login_method).map_err(|_| Error::Denied)?;
        if let Some(auth) = self.auth.as_ref() {
            if method == LoginMethod::Unspecified || !auth.supports(method) {
                return Err(Error::Denied);
            }
            self.challenge = Some(hello);
            return self.link.send(proto::LoginContinue {
                method: method.into(),
            });
        }
        if method != LoginMethod::Unspecified {
            return Err(Error::Denied);
        }
        self.welcome(hello)
    }
    fn login(&mut self, login: proto::Login) -> Result<(), Error> {
        if self.link.tx.queued(proto::MessageType::LoginContinue) {
            return Err(Error::Denied);
        }
        let hello = self.challenge.take().ok_or(Error::Denied)?;
        let credentials = Credentials::new(hello.login_method(), login)?;
        let auth = self.auth.as_mut().ok_or(Error::Denied)?;
        self.peer = Some(auth.authenticate(&credentials).ok_or(Error::Denied)?);
        self.granted = self.link.now;
        self.welcome(hello)
    }
    fn welcome(&mut self, hello: proto::ClientHello) -> Result<(), Error> {
        self.check()?;
        let peer = self.peer.as_ref().ok_or(Error::Denied)?;
        let features =
            endpoint::supported(self.platform.capabilities() & peer.allowed & hello.capabilities)
                & hello.capabilities
                | (peer.allowed & hello.capabilities & Capability::HeartbeatEcho.mask());
        self.link.negotiate(features);
        self.method = hello.login_method();
        self.phase = Phase::Idle(self.link.now);
        self.link.send(proto::ServerHello {
            version: 1,
            login_method: hello.login_method,
            capabilities: features,
            agent: crate::AGENT.into(),
            platform: std::env::consts::OS.into(),
        })
    }

    fn busy(&mut self) -> Result<(), Error> {
        self.registration = None;
        self.phase = Phase::Idle(self.link.now);
        self.link.send(proto::SessionBusy {
            takeover_available: false,
        })
    }

    fn open(&mut self, mut session: OpenSession) -> Result<(), Error> {
        if self.link.tx.queued(proto::MessageType::ServerHello)
            || self.link.tx.queued(proto::MessageType::SessionBusy)
        {
            return Err(Error::Protocol("open precedes server response"));
        }
        validation::open(&session)?;
        let peer = self.peer.as_ref().ok_or(Error::Denied)?;
        session.read_only |= peer.access == Access::View;
        validation::access(&session)?;
        session.capabilities = Some(endpoint::scope(self.capabilities(), &session));
        if session.audio && session.capabilities.unwrap_or_default() & Capability::Audio.mask() == 0
        {
            return Err(Error::Unsupported);
        }
        let request = ConsentRequest {
            id: ConsentId::fresh(),
            identity: peer.identity().to_owned(),
            method: self.method,
            session,
        };
        let mode = self
            .host
            .consent
            .as_ref()
            .map_or_else(ConsentMode::default, |p| p.decide(&request));
        match mode {
            ConsentMode::Ask(timeout)
                if (Duration::from_millis(1)..=Duration::from_secs(300)).contains(&timeout) =>
            {
                self.registration = match self.host.context.register(
                    Direction::Incoming,
                    &request.identity,
                    request.access(),
                    DesktopPhase::AwaitingConsent,
                ) {
                    Ok(registration) => Some(registration),
                    Err(Error::DesktopBusy) => return self.busy(),
                    Err(e) => return Err(e),
                };
                self.phase = Phase::Approving {
                    request,
                    expires: self.link.now.saturating_add(timeout),
                };
                self.link.send(proto::SessionState {
                    requires_consent: true,
                    approval_timeout_ms: timeout.as_millis() as u32,
                    ..Default::default()
                })
            }
            ConsentMode::Unattended => self.authorize(request.session, ConsentDecision::Allow),
            _ => self.finish(Code::ApprovalDenied, true),
        }
    }

    fn authorize(
        &mut self,
        mut request: OpenSession,
        decision: ConsentDecision,
    ) -> Result<(), Error> {
        let mask = match decision {
            ConsentDecision::Deny => return self.finish(Code::ApprovalDenied, true),
            ConsentDecision::ViewOnly => {
                request.read_only = true;
                Capability::Adaptive.mask()
            }
            ConsentDecision::Restrict {
                access,
                capabilities,
            } => {
                request.read_only |= access == Access::View;
                capabilities
            }
            ConsentDecision::Allow => u64::MAX,
        };
        validation::access(&request)?;
        let scope = endpoint::scope(self.capabilities() & mask, &request);
        request.capabilities = Some(scope);
        request.audio &= scope & Capability::Audio.mask() != 0;
        let access = Access::for_request(request.read_only);
        let admission = if let Some(registration) = &self.registration {
            registration.reserve(access)
        } else {
            let peer = self.peer.as_ref().ok_or(Error::Denied)?;
            self.host
                .context
                .register(
                    Direction::Incoming,
                    peer.identity(),
                    access,
                    DesktopPhase::Opening,
                )
                .map(|registration| self.registration = Some(registration))
        };
        match admission {
            Ok(()) => (),
            Err(Error::DesktopBusy) => return self.busy(),
            Err(e) => return Err(e),
        }
        self.phase = Phase::Opening {
            request,
            expires: self.link.now.saturating_add(Duration::from_secs(120)),
        };
        self.initialize()
    }

    fn initialize(&mut self) -> Result<(), Error> {
        let Phase::Opening { request, .. } = &self.phase else {
            return Err(Error::NotReady);
        };
        let status = self
            .platform
            .open(self.peer.as_ref().ok_or(Error::Denied)?, request)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::PermissionDenied {
                    Error::Denied
                } else {
                    Error::Platform(e)
                }
            })?;
        match status {
            Opening::Pending(mut state) => {
                state.approval_timeout_ms = 0;
                self.link.send(state)
            }
            Opening::Ready(mut ready) => {
                ready.read_only |= request.read_only;
                ready.capabilities = request.capabilities.unwrap_or_default();
                if ready.read_only && !request.read_only {
                    let mut restricted = request.clone();
                    restricted.read_only = true;
                    validation::access(&restricted)?;
                    ready.capabilities = endpoint::scope(ready.capabilities, &restricted);
                }
                if !ready.read_only && self.platform.input().is_none() {
                    return Err(Error::Denied);
                }
                ready.desktop_epoch = self.host.context.epoch()?;
                let local = self.host.limits;
                ready.frame_window = validation::budget(
                    request.max_in_flight,
                    validation::budget(ready.frame_window, local.window),
                );
                ready.max_fps = validation::budget(
                    request.max_fps,
                    validation::budget(ready.max_fps, local.fps),
                );
                ready.max_bitrate_bps = validation::budget(
                    request.max_bitrate_bps,
                    validation::budget(ready.max_bitrate_bps, local.bitrate_bps),
                );
                self.video.codec = validation::ready(&ready, request)?;
                self.policy.configure(
                    Limits::new(ready.max_bitrate_bps, ready.max_fps, ready.frame_window),
                    request.strategy(),
                );
                self.decoders.clone_from(&request.decoders);
                self.audio = request.audio;
                self.link.send(ready.clone())?;
                self.link.features = Some(ready.capabilities);
                self.phase = Phase::Ready(ready);
                self.check()?;
                self.registration
                    .as_ref()
                    .ok_or(Error::NotReady)?
                    .ready(self.phase.ready().ok_or(Error::NotReady)?);
                Ok(())
            }
        }
    }

    fn reject(&mut self, code: Code) -> Result<(), Error> {
        self.link.send(proto::Error {
            code: code.into(),
            ..Default::default()
        })
    }

    fn application(&mut self, packet: Packet) -> Result<(), Error> {
        let ready = self.phase.ready().ok_or(Error::NotReady)?;
        let caps = self.capabilities();
        let input = validation::input_epoch(&packet);
        let epoch = input.or({
            if let Packet::Clipboard(v) = &packet {
                Some(v.desktop_epoch)
            } else {
                None
            }
        });
        if epoch.is_some_and(|epoch| epoch != ready.desktop_epoch) {
            return Ok(());
        }
        if let Err(error) = validation::from_client(&packet, caps, ready) {
            return self.reject(error.code());
        }
        if input.is_some() || matches!(packet, Packet::ReleaseAll(_)) {
            let device = self.platform.input().ok_or(Error::Denied)?;
            if input.is_none() {
                if device.release_all().is_err() {
                    self.host.context.fence();
                    return Err(Error::Cleanup);
                }
                return Ok(());
            }
            return match device.apply(&packet) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Unsupported => self.reject(Code::Unavailable),
                Err(e) => Err(e.into()),
            };
        }
        match &packet {
            Packet::NetworkFeedback(v) => {
                self.policy.report(self.link.now, v);
                return Ok(());
            }
            Packet::KeyframeRequest(v) => {
                return self
                    .video
                    .request_key(v.stream_id as usize, v.discard_through);
            }
            Packet::VideoPreference(v) => {
                if !v.decoders.iter().all(|id| self.decoders.contains(id)) {
                    return self.reject(Code::Protocol);
                }
                let old_codec = self.video.codec;
                let old_quality = self.policy.quality();
                if !v.decoders.is_empty() {
                    let Some(codec) = v
                        .decoders
                        .iter()
                        .filter(|id| ready.encoders.contains(id))
                        .filter_map(|&id| proto::Codec::try_from(id).ok())
                        .find(|c| *c != proto::Codec::Unspecified)
                    else {
                        return self.reject(Code::Unavailable);
                    };
                    self.video.codec = codec;
                }
                self.policy.preference(v);
                let quality = self.policy.quality();
                // Do not restart every stream for a repeated preference or a window change.
                // A static source still needs to redraw when the requested picture changes.
                if old_codec != self.video.codec
                    || self.video.size != v.max_size
                    || old_quality.scale_percent != quality.scale_percent
                    || (self.video.codec == proto::Codec::Jpeg
                        && old_quality.jpeg_quality != quality.jpeg_quality)
                {
                    self.video.size = v.max_size;
                    self.video.reset();
                }
                return Ok(());
            }
            Packet::ClipboardMirror(v) => self.mirror = v.enabled,
            Packet::AudioControl(v) => {
                self.audio = v.enabled;
                self.microphone = v.microphone;
            }
            Packet::MicPacket(_) if !self.microphone => return self.reject(Code::Denied),
            _ => (),
        }
        if self.transfers.receive(&packet, &self.link.tx)?
            && let Some(response) = self.platform.event(packet)?
        {
            self.send(response)?;
        }
        Ok(())
    }
}

impl<P: HostPlatform> Side for HostSession<P> {
    fn link(&self) -> &Link {
        &self.link
    }
    fn link_mut(&mut self) -> &mut Link {
        &mut self.link
    }
    fn check(&self) -> Result<(), Error> {
        if let Some(peer) = &self.peer
            && (peer
                .lifetime
                .is_some_and(|ttl| self.link.now.saturating_sub(self.granted) >= ttl)
                || self.auth.as_ref().is_some_and(|a| !a.still_valid(peer)))
        {
            return Err(Error::Denied);
        }
        if matches!(self.phase, Phase::Opening { .. } | Phase::Ready(_))
            && !self.platform.authorized()
        {
            return Err(Error::Denied);
        }
        match &self.phase {
            Phase::Idle(since)
                if self.link.now.saturating_sub(*since) >= Duration::from_secs(30) =>
            {
                return Err(Error::Timeout);
            }
            Phase::Approving { expires, .. } if self.link.now >= *expires => {
                return Err(Error::ApprovalTimeout);
            }
            Phase::Opening { expires, .. } if self.link.now >= *expires => {
                return Err(Error::Timeout);
            }
            _ => (),
        }
        if self.video.stalled(self.link.now) {
            return Err(Error::Timeout);
        }
        Ok(())
    }
    fn on_sent(&mut self, frame: SentFrame) {
        self.video.sent(frame, self.link.now);
    }
    fn on_rtt(&mut self, rtt: Duration) {
        self.policy.rtt(self.link.now, rtt);
    }
    fn dispatch(&mut self, packet: Packet, _: Duration) -> Result<(), Error> {
        match packet {
            Packet::ClientHello(v) if self.link.features.is_none() && self.challenge.is_none() => {
                self.hello(v)
            }
            Packet::Login(v) if self.link.features.is_none() => self.login(v),
            Packet::OpenSession(v) if matches!(self.phase, Phase::Idle(_)) => self.open(v),
            Packet::ClientHello(_) | Packet::Login(_) | Packet::OpenSession(_) => {
                Err(Error::Protocol("repeated handshake"))
            }
            Packet::Error(_) if self.phase.ready().is_none() => Ok(()),
            _ if self.phase.ready().is_some()
                && self.link.tx.queued(proto::MessageType::SessionReady) =>
            {
                Err(Error::Protocol("application message precedes Ready"))
            }
            Packet::FrameAck(v) if self.phase.ready().is_some() => {
                let stream = validation::stream(v.stream_id, self.capabilities())?;
                if v.receive_us.is_some() && !self.link.has(Capability::Adaptive) {
                    return Err(Error::Unsupported);
                }
                self.video
                    .acknowledge(stream, v, &self.link, &mut self.policy)
            }
            _ if self.phase.ready().is_some() => self.application(packet),
            _ => Err(Error::Protocol("expected ClientHello or OpenSession")),
        }
    }
    fn cleanup(&mut self) -> Result<(), Error> {
        let previous = std::mem::replace(&mut self.phase, Phase::Closed);
        let registration = self.registration.take();
        if !matches!(previous, Phase::Ready(_) | Phase::Opening { .. }) {
            return Ok(());
        }
        if let Some(r) = &registration {
            r.closing();
        }
        let had_input = previous.ready().is_some_and(|r| !r.read_only);
        let released = !had_input
            || self
                .platform
                .input()
                .is_some_and(|d| d.release_all().is_ok());
        let restored = self.platform.close().is_ok();
        if released && restored {
            if let Some(r) = registration {
                r.released();
            }
            Ok(())
        } else {
            Err(Error::Cleanup)
        }
    }
}
impl<P: HostPlatform> Drop for HostSession<P> {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
