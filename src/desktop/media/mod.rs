//! Explicit, low-delay GStreamer graphs. Do not use autoplugging: HardwareOnly must
//! fail rather than silently substitute a CPU decoder.
use super::{JpegEncoder, JpegViewer, RgbEncoder, RgbImage};
use crate::{
    CaptureRequest, ClientPlatform, Frame, Presentation,
    proto::{Codec, Size, VideoConfig, VideoFrame},
};
use gstreamer as gst;
use pipeline::Transform;
use std::{borrow::Cow, fmt, io, time::Instant};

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

#[derive(Clone, Copy, PartialEq, Eq)]
struct Settings {
    codec: Codec,
    w: u32,
    h: u32,
    fps: u32,
    kbps: u32,
}
impl Settings {
    fn build(self) -> io::Result<Transform> {
        let Self {
            codec,
            w,
            h,
            fps,
            kbps,
        } = self;
        let gop = fps * 2;
        let encoder = match codec {
            Codec::H264 => format!(
                "x264enc name=x264 bitrate={kbps} speed-preset=ultrafast tune=zerolatency threads=4 key-int-max={gop} byte-stream=true bframes=0 ! h264parse config-interval=-1"
            ),
            Codec::H265 => format!(
                "x265enc bitrate={kbps} speed-preset=ultrafast tune=zerolatency key-int-max={gop} option-string=pools=none:frame-threads=1:repeat-headers=1 ! h265parse config-interval=-1"
            ),
            Codec::Vp9 => format!(
                "vp9enc target-bitrate={} threads=4 cpu-used=8 deadline=1 lag-in-frames=0 keyframe-max-dist={gop}",
                kbps * 1000
            ),
            Codec::Av1 => format!(
                "av1enc target-bitrate={kbps} threads=4 cpu-used=8 usage-profile=realtime lag-in-frames=0 keyframe-max-dist={gop}"
            ),
            _ => return Err(io::ErrorKind::Unsupported.into()),
        };
        Transform::new(
            &format!(
                "caps=\"video/x-raw,format=RGB,width={w},height={h},framerate={fps}/1\" ! videoconvert ! video/x-raw,format=I420 ! {encoder} ! {}",
                wire(codec)?
            ),
            fps,
        )
    }

    fn frame(
        self,
        pipeline: &mut Transform,
        input: gst::Buffer,
        require_key: bool,
    ) -> io::Result<Frame> {
        let output = pipeline.run(input, true)?;
        let buffer = output.buffer().ok_or(io::ErrorKind::InvalidData)?;
        let key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        if require_key && !key {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let data = buffer.map_readable().map_err(io::Error::other)?.to_vec();
        Ok(Frame {
            size: Size {
                width: self.w,
                height: self.h,
                scale: 1.,
            },
            key,
            data,
        })
    }
}

/// Single-stream, CPU-based RGB encoder. GStreamer and plugins are installed by the
/// application. x264 can update bitrate and force a keyframe without restarting.
/// Incompatible settings or unsupported live updates rebuild the pipeline.
pub struct GstEncoder {
    codecs: Vec<Codec>,
    current: Option<(Settings, Transform)>,
}
impl fmt::Debug for GstEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GstEncoder")
            .field("codecs", &self.codecs)
            .finish_non_exhaustive()
    }
}
impl GstEncoder {
    /// Restrict the local offer to the given list, enabled features and installed plugins.
    /// A registered plugin is a candidate, not proof it supports the requested resolution.
    ///
    /// # Errors
    /// Fails on GStreamer initialization error or an empty effective offer.
    pub fn new(allowed: &[Codec]) -> io::Result<Self> {
        let codecs = offer(allowed, |c| {
            let factories: &[&str] = match c {
                Codec::Jpeg => return true,
                Codec::H264 => &["x264enc", "h264parse"],
                Codec::H265 => &["x265enc", "h265parse"],
                Codec::Vp9 => &["vp9enc"],
                Codec::Av1 => &["av1enc"],
                _ => return false,
            };
            ["videoconvert", "appsrc", "appsink"]
                .into_iter()
                .chain(factories.iter().copied())
                .all(available)
        })?;
        Ok(Self {
            codecs,
            current: None,
        })
    }
}
impl RgbEncoder for GstEncoder {
    fn encoders(&self) -> &[Codec] {
        &self.codecs
    }
    fn reset(&mut self) {
        self.current = None;
    }
    fn encode(&mut self, req: CaptureRequest, source: &RgbImage) -> io::Result<Frame> {
        self.encode_rgb(req, Cow::Borrowed(source))
    }
    fn encode_owned(&mut self, req: CaptureRequest, source: RgbImage) -> io::Result<Frame> {
        self.encode_rgb(req, Cow::Owned(source))
    }
}

