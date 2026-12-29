use super::*;
use crate::{CaptureRequest, Quality, desktop::RgbEncoder};

pub(super) fn request(codec: Codec, keyframe: bool) -> CaptureRequest {
    CaptureRequest {
        stream_id: 0,
        codec,
        keyframe,
        max_size: None,
        quality: Quality {
            bitrate_bps: 1_200_000,
            fps: 60,
            window: 4,
            scale_percent: 100,
            jpeg_quality: 80,
        },
    }
}

#[test]
fn unavailable_or_disabled_codecs_are_not_offered() {
    assert!(GstEncoder::new(&[Codec::Unspecified]).is_err());
    let mut wanted = vec![Codec::Unspecified, Codec::Jpeg, Codec::Jpeg];
    for (codec, enabled) in [
        (Codec::H264, cfg!(feature = "h264")),
        (Codec::H265, cfg!(feature = "h265")),
        (Codec::Vp9, cfg!(feature = "vp9")),
        (Codec::Av1, cfg!(feature = "av1")),
    ] {
        if !enabled {
            wanted.push(codec);
        }
    }
    assert_eq!(GstEncoder::new(&wanted).unwrap().encoders(), &[Codec::Jpeg]);
    let viewer = GstViewer::new(&wanted, DecodePolicy::Software, |_| Ok(())).unwrap();
    assert_eq!(viewer.decoders(), vec![i32::from(Codec::Jpeg)]);
    assert!(viewer.active_decoder().is_none());
}

#[cfg(feature = "hwdecode")]
#[test]
fn strict_hardware_policy_never_offers_software() {
    assert!(GstViewer::new(&[Codec::Jpeg], DecodePolicy::HardwareOnly, |_| Ok(())).is_err());
    for codec in [Codec::H264, Codec::H265, Codec::Vp9, Codec::Av1] {
        let strict = candidates(codec, DecodePolicy::HardwareOnly);
        let prefer = candidates(codec, DecodePolicy::PreferHardware);
        assert!(strict.iter().all(|d| d.hardware));
        assert!(prefer.starts_with(&strict));
        assert!(prefer[strict.len()..].iter().all(|d| !d.hardware));
    }
}

// Require an actual codec installation; CI installs and explicitly runs these tests on Linux.
#[test]
#[ignore = "requires the GStreamer encoder, parser and decoder plugins for each enabled codec"]
fn real_media_roundtrip() {
    for codec in [
        Codec::H264,
        Codec::H265,
        Codec::Vp9,
        Codec::Av1,
        Codec::Jpeg,
    ] {
        if !enabled(codec) {
            continue;
        }
        eprintln!("testing {codec:?}");
        let mut encoder = GstEncoder::new(&[codec]).unwrap();
        let mut observed = vec![];
        let mut viewer = GstViewer::new(&[codec], DecodePolicy::Software, |rgb| {
            observed.push((rgb.dimensions(), rgb.get_pixel(30, 30)[0]));
            Ok(())
        })
        .unwrap();
        for (i, (w, key)) in [
            (162, true),
            (162, false),
            (162, false),
            (162, true),
            (128, false),
        ]
        .into_iter()
        .enumerate()
        {
            let image = RgbImage::from_pixel(w, 96, image::Rgb([180, 64, 32]));
            let f = if i % 2 == 0 {
                encoder.encode_owned(request(codec, key), image).unwrap()
            } else {
                encoder.encode(request(codec, key), &image).unwrap()
            };
            assert_eq!(f.size.width, w);
            assert!(!encoder.active_encoder().unwrap().hardware);
            if key || i == 4 {
                assert!(f.key);
            }
            if f.key && matches!(codec, Codec::H264 | Codec::H265) {
                assert!(
                    encoder::independent(codec, &f.data),
                    "{codec:?} missing IDR or headers"
                );
            }
            if codec == Codec::Vp9 {
                assert!(!f.data.starts_with(b"DKIF"));
            }
            let cfg = VideoConfig {
                config_id: if i == 4 { 2 } else { 1 },
                codec: codec.into(),
                size: Some(f.size),
                first_seq: if i == 4 { 5 } else { 1 },
                ..Default::default()
            };
            let frame = VideoFrame {
                config_id: cfg.config_id,
                seq: i as u64 + 1,
                pts_us: i as i64 * 16_667,
                key: f.key,
                data: f.data,
                ..Default::default()
            };
            assert!(matches!(
                viewer.present(&cfg, frame).unwrap(),
                Presentation::Presented(_)
            ));
            assert!(!viewer.active_decoder().unwrap().hardware);
        }
        viewer.close();
        assert!(viewer.active_decoder().is_none());
        drop(viewer);
        assert_eq!(observed.len(), 5);
        assert_eq!(observed[0].0, (162, 96));
        assert_eq!(observed[4].0, (128, 96));
        assert!(
            observed.iter().all(|(_, r)| r.abs_diff(180) < 25),
            "{codec:?}: {observed:?}"
        );
    }
}

