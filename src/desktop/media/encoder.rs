//! Explicit low-delay video encoders. A hardware failure can be retried from
//! the same RGB picture, never by feeding an old bitstream to another encoder.
use super::{Transform, available, gst, media_caps, offer, parser, wire};
use crate::{
    CaptureRequest, Frame,
    desktop::{JpegEncoder, RgbEncoder, RgbImage},
    proto::{Codec, Size},
};
use std::{borrow::Cow, fmt, io};

#[cfg(all(test, feature = "hwencode"))]
mod tests;

/// Local encoder selection. A peer can negotiate a codec, never a plugin.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum EncodePolicy {
    /// Only use software encoders, even when hardware plugins are installed.
    #[default]
    Software,
    /// Try hardware first, then encode the same picture in software with the same codec.
    #[cfg(feature = "hwencode")]
    PreferHardware,
    /// Require a hardware encoder. No software codecs, including JPEG, are offered.
    #[cfg(feature = "hwencode")]
    HardwareOnly,
}

/// Local plugin that produced a complete encoded picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct EncoderInfo {
    /// GStreamer element factory, or `jpeg` for the built-in encoder.
    pub name: &'static str,
    /// A dedicated hardware plugin, not a measurement of GPU usage.
    pub hardware: bool,
}

const JPEG: EncoderInfo = EncoderInfo {
    name: "jpeg",
    hardware: false,
};

fn candidates(codec: Codec, policy: EncodePolicy) -> Vec<EncoderInfo> {
    let mut list = Vec::new();
    match policy {
        EncodePolicy::Software => (),
        #[cfg(feature = "hwencode")]
        EncodePolicy::PreferHardware | EncodePolicy::HardwareOnly => {
            let gpu: &[&str] = match codec {
                Codec::H264 => &["nvh264enc", "qsvh264enc", "vah264enc", "vtenc_h264_hw"],
                Codec::H265 => &["nvh265enc", "qsvh265enc", "vah265enc", "vtenc_h265_hw"],
                _ => &[],
            };
            list.extend(gpu.iter().map(|&name| EncoderInfo {
                name,
                hardware: true,
            }));
            if policy == EncodePolicy::HardwareOnly {
                return list;
            }
        }
    }
    let name = match codec {
        Codec::H264 => "x264enc",
        Codec::H265 => "x265enc",
        Codec::Vp9 => "vp9enc",
        Codec::Av1 => "av1enc",
        Codec::Jpeg => JPEG.name,
        Codec::Unspecified => return list,
    };
    list.push(EncoderInfo {
        name,
        hardware: false,
    });
    list
}

