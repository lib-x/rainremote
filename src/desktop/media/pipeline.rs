use super::RgbImage;
use crate::proto::Size;
use gstreamer::{self as gst, prelude::*};
use gstreamer_app::{AppSink, AppSrc};
use gstreamer_video::{VideoFormat, VideoFrameRef, VideoInfo, prelude::*};
use std::{cell::Cell, io};

/// A fixed, locally constructed pipeline. Neither the peer nor the host's UI supplies a
/// launch string. Raw capture can drop stale images; predictive access units never can.
pub(crate) struct Pipeline {
    graph: gst::Pipeline,
    sink: AppSink,
    bus: gst::Bus,
    failed: Cell<bool>,
}
impl Drop for Pipeline {
    fn drop(&mut self) {
        let _ = self.graph.set_state(gst::State::Null);
    }
}
impl Pipeline {
    pub(super) fn start(chain: &str, latest: bool) -> io::Result<Self> {
        let spec = format!(
            "{chain} ! appsink name=output sync=false async=false max-buffers=1 drop={latest} enable-last-sample=false wait-on-eos=false"
        );
        let graph = gst::parse::launch(&spec)
            .map_err(io::Error::other)?
            .downcast::<gst::Pipeline>()
            .map_err(|_| io::ErrorKind::InvalidInput)?;
        let sink = graph
            .by_name("output")
            .and_then(|e| e.downcast::<AppSink>().ok())
            .ok_or(io::ErrorKind::NotFound)?;
        let bus = graph.bus().ok_or(io::ErrorKind::NotFound)?;
        if let Some(decoder) = graph.by_name("decoder") {
            configure_low_delay(&decoder);
        }
        let pipeline = Self {
            graph,
            sink,
            bus,
            failed: Cell::new(false),
        };
        pipeline
            .graph
            .set_state(gst::State::Playing)
            .map_err(io::Error::other)?;
        Ok(pipeline)
    }
    fn check(&self) -> io::Result<()> {
        if self.failed.get() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        // Avoid accumulating state/latency notifications on a long-lived session.
        while let Some(event) = self.bus.pop() {
            match event.view() {
                gst::MessageView::Error(_) => {
                    self.failed.set(true);
                    return Err(io::Error::other("media pipeline failed"));
                }
                gst::MessageView::Eos(_) => {
                    self.failed.set(true);
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                _ => (),
            }
        }
        Ok(())
    }
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub(crate) fn screen(chain: &str) -> io::Result<Self> {
        Self::start(chain, true)
    }
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub(crate) fn live(&self) -> bool {
        self.check().is_ok() && !self.sink.is_eos()
    }
    #[cfg(all(feature = "wayland", target_os = "linux"))]
    pub(crate) fn latest(&self, last: &mut RgbImage) -> io::Result<bool> {
        self.check()?;
        let Some(sample) = self.sink.try_pull_sample(gst::ClockTime::ZERO) else {
            return Ok(false);
        };
        read_rgb(&sample, None, last)?;
        Ok(true)
    }
}

// Hardware plugins differ across GStreamer versions. Only set writable properties
// of the expected type, while the element is still in NULL state.
fn configure_low_delay(decoder: &gst::Element) {
    use gst::glib::{ParamFlags, ParamSpecBoolean, ParamSpecInt};
    let option = |name: &str| {
        decoder.find_property(name).filter(|p| {
            p.flags().contains(ParamFlags::WRITABLE)
                && !p.flags().contains(ParamFlags::CONSTRUCT_ONLY)
        })
    };
    if let Some(p) = option("max-display-delay")
        && let Some(bounds) = p.downcast_ref::<ParamSpecInt>()
        && bounds.minimum() <= 0
        && bounds.maximum() >= 0
    {
        decoder.set_property("max-display-delay", 0i32);
    }
    if option("low-latency").is_some_and(|p| p.is::<ParamSpecBoolean>()) {
        decoder.set_property("low-latency", true);
    }
}

/// Exactly one input AU and one output sample at a time. No reordering or lookahead.
pub(super) struct Transform {
    pipeline: Pipeline,
    src: AppSrc,
    clock: u64,
    decoding: bool,
    duration: gst::ClockTime,
}
impl Transform {
    #[cfg(all(test, feature = "h264"))]
    pub fn graph(&self) -> &gst::Pipeline {
        &self.pipeline.graph
    }

