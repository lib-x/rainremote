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
#[cfg(all(feature = "desktop", target_os = "linux"))]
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
    let sync = |h: &mut dyn Endpoint, c: &mut dyn Endpoint| {
        for _ in 0..4 {
            while let Some(b) = h.next_chunk() {
                c.receive(&b).unwrap();
            }
            while let Some(b) = c.next_chunk() {
                h.receive(&b).unwrap();
            }
        }
    };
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
