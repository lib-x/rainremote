use crate::{
    Access, ClientPlatform, Credentials, DesktopContext, DesktopPhase, Direction, Endpoint, Error,
    Packet, Presentation, SessionId,
    context::Registration,
    endpoint::{self, Link, Side},
    proto::{
        self, Capability, Code, Codec, LoginMethod, OpenSession, SessionReady, SessionState,
        VideoConfig, VideoFrame,
    },
    transfer::Transfers,
    validation,
};
use std::{collections::VecDeque, fmt, time::Duration};

// Maximum approval + OS wait + one heartbeat deadline for the response. A peer
// sending only heartbeats or fresh status text cannot hold a desktop forever.
const OPEN_TIMEOUT: Duration = Duration::from_secs(300 + 120 + 5);

#[derive(Default)]
struct Stream {
    config: Option<VideoConfig>,
    received: u64,
    pts: i64,
    pending: VecDeque<(u64, Duration)>,
    recovering: bool,
}

/// Read-only snapshot for UI and headless drivers. Poll after driving [`Endpoint`].
#[derive(Debug, Clone, Copy, PartialEq)]
#[non_exhaustive]
pub enum ClientStatus<'a> {
    /// Waiting for protocol negotiation or credential verification.
    Connecting,
    /// Open requested. No desktop access yet.
    Opening,
    /// The host owner must confirm locally. This countdown is advisory, not a lease.
    AwaitingApproval {
        /// Approximate remaining time from receiving the notice. The host is authoritative.
        remaining: Duration,
    },
    /// Platform initialization, OS permission or lock state; text fields are untrusted.
    Platform(&'a SessionState),
    /// The target desktop is busy. Offer cancel or an explicit [`Client::retry`].
    Busy,
    /// Granted scope. This can be more restrictive than the request.
    Ready(&'a SessionReady),
    /// Terminal reason. A retry now needs a fresh connection and credentials.
    Closed(Code),
}

/// Viewer endpoint for one authenticated channel. Start by draining [`Endpoint::next_chunk`].
pub struct Client<P: ClientPlatform> {
    platform: P,
    link: Link,
    offered: u64,
    login_method: LoginMethod,
    credentials: Option<Credentials>,
    request: OpenSession,
    registration: Option<Registration>,
    opening_started: Option<Duration>,
    busy: bool,
    waiting: Option<(SessionState, Duration)>,
    ready: Option<SessionReady>,
    streams: [Stream; 4],
    config_id: u32,
    transfers: Transfers,
    audio: bool,
    microphone: bool,
    mirror: bool,
    coalesce_pointer: bool,
    cleaned: bool,
}

impl<P: ClientPlatform> fmt::Debug for Client<P> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("ready", &self.ready.is_some())
            .field("closed", &self.closed())
            .finish_non_exhaustive()
    }
}

fn duration_us(time: Duration) -> u32 {
    u32::try_from(time.as_micros()).unwrap_or(u32::MAX)
}