#[cfg(all(feature = "h264", feature = "hwdecode"))]
#[test]
#[ignore = "requires x264enc + H.264 software decoder"]
fn real_media_failed_gpu_waits_for_keyframe_and_display_errors_are_final() {
    let codec = Codec::H264;
    let mut enc = GstEncoder::new(&[codec]).unwrap();
    let image = RgbImage::from_pixel(320, 240, image::Rgb([16, 80, 160]));
    let key = enc.encode(request(codec, true), &image).unwrap();
    let delta = enc.encode(request(codec, false), &image).unwrap();
    assert!(key.key && !delta.key);
    let config = VideoConfig {
        codec: codec.into(),
        config_id: 1,
        size: Some(key.size),
        first_seq: 1,
        ..Default::default()
    };
    let frame = |seq, key, data| VideoFrame {
        config_id: 1,
        seq,
        key,
        data,
        ..Default::default()
    };
    let mut count = 0;
    let mut viewer = GstViewer::new(&[codec], DecodePolicy::PreferHardware, |_| {
        count += 1;
        Ok(())
    })
    .unwrap();
    // Inject a missing factory instead of depending on the machine's GPU availability.
    let missing = DecoderInfo {
        name: "rainremotemissinggpu",
        hardware: true,
    };
    viewer.backends.retain(|(_, d)| !d.hardware);
    viewer.backends.insert(0, (codec, missing));
    assert!(matches!(
        viewer
            .present(&config, frame(1, true, key.data.clone()))
            .unwrap(),
        Presentation::Presented(_)
    ));
    assert_eq!(viewer.failed, vec![(codec, missing)]);
    assert!(!viewer.active_decoder().unwrap().hardware);
    // Simulate losing a working device on a dependent frame. A valid software decoder
    // exists but must not be given that delta, or report a presentation.
    let lost = DecoderInfo {
        name: "rainremotelostgpu",
        hardware: true,
    };
    viewer.current = Some(Decoder {
        config,
        backend: lost,
        pipeline: Transform::new(
            "caps=\"application/octet-stream\" ! identity name=decoder",
            60,
        )
        .unwrap(),
    });
    for n in 2..=3 {
        assert_eq!(
            viewer
                .present(&config, frame(n, false, delta.data.clone()))
                .unwrap(),
            Presentation::NeedKeyframe
        );
        assert!(viewer.active_decoder().is_none());
    }
    assert!(viewer.failed.contains(&(codec, lost)));
    assert!(matches!(
        viewer
            .present(&config, frame(4, true, key.data.clone()))
            .unwrap(),
        Presentation::Presented(_)
    ));
    drop(viewer);
    assert_eq!(count, 2);
    let mut attempts = 0;
    let mut viewer = GstViewer::new(&[codec], DecodePolicy::Software, |_| {
        attempts += 1;
        Err(io::ErrorKind::BrokenPipe.into())
    })
    .unwrap();
    assert_eq!(
        viewer
            .present(&config, frame(1, true, key.data))
            .unwrap_err()
            .kind(),
        io::ErrorKind::BrokenPipe
    );
    assert!(viewer.active_decoder().is_none());
    drop(viewer);
    assert_eq!(attempts, 1);
}

#[cfg(all(feature = "hwdecode", feature = "h264"))]
#[test]
#[ignore = "target machine only: requires a real H.264 GPU decoder and x264enc"]
fn hardware_only_h264_on_device() {
    let codecs = [Codec::H264];
    let mut enc = GstEncoder::new(&codecs).unwrap();
    let mut viewer = GstViewer::new(&codecs, DecodePolicy::HardwareOnly, |image| {
        assert_eq!(image.dimensions(), (1280, 720));
        assert!(image.get_pixel(100, 100)[0].abs_diff(160) < 25);
        Ok(())
    })
    .unwrap();
    for n in 1..=10 {
        let image = RgbImage::from_pixel(1280, 720, image::Rgb([160, 70, n as u8]));
        let f = enc.encode(request(Codec::H264, n == 1), &image).unwrap();
        let config = VideoConfig {
            codec: Codec::H264.into(),
            config_id: 1,
            size: Some(f.size),
            first_seq: 1,
            ..Default::default()
        };
        let frame = VideoFrame {
            seq: n,
            config_id: 1,
            key: f.key,
            data: f.data,
            ..Default::default()
        };
        assert!(matches!(
            viewer.present(&config, frame).unwrap(),
            Presentation::Presented(_)
        ));
        assert!(viewer.active_decoder().unwrap().hardware);
    }
    eprintln!("{:?}", viewer.active_decoder());
}

