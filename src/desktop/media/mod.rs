//! Explicit, low-delay GStreamer graphs. Do not use autoplugging: HardwareOnly must
//! fail rather than silently substitute a CPU codec.
use super::{JpegViewer, RgbImage};
use crate::{
    ClientPlatform, Presentation,
    proto::{Codec, Size, VideoConfig, VideoFrame},
};
use gstreamer as gst;
use pipeline::Transform;
use std::{fmt, io, time::Instant};

mod encoder;
pub use encoder::{EncodePolicy, EncoderInfo, GstEncoder};
mod pipeline;
#[cfg(all(feature = "wayland", target_os = "linux"))]
pub(super) use pipeline::Pipeline;
#[cfg(test)]
mod tests;

fn enabled(codec: Codec) -> bool {
    match codec {
        Codec::H264 => cfg!(feature = "h264"),
        Codec::H265 => cfg!(feature = "h265"),
        Codec::Vp9 => cfg!(feature = "vp9"),
        Codec::Av1 => cfg!(feature = "av1"),
        Codec::Jpeg => true,
        Codec::Unspecified => false,
    }
}
fn available(name: &str) -> bool {
    gst::ElementFactory::find(name).is_some()
}
fn offer(order: &[Codec], mut supports: impl FnMut(Codec) -> bool) -> io::Result<Vec<Codec>> {
    gst::init().map_err(io::Error::other)?;
    let mut result = Vec::new();
    for &codec in order {
        if enabled(codec) && !result.contains(&codec) && supports(codec) {
            result.push(codec);
        }
    }
    if result.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no enabled codec with matching plugins",
        ));
    }
    Ok(result)
}
fn wire(codec: Codec) -> io::Result<&'static str> {
    match codec {
        Codec::H264 => Ok("video/x-h264,stream-format=byte-stream,alignment=au"),
        Codec::H265 => Ok("video/x-h265,stream-format=byte-stream,alignment=au"),
        Codec::Vp9 => Ok("video/x-vp9"),
        Codec::Av1 => Ok("video/x-av1,stream-format=obu-stream,alignment=tu"),
        _ => Err(io::ErrorKind::Unsupported.into()),
    }
}

// A parser can change stream format, so match the codec rather than Annex B, AVC, etc.
fn media_caps(codec: Codec) -> io::Result<gst::Caps> {
    let caps = wire(codec)?;
    Ok(gst::Caps::builder(caps.split_once(',').map_or(caps, |(name, _)| name)).build())
}