    /// Only the named x264 element has a tested live update path. A plugin that
    /// cannot honor the change must be replaced before the next input picture.
    pub fn update_x264(&self, kbps: Option<u32>, keyframe: bool) -> bool {
        use gst::glib::{ParamFlags, ParamSpecUInt};
        let Some(encoder) = self.pipeline.graph.by_name("x264") else {
            return false;
        };
        if let Some(rate) = kbps {
            let Some(property) = encoder.find_property("bitrate") else {
                return false;
            };
            let Some(bounds) = property.downcast_ref::<ParamSpecUInt>() else {
                return false;
            };
            if !property
                .flags()
                .contains(ParamFlags::READWRITE | gst::PARAM_FLAG_MUTABLE_PLAYING)
                || property.flags().contains(ParamFlags::CONSTRUCT_ONLY)
                || !(bounds.minimum()..=bounds.maximum()).contains(&rate)
            {
                return false;
            }
            encoder.set_property("bitrate", rate);
            if encoder.property::<u32>("bitrate") != rate {
                return false;
            }
        }
        !keyframe
            || encoder.static_pad("src").is_some_and(|pad| {
                pad.send_event(
                    gstreamer_video::UpstreamForceKeyUnitEvent::builder()
                        .all_headers(true)
                        .build(),
                )
            })
    }

    pub fn new(chain: &str, fps: u32) -> io::Result<Self> {
        let pipeline = Pipeline::start(
            &format!("appsrc name=input format=time is-live=true max-buffers=1 {chain}"),
            false,
        )?;
        let src = pipeline
            .graph
            .by_name("input")
            .and_then(|e| e.downcast::<AppSrc>().ok())
            .ok_or(io::ErrorKind::NotFound)?;
        Ok(Self {
            decoding: pipeline.graph.by_name("decoder").is_some(),
            pipeline,
            src,
            clock: 0,
            duration: gst::ClockTime::from_nseconds(1_000_000_000 / u64::from(fps.max(1))),
        })
    }
    pub fn run(&mut self, mut buffer: gst::Buffer, key: bool) -> io::Result<gst::Sample> {
        let b = buffer.make_mut();
        let pts = gst::ClockTime::from_nseconds(self.clock);
        b.set_pts(pts);
        b.set_duration(self.duration);
        if !key {
            b.set_flags(gst::BufferFlags::DELTA_UNIT);
        }
        self.clock = self
            .clock
            .checked_add(self.duration.nseconds())
            .ok_or(io::ErrorKind::InvalidData)?;
        self.src.push_buffer(buffer).map_err(io::Error::other)?;
        let sample = self
            .pipeline
            .sink
            .try_pull_sample(gst::ClockTime::from_mseconds(750));
        self.pipeline.check()?;
        let sample = sample.ok_or(io::ErrorKind::TimedOut)?;
        if sample.buffer().is_none_or(|b| {
            b.size() == 0
                || (self.decoding && b.pts() != Some(pts))
                || b.flags()
                    .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY)
        }) {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(sample)
    }
}

pub(super) fn rgb(sample: &gst::Sample, expected: Option<Size>) -> io::Result<RgbImage> {
    let mut out = RgbImage::default();
    read_rgb(sample, expected, &mut out)?;
    Ok(out)
}

/// Validate the entire sample before modifying a cached Portal picture. Changing
/// monitor dimensions would also invalidate the absolute input mapping.
pub(super) fn read_rgb(
    sample: &gst::Sample,
    expected: Option<Size>,
    out: &mut RgbImage,
) -> io::Result<()> {
    let bad = io::ErrorKind::InvalidData;
    let info = VideoInfo::from_caps(sample.caps().ok_or(bad)?).map_err(io::Error::other)?;
    let (w, h) = (info.width(), info.height());
    if info.format() != VideoFormat::Rgb
        || !(1..=8192).contains(&w)
        || !(1..=8192).contains(&h)
        || expected.is_some_and(|s| (s.width, s.height) != (w, h))
        || (out.dimensions() != (0, 0) && out.dimensions() != (w, h))
    {
        return Err(bad.into());
    }
    let buffer = sample.buffer().ok_or(bad)?;
    if buffer
        .flags()
        .intersects(gst::BufferFlags::CORRUPTED | gst::BufferFlags::DECODE_ONLY)
    {
        return Err(bad.into());
    }
    let frame = VideoFrameRef::from_buffer_ref_readable(buffer, &info).map_err(io::Error::other)?;
    let stride = usize::try_from(*frame.plane_stride().first().ok_or(bad)?).map_err(|_| bad)?;
    let plane = frame.plane_data(0).map_err(io::Error::other)?;
    let row = w as usize * 3;
    if stride < row
        || stride
            .checked_mul(h as usize)
            .is_none_or(|bytes| bytes > plane.len())
    {
        return Err(bad.into());
    }
    if out.dimensions() == (0, 0) {
        *out = RgbImage::new(w, h);
    }
    for (src, dst) in plane.chunks_exact(stride).zip(out.chunks_exact_mut(row)) {
        dst.copy_from_slice(&src[..row]);
    }
    Ok(())
}
