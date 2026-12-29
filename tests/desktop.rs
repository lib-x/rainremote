#![cfg(feature = "jpeg")]
use rainremote::{
    desktop::JpegViewer,
    proto::{self as p, Codec},
    *,
};
#[test]
fn jpeg_is_validated_before_presentation() {
    let mut images = Vec::new();
    let mut viewer = JpegViewer::new(|image| {
        images.push(image);
        Ok(())
    });
    let mut data = Vec::new();
    image::codecs::jpeg::JpegEncoder::new(&mut data)
        .encode_image(&image::RgbImage::new(32, 24))
        .unwrap();
    let mut config = p::VideoConfig {
        codec: Codec::Jpeg.into(),
        size: Some(p::Size {
            width: 31,
            height: 24,
            scale: 1.,
        }),
        ..Default::default()
    };
    let frame = p::VideoFrame {
        key: true,
        data,
        ..Default::default()
    };
    assert!(viewer.present(&config, frame.clone()).is_err());
    config.size.as_mut().unwrap().width = 32;
    viewer.present(&config, frame).unwrap();
    assert_eq!(images.len(), 1);
}
#[cfg(all(feature = "x11", target_os = "linux"))]
#[test]
#[ignore = "requires a disposable Xvfb server; never target a real desktop"]
fn x11_roundtrip() {
    use x11rb::{connection::Connection, protocol::xproto::ConnectionExt};
    assert_eq!(std::env::var("RAINREMOTE_XVFB").as_deref(), Ok("1"));
    let (conn, index) = x11rb::connect(None).unwrap();
    let root = conn.setup().roots[index].root;
    let mut images = Vec::new();
    let mut h = Host::new().accept(
        Peer::new("xvfb", Access::Control).unwrap(),
        desktop::NativeDesktop::new(|| true),
    );
    let mut c = Client::new(
        JpegViewer::new(|image| {
            images.push(image);
            Ok(())
        }),
        p::OpenSession {
            decoders: vec![Codec::Jpeg.into()],
            ..Default::default()
        },
    )
    .unwrap();
    sync(&mut h, &mut c);
    let id = h.pending_consent().unwrap().id.clone();
    h.respond(&id, ConsentDecision::Allow).unwrap();
    sync(&mut h, &mut c);
    let desktop_epoch = c.ready().unwrap().desktop_epoch;
    c.send(p::PointerMove {
        x: 1.,
        y: 0.,
        desktop_epoch,
        stream_id: 0,
    })
    .unwrap();
    c.send(p::Key {
        evdev_code: 30,
        pressed: true,
        desktop_epoch,
    })
    .unwrap();
    sync(&mut h, &mut c);
    let position = conn.query_pointer(root).unwrap().reply().unwrap();
    assert_eq!((position.root_x, position.root_y), (639, 0));
    let down = || conn.query_keymap().unwrap().reply().unwrap().keys[38 / 8] & (1 << (38 % 8)) != 0;
    assert!(down());
    assert!(h.capture(0).unwrap());
    sync(&mut h, &mut c);
    h.eof().unwrap();
    assert!(!down());
    drop(c);
    assert_eq!(images[0].dimensions(), (640, 480));
}

#[cfg(all(feature = "x11", target_os = "linux"))]
fn sync(h: &mut dyn Endpoint, c: &mut dyn Endpoint) {
    for _ in 0..4 {
        while let Some(b) = h.next_chunk() {
            c.receive(&b).unwrap();
        }
        while let Some(b) = c.next_chunk() {
            h.receive(&b).unwrap();
        }
    }
}