/// Local decoder choice; never accept a plugin name from the wire.
/// Enabling `hwdecode` makes hardware policies available, but the default
/// stays software-only regardless of the remote encoder.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodePolicy {
    /// Do not try GPU backends.
    #[default]
    Software,
    /// Automatically try compatible local GPU plugins, then software at an
    /// independent frame. Check [`GstViewer::active_decoder`] after presentation.
    #[cfg(feature = "hwdecode")]
    PreferHardware,
    /// Never try a software decoder (including JPEG). No suitable decoder is an error.
    #[cfg(feature = "hwdecode")]
    HardwareOnly,
}
impl DecodePolicy {
    fn software(self) -> bool {
        #[cfg(feature = "hwdecode")]
        {
            self != Self::HardwareOnly
        }
        #[cfg(not(feature = "hwdecode"))]
        {
            true
        }
    }
}
/// The decoder that produced the most recent successfully presented frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct DecoderInfo {
    /// Explicit local factory, or `jpeg` for the built-in CPU implementation.
    pub name: &'static str,
    /// A dedicated hardware decoder was selected, not a measurement of GPU utilization.
    pub hardware: bool,
}
fn parser(codec: Codec) -> Option<&'static str> {
    match codec {
        Codec::H264 => Some("h264parse"),
        Codec::H265 => Some("h265parse"),
        Codec::Av1 => Some("av1parse"),
        Codec::Vp9 => Some("vp9parse"),
        _ => None,
    }
}
fn candidates(codec: Codec, policy: DecodePolicy) -> Vec<DecoderInfo> {
    let mut list = vec![];
    #[cfg(feature = "hwdecode")]
    if policy != DecodePolicy::Software {
        let gpu: &[&str] = match codec {
            Codec::H264 => &[
                "d3d11h264dec",
                "d3d12h264dec",
                "v4l2slh264dec",
                "vah264dec",
                "nvh264dec",
                "qsvh264dec",
                "vtdec_hw",
            ],
            Codec::H265 => &[
                "d3d11h265dec",
                "d3d12h265dec",
                "v4l2slh265dec",
                "vah265dec",
                "nvh265dec",
                "qsvh265dec",
                "vtdec_hw",
            ],
            Codec::Vp9 => &[
                "d3d11vp9dec",
                "d3d12vp9dec",
                "v4l2slvp9dec",
                "vavp9dec",
                "nvvp9dec",
                "qsvvp9dec",
                "vtdec_hw",
            ],
            Codec::Av1 => &[
                "d3d11av1dec",
                "d3d12av1dec",
                "v4l2slav1dec",
                "vaav1dec",
                "nvav1dec",
                "qsvav1dec",
                "vtdec_hw",
            ],
            _ => &[],
        };
        list.extend(gpu.iter().map(|&name| DecoderInfo {
            name,
            hardware: true,
        }));
    }
    if policy.software() {
        let cpu: &[&str] = match codec {
            Codec::H264 => &["avdec_h264", "openh264dec"],
            Codec::H265 => &["avdec_h265", "libde265dec"],
            Codec::Vp9 => &["vp9dec", "avdec_vp9"],
            Codec::Av1 => &["av1dec", "dav1ddec", "avdec_av1"],
            Codec::Jpeg => &["jpeg"],
            Codec::Unspecified => &[],
        };
        list.extend(cpu.iter().map(|&name| DecoderInfo {
            name,
            hardware: false,
        }));
    }
    list
}
fn installed(c: Codec, p: DecodePolicy) -> Vec<DecoderInfo> {
    if c == Codec::Jpeg {
        return candidates(c, p);
    }
    if !parser(c).is_some_and(available)
        || !["appsrc", "appsink", "videoconvert"]
            .into_iter()
            .all(available)
    {
        return Vec::new();
    }
    // Parsers may change the stream format (e.g. Annex B to AVC for VideoToolbox).
    // Check the media type, not merely a factory name shared across codecs.
    let Ok(media) = media_caps(c) else {
        return Vec::new();
    };
    candidates(c, p)
        .into_iter()
        .filter(|d| gst::ElementFactory::find(d.name).is_some_and(|f| f.can_sink_any_caps(&media)))
        .collect()
}

struct Decoder {
    config: VideoConfig,
    backend: DecoderInfo,
    pipeline: Transform,
}
impl Decoder {
    fn new(config: &VideoConfig, backend: DecoderInfo, size: Size) -> io::Result<Self> {
        let caps = wire(config.codec())?;
        let parse = parser(config.codec()).ok_or(io::ErrorKind::Unsupported)?;
        let options = if backend.name.starts_with("avdec_") {
            "max-threads=1 output-corrupt=false"
        } else {
            ""
        };
        let chain = format!(
            "caps=\"{caps},width={},height={}\" ! {parse} ! {} name=decoder {options} ! videoconvert ! video/x-raw,format=RGB,width={},height={}",
            size.width, size.height, backend.name, size.width, size.height
        );
        Ok(Self {
            config: *config,
            backend,
            pipeline: Transform::new(&chain, 60)?,
        })
    }
    fn decode(&mut self, data: gst::Buffer, key: bool, size: Size) -> io::Result<RgbImage> {
        pipeline::rgb(&self.pipeline.run(data, key)?, Some(size))
    }
}