#[test]
fn rgb_rejects_wrong_dimensions_and_corrupt_buffers() {
    gst::init().unwrap();
    let caps = gstreamer_video::VideoInfo::builder(gstreamer_video::VideoFormat::Rgb, 2, 2)
        .build()
        .unwrap()
        .to_caps()
        .unwrap();
    let sample = |flags| {
        // 2 x RGB plus 2 padding bytes per row.
        let mut data =
            gst::Buffer::from_slice(vec![1u8, 2, 3, 4, 5, 6, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0]);
        data.make_mut().set_flags(flags);
        gst::Sample::builder().caps(&caps).buffer(&data).build()
    };
    let valid = sample(gst::BufferFlags::empty());
    assert_eq!(
        pipeline::rgb(&valid, None).unwrap().as_raw(),
        &(1..=12).collect::<Vec<_>>()
    );
    let mut cached = RgbImage::new(2, 2);
    let ptr = cached.as_raw().as_ptr();
    pipeline::read_rgb(&valid, None, &mut cached).unwrap();
    assert_eq!(cached.as_raw().as_ptr(), ptr);
    assert_eq!(cached.as_raw(), &(1..=12).collect::<Vec<_>>());
    let mut stale = RgbImage::new(4, 1);
    assert!(pipeline::read_rgb(&valid, None, &mut stale).is_err());
    assert_eq!(stale, RgbImage::new(4, 1));
    let wrong = Size {
        width: 3,
        height: 2,
        scale: 1.,
    };
    assert!(pipeline::rgb(&valid, Some(wrong)).is_err());
    for flags in [gst::BufferFlags::CORRUPTED, gst::BufferFlags::DECODE_ONLY] {
        let mut previous = RgbImage::new(2, 2);
        assert!(pipeline::read_rgb(&sample(flags), None, &mut previous).is_err());
        assert_eq!(previous, RgbImage::new(2, 2));
    }
}

#[cfg(feature = "h264")]
#[test]
#[ignore = "requires x264enc, h264parse and an H.264 decoder"]
fn real_media_x264_retunes_and_resyncs_in_place() {
    use gst::prelude::*;
    let mut encoder = GstEncoder::new(&[Codec::H264]).unwrap();
    let image = RgbImage::from_pixel(160, 96, image::Rgb([180, 64, 32]));
    let mut req = request(Codec::H264, true);
    assert!(encoder.encode(req, &image).unwrap().key);
    let graph = encoder.graph().clone();
    req.keyframe = false;
    req.quality.bitrate_bps = 900_000;
    let next = encoder.encode(req, &image).unwrap();
    assert_eq!(encoder.graph(), &graph);
    assert!(!next.key);
    assert_eq!(
        graph.by_name("x264").unwrap().property::<u32>("bitrate"),
        900
    );
    req.keyframe = true;
    let key = encoder.encode(req, &image).unwrap();
    assert!(key.key);
    assert_eq!(encoder.graph(), &graph);
    // A brand new decoder has no SPS/PPS or reference pictures from the old chain.
    let mut viewer = GstViewer::new(&[Codec::H264], DecodePolicy::Software, |_| Ok(())).unwrap();
    let config = VideoConfig {
        config_id: 1,
        first_seq: 1,
        size: Some(key.size),
        codec: req.codec.into(),
        ..Default::default()
    };
    assert!(matches!(
        viewer
            .present(
                &config,
                VideoFrame {
                    config_id: 1,
                    seq: 1,
                    key: true,
                    data: key.data,
                    ..Default::default()
                }
            )
            .unwrap(),
        Presentation::Presented(_)
    ));
    req.keyframe = false;
    req.quality.fps = 30;
    assert!(encoder.encode(req, &image).unwrap().key);
    assert_ne!(encoder.graph(), &graph);
}

#[test]
fn aligned_owned_rgb_reuses_pixels_but_never_sends_extra_storage() {
    use super::encoder::rgb_input;
    use std::borrow::Cow;
    gst::init().unwrap();
    let image = RgbImage::from_raw(4, 2, (0..48).collect()).unwrap();
    let pixels = image.as_raw().as_ptr();
    let input = rgb_input(Cow::Owned(image));
    let data = input.map_readable().unwrap();
    assert_eq!(data.as_ptr(), pixels);
    assert_eq!(data.as_slice(), (0..24).collect::<Vec<_>>());
    let padded = RgbImage::from_raw(2, 2, (1..=24).collect()).unwrap();
    let borrowed = rgb_input(Cow::Borrowed(&padded));
    let owned = rgb_input(Cow::Owned(padded));
    for buffer in [borrowed, owned] {
        assert_eq!(
            buffer.map_readable().unwrap().as_slice(),
            &[1, 2, 3, 4, 5, 6, 0, 0, 7, 8, 9, 10, 11, 12, 0, 0]
        );
    }
}