impl<P: ClientPlatform> Client<P> {
    /// Standalone viewer. If the same surface can be hosted, use [`DesktopContext::client`]
    /// instead so the desktop can prevent reverse sessions.
    ///
    /// # Errors
    /// Rejects invalid dimensions, codec lists, strategies, rates and audio offers.
    pub fn new(platform: P, request: OpenSession) -> Result<Self, Error> {
        Self::start(platform, request, None, None)
    }
    /// Standalone login on a server-authenticated encrypted stream. Never use plaintext or early data.
    /// Use [`DesktopContext::client_with_login`] on desktops that also accept incoming sessions.
    /// No credentials are sent until the server confirms the requested method.
    ///
    /// # Errors
    /// As for [`Self::new`]. A downgrade or rejection during negotiation closes the session.
    pub fn with_login(
        platform: P,
        request: OpenSession,
        credentials: Credentials,
    ) -> Result<Self, Error> {
        Self::start(platform, request, Some(credentials), None)
    }
    pub(crate) fn start(
        platform: P,
        request: OpenSession,
        credentials: Option<Credentials>,
        binding: Option<(&DesktopContext, &str)>,
    ) -> Result<Self, Error> {
        let login_method = credentials
            .as_ref()
            .map_or(LoginMethod::Unspecified, Credentials::method);
        validation::open(&request)?;
        validation::access(&request)?;
        let mut request = request;
        let echo = Capability::HeartbeatEcho.mask();
        let offered = endpoint::supported(platform.capabilities())
            | (request.capabilities.unwrap_or_default() & echo);
        request.capabilities = request.capabilities.map(|caps| caps & !echo);
        if request.audio && endpoint::scope(offered, &request) & Capability::Audio.mask() == 0 {
            return Err(Error::Unsupported);
        }
        let registration = binding
            .map(|(context, target)| {
                context.register(
                    Direction::Outgoing,
                    target,
                    Access::for_request(request.read_only),
                    DesktopPhase::Opening,
                )
            })
            .transpose()?;
        let mut link = Link::default();
        link.send(proto::ClientHello {
            login_method: login_method.into(),
            min_version: 1,
            max_version: 1,
            capabilities: offered,
            agent: crate::AGENT.into(),
            platform: std::env::consts::OS.into(),
        })?;
        Ok(Self {
            platform,
            link,
            offered,
            credentials,
            login_method,
            request,
            registration,
            opening_started: None,
            busy: false,
            waiting: None,
            ready: None,
            streams: Default::default(),
            config_id: 0,
            transfers: Transfers::default(),
            audio: false,
            microphone: false,
            mirror: false,
            coalesce_pointer: false,
            cleaned: false,
        })
    }
    /// Opt in to replacing the last unsent absolute pointer move with the newest
    /// position on the same stream and epoch. Any intervening control packet is a
    /// barrier. Leave disabled (the default) when the full pointer path matters.
    #[must_use]
    pub fn with_pointer_coalescing(mut self, enabled: bool) -> Self {
        self.coalesce_pointer = enabled;
        self
    }