/// Synchronous single-stream viewer. The callback must present before returning success.
/// For asynchronous rendering use a custom [`ClientPlatform`] and `Presentation::Deferred`.
pub struct GstViewer<F> {
    codecs: Vec<Codec>,
    backends: Vec<(Codec, DecoderInfo)>,
    policy: DecodePolicy,
    display: F,
    current: Option<Decoder>,
    shown: Option<DecoderInfo>,
    failed: Vec<(Codec, DecoderInfo)>,
}
impl<F> fmt::Debug for GstViewer<F> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GstViewer")
            .field("policy", &self.policy)
            .field("active", &self.shown)
            .finish_non_exhaustive()
    }
}
impl<F: FnMut(RgbImage) -> io::Result<()>> GstViewer<F> {
    /// Filter the supplied preference list by compiled codecs and installed decoder plugins.
    /// Device, driver and stream compatibility are checked when the first frame arrives.
    ///
    /// # Errors
    /// Returns an error if initialization fails or there are no candidates.
    pub fn new(order: &[Codec], policy: DecodePolicy, display: F) -> io::Result<Self> {
        let mut backends = Vec::new();
        let codecs = offer(order, |codec| {
            let options = installed(codec, policy);
            if options.is_empty() {
                return false;
            }
            backends.extend(options.into_iter().map(|d| (codec, d)));
            true
        })?;
        Ok(Self {
            codecs,
            backends,
            policy,
            display,
            current: None,
            shown: None,
            failed: Vec::new(),
        })
    }
    /// Offer exactly this list in `OpenSession.decoders`.
    #[must_use]
    pub fn decoders(&self) -> Vec<i32> {
        self.codecs.iter().map(|&c| c.into()).collect()
    }
    /// Only populated after successful presentation. A registered plugin is not proof of use.
    #[must_use]
    pub fn active_decoder(&self) -> Option<DecoderInfo> {
        self.shown
    }

    fn decode(
        &mut self,
        c: &VideoConfig,
        frame: VideoFrame,
        size: Size,
    ) -> io::Result<Option<(RgbImage, DecoderInfo)>> {
        let codec = c.codec();
        if self.current.as_ref().is_some_and(|d| d.config != *c) {
            self.current = None;
        }
        // Share immutable payload bytes across keyframe attempts. Each pipeline sets
        // its own timestamps on the buffer header, never on the shared media data.
        let data = gst::Buffer::from_slice(frame.data);
        if !frame.key {
            let Some(dec) = self.current.as_mut() else {
                return Ok(None);
            };
            match dec.decode(data, false, size) {
                Ok(image) => return Ok(Some((image, dec.backend))),
                Err(_) => {
                    // An alternative decoder cannot consume a delta without its references.
                    if dec.backend.hardware {
                        self.failed.push((codec, dec.backend));
                    }
                    self.current = None;
                    return Ok(None);
                }
            }
        }
        let mut failure = io::Error::new(io::ErrorKind::Unsupported, "no eligible decoder remains");
        for &(offered, candidate) in &self.backends {
            if offered != codec || self.failed.contains(&(codec, candidate)) {
                continue;
            }
            let next = match self.current.take() {
                Some(dec) if dec.backend == candidate => Ok(dec),
                _ => Decoder::new(c, candidate, size),
            };
            match next.and_then(|mut dec| {
                dec.decode(data.clone(), true, size)
                    .map(|image| (dec, image))
            }) {
                Ok((dec, image)) => {
                    self.current = Some(dec);
                    return Ok(Some((image, candidate)));
                }
                Err(err) => {
                    failure = err;
                    self.failed.push((codec, candidate));
                }
            }
        }
        Err(failure)
    }
}
impl<F: FnMut(RgbImage) -> io::Result<()>> ClientPlatform for GstViewer<F> {
    fn present(&mut self, c: &VideoConfig, frame: VideoFrame) -> io::Result<Presentation> {
        self.shown = None;
        let now = Instant::now();
        let size = c
            .size
            .filter(crate::validation::size)
            .ok_or(io::ErrorKind::InvalidData)?;
        if c.stream_id != 0
            || !self.codecs.contains(&c.codec())
            || c.config_id != frame.config_id
            || frame.data.is_empty()
        {
            return Err(io::ErrorKind::InvalidData.into());
        }
        if c.codec() == Codec::Jpeg {
            self.current = None;
            let result = JpegViewer::new(&mut self.display).present(c, frame)?;
            self.shown = Some(DecoderInfo {
                name: "jpeg",
                hardware: false,
            });
            return Ok(result);
        }
        let Some((image, backend)) = self.decode(c, frame, size)? else {
            return Ok(Presentation::NeedKeyframe);
        };
        (self.display)(image)?;
        self.shown = Some(backend);
        Ok(Presentation::Presented(now.elapsed()))
    }
    fn close(&mut self) {
        self.current = None;
        self.shown = None;
        self.failed.clear();
    }
}