#[test]
fn encoder_reports_only_successful_output() {
    let mut enc = GstEncoder::new(&[Codec::Jpeg]).unwrap();
    assert_eq!(enc.active_encoder(), None);
    let req = request(Codec::Jpeg, true);
    enc.encode_owned(req, RgbImage::new(64, 32)).unwrap();
    let info = enc.active_encoder().unwrap();
    assert_eq!(info.name, "jpeg");
    assert!(!info.hardware);
    enc.reset();
    assert_eq!(enc.active_encoder(), None);
    enc.encode_owned(req, RgbImage::new(64, 32)).unwrap();
    assert!(enc.encode(req, &RgbImage::default()).is_err());
    assert_eq!(enc.active_encoder(), None);
}

#[cfg(feature = "hwencode")]
#[test]
fn hardware_only_encoder_excludes_software_and_unsupported_formats() {
    for codec in [Codec::Jpeg, Codec::Vp9, Codec::Av1, Codec::Unspecified] {
        let error = GstEncoder::with_policy(&[codec], EncodePolicy::HardwareOnly).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }
    let enc = GstEncoder::with_policy(&[Codec::Jpeg], EncodePolicy::PreferHardware).unwrap();
    assert_eq!(enc.encoders(), &[Codec::Jpeg]);
    assert_eq!(enc.active_encoder(), None);
}

// An independent, fresh software viewer at resync catches missing headers or
// references to an older graph. Only synthetic pictures, never a desktop.
#[cfg(all(feature = "hwencode", any(feature = "h264", feature = "h265")))]
fn probe_encoder(codec: Codec, policy: EncodePolicy) {
    let mut encoder = GstEncoder::with_policy(&[codec], policy).unwrap();
    let mut req = request(codec, true);
    req.quality.fps = 30;
    req.quality.bitrate_bps = 4_000_000;
    let red = |seq: u64| if seq.is_multiple_of(2) { 180u8 } else { 60u8 };
    let mut last = None;
    for start in [1, 7] {
        let mut expected = start;
        let mut viewer = GstViewer::new(&[codec], DecodePolicy::Software, |image| {
            assert_eq!(image.dimensions(), (1280, 720));
            assert!(
                image.get_pixel(100, 100)[0].abs_diff(red(expected)) < 25,
                "wrong picture at {expected}"
            );
            expected += 1;
            Ok(())
        })
        .unwrap();
        for seq in start..start + 6 {
            req.keyframe = seq == start;
            if seq == 4 {
                req.quality.bitrate_bps = 2_000_000;
            }
            let image = RgbImage::from_pixel(1280, 720, image::Rgb([red(seq), 90, 40]));
            let frame = encoder.encode_owned(req, image).unwrap();
            let info = encoder.active_encoder().unwrap();
            if policy == EncodePolicy::HardwareOnly {
                assert!(info.hardware);
            }
            if req.keyframe || last != Some(info) {
                assert!(frame.key && encoder::independent(codec, &frame.data));
                eprintln!("{codec:?} {policy:?} frame={seq} {info:?}");
                last = Some(info);
            }
            let config = VideoConfig {
                codec: codec.into(),
                config_id: 1,
                first_seq: start,
                size: Some(frame.size),
                ..Default::default()
            };
            let video = VideoFrame {
                seq,
                config_id: 1,
                key: frame.key,
                data: frame.data,
                ..Default::default()
            };
            assert!(matches!(
                viewer.present(&config, video).unwrap(),
                Presentation::Presented(_)
            ));
        }
        drop(viewer);
        assert_eq!(expected, start + 6);
    }
}

#[cfg(all(feature = "hwencode", any(feature = "h264", feature = "h265")))]
#[test]
#[ignore = "requires software encoders, parsers and decoders for enabled H.26x formats"]
fn real_media_encoder_probe_software_control() {
    for codec in [Codec::H264, Codec::H265] {
        if enabled(codec) {
            probe_encoder(codec, EncodePolicy::Software);
        }
    }
}

#[cfg(all(feature = "hwencode", feature = "h264"))]
#[test]
#[ignore = "target machine only: requires a real hardware H.264 encoder and software decoder"]
fn hardware_encode_h264_on_device() {
    probe_encoder(Codec::H264, EncodePolicy::HardwareOnly);
}

#[cfg(all(feature = "hwencode", feature = "h265"))]
#[test]
#[ignore = "target machine only: requires a real hardware H.265 encoder and software decoder"]
fn hardware_encode_h265_on_device() {
    probe_encoder(Codec::H265, EncodePolicy::HardwareOnly);
}