fn installed(codec: Codec, policy: EncodePolicy) -> Vec<EncoderInfo> {
    let mut list = candidates(codec, policy);
    if codec == Codec::Jpeg || list.is_empty() {
        return list;
    }
    if !["appsrc", "appsink", "videoconvert"]
        .into_iter()
        .all(available)
        || (matches!(codec, Codec::H264 | Codec::H265) && !parser(codec).is_some_and(available))
    {
        return Vec::new();
    }
    let Ok(media) = media_caps(codec) else {
        return Vec::new();
    };
    // RGB capture uses system memory. GPU-only sink pads require a different upload path.
    let nv12 = gst::Caps::builder("video/x-raw")
        .field("format", "NV12")
        .build();
    list.retain(|backend| {
        gst::ElementFactory::find(backend.name).is_some_and(|factory| {
            !backend.hardware
                || (factory.can_sink_any_caps(&nv12) && factory.can_src_any_caps(&media))
        })
    });
    list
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
    fn chain(self, backend: EncoderInfo) -> io::Result<String> {
        let Self {
            codec,
            w,
            h,
            fps,
            kbps,
        } = self;
        let gop = fps * 2;
        let name = backend.name;
        let options = match name {
            "x264enc" => format!(
                "bitrate={kbps} speed-preset=ultrafast tune=zerolatency threads=4 key-int-max={gop} byte-stream=true bframes=0"
            ),
            "x265enc" => format!(
                "bitrate={kbps} speed-preset=ultrafast tune=zerolatency key-int-max={gop} option-string=pools=none:frame-threads=1:repeat-headers=1"
            ),
            "vp9enc" => format!(
                "target-bitrate={} threads=4 cpu-used=8 deadline=1 lag-in-frames=0 keyframe-max-dist={gop}",
                kbps * 1000
            ),
            "av1enc" => format!(
                "target-bitrate={kbps} threads=4 cpu-used=8 usage-profile=realtime lag-in-frames=0 keyframe-max-dist={gop}"
            ),
            #[cfg(feature = "hwencode")]
            "nvh264enc" | "nvh265enc" => {
                format!("bitrate={kbps} bframes=0 zerolatency=true rc-lookahead=0 gop-size={gop}")
            }
            #[cfg(feature = "hwencode")]
            "qsvh264enc" | "qsvh265enc" => {
                format!("bitrate={kbps} b-frames=0 low-latency=true gop-size={gop}")
            }
            #[cfg(feature = "hwencode")]
            "vah264enc" | "vah265enc" => {
                format!("rate-control=cbr bitrate={kbps} b-frames=0 key-int-max={gop}")
            }
            #[cfg(feature = "hwencode")]
            "vtenc_h264_hw" | "vtenc_h265_hw" => format!(
                "bitrate={kbps} allow-frame-reordering=false realtime=true max-keyframe-interval={gop}"
            ),
            _ => return Err(io::ErrorKind::Unsupported.into()),
        };
        let raw = if backend.hardware { "NV12" } else { "I420" };
        let parse = match codec {
            Codec::H264 => " ! h264parse config-interval=-1",
            Codec::H265 => " ! h265parse config-interval=-1",
            _ => "",
        };
        Ok(format!(
            "caps=\"video/x-raw,format=RGB,width={w},height={h},framerate={fps}/1\" ! videoconvert ! video/x-raw,format={raw} ! {name} name=encoder {options}{parse} ! {}",
            wire(codec)?
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Picture {
    Key,
    Delta,
}

// The parser supplies Annex B access units. Check the first slice, not just
// DELTA_UNIT: a driver can emit only headers or a non-IDR intra picture.
// Stop at the first VCL header; decoding the payload is the viewer's job.
pub(super) fn picture(codec: Codec, data: &[u8]) -> Option<Picture> {
    let mut starts = data
        .windows(3)
        .enumerate()
        .filter_map(|(i, bytes)| (bytes == [0, 0, 1]).then_some(i));
    let first = starts.next()?;
    if data[..first].iter().any(|&byte| byte != 0) {
        return None;
    }
    let mut headers = 0;
    for i in std::iter::once(first).chain(starts) {
        let (&head, rest) = data[i + 3..].split_first()?;
        if head & 0x80 != 0 {
            return None;
        }
        let payload = match codec {
            Codec::H264 => rest,
            Codec::H265 if rest.first()? & 7 != 0 => &rest[1..],
            _ => return None,
        };
        // Reject a bare NAL header, including one followed by another prefix.
        if matches!(payload, [] | [0] | [0, 0] | [0, 0, 0..=1, ..]) {
            return None;
        }
        if codec == Codec::H264 {
            match head & 0x1f {
                7 => headers |= 1,
                8 => headers |= 2,
                5 => return (headers == 3).then_some(Picture::Key),
                1..=4 => return Some(Picture::Delta),
                _ => (),
            }
        } else {
            match head >> 1 {
                32 => headers |= 1,
                33 => headers |= 2,
                34 => headers |= 4,
                19 | 20 => return (headers == 7).then_some(Picture::Key),
                0..=9 => return Some(Picture::Delta),
                10..=31 => return None,
                _ => (),
            }
        }
    }
    None
}

struct Stream {
    settings: Settings,
    backend: EncoderInfo,
    pipeline: Transform,
}
impl Stream {
    fn start(settings: Settings, backend: EncoderInfo) -> io::Result<Self> {
        let pipeline = Transform::new(&settings.chain(backend)?, settings.fps)?;
        Ok(Self {
            settings,
            backend,
            pipeline,
        })
    }

    fn retune(&mut self, settings: Settings, key: bool) -> bool {
        let previous = self.settings;
        let rate = (previous.kbps != settings.kbps).then_some(settings.kbps);
        let same_format = Settings {
            kbps: settings.kbps,
            ..previous
        } == settings;
        let live = self.backend.hardware || self.backend.name == "x264enc";
        if !live || !same_format || !self.pipeline.update_encoder(rate, key) {
            return false;
        }
        self.settings = settings;
        true
    }

    fn frame(mut self, input: gst::Buffer, require_key: bool) -> io::Result<(Self, Frame)> {
        let output = self.pipeline.run(input, true)?;
        let buffer = output.buffer().ok_or(io::ErrorKind::InvalidData)?;
        let key = !buffer.flags().contains(gst::BufferFlags::DELTA_UNIT);
        let data = buffer.map_readable().map_err(io::Error::other)?;
        let codec = self.settings.codec;
        let check_au =
            self.backend.hardware || (require_key && matches!(codec, Codec::H264 | Codec::H265));
        let expected = if key { Picture::Key } else { Picture::Delta };
        if (require_key && !key) || (check_au && picture(codec, &data) != Some(expected)) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let frame = Frame {
            size: Size {
                width: self.settings.w,
                height: self.settings.h,
                scale: 1.,
            },
            key,
            data: data.to_vec(),
        };
        Ok((self, frame))
    }
}

enum Active {
    Jpeg,
    Video(Stream),
}

/// Single-stream RGB encoder. Software by default; optional hardware H.264/H.265
/// uses local factories and the same wire formats as the software path.
pub struct GstEncoder {
    codecs: Vec<Codec>,
    backends: Vec<(Codec, EncoderInfo)>,
    current: Option<Active>,
    failed: Vec<EncoderInfo>,
}
impl fmt::Debug for GstEncoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GstEncoder")
            .field("codecs", &self.codecs)
            .field("active", &self.active_encoder())
            .finish_non_exhaustive()
    }
}
impl GstEncoder {
    /// Use software encoders only. This remains the default with all features enabled.
    ///
    /// # Errors
    /// Fails on GStreamer initialization error or an empty effective offer.
    pub fn new(allowed: &[Codec]) -> io::Result<Self> {
        Self::with_policy(allowed, EncodePolicy::Software)
    }

    /// Restrict the offer by the requested order, features, local policy and installed
    /// plugins. Device access and actual format support are tested at encode time.
    /// A failed hardware plugin is skipped until [`RgbEncoder::reset`].
    ///
    /// # Errors
    /// Fails on GStreamer initialization error or an empty effective offer.
    pub fn with_policy(allowed: &[Codec], policy: EncodePolicy) -> io::Result<Self> {
        let mut backends = Vec::new();
        let codecs = offer(allowed, |codec| {
            let options = installed(codec, policy);
            let supported = !options.is_empty();
            backends.extend(options.into_iter().map(|backend| (codec, backend)));
            supported
        })?;
        Ok(Self {
            codecs,
            backends,
            current: None,
            failed: Vec::new(),
        })
    }

    /// The plugin that last produced an encoded frame, not just an installed candidate.
    /// Returns `None` before the first frame, after a failed encode or after reset.
    #[must_use]
    pub fn active_encoder(&self) -> Option<EncoderInfo> {
        self.current.as_ref().map(|active| match active {
            Active::Jpeg => JPEG,
            Active::Video(stream) => stream.backend,
        })
    }

    #[cfg(all(test, feature = "h264"))]
    pub(super) fn graph(&self) -> &gst::Pipeline {
        let Some(Active::Video(stream)) = &self.current else {
            panic!("no active encoder pipeline")
        };
        stream.pipeline.graph()
    }
}
impl RgbEncoder for GstEncoder {
    fn encoders(&self) -> &[Codec] {
        &self.codecs
    }
    fn reset(&mut self) {
        self.current = None;
        self.failed.clear();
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
pub(super) fn rgb_input(image: Cow<'_, RgbImage>) -> gst::Buffer {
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
        let current = self.current.take();
        if req.stream_id != 0 || !self.codecs.contains(&req.codec) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        if req.codec == Codec::Jpeg {
            drop(current);
            let frame = JpegEncoder.encode(req, &source)?;
            self.current = Some(Active::Jpeg);
            return Ok(frame);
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
        let (stream, frame) =
            self.encode_video(current, settings, rgb_input(image), req.keyframe)?;
        self.current = Some(Active::Video(stream));
        Ok(frame)
    }

    fn encode_video(
        &mut self,
        current: Option<Active>,
        settings: Settings,
        input: gst::Buffer,
        key: bool,
    ) -> io::Result<(Stream, Frame)> {
        let mut error = io::ErrorKind::Unsupported.into();
        if let Some(Active::Video(mut stream)) = current {
            let backend = stream.backend;
            let unchanged = stream.settings == settings && !key;
            if unchanged && !backend.hardware {
                return stream.frame(input, false);
            }
            // Keep the original buffer until the current GPU or retuned graph
            // delivers a valid AU. Cloning a GStreamer buffer shares pixel storage.
            if unchanged || stream.retune(settings, key) {
                match stream.frame(input.clone(), key) {
                    Ok(frame) => return Ok(frame),
                    Err(e) => {
                        error = e;
                        // A refused live change need not mean the device is lost.
                        // Give it one cold start before excluding it for this session.
                        if unchanged && backend.hardware {
                            self.failed.push(backend);
                        }
                    }
                }
            }
        }
        // A new graph must start with an independent picture, including after a
        // failure on a delta. Software is always the final candidate, if allowed.
        for &(codec, backend) in &self.backends {
            if codec != settings.codec || self.failed.contains(&backend) {
                continue;
            }
            let stream = Stream::start(settings, backend);
            if !backend.hardware {
                return stream?.frame(input, true);
            }
            match stream.and_then(|s| s.frame(input.clone(), true)) {
                Ok(frame) => return Ok(frame),
                Err(e) => {
                    self.failed.push(backend);
                    error = e;
                }
            }
        }
        Err(error)
    }
}
