//! Optional RGB capture, codecs and viewers. Enabling a feature never opens a device.
use crate::{
    CaptureRequest, ClientPlatform, Frame, Presentation,
    proto::{Codec, Size, VideoConfig, VideoFrame},
};
pub use image::RgbImage;
use image::{ImageDecoder, codecs::jpeg::JpegDecoder};
use std::{
    fmt,
    io::{self, Cursor},
};

#[cfg(any(
    all(target_os = "linux", any(feature = "x11", feature = "wayland")),
    all(feature = "native", any(target_os = "windows", target_os = "macos"))
))]
mod native;
#[cfg(any(
    all(target_os = "linux", any(feature = "x11", feature = "wayland")),
    all(feature = "native", any(target_os = "windows", target_os = "macos"))
))]
pub use native::{IdlePolicy, NativeDesktop};
#[cfg(all(
    feature = "gst",
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]
mod media;
#[cfg(all(feature = "x11", target_os = "linux"))]
#[path = "x11.rs"]
mod os;
#[cfg(all(feature = "native", any(target_os = "windows", target_os = "macos")))]
#[path = "system.rs"]
mod os;
#[cfg(all(feature = "wayland", target_os = "linux"))]
mod portal;
#[cfg(all(
    feature = "gst",
    any(target_os = "linux", target_os = "windows", target_os = "macos")
))]
pub use media::{DecodePolicy, DecoderInfo, EncodePolicy, EncoderInfo, GstEncoder, GstViewer};

/// A single-stream RGB8 encoder. Create a fresh instance per connection.
pub trait RgbEncoder {
    /// Only codecs the local implementation is configured to use.
    fn encoders(&self) -> &[Codec];
    /// Encode a scaled RGB image as one RRP access unit. Honor keyframe requests.
    ///
    /// # Errors
    /// Fail on unsupported settings or an incomplete frame. Never relabel another codec.
    fn encode(&mut self, request: CaptureRequest, image: &RgbImage) -> io::Result<Frame>;
    /// Encode a disposable RGB image. Implementations may transfer its storage directly
    /// to a media buffer. The default delegates to [`Self::encode`] without cloning.
    ///
    /// # Errors
    /// Same as [`Self::encode`].
    fn encode_owned(&mut self, request: CaptureRequest, image: RgbImage) -> io::Result<Frame> {
        self.encode(request, &image)
    }
    /// Forget reference frames and release resources at a privacy boundary.
    fn reset(&mut self) {}
}

/// CPU JPEG encoder, independent of any system multimedia plugins.
#[derive(Debug, Clone, Copy, Default)]
pub struct JpegEncoder;
impl RgbEncoder for JpegEncoder {
    fn encoders(&self) -> &[Codec] {
        &[Codec::Jpeg]
    }
    fn encode(&mut self, request: CaptureRequest, image: &RgbImage) -> io::Result<Frame> {
        if request.codec != Codec::Jpeg || request.stream_id != 0 {
            return Err(io::ErrorKind::Unsupported.into());
        }
        let size = Size {
            width: image.width(),
            height: image.height(),
            scale: 1.,
        };
        if !crate::validation::size(&size) {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let mut data = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, request.quality.jpeg_quality)
            .encode_image(image)
            .map_err(io::Error::other)?;
        Ok(Frame {
            size,
            key: true,
            data,
        })
    }
}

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
