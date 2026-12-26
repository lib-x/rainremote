use super::{RgbImage, native::Switch};
use crate::proto::Size;
use std::{env, io};
use x11rb::{
    connection::Connection,
    protocol::{
        xproto::{self, ConnectionExt, ImageFormat, ImageOrder},
        xtest,
    },
    rust_connection::RustConnection,
};

pub(super) struct Screen {
    connection: RustConnection,
    root: u32,
    size: Size,
    stride: usize,
    bpp: usize,
}
impl Screen {
    pub const NAME: &str = "x11-xtest";
    pub fn open(control: bool) -> io::Result<Self> {
        if env::var_os("WAYLAND_DISPLAY").is_some()
            || env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland"))
        {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Wayland requires a portal backend",
            ));
        }
        let (connection, index) = x11rb::connect(None).map_err(io::Error::other)?;
        let setup = connection.setup();
        let screen = setup.roots.get(index).ok_or(io::ErrorKind::NotFound)?;
        let visual = screen
            .allowed_depths
            .iter()
            .flat_map(|d| &d.visuals)
            .find(|v| v.visual_id == screen.root_visual)
            .ok_or(io::ErrorKind::Unsupported)?;
        let fmt = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == screen.root_depth)
            .ok_or(io::ErrorKind::Unsupported)?;
        if setup.image_byte_order != ImageOrder::LSB_FIRST
            || !matches!(fmt.bits_per_pixel, 24 | 32)
            || fmt.scanline_pad != 32
            || (visual.red_mask, visual.green_mask, visual.blue_mask) != (0x00ff_0000, 0xff00, 0xff)
        {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if control {
            xtest::get_version(&connection, 2, 2)
                .map_err(io::Error::other)?
                .reply()
                .map_err(io::Error::other)?;
        }
        let bpp = usize::from(fmt.bits_per_pixel / 8);
        let stride = (usize::from(screen.width_in_pixels) * bpp).next_multiple_of(4);
        let root = screen.root;
        let size = Size {
            width: screen.width_in_pixels.into(),
            height: screen.height_in_pixels.into(),
            scale: 1.,
        };
        Ok(Self {
            connection,
            root,
            size,
            bpp,
            stride,
        })
    }
    pub fn size(&self) -> io::Result<Size> {
        let current = self
            .connection
            .get_geometry(self.root)
            .map_err(io::Error::other)?
            .reply()
            .map_err(io::Error::other)?;
        if u32::from(current.width) != self.size.width
            || u32::from(current.height) != self.size.height
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(self.size)
    }
    pub fn capture(&self) -> io::Result<RgbImage> {
        let s = self.size()?;
        let image = self
            .connection
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.root,
                0,
                0,
                s.width as u16,
                s.height as u16,
                u32::MAX,
            )
            .map_err(io::Error::other)?
            .reply()
            .map_err(io::Error::other)?;
        if image.data.len() != self.stride * s.height as usize {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut out = RgbImage::new(s.width, s.height);
        for (src, dst) in image
            .data
            .chunks_exact(self.stride)
            .zip(out.chunks_exact_mut(s.width as usize * 3))
        {
            for (bgr, rgb) in src.chunks_exact(self.bpp).zip(dst.as_chunks_mut::<3>().0) {
                rgb.copy_from_slice(&[bgr[2], bgr[1], bgr[0]]);
            }
        }
        Ok(out)
    }
    fn event(&self, kind: u8, detail: u8, x: i16, y: i16) -> io::Result<()> {
        xtest::fake_input(&self.connection, kind, detail, 0, self.root, x, y, 0)
            .map_err(io::Error::other)?
            .check()
            .map_err(io::Error::other)
    }
}

impl super::native::Device for Screen {
    fn position(&mut self, x: f64, y: f64) -> io::Result<()> {
        let s = self.size()?;
        self.event(
            xproto::MOTION_NOTIFY_EVENT,
            0,
            (x * f64::from(s.width - 1)).round() as i16,
            (y * f64::from(s.height - 1)).round() as i16,
        )
    }
    fn toggle(&mut self, key: Switch, pressed: bool) -> io::Result<()> {
        let (kind, detail) = match key {
            Switch::Key(code @ 1..=247) => (xproto::KEY_PRESS_EVENT, (code + 8) as u8),
            Switch::Button(id @ 0..=2) => (xproto::BUTTON_PRESS_EVENT, id as u8 + 1),
            _ => return Err(io::ErrorKind::Unsupported.into()),
        };
        self.event(kind + u8::from(!pressed), detail, 0, 0)
    }
    fn scroll(&mut self, horizontal: bool, steps: i32) -> io::Result<()> {
        let id = if horizontal { 6 } else { 4 } + u8::from(steps > 0);
        for _ in 0..steps.unsigned_abs() {
            self.event(xproto::BUTTON_PRESS_EVENT, id, 0, 0)?;
            self.event(xproto::BUTTON_RELEASE_EVENT, id, 0, 0)?;
        }
        Ok(())
    }
    fn text(&mut self, _text: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