// appsrc can keep a buffer beyond the call. Move packed storage when available;
// borrowed or padded pictures require a copy. Only expose the actual pixel range.
fn rgb_input(image: Cow<'_, RgbImage>) -> gst::Buffer {
    let row = image.width() as usize * 3;
    let height = image.height() as usize;
    let stride = row.next_multiple_of(4);
    let data = if stride == row {
        match image {
            Cow::Owned(image) => {
                let mut data = image.into_raw();
                data.truncate(row * height);
                data
            }
            Cow::Borrowed(image) => image.as_raw()[..row * height].to_vec(),
        }
    } else {
        let mut padded = vec![0; stride * height];
        for (src, dst) in image.chunks_exact(row).zip(padded.chunks_exact_mut(stride)) {
            dst[..row].copy_from_slice(src);
        }
        padded
    };
    gst::Buffer::from_mut_slice(data)
}

impl GstEncoder {
    fn encode_rgb(&mut self, req: CaptureRequest, source: Cow<'_, RgbImage>) -> io::Result<Frame> {
        if req.stream_id != 0 || !self.codecs.contains(&req.codec) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if req.codec == Codec::Jpeg {
            self.reset();
            return JpegEncoder.encode(req, &source);
        }
        let (w, h) = (source.width() & !1, source.height() & !1);
        if !(16..=8192).contains(&source.width())
            || !(16..=8192).contains(&source.height())
            || !(1..=480).contains(&req.quality.fps)
        {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        let settings = Settings {
            codec: req.codec,
            w,
            h,
            fps: req.quality.fps,
            kbps: (req.quality.bitrate_bps / 1000).clamp(1, 102_400),
        };
        // 4:2:0 requires even dimensions. Keep the full field of view; never crop an edge.
        let image = if (w, h) == source.dimensions() {
            source
        } else {
            Cow::Owned(image::imageops::resize(
                &*source,
                w,
                h,
                image::imageops::FilterType::Triangle,
            ))
        };
        let input = rgb_input(image);
        if let Some((active, pipeline)) = &mut self.current {
            if *active == settings && !req.keyframe {
                return settings
                    .frame(pipeline, input, false)
                    .inspect_err(|_| self.reset());
            }
            let rate = (active.kbps != settings.kbps).then_some(settings.kbps);
            let same_format = Settings {
                kbps: settings.kbps,
                ..*active
            } == settings;
            // Keep a reference to the RGB input until the updated graph produces a
            // validated AU. A refused event, delta instead of IDR or bus error gets
            // one fresh graph and one retry; never send the failed access unit.
            if same_format
                && settings.codec == Codec::H264
                && pipeline.update_x264(rate, req.keyframe)
                && let Ok(frame) = settings.frame(pipeline, input.clone(), req.keyframe)
            {
                *active = settings;
                return Ok(frame);
            }
        }
        self.reset();
        let mut pipeline = settings.build()?;
        let frame = settings.frame(&mut pipeline, input, true)?;
        self.current = Some((settings, pipeline));
        Ok(frame)
    }
}

/// Local decoder choice; never accept a plugin name from the wire.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DecodePolicy {
    /// Do not try GPU backends.
    #[default]
    Software,
    /// Try explicit GPU decoders first, then software at an independent frame.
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
    let Ok(caps) = wire(c) else {
        return Vec::new();
    };
    let media = gst::Caps::builder(caps.split_once(',').map_or(caps, |(name, _)| name)).build();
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