    /// Local snapshot key on a context-bound client. None after close or for standalone viewers.
    pub fn session_id(&self) -> Option<SessionId> {
        self.registration.as_ref().map(|r| r.id)
    }
    /// Inspect the current state without a callback or a UI toolkit.
    pub fn status(&self) -> ClientStatus<'_> {
        if let Some(code) = self.closed() {
            return ClientStatus::Closed(code);
        }
        if let Some(ready) = &self.ready {
            return ClientStatus::Ready(ready);
        }
        if self.busy {
            return ClientStatus::Busy;
        }
        if let Some((state, at)) = &self.waiting {
            if state.approval_timeout_ms != 0 {
                let wait = Duration::from_millis(state.approval_timeout_ms.into());
                return ClientStatus::AwaitingApproval {
                    remaining: wait.saturating_sub(self.link.now.saturating_sub(*at)),
                };
            }
            return ClientStatus::Platform(state);
        }
        if self.link.features.is_some() {
            ClientStatus::Opening
        } else {
            ClientStatus::Connecting
        }
    }
    /// Current grant, dimensions, codecs, epoch and hard ceilings.
    pub fn ready(&self) -> Option<&SessionReady> {
        self.ready.as_ref()
    }
    /// Whether the host permits a new open attempt on the same connection.
    pub fn busy(&self) -> bool {
        self.busy
    }
    /// Access the viewer state.
    pub fn platform(&self) -> &P {
        &self.platform
    }
    /// Update viewer state or consume locally decoded images.
    pub fn platform_mut(&mut self) -> &mut P {
        &mut self.platform
    }

    /// Retry after `SessionBusy`, for example with `read_only` set.
    ///
    /// # Errors
    /// Refuses a second open on an active or pending desktop. A local direction conflict
    /// returns [`Error::DesktopBusy`] without enqueueing a request or consuming the retry.
    pub fn retry(&mut self, mut request: OpenSession) -> Result<(), Error> {
        request.capabilities = request
            .capabilities
            .map(|caps| caps & !Capability::HeartbeatEcho.mask());
        if !self.busy {
            return Err(Error::NotReady);
        }
        validation::open(&request)?;
        validation::access(&request)?;
        if request.audio
            && endpoint::scope(self.capabilities(), &request) & Capability::Audio.mask() == 0
        {
            return Err(Error::Unsupported);
        }
        if let Some(registration) = &self.registration {
            registration.reserve(Access::for_request(request.read_only))?;
        }
        if let Err(e) = self.link.send(request.clone()) {
            if let Some(registration) = &self.registration {
                registration.busy();
            }
            return Err(e);
        }
        self.opening_started = Some(self.link.now);
        self.request = request;
        self.busy = false;
        Ok(())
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

    /// Submit a validated input, preference, feedback or extension. Use the epoch in
    /// [`Self::ready`] when the user action occurs. Never retag buffered inputs on reconnect.
    ///
    /// # Errors
    /// Reports missing grants, invalid messages, ordering errors and backpressure.
    pub fn send(&mut self, packet: impl Into<Packet>) -> Result<(), Error> {
        let ready = self.ready.as_ref().ok_or(Error::NotReady)?;
        let p = packet.into();
        validation::from_client(&p, self.capabilities(), ready)?;
        if validation::input_epoch(&p).is_some_and(|id| id != ready.desktop_epoch)
            || matches!(&p,Packet::Clipboard(v) if v.desktop_epoch != ready.desktop_epoch)
            || matches!(&p,Packet::MicPacket(_) if !self.microphone)
        {
            return Err(Error::Denied);
        }
        if matches!(&p,Packet::KeyframeRequest(v) if v.discard_through != 0) {
            return Err(Error::Protocol("use Client::resync"));
        }
        if let Packet::VideoPreference(v) = &p
            && !v
                .decoders
                .iter()
                .all(|id| self.request.decoders.contains(id))
        {
            return Err(Error::Unsupported);
        }
        if self.coalesce_pointer
            && let Packet::PointerMove(position) = &p
            && self.link.tx.replace_motion(position)
        {
            return Ok(());
        }
        self.capacity(&p)?;
        self.transfers.send(&p)?;
        if let Packet::ClipboardMirror(v) = &p {
            self.mirror = v.enabled;
        }
        if let Packet::AudioControl(v) = &p {
            self.audio = v.enabled;
            self.microphone = v.microphone;
        }
        self.link.send(p)
    }

    /// Cumulatively acknowledge actual presentation after [`Presentation::Deferred`].
    /// Processing a newer decoded picture can supersede older unpresented pictures.
    ///
    /// # Errors
    /// Rejects future, stale or already retired sequence numbers.
    pub fn presented(&mut self, stream_id: u32, seq: u64, elapsed: Duration) -> Result<(), Error> {
        if self.ready.is_none() {
            return Err(Error::NotReady);
        }
        let stream = validation::stream(stream_id, self.capabilities())?;
        let pending = &mut self.streams[stream].pending;
        let index = pending
            .iter()
            .position(|(id, _)| *id == seq)
            .ok_or(Error::Protocol("not pending presentation"))?;
        let receive_us = self
            .link
            .has(Capability::Adaptive)
            .then(|| duration_us(pending[index].1));
        let ack = Packet::from(proto::FrameAck {
            seq,
            stream_id,
            viewer_wait_us: duration_us(elapsed),
            receive_us,
        });
        self.capacity(&ack)?;
        self.link.send(ack)?;
        self.streams[stream].pending.drain(..=index);
        Ok(())
    }

    /// Discard all outstanding work on a failed decoder without falsely `ACKing` presentation.
    /// Flush the platform decoder before calling. Predictive frames are skipped until a key.
    ///
    /// # Errors
    /// Rejects an inactive or unnegotiated stream.
    pub fn resync(&mut self, stream_id: u32) -> Result<(), Error> {
        if self.ready.is_none() {
            return Err(Error::NotReady);
        }
        let stream = validation::stream(stream_id, self.capabilities())?;
        let s = &mut self.streams[stream];
        let request = Packet::from(proto::KeyframeRequest {
            stream_id,
            discard_through: if s.pending.is_empty() { 0 } else { s.received },
        });
        self.capacity(&request)?;
        self.link.send(request)?;
        self.streams[stream].pending.clear();
        self.streams[stream].recovering = true;
        Ok(())
    }

    fn configure(&mut self, c: VideoConfig) -> Result<(), Error> {
        let ready = self.ready.as_ref().ok_or(Error::NotReady)?;
        let stream = validation::stream(c.stream_id, self.capabilities())?;
        let s = &mut self.streams[stream];
        if c.config_id <= self.config_id
            || !c.size.as_ref().is_some_and(validation::size)
            || c.codec() == Codec::Unspecified
            || !self.request.decoders.contains(&c.codec)
            || !ready.encoders.contains(&c.codec)
            || Some(c.first_seq) != s.received.checked_add(1)
            || s.config.is_some_and(|old| old.first_seq > s.received)
        {
            return Err(Error::Protocol("invalid video configuration"));
        }
        self.config_id = c.config_id;
        s.config = Some(c);
        Ok(())
    }
    fn video(&mut self, frame: VideoFrame, received_in: Duration) -> Result<(), Error> {
        let ready = self.ready.as_ref().ok_or(Error::NotReady)?;
        let s = self
            .streams
            .iter_mut()
            .find(|s| s.config.is_some_and(|c| c.config_id == frame.config_id))
            .ok_or(Error::Protocol("unknown configuration"))?;
        let config = s.config.ok_or(Error::Protocol("missing configuration"))?;
        if Some(frame.seq) != s.received.checked_add(1)
            || frame.data.is_empty()
            || frame.pts_us < s.pts
            || (!frame.key && (frame.seq == config.first_seq || config.codec() == Codec::Jpeg))
            || s.pending.len() >= ready.frame_window as usize
        {
            return Err(Error::Protocol("invalid video frame"));
        }
        let seq = frame.seq;
        s.received = seq;
        s.pts = frame.pts_us;
        s.pending.push_back((seq, received_in));
        if s.recovering && !frame.key {
            return self.resync(config.stream_id);
        }
        s.recovering = false;
        match self.platform.present(&config, frame)? {
            Presentation::Presented(elapsed) => self.presented(config.stream_id, seq, elapsed),
            Presentation::Deferred => Ok(()),
            Presentation::NeedKeyframe => self.resync(config.stream_id),
        }
    }
}

