use super::*;
#[cfg(feature = "h264")]
use crate::{
    ClientPlatform, Presentation,
    desktop::{DecodePolicy, GstViewer, media::tests::request},
    proto::{VideoConfig, VideoFrame},
};

fn settings(codec: Codec) -> Settings {
    Settings {
        codec,
        w: 320,
        h: 240,
        fps: 60,
        kbps: 1200,
    }
}

#[test]
fn encoder_candidates_are_explicit_and_ordered() {
    for codec in [Codec::H264, Codec::H265] {
        let strict = candidates(codec, EncodePolicy::HardwareOnly);
        let prefer = candidates(codec, EncodePolicy::PreferHardware);
        let cpu = candidates(codec, EncodePolicy::Software);
        assert_eq!(strict.len(), 4);
        assert_eq!(cpu.len(), 1);
        assert!(prefer.starts_with(&strict));
        assert_eq!(&prefer[strict.len()..], cpu);
        assert!(!cpu[0].hardware);
        for backend in strict {
            assert!(backend.hardware);
            let chain = settings(codec).chain(backend).unwrap();
            assert!(chain.contains(&format!("format=NV12 ! {} ", backend.name)));
            assert!(chain.contains("bitrate=1200 "));
            assert!(chain.ends_with(wire(codec).unwrap()));
            assert!(!chain.contains(cpu[0].name));
        }
    }
}

fn independent(codec: Codec, data: &[u8]) -> bool {
    picture(codec, data) == Some(Picture::Key)
}

#[test]
fn malformed_or_header_only_buffers_cannot_be_sent_as_delta_pictures() {
    for (codec, slice, parameter) in [(Codec::H264, 0x41, 0x67), (Codec::H265, 0x02, 64)] {
        let delta = [0, 0, 0, 1, slice, 1, 50];
        assert_eq!(picture(codec, &delta), Some(Picture::Delta));
        assert_eq!(picture(codec, &delta[..5]), None);
        assert_eq!(picture(codec, &[0, 0, 1, parameter, 1, 50]), None);
        assert_eq!(picture(codec, &[0, 0, 1, slice | 128, 1, 50]), None);
        assert_eq!(picture(codec, &[8, 0, 0, 1, slice, 1, 50]), None);
        assert_eq!(picture(codec, &[0; 1024]), None);
    }
    assert_eq!(picture(Codec::H265, &[0, 0, 1, 2, 0, 65]), None);
}

#[test]
fn encoder_independent_pictures_need_parameter_sets_before_idr() {
    for (codec, units) in [
        (Codec::H264, &[0x67u8, 0x68, 0x65][..]),
        (Codec::H265, &[64u8, 66, 68, 38][..]),
    ] {
        let mut data: Vec<_> = units.iter().flat_map(|&n| [0, 0, 1, n, 1, 95]).collect();
        assert!(independent(codec, &data));
        assert!(!independent(codec, &data[6..]));
        assert!(!independent(codec, &data[..data.len() - 6]));
        data.splice(..0, [0, 0, 0, 1, 0x02, 1, 95]);
        assert!(!independent(codec, &data));
    }
}

#[cfg(feature = "h264")]
#[test]
#[ignore = "requires x264enc, h264parse, an H.264 software decoder and identity"]
fn real_media_encoder_retries_original_pixels_after_hardware_loss() {
    let codec = Codec::H264;
    let req = request(codec, false);
    let image = || RgbImage::from_pixel(320, 240, image::Rgb([180, 60, 10]));
    // Inject a graph that returns raw bytes, not a usable IDR, on a running
    // stream. A second, missing candidate fails before consuming any pixels.
    let lost = EncoderInfo {
        name: "lost",
        hardware: true,
    };
    let missing = EncoderInfo {
        name: "missing",
        hardware: true,
    };
    let mut enc = GstEncoder::new(&[codec, Codec::Jpeg]).unwrap();
    enc.backends.insert(0, (codec, missing));
    enc.backends.insert(0, (codec, lost));
    enc.current = Some(Active::Video(Stream {
        settings: settings(codec),
        backend: lost,
        pipeline: Transform::new("caps=\"application/octet-stream\" ! identity", 60).unwrap(),
    }));
    let fallback = enc.encode_owned(req, image()).unwrap();
    assert!(fallback.key);
    assert_eq!(enc.failed, [lost, missing]);
    assert_eq!(enc.active_encoder().unwrap().name, "x264enc");
    let mut viewer = GstViewer::new(&[codec], DecodePolicy::Software, |rgb| {
        assert_eq!(rgb.dimensions(), (320, 240));
        assert!(rgb.get_pixel(32, 32)[0].abs_diff(180) < 25);
        Ok(())
    })
    .unwrap();
    let cfg = VideoConfig {
        config_id: 1,
        first_seq: 1,
        codec: codec.into(),
        size: Some(fallback.size),
        ..Default::default()
    };
    let frame = VideoFrame {
        config_id: 1,
        seq: 1,
        key: fallback.key,
        data: fallback.data,
        ..Default::default()
    };
    assert!(matches!(
        viewer.present(&cfg, frame).unwrap(),
        Presentation::Presented(_)
    ));
    assert!(!enc.encode_owned(req, image()).unwrap().key);
    enc.encode_owned(request(Codec::Jpeg, true), image())
        .unwrap();
    assert_eq!(enc.active_encoder(), Some(JPEG));
    assert!(enc.encode_owned(req, image()).unwrap().key);
    assert_eq!(enc.failed, [lost, missing]);
    enc.reset();
    assert!(enc.failed.is_empty());
    assert!(enc.active_encoder().is_none());

    // Keep a different codec's CPU encoder. A failed H.264 must never silently
    // turn into JPEG or select a CPU backend excluded by the effective policy.
    enc.backends.retain(|(c, b)| *c != codec || b.hardware);
    assert!(enc.encode_owned(req, image()).is_err());
    assert_eq!(enc.failed, [lost, missing]);
    assert!(enc.active_encoder().is_none());
    assert!(enc.encode_owned(req, image()).is_err());
    assert_eq!(enc.failed, [lost, missing]);
}

