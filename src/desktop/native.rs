use super::{JpegEncoder, RgbEncoder};
use crate::{
    Capture, CaptureRequest, Frame, HostPlatform, Input, Opening, Packet, Peer,
    proto::{Codec, DesktopMode, OpenSession, SessionReady},
};
use image::imageops;
use std::{borrow::Cow, fmt, io};

/// Native capture behavior when consecutive RGB pictures are identical.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum IdlePolicy {
    /// Encode every new backend sample without keeping an additional image.
    #[default]
    EverySample,
    /// Compare pixels before resizing or encoding; retain one source image.
    SkipUnchanged,
    /// Like `SkipUnchanged`, plus one higher-quality JPEG after the picture settles.
    RefreshJpeg,
}

/// A consent-gated physical desktop. Supply a live local authorization and unlocked-session
/// check. The embedding application must revoke on lock/session switch. Do not run on
/// a protected desktop. Constructors do not open any device or prompt for permission.
pub struct NativeDesktop<F, E = JpegEncoder> {
    authorized: F,
    backend: Backend,
    encoder: E,
    idle: IdlePolicy,
    previous: Option<(CaptureRequest, super::RgbImage)>,
    control: bool,
    held: Vec<Switch>,
    wheel: [f64; 2],
}

enum Backend {
    #[cfg(any(feature = "x11", not(target_os = "linux")))]
    Local(Option<Box<super::os::Screen>>),
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    Portal(super::portal::Portal),
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Switch {
    Key(u32),
    Button(u32),
}
pub(super) trait Device {
    fn position(&mut self, x: f64, y: f64) -> io::Result<()>;
    fn toggle(&mut self, key: Switch, pressed: bool) -> io::Result<()>;
    fn scroll(&mut self, horizontal: bool, steps: i32) -> io::Result<()>;
    fn text(&mut self, text: &str) -> io::Result<()>;
}
impl<F, E> fmt::Debug for NativeDesktop<F, E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeDesktop")
            .field("control", &self.control)
            .finish_non_exhaustive()
    }
}
impl<F: Fn() -> bool> NativeDesktop<F> {
    /// X11 root or Windows/macOS primary monitor, with JPEG. Never falls back to XWayland.
    #[cfg(any(feature = "x11", not(target_os = "linux")))]
    pub fn new(authorized: F) -> Self {
        Self::new_with_encoder(authorized, JpegEncoder)
    }
    /// Ask the XDG Desktop Portal to share one monitor, with JPEG. Only control
    /// requests ask for keyboard and pointer access. No persistent permission tokens.
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub fn portal(authorized: F) -> Self {
        Self::portal_with_encoder(authorized, JpegEncoder)
    }
    /// Share only one locally selected window via ScreenCast, with JPEG.
    /// Requires a read-only request and an explicit window grant. Never falls
    /// back to a monitor or requests input devices.
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub fn portal_window(authorized: F) -> Self {
        Self::portal_window_with_encoder(authorized, JpegEncoder)
    }
}
impl<F: Fn() -> bool, E: RgbEncoder> NativeDesktop<F, E> {
    fn build(authorized: F, encoder: E, backend: Backend) -> Self {
        Self {
            authorized,
            encoder,
            idle: IdlePolicy::default(),
            previous: None,
            backend,
            control: false,
            held: Vec::new(),
            wheel: [0.; 2],
        }
    }
    /// Inspect the session encoder, for example to report the last active plugin.
    #[must_use]
    pub fn encoder(&self) -> &E {
        &self.encoder
    }

    /// Choose duplicate suppression before opening a session. Both opt-in modes
    /// retain up to one additional full-size RGB image until close.
    #[must_use]
    pub fn with_idle_policy(mut self, policy: IdlePolicy) -> Self {
        self.idle = policy;
        self.previous = None;
        self
    }

