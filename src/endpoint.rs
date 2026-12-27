use crate::{
    Error, Packet,
    proto::{self, Capability, Code},
    wire::{Decoder, Outbox, SentFrame},
};
use std::{collections::VecDeque, time::Duration};

/// Link diagnostics. Not proof of authentication or permission to control.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HeartbeatHealth {
    /// Both sides agreed to check progress in both directions.
    pub negotiated: bool,
    /// Latest positive, delay-adjusted round trip, if available.
    pub rtt: Option<Duration>,
}

const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(5);

/// A single ordered duplex connection. No hidden I/O, clocks, tasks or threads.
///
/// Drain `next_chunk` in order, even after a local close (there may be a final Bye).
/// Never pass a connection's leftover bytes to another session.
pub trait Endpoint {
    /// Feed any number of bytes, including a partial header or multiple messages.
    ///
    /// # Errors
    /// Fatal protocol or platform failures close the session and trigger cleanup.
    fn receive(&mut self, bytes: &[u8]) -> Result<(), Error>;
    /// Advance by elapsed monotonic time, including time spent in platform callbacks.
    ///
    /// # Errors
    /// Closes on timeout or if the peer cannot keep up with control traffic.
    fn advance(&mut self, elapsed: Duration) -> Result<(), Error>;
    /// Take the next fragment. Finish writing it before requesting another.
    fn next_chunk(&mut self) -> Option<Vec<u8>>;
    /// Local shutdown. Idempotent; drain output to notify the peer.
    ///
    /// # Errors
    /// Reports desktop cleanup failures.
    fn close(&mut self) -> Result<(), Error>;
    /// Signal transport EOF. An incomplete frame is never considered committed.
    ///
    /// # Errors
    /// Reports truncation and cleanup failures.
    fn eof(&mut self) -> Result<(), Error>;
    /// Terminal reason, including a peer's Bye code, if the session has ended.
    fn closed(&self) -> Option<Code>;
    /// Negotiated features, or zero before Hello.
    fn capabilities(&self) -> u64;
    /// Heartbeat diagnostics, independent of desktop permissions.
    fn heartbeat_health(&self) -> HeartbeatHealth {
        HeartbeatHealth::default()
    }
}

impl Capability {
    /// Bit for use in the negotiated capability mask. Unspecified has no bit.
    #[must_use]
    pub const fn mask(self) -> u64 {
        match self {
            Self::Unspecified => 0,
            _ => 1 << (self as u32 - 1),
        }
    }
}

pub(crate) fn supported(features: u64) -> u64 {
    use Capability as C;
    // Opt-in extensions only. Never advertise protected-desktop access or datagrams.
    let allowed = [
        C::Audio,
        C::Cursor,
        C::Displays,
        C::Viewport,
        C::Clipboard,
        C::ClipboardRich,
        C::FilesUpload,
        C::FilesDownload,
        C::PointerDelta,
        C::ClipboardMirror,
        C::Stats,
        C::Gamepad,
        C::Pen,
        C::Microphone,
        C::MultiStream,
        C::Touch,
        C::DesktopList,
    ];
    let mut bits = allowed.iter().fold(C::Adaptive.mask(), |bits, cap| {
        bits | (features & cap.mask())
    });
    if bits & C::Clipboard.mask() == 0 {
        bits &= !(C::ClipboardRich.mask() | C::ClipboardMirror.mask());
    }
    if bits & C::Audio.mask() == 0 {
        bits &= !C::Microphone.mask();
    }
    bits
}

pub(crate) fn scope(features: u64, request: &proto::OpenSession) -> u64 {
    use Capability as C;
    let mut mask = features & request.capabilities.unwrap_or(u64::MAX);
    if request.read_only {
        mask &= !(C::FilesUpload.mask()
            | C::Viewport.mask()
            | C::PointerDelta.mask()
            | C::Gamepad.mask()
            | C::Pen.mask()
            | C::Microphone.mask()
            | C::Touch.mask());
    }
    supported(mask) & mask
}

pub(crate) fn micros(duration: Duration) -> i64 {
    i64::try_from(duration.as_micros()).unwrap_or(i64::MAX)
}

#[derive(Default)]
pub(crate) struct Link {
    decoder: Decoder,
    pub tx: Outbox,
    pub features: Option<u64>,
    pub now: Duration,
    last_heartbeat: Duration,
    sent_heartbeat: Duration,
    peer_stamp: i64,
    health: HeartbeatHealth,
    // At most one per second; tick expires the oldest before a sixth probe.
    probes: VecDeque<Duration>,
    confirmed: i64,
    pub closed: Option<Code>,
}

impl Link {
    pub fn negotiate(&mut self, features: u64) {
        let echo = Capability::HeartbeatEcho.mask();
        self.health.negotiated = features & echo != 0;
        self.features = Some(features & !echo);
        self.last_heartbeat = self.now;
        self.sent_heartbeat = self.now;
    }

    pub fn send(&mut self, message: impl Into<Packet>) -> Result<(), Error> {
        if self.closed.is_some() {
            return Err(Error::Closed);
        }
        self.tx.push(message.into(), None)
    }

    pub fn has(&self, cap: Capability) -> bool {
        self.features.unwrap_or_default() & cap.mask() != 0
    }

