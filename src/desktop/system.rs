use super::{RgbImage, native::Switch};
use crate::proto::Size;
use enigo::{Axis, Button, Coordinate, Direction, Enigo, Keyboard, Mouse, Settings};
use std::io;
use xcap::Monitor;

pub(super) struct Screen {
    screen: Monitor,
    input: Option<Enigo>,
}
impl Screen {
    pub const NAME: &str = "primary-monitor";
    pub fn open(control: bool) -> io::Result<Self> {
        let screen = Monitor::all()
            .map_err(io::Error::other)?
            .into_iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .ok_or(io::ErrorKind::NotFound)?;
        let input = if control {
            Some(
                Enigo::new(&Settings {
                    open_prompt_to_get_permissions: false,
                    ..Default::default()
                })
                .map_err(io::Error::other)?,
            )
        } else {
            None
        };
        Ok(Self { screen, input })
    }
    fn input(&mut self) -> io::Result<&mut Enigo> {
        self.input
            .as_mut()
            .ok_or(io::ErrorKind::PermissionDenied.into())
    }
    pub fn size(&self) -> io::Result<Size> {
        Ok(Size {
            width: self.screen.width().map_err(io::Error::other)?,
            height: self.screen.height().map_err(io::Error::other)?,
            scale: 1.,
        })
    }
    pub fn capture(&self) -> io::Result<RgbImage> {
        let image = self.screen.capture_image().map_err(io::Error::other)?;
        Ok(image::DynamicImage::ImageRgba8(image).into_rgb8())
    }
}

impl super::native::Device for Screen {
    fn position(&mut self, x: f64, y: f64) -> io::Result<()> {
        let input = self.input()?;
        let (w, h) = input.main_display().map_err(io::Error::other)?;
        if w <= 0 || h <= 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        input
            .move_mouse(
                (x * f64::from(w - 1)).round() as i32,
                (y * f64::from(h - 1)).round() as i32,
                Coordinate::Abs,
            )
            .map_err(io::Error::other)
    }
    fn toggle(&mut self, key: Switch, pressed: bool) -> io::Result<()> {
        let direction = if pressed {
            Direction::Press
        } else {
            Direction::Release
        };
        let input = self.input()?;
        match key {
            Switch::Key(code) => {
                input.raw(scan(code).ok_or(io::ErrorKind::Unsupported)?, direction)
            }
            Switch::Button(0) => input.button(Button::Left, direction),
            Switch::Button(1) => input.button(Button::Middle, direction),
            Switch::Button(2) => input.button(Button::Right, direction),
            _ => return Err(io::ErrorKind::Unsupported.into()),
        }
        .map_err(io::Error::other)
    }
    fn scroll(&mut self, horizontal: bool, steps: i32) -> io::Result<()> {
        self.input()?
            .scroll(
                steps,
                if horizontal {
                    Axis::Horizontal
                } else {
                    Axis::Vertical
                },
            )
            .map_err(io::Error::other)
    }
    fn text(&mut self, text: &str) -> io::Result<()> {
        self.input()?.text(text).map_err(io::Error::other)
    }
}

// Linux evdev physical positions to PC set 1 (extended codes include E0).
#[cfg(target_os = "windows")]
fn scan(code: u32) -> Option<u16> {
    Some(match code {
        1..=83 | 86..=88 => code as u16,
        96 => 0xe01c,
        97 => 0xe01d,
        98 => 0xe035,
        100 => 0xe038,
        102 => 0xe047,
        103 => 0xe048,
        104 => 0xe049,
        105 => 0xe04b,
        106 => 0xe04d,
        107 => 0xe04f,
        108 => 0xe050,
        109 => 0xe051,
        110 => 0xe052,
        111 => 0xe053,
        125 => 0xe05b,
        126 => 0xe05c,
        127 => 0xe05d,
        _ => return None,
    })
}
// Physical ANSI positions, not layout-dependent characters. Reject unlisted devices.
#[cfg(target_os = "macos")]
fn scan(code: u32) -> Option<u16> {
    const ROWS: [u16; 58] = [
        0, 53, 18, 19, 20, 21, 23, 22, 26, 28, 25, 29, 27, 24, 51, 48, 12, 13, 14, 15, 17, 16, 32,
        34, 31, 35, 33, 30, 36, 59, 0, 1, 2, 3, 5, 4, 38, 40, 37, 41, 39, 50, 56, 42, 6, 7, 8, 9,
        11, 45, 46, 43, 47, 44, 60, 67, 58, 49,
    ];
    Some(match code {
        1..=57 => ROWS[code as usize],
        58 => 57,
        59..=68 => [122, 120, 99, 118, 96, 97, 98, 100, 101, 109][code as usize - 59],
        87 => 103,
        88 => 111,
        96 => 76,
        97 => 62,
        100 => 61,
        102 => 115,
        103 => 126,
        104 => 116,
        105 => 123,
        106 => 124,
        107 => 119,
        108 => 125,
        109 => 121,
        111 => 117,
        125 => 55,
        126 => 54,
        _ => return None,
    })
}