    /// Like `new`, with a per-session encoder and an explicit codec offer.
    #[cfg(any(feature = "x11", not(target_os = "linux")))]
    pub fn new_with_encoder(authorized: F, encoder: E) -> Self {
        Self::build(authorized, encoder, Backend::Local(None))
    }
    /// Like `portal`, with a per-session encoder and an explicit codec offer.
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub fn portal_with_encoder(authorized: F, encoder: E) -> Self {
        Self::build(
            authorized,
            encoder,
            Backend::Portal(super::portal::Portal::monitor()),
        )
    }
    /// Like [`Self::portal_window`], with a per-session encoder.
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub fn portal_window_with_encoder(authorized: F, encoder: E) -> Self {
        Self::build(
            authorized,
            encoder,
            Backend::Portal(super::portal::Portal::window()),
        )
    }
    /// Poll a pending portal attempt. When true, call [`crate::HostSession::resume`]
    /// once to consume its success **or failure**. Keep ticking during system UI.
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    #[must_use]
    pub fn portal_ready(&self) -> bool {
        match &self.backend {
            Backend::Portal(portal) => portal.ready(),
            #[cfg(feature = "x11")]
            Backend::Local(_) => false,
        }
    }
    fn device(&mut self) -> io::Result<&mut dyn Device> {
        match &mut self.backend {
            #[cfg(any(feature = "x11", not(target_os = "linux")))]
            Backend::Local(screen) => {
                Ok(screen.as_deref_mut().ok_or(io::ErrorKind::NotConnected)?)
            }
            #[cfg(all(feature = "wayland", target_os = "linux"))]
            Backend::Portal(portal) => Ok(portal),
        }
    }
    fn toggle(&mut self, key: Switch, down: bool) -> io::Result<()> {
        let held = self.held.iter().position(|k| *k == key);
        if down == held.is_some() {
            return Ok(());
        }
        self.device()?.toggle(key, down)?;
        if let Some(i) = held {
            self.held.remove(i);
        } else {
            self.held.push(key);
        }
        Ok(())
    }
}
impl<F: Fn() -> bool, E: RgbEncoder> HostPlatform for NativeDesktop<F, E> {
    fn open(&mut self, _peer: &Peer, o: &OpenSession) -> io::Result<Opening> {
        if !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let encoders: Vec<i32> = self.encoder.encoders().iter().map(|&c| c.into()).collect();
        if o.desktop() == DesktopMode::Virtual
            || o.standby
            || o.output.is_some()
            || !o.decoders.iter().any(|id| encoders.contains(id))
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let (name, picture, cursor_embedded) = match &mut self.backend {
            #[cfg(any(feature = "x11", not(target_os = "linux")))]
            Backend::Local(screen) => {
                use super::os::Screen;
                if screen.is_some() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                let local = Screen::open(!o.read_only)?;
                let picture = local.size()?;
                *screen = Some(Box::new(local));
                (Screen::NAME, picture, false)
            }
            #[cfg(all(feature = "wayland", target_os = "linux"))]
            Backend::Portal(portal) => {
                let Some(picture) = portal.open(!o.read_only)? else {
                    return Ok(Opening::Pending(crate::proto::SessionState {
                        requires_consent: true,
                        initializing: true,
                        ..Default::default()
                    }));
                };
                ("xdg-portal-pipewire", picture, true)
            }
        };
        if !crate::validation::size(&picture) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.control = !o.read_only;
        Ok(Opening::Ready(SessionReady {
            backend: name.into(),
            picture: Some(picture),
            cursor_embedded,
            read_only: o.read_only,
            desktop: DesktopMode::Physical.into(),
            encoders,
            ..Default::default()
        }))
    }
    fn authorized(&self) -> bool {
        if !(self.authorized)() {
            return false;
        }
        match &self.backend {
            #[cfg(any(feature = "x11", not(target_os = "linux")))]
            Backend::Local(_) => true,
            #[cfg(all(feature = "wayland", target_os = "linux"))]
            Backend::Portal(portal) => portal.live(),
        }
    }
    fn input(&mut self) -> Option<&mut dyn Input> {
        if self.control { Some(self) } else { None }
    }
    fn close(&mut self) -> io::Result<()> {
        // HostSession already tried release_all. Never retry ambiguous OS effects.
        let released = self.held.is_empty();
        self.control = false;
        self.previous = None;
        self.encoder.reset();
        match &mut self.backend {
            #[cfg(any(feature = "x11", not(target_os = "linux")))]
            Backend::Local(screen) => *screen = None,
            #[cfg(all(feature = "wayland", target_os = "linux"))]
            Backend::Portal(portal) => portal.close()?,
        }
        if !released {
            return Err(io::Error::other("input release not confirmed"));
        }
        Ok(())
    }
}
impl<F: Fn() -> bool, E: RgbEncoder> Capture for NativeDesktop<F, E> {
    fn capture(&mut self, request: CaptureRequest) -> io::Result<Option<Frame>> {
        if !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if request.stream_id != 0 || !self.encoder.encoders().contains(&request.codec) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let redraw = request.keyframe
            || self.previous.as_ref().is_some_and(|(last, _)| {
                request.codec != last.codec
                    || request.max_size != last.max_size
                    || request.quality.scale_percent != last.quality.scale_percent
                    || (request.codec == Codec::Jpeg
                        && request.quality.jpeg_quality != last.quality.jpeg_quality)
            });
        let image: Cow<'_, super::RgbImage> = match &mut self.backend {
            #[cfg(any(feature = "x11", not(target_os = "linux")))]
            Backend::Local(screen) => Cow::Owned(
                screen
                    .as_ref()
                    .ok_or(io::ErrorKind::NotConnected)?
                    .capture()?,
            ),
            #[cfg(all(feature = "wayland", target_os = "linux"))]
            Backend::Portal(portal) => {
                let Some(rgb) = portal.capture(redraw)? else {
                    return Ok(None);
                };
                Cow::Borrowed(rgb)
            }
        };
        if !redraw
            && self
                .previous
                .as_ref()
                .is_some_and(|(_, pixels)| pixels == &*image)
        {
            return Ok(None);
        }
        if self.idle == IdlePolicy::EverySample {
            return encode_scaled(&mut self.encoder, request, image).map(Some);
        }
        let frame = encode_scaled(&mut self.encoder, request, Cow::Borrowed(&image))?;
        self.previous = Some((request, image.into_owned()));
        Ok(Some(frame))
    }

    fn refresh_jpeg(&mut self, request: CaptureRequest) -> io::Result<Option<Frame>> {
        if !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self.idle == IdlePolicy::RefreshJpeg
            && let Some((last, image)) = &self.previous
            && last.codec == Codec::Jpeg
            && request.codec == Codec::Jpeg
            && request.stream_id == 0
            && request.max_size == last.max_size
            && request.quality.scale_percent == last.quality.scale_percent
            && request.quality.jpeg_quality > last.quality.jpeg_quality
        {
            return encode_scaled(&mut self.encoder, request, Cow::Borrowed(image)).map(Some);
        }
        Ok(None)
    }
}

