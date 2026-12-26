use super::os::Screen;
use crate::{
    Capture, CaptureRequest, Frame, HostPlatform, Input, Opening, Packet, Peer,
    proto::{Codec, DesktopMode, OpenSession, SessionReady, Size},
};
use image::{codecs::jpeg::JpegEncoder, imageops};
use std::{fmt, io};

/// A consent-gated physical desktop. X11 root on Linux; primary display on Windows/macOS.
/// The embedding application must monitor OS privacy boundaries, explicitly revoke on
/// lock/session switch, and run in the user's session, never on a protected desktop.
pub struct NativeDesktop<F> {
    authorized: F,
    screen: Option<Screen>,
    control: bool,
    held: Vec<Switch>,
    wheel: [f64; 2],
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Switch {
    Key(u32),
    Button(u32),
}
impl<F> fmt::Debug for NativeDesktop<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NativeDesktop")
            .field("active", &self.screen.is_some())
            .finish_non_exhaustive()
    }
}
impl<F: Fn() -> bool> NativeDesktop<F> {
    /// Supply a live, fail-closed local consent and unlocked-session check. Nothing is
    /// captured and no input API is opened until the authenticated open succeeds.
    pub fn new(authorized: F) -> Self {
        Self {
            authorized,
            screen: None,
            control: false,
            held: vec![],
            wheel: [0.; 2],
        }
    }
    fn screen(&mut self) -> io::Result<&mut Screen> {
        self.screen
            .as_mut()
            .ok_or(io::ErrorKind::NotConnected.into())
    }
    fn toggle(&mut self, key: Switch, down: bool) -> io::Result<()> {
        let held = self.held.iter().position(|k| *k == key);
        if down == held.is_some() {
            return Ok(());
        }
        self.screen()?.toggle(key, down)?;
        if let Some(i) = held {
            self.held.remove(i);
        } else {
            self.held.push(key);
        }
        Ok(())
    }
}
impl<F: Fn() -> bool> HostPlatform for NativeDesktop<F> {
    fn open(&mut self, _peer: &Peer, o: &OpenSession) -> io::Result<Opening> {
        if !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self.screen.is_some()
            || o.desktop() == DesktopMode::Virtual
            || o.standby
            || o.output.is_some()
            || !o.decoders.contains(&i32::from(Codec::Jpeg))
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.control = !o.read_only;
        let screen = Screen::open(self.control)?;
        let picture = screen.size()?;
        if !crate::validation::size(&picture) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        self.screen = Some(screen);
        Ok(Opening::Ready(SessionReady {
            backend: Screen::NAME.into(),
            picture: Some(picture),
            read_only: o.read_only,
            desktop: DesktopMode::Physical.into(),
            encoders: vec![Codec::Jpeg.into()],
            ..Default::default()
        }))
    }
    fn authorized(&self) -> bool {
        (self.authorized)()
    }
    fn input(&mut self) -> Option<&mut dyn Input> {
        if self.control { Some(self) } else { None }
    }
    fn close(&mut self) -> io::Result<()> {
        self.control = false;
        self.screen = None;
        Ok(())
    }
}
impl<F: Fn() -> bool> Capture for NativeDesktop<F> {
    fn capture(&mut self, request: CaptureRequest) -> io::Result<Option<Frame>> {
        if !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if request.stream_id != 0 || request.codec != Codec::Jpeg {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let image = self.screen()?.capture()?;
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
        let image = if factor < 1. {
            imageops::resize(&image, fit(w), fit(h), imageops::FilterType::Triangle)
        } else {
            image
        };
        let mut data = Vec::new();
        JpegEncoder::new_with_quality(&mut data, request.quality.jpeg_quality)
            .encode_image(&image)
            .map_err(io::Error::other)?;
        Ok(Some(Frame {
            size: Size {
                width: image.width(),
                height: image.height(),
                scale: 1.,
            },
            key: true,
            data,
        }))
    }
}
impl<F: Fn() -> bool> Input for NativeDesktop<F> {
    fn apply(&mut self, p: &Packet) -> io::Result<()> {
        if !self.control || !self.authorized() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        match p {
            Packet::Key(v) => self.toggle(Switch::Key(v.evdev_code), v.pressed),
            Packet::PointerButton(v) => self.toggle(Switch::Button(v.button), v.pressed),
            Packet::PointerMove(v) => self.screen()?.position(v.x, v.y),
            Packet::Text(v) => self.screen()?.text(&v.text),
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
                        self.screen()?.scroll(axis == 0, steps)?;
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
