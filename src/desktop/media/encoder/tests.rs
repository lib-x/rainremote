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