fn encode_scaled(
    encoder: &mut impl RgbEncoder,
    request: CaptureRequest,
    image: Cow<'_, super::RgbImage>,
) -> io::Result<Frame> {
    let (w, h) = image.dimensions();
    if w == 0 || h == 0 || w > 8192 || h > 8192 {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut factor = f64::from(request.quality.scale_percent) / 100.;
    if let Some(limit) = request.max_size {
        factor = factor
            .min(f64::from(limit.width) / f64::from(w))
            .min(f64::from(limit.height) / f64::from(h));
    }
    let fit = |d| ((f64::from(d) * factor).floor() as u32).max(1);
    if factor < 1. {
        let scaled = imageops::resize(&*image, fit(w), fit(h), imageops::FilterType::Triangle);
        drop(image);
        return encoder.encode_owned(request, scaled);
    }
    match image {
        Cow::Owned(image) => encoder.encode_owned(request, image),
        Cow::Borrowed(image) => encoder.encode(request, image),
    }
}
impl<F: Fn() -> bool, E: RgbEncoder> Input for NativeDesktop<F, E> {
    fn apply(&mut self, p: &Packet) -> io::Result<()> {
        if !self.control || !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match p {
            Packet::Key(v) => self.toggle(Switch::Key(v.evdev_code), v.pressed),
            Packet::PointerButton(v) => self.toggle(Switch::Button(v.button), v.pressed),
            Packet::PointerMove(v) => self.device()?.position(v.x, v.y),
            Packet::Text(v) => self.device()?.text(&v.text),
            Packet::KeyChord(v) => {
                let start = self.held.len();
                let result = v
                    .evdev_codes
                    .iter()
                    .try_for_each(|&code| self.toggle(Switch::Key(code), true));
                while self.held.len() > start {
                    let key = self.held[self.held.len() - 1];
                    self.toggle(key, false)?;
                }
                result
            }
            Packet::Wheel(v) => {
                for (axis, distance) in [v.dx, v.dy].into_iter().enumerate() {
                    self.wheel[axis] += distance;
                    let steps = (self.wheel[axis] / 100.).trunc() as i32;
                    self.wheel[axis] -= f64::from(steps) * 100.;
                    if steps != 0 {
                        self.device()?.scroll(axis == 0, steps)?;
                    }
                }
                Ok(())
            }
            _ => Err(io::ErrorKind::Unsupported.into()),
        }
    }
    fn release_all(&mut self) -> io::Result<()> {
        self.wheel = [0.; 2];
        let mut result = Ok(());
        for key in self.held.clone().into_iter().rev() {
            if let Err(e) = self.toggle(key, false) {
                result = Err(e);
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Quality, desktop::RgbImage};

    #[derive(Default)]
    struct Probe {
        owned: Vec<(u32, u32)>,
    }
    impl RgbEncoder for Probe {
        fn encoders(&self) -> &[Codec] {
            &[Codec::Jpeg]
        }
        fn encode(&mut self, request: CaptureRequest, image: &RgbImage) -> io::Result<Frame> {
            JpegEncoder.encode(request, image)
        }
        fn encode_owned(&mut self, request: CaptureRequest, image: RgbImage) -> io::Result<Frame> {
            self.owned.push(image.dimensions());
            JpegEncoder.encode_owned(request, image)
        }
    }

    #[test]
    fn only_disposable_images_transfer_ownership() {
        let mut encoder = Probe::default();
        let image = RgbImage::new(64, 32);
        let mut req = CaptureRequest {
            stream_id: 0,
            codec: Codec::Jpeg,
            keyframe: true,
            max_size: None,
            quality: Quality {
                bitrate_bps: 1_200_000,
                fps: 30,
                window: 4,
                jpeg_quality: 80,
                scale_percent: 100,
            },
        };
        encode_scaled(&mut encoder, req, Cow::Borrowed(&image)).unwrap();
        assert!(encoder.owned.is_empty());
        req.quality.scale_percent = 50;
        encode_scaled(&mut encoder, req, Cow::Borrowed(&image)).unwrap();
        req.quality.scale_percent = 100;
        encode_scaled(&mut encoder, req, Cow::Owned(image)).unwrap();
        assert_eq!(encoder.owned, [(32, 16), (64, 32)]);
    }
}