#[cfg(all(feature = "h264", feature = "x11", target_os = "linux"))]
#[test]
#[ignore = "requires a disposable Xvfb and H.264 plugins"]
fn native_codec_switch_preserves_negotiated_scope() {
    use desktop::{DecodePolicy, GstEncoder, GstViewer, NativeDesktop};
    use std::time::Duration;
    assert_eq!(std::env::var("RAINREMOTE_XVFB").as_deref(), Ok("1"));
    let order = [Codec::H264, Codec::Jpeg];
    let mut seen = Vec::new();
    let viewer = GstViewer::new(&order, DecodePolicy::Software, |rgb| {
        seen.push(rgb.dimensions());
        Ok(())
    })
    .unwrap();
    let req = p::OpenSession {
        decoders: viewer.decoders(),
        read_only: true,
        ..Default::default()
    };
    let mut h = Host::new().accept(
        Peer::new("xvfb", Access::View).unwrap(),
        NativeDesktop::new_with_encoder(|| true, GstEncoder::new(&order).unwrap())
            .with_idle_policy(desktop::IdlePolicy::SkipUnchanged),
    );
    let mut c = Client::new(viewer, req).unwrap();
    sync(&mut h, &mut c);
    let id = h.pending_consent().unwrap().id.clone();
    h.respond(&id, ConsentDecision::Allow).unwrap();
    sync(&mut h, &mut c);
    assert!(h.platform_mut().input().is_none());
    assert!(h.capture(0).unwrap());
    sync(&mut h, &mut c);
    assert_ne!(c.platform().active_decoder().unwrap().name, "jpeg");
    assert_eq!(
        h.platform().encoder().active_encoder().unwrap().name,
        "x264enc"
    );
    for codec in [Codec::Jpeg, Codec::H264] {
        c.send(p::VideoPreference {
            decoders: vec![codec.into()],
            max_size: Some(p::Size {
                width: 320,
                height: 240,
                scale: 1.,
            }),
            ..Default::default()
        })
        .unwrap();
        sync(&mut h, &mut c);
        h.advance(Duration::from_millis(500)).unwrap();
        c.advance(Duration::from_millis(500)).unwrap();
        assert!(h.capture(0).unwrap());
        sync(&mut h, &mut c);
        assert_eq!(
            c.platform().active_decoder().unwrap().name == "jpeg",
            codec == Codec::Jpeg
        );
        assert_eq!(
            h.platform().encoder().active_encoder().unwrap().name == "jpeg",
            codec == Codec::Jpeg
        );
        assert!(c.ready().unwrap().read_only);
    }
    h.eof().unwrap();
    assert!(h.platform().encoder().active_encoder().is_none());
    drop(c);
    assert_eq!(seen, [(640, 480), (320, 240), (320, 240)]);
}

#[cfg(all(feature = "x11", target_os = "linux"))]
#[test]
#[ignore = "requires a disposable Xvfb server; never target a real desktop"]
fn native_idle_policy_suppresses_duplicates_but_allows_one_jpeg_refresh() {
    use desktop::{IdlePolicy, NativeDesktop};
    use std::time::Duration;
    assert_eq!(std::env::var("RAINREMOTE_XVFB").as_deref(), Ok("1"));
    for policy in [IdlePolicy::SkipUnchanged, IdlePolicy::RefreshJpeg] {
        let mut h = Host::new().accept(
            Peer::new("xvfb", Access::View).unwrap(),
            NativeDesktop::new(|| true).with_idle_policy(policy),
        );
        let mut c = Client::new(
            JpegViewer::new(|_| Ok(())),
            p::OpenSession {
                read_only: true,
                decoders: vec![Codec::Jpeg.into()],
                ..Default::default()
            },
        )
        .unwrap();
        sync(&mut h, &mut c);
        let id = h.pending_consent().unwrap().id.clone();
        h.respond(&id, ConsentDecision::Allow).unwrap();
        sync(&mut h, &mut c);
        assert!(h.capture(0).unwrap());
        sync(&mut h, &mut c);
        for elapsed in [100, 260, 500] {
            h.advance(Duration::from_millis(elapsed)).unwrap();
            c.advance(Duration::from_millis(elapsed)).unwrap();
            assert_eq!(
                h.capture(0).unwrap(),
                elapsed == 260 && policy == IdlePolicy::RefreshJpeg
            );
            sync(&mut h, &mut c);
        }
        c.send(p::KeyframeRequest::default()).unwrap();
        sync(&mut h, &mut c);
        assert!(h.capture(0).unwrap());
        sync(&mut h, &mut c);
        assert_eq!(
            h.stream_stats(0).unwrap().refreshes,
            u64::from(policy == IdlePolicy::RefreshJpeg)
        );
        h.eof().unwrap();
    }
}