impl<P: ClientPlatform> Side for Client<P> {
    fn link(&self) -> &Link {
        &self.link
    }
    fn link_mut(&mut self) -> &mut Link {
        &mut self.link
    }
    fn check(&self) -> Result<(), Error> {
        if self
            .opening_started
            .is_some_and(|since| self.link.now.saturating_sub(since) >= OPEN_TIMEOUT)
        {
            return Err(Error::Timeout);
        }
        Ok(())
    }
    fn dispatch(&mut self, p: Packet, received_in: Duration) -> Result<(), Error> {
        match &p {
            Packet::LoginContinue(v) if self.link.features.is_none() => {
                let c = self.credentials.take().ok_or(Error::Denied)?;
                if v.method != i32::from(self.login_method)
                    || self.link.tx.queued(proto::MessageType::ClientHello)
                {
                    return Err(Error::Denied);
                }
                return self.link.send(c.login);
            }
            Packet::ServerHello(v) if self.link.features.is_none() => {
                if self.credentials.is_some()
                    || v.login_method != i32::from(self.login_method)
                    || self.link.tx.queued(proto::MessageType::Login)
                    || self.link.tx.queued(proto::MessageType::ClientHello)
                {
                    return Err(Error::Denied);
                }
                if v.version != 1 {
                    return Err(Error::Version);
                }
                if v.capabilities & !self.offered != 0
                    || v.capabilities
                        & !(endpoint::supported(v.capabilities) | Capability::HeartbeatEcho.mask())
                        != 0
                {
                    return Err(Error::Unsupported);
                }
                self.link.negotiate(v.capabilities);
                if self.request.audio && !self.link.has(Capability::Audio) {
                    return Err(Error::Unsupported);
                }
                self.opening_started = Some(self.link.now);
                return self.link.send(self.request.clone());
            }
            Packet::Error(_) if self.ready.is_none() => (),
            _ if self.link.features.is_none()
                || self.busy
                || (self.ready.is_none()
                    && self.link.tx.queued(proto::MessageType::OpenSession)) =>
            {
                return Err(Error::Protocol("expected hello or retry"));
            }
            Packet::SessionBusy(_) if self.ready.is_none() => {
                self.opening_started = None;
                if let Some(registration) = &self.registration {
                    registration.busy();
                }
                self.waiting = None;
                self.busy = true;
            }
            Packet::SessionState(state) if self.ready.is_none() => {
                if state.approval_timeout_ms > 300_000
                    || (state.approval_timeout_ms != 0 && !state.requires_consent)
                {
                    return Err(Error::Protocol("invalid approval state"));
                }
                self.waiting = Some((state.clone(), self.link.now));
            }
            Packet::SessionReady(v) if self.ready.is_none() => {
                validation::ready(v, &self.request)?;
                let mut scope = self.request.clone();
                scope.read_only = v.read_only;
                validation::access(&scope)?;
                let allowed = endpoint::scope(self.capabilities() & v.capabilities, &scope);
                if allowed != v.capabilities {
                    return Err(Error::Denied);
                }
                self.link.features = Some(allowed);
                self.opening_started = None;
                self.waiting = None;
                self.ready = Some(v.clone());
                if let Some(registration) = &self.registration {
                    registration.ready(v);
                }
                self.audio = self.request.audio && self.link.has(Capability::Audio);
            }
            _ if self.ready.is_none() => return Err(Error::NotReady),
            Packet::VideoConfig(v) => return self.configure(*v),
            Packet::VideoFrame(_) => {
                if let Packet::VideoFrame(frame) = p {
                    return self.video(frame, received_in);
                }
            }
            _ => {
                validation::from_host(&p, self.capabilities())?;
                // Packets already in flight when local audio is muted must not be played.
                if matches!(p, Packet::AudioPacket(_)) && !self.audio {
                    return Ok(());
                }
                if !self.transfers.receive(&p, &self.link.tx)? {
                    return Ok(());
                }
                if let Packet::Clipboard(data) = &p
                    && data.response_to == 0
                    && !self.mirror
                {
                    return self.send(proto::ClipboardResult {
                        id: data.id,
                        error: "mirror disabled".into(),
                    });
                }
            }
        }
        self.platform.event(p)?;
        Ok(())
    }
    fn cleanup(&mut self) -> Result<(), Error> {
        if !self.cleaned {
            self.cleaned = true;
            let registration = self.registration.take();
            if let Some(r) = &registration {
                r.closing();
            }
            self.credentials = None;
            self.opening_started = None;
            self.waiting = None;
            self.ready = None;
            self.busy = false;
            self.platform.close();
            if let Some(r) = registration {
                r.released();
            }
        }
        Ok(())
    }
}
impl<P: ClientPlatform> Drop for Client<P> {
    fn drop(&mut self) {
        let _ = self.cleanup();
    }
}
