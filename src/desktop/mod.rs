//! Optional baseline JPEG desktop. Use native GPU capture/codec implementations of the
//! platform traits for high refresh rates. No unattended service or implicit consent.
use crate::{
    ClientPlatform, Presentation,
    proto::{Codec, VideoConfig, VideoFrame},
};
pub use image::RgbImage;
use image::{ImageDecoder, codecs::jpeg::JpegDecoder};
use std::{
    fmt,
    io::{self, Cursor},
};

#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
mod native;
#[cfg(all(
    feature = "desktop",
    any(target_os = "windows", target_os = "macos", target_os = "linux")
))]
pub use native::NativeDesktop;
#[cfg(all(feature = "desktop", target_os = "linux"))]
#[path = "x11.rs"]
mod os;
#[cfg(all(feature = "desktop", any(target_os = "windows", target_os = "macos")))]
#[path = "system.rs"]
mod os;

/// JPEG decoder which acknowledges only after the synchronous display callback succeeds.
pub struct JpegViewer<F> {
    display: F,
}
impl<F> fmt::Debug for JpegViewer<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("JpegViewer")
    }
}
impl<F: FnMut(RgbImage) -> io::Result<()>> JpegViewer<F> {
    /// Provide a sink for decoded, tightly packed RGB8 images. Offer `Codec::Jpeg` only.
    pub fn new(display: F) -> Self {
        Self { display }
    }
}
impl<F: FnMut(RgbImage) -> io::Result<()>> ClientPlatform for JpegViewer<F> {
    fn present(&mut self, c: &VideoConfig, frame: VideoFrame) -> io::Result<Presentation> {
        #[cfg(not(target_family = "wasm"))]
        let start = std::time::Instant::now();
        let size = c
            .size
            .filter(crate::validation::size)
            .ok_or(io::ErrorKind::InvalidData)?;
        if c.codec() != Codec::Jpeg || !frame.key {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let decoder = JpegDecoder::new(Cursor::new(frame.data)).map_err(io::Error::other)?;
        if decoder.dimensions() != (size.width, size.height)
            || decoder.color_type() != image::ColorType::Rgb8
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let mut image = RgbImage::new(size.width, size.height);
        decoder
            .read_image(image.as_mut())
            .map_err(io::Error::other)?;
        (self.display)(image)?;
        // std::time::Instant is not available in a bare browser Wasm module.
        #[cfg(target_family = "wasm")]
        let elapsed = std::time::Duration::ZERO;
        #[cfg(not(target_family = "wasm"))]
        let elapsed = start.elapsed();
        Ok(Presentation::Presented(elapsed))
    }
}