#[test]
fn incomplete_parameter_sets_and_truncated_idrs_are_not_independent() {
    let mut avc = vec![0, 0, 0, 1, 0x67, 42, 0, 0, 1, 0x68, 42, 0, 0, 1, 0x65];
    assert!(!independent(Codec::H264, &avc));
    avc.push(42);
    assert!(independent(Codec::H264, &avc));
    avc.remove(5); // No SPS payload before the PPS start code.
    assert!(!independent(Codec::H264, &avc));
    let mut hevc: Vec<_> = [64, 66, 68, 40]
        .into_iter()
        .flat_map(|n| [0, 0, 1, n, 1, 42])
        .collect();
    assert!(independent(Codec::H265, &hevc));
    hevc.pop();
    assert!(!independent(Codec::H265, &hevc));
    hevc.pop();
    assert!(!independent(Codec::H265, &hevc));
}

#[cfg(feature = "h264")]
#[test]
#[ignore = "software stand-in for a live, retunable hardware graph; needs x264enc and h264parse"]
fn real_media_encoder_can_retune_a_writable_hardware_graph() {
    use gst::prelude::*;
    let mut enc = GstEncoder::new(&[Codec::H264]).unwrap();
    let mut req = request(Codec::H264, true);
    let image = RgbImage::from_pixel(320, 240, image::Rgb([60, 80, 140]));
    enc.encode(req, &image).unwrap();
    // Exercise the hardware control path with a real mutable GStreamer property,
    // without advertising this software graph as a device to production callers.
    let Some(Active::Video(stream)) = &mut enc.current else {
        panic!("expected video")
    };
    let test_backend = EncoderInfo {
        name: "test-hardware",
        hardware: true,
    };
    stream.backend = test_backend;
    let graph = enc.graph().clone();
    req.keyframe = false;
    req.quality.bitrate_bps = 750_000;
    assert!(!enc.encode(req, &image).unwrap().key);
    assert_eq!(enc.graph(), &graph);
    assert_eq!(
        graph.by_name("encoder").unwrap().property::<u32>("bitrate"),
        750
    );
    req.keyframe = true;
    let sync = enc.encode(req, &image).unwrap();
    assert!(sync.key && independent(Codec::H264, &sync.data));
    assert_eq!(enc.graph(), &graph);
    assert_eq!(enc.active_encoder(), Some(test_backend));
    assert!(enc.failed.is_empty());
}

#[cfg(feature = "h264")]
#[test]
#[ignore = "injects an invalid delta after a real x264enc and h264parse graph"]
fn real_media_encoder_restarts_only_after_a_failed_live_change() {
    use gst::prelude::*;
    // Exercise the NV12, live-change and retry paths using x264 as a stand-in.
    let codec = Codec::H264;
    let device = EncoderInfo {
        name: "x264enc",
        hardware: true,
    };
    let mut enc = GstEncoder::new(&[codec]).unwrap();
    enc.backends.insert(0, (codec, device));
    let image = RgbImage::from_pixel(320, 240, image::Rgb([80, 60, 140]));
    assert!(enc.encode(request(codec, true), &image).unwrap().key);
    let mut req = request(codec, false);
    req.quality.bitrate_bps = 750_000;
    for retuning in [true, false] {
        assert_eq!(enc.active_encoder(), Some(device));
        let old = enc.graph().clone();
        old.by_name("output")
            .unwrap()
            .static_pad("sink")
            .unwrap()
            .add_probe(gst::PadProbeType::BUFFER, |_, info| {
                // A parameter set alone, mislabeled as a predictive picture.
                if let Some(buffer) = info.buffer_mut() {
                    *buffer = gst::Buffer::from_slice(vec![0, 0, 1, 0x67, 42]);
                    buffer.make_mut().set_flags(gst::BufferFlags::DELTA_UNIT);
                }
                gst::PadProbeReturn::Remove
            })
            .unwrap();
        let frame = enc.encode(req, &image).unwrap();
        assert!(frame.key && independent(codec, &frame.data));
        assert_ne!(enc.graph(), &old);
        assert_eq!(enc.active_encoder().unwrap().hardware, retuning);
        assert_eq!(enc.failed.is_empty(), retuning);
    }
    assert_eq!(enc.failed, [device]);
}