    fn tick(&mut self, elapsed: Duration) -> Result<(), Error> {
        self.now = self.now.saturating_add(elapsed);
        if self.now.saturating_sub(self.last_heartbeat) >= HEARTBEAT_TIMEOUT
            || self
                .probes
                .front()
                .is_some_and(|sent| self.now.saturating_sub(*sent) >= HEARTBEAT_TIMEOUT)
        {
            return Err(Error::Timeout);
        }
        if self.features.is_some()
            && self.now.saturating_sub(self.sent_heartbeat) >= Duration::from_secs(1)
        {
            self.sent_heartbeat = self.now;
            if self.health.negotiated {
                self.probes.push_back(self.now);
            }
            self.send(proto::Heartbeat {
                time_us: micros(self.now),
                echo_us: self.peer_stamp,
                held_us: if self.peer_stamp == 0 {
                    0
                } else {
                    micros(self.now.saturating_sub(self.last_heartbeat))
                },
            })?;
        }
        Ok(())
    }

    fn heartbeat(&mut self, beat: proto::Heartbeat) -> Result<Option<Duration>, Error> {
        if self.features.is_none()
            || beat.time_us <= self.peer_stamp
            || beat.held_us < 0
            || beat.echo_us < 0
            || beat.echo_us > micros(self.sent_heartbeat)
        {
            return Err(Error::Protocol("invalid heartbeat"));
        }
        self.last_heartbeat = self.now;
        self.peer_stamp = beat.time_us;
        if self.health.negotiated {
            if beat.echo_us == 0 && beat.held_us != 0 {
                return Err(Error::Protocol("unmatched heartbeat delay"));
            }
            if beat.echo_us == self.confirmed {
                return Ok(None);
            }
            let Some(index) = self
                .probes
                .iter()
                .position(|sent| micros(*sent) == beat.echo_us)
            else {
                return Err(Error::Protocol("unknown heartbeat echo"));
            };
            self.probes.drain(..=index);
            self.confirmed = beat.echo_us;
        }
        let rtt = micros(self.now)
            .saturating_sub(beat.echo_us)
            .saturating_sub(beat.held_us);
        if beat.echo_us == 0 || rtt <= 0 {
            return Ok(None);
        }
        let sample = Duration::from_micros(rtt as u64);
        self.health.rtt = Some(sample);
        Ok(Some(sample))
    }
}

pub(crate) trait Side {
    fn link(&self) -> &Link;
    fn link_mut(&mut self) -> &mut Link;
    fn dispatch(&mut self, packet: Packet, received_in: Duration) -> Result<(), Error>;
    fn check(&self) -> Result<(), Error> {
        Ok(())
    }
    fn on_sent(&mut self, _sent: SentFrame) {}
    fn on_rtt(&mut self, _rtt: Duration) {}
    fn cleanup(&mut self) -> Result<(), Error> {
        Ok(())
    }

    fn capacity(&mut self, packet: &Packet) -> Result<(), Error> {
        match self.link().tx.capacity(packet) {
            Err(Error::ControlFull) => self.fail(Error::ControlFull),
            result => result.map(|_| ()),
        }
    }

    fn finish(&mut self, code: Code, notify: bool) -> Result<(), Error> {
        if self.link().closed.is_some() {
            return Ok(());
        }
        let result = self.cleanup();
        let link = self.link_mut();
        let code = if result.is_err() {
            Code::InputReleaseFailed
        } else {
            code
        };
        link.tx.clear();
        if notify && link.decoder.has_magic() {
            link.send(proto::Bye {
                code: code.into(),
                reason: String::new(),
            })?;
        }
        link.decoder = Decoder::default();
        link.closed = Some(code);
        result
    }

    fn fail<T>(&mut self, error: Error) -> Result<T, Error> {
        self.finish(error.code(), true)?;
        Err(error)
    }
}

impl<T: Side> Endpoint for T {
    fn receive(&mut self, mut bytes: &[u8]) -> Result<(), Error> {
        if self.closed().is_some() {
            return Err(Error::Closed);
        }
        while !bytes.is_empty() && self.closed().is_none() {
            self.check().or_else(|e| self.fail(e))?;
            let link = self.link_mut();
            let (packet, elapsed) =
                match link
                    .decoder
                    .read(&mut bytes, link.features.is_some(), link.now)
                {
                    Ok(Some(message)) => message,
                    Ok(None) => break,
                    Err(error) => return self.fail(error),
                };
            let result = match packet {
                Packet::Bye(bye) => {
                    return self
                        .finish(Code::try_from(bye.code).unwrap_or(Code::Unspecified), false);
                }
                Packet::Heartbeat(beat) => link.heartbeat(beat).map(|sample| {
                    if let Some(rtt) = sample {
                        self.on_rtt(rtt);
                    }
                }),
                _ => self.dispatch(packet, elapsed),
            };
            if let Err(error) = result {
                return self.fail(error);
            }
        }
        Ok(())
    }
    fn advance(&mut self, elapsed: Duration) -> Result<(), Error> {
        if self.closed().is_some() {
            return Err(Error::Closed);
        }
        self.link_mut()
            .tick(elapsed)
            .and_then(|()| self.check())
            .or_else(|e| self.fail(e))
    }
    fn next_chunk(&mut self) -> Option<Vec<u8>> {
        if self.closed().is_none()
            && let Err(e) = self.check()
        {
            let _ = self.finish(e.code(), true);
        }
        let (bytes, sent) = self.link_mut().tx.pop()?;
        if let Some(sent) = sent {
            self.on_sent(sent);
        }
        Some(bytes)
    }
    fn close(&mut self) -> Result<(), Error> {
        self.finish(Code::Normal, true)
    }
    fn eof(&mut self) -> Result<(), Error> {
        if self.closed().is_none() && self.link().decoder.incomplete() {
            return self.fail(Error::Protocol("truncated stream"));
        }
        self.finish(Code::Unavailable, false)
    }
    fn closed(&self) -> Option<Code> {
        self.link().closed
    }
    fn heartbeat_health(&self) -> HeartbeatHealth {
        self.link().health
    }
    fn capabilities(&self) -> u64 {
        self.link().features.unwrap_or_default()
    }
}
