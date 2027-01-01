#![cfg(all(feature = "wayland", target_os = "linux"))]
use rainremote::{
    Access, HostPlatform, Peer,
    desktop::NativeDesktop,
    proto::{Codec, OpenSession},
};

#[test]
fn portal_is_lazy_and_rejects_before_os_access() {
    let mut desktop = NativeDesktop::portal(|| false);
    let peer = Peer::new("local", Access::Control).unwrap();
    assert!(desktop.input().is_none());
    let req = OpenSession {
        decoders: vec![Codec::Jpeg.into()],
        ..Default::default()
    };
    assert_eq!(
        desktop.open(&peer, &req).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    desktop.close().unwrap();
    let mut window = NativeDesktop::portal_window(|| true);
    assert_eq!(
        window.open(&peer, &req).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(!window.portal_ready());
    assert!(window.input().is_none());
    let mut desktop = NativeDesktop::portal(|| true);
    let incompatible = OpenSession {
        decoders: vec![Codec::H264.into()],
        ..Default::default()
    };
    assert_eq!(
        desktop.open(&peer, &incompatible).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(!desktop.portal_ready());
}

#[test]
#[ignore = "use only with an isolated, portal-free test bus"]
fn missing_portal_fails_closed_without_x11_fallback() {
    use rainremote::Opening;
    use std::time::{Duration, Instant};
    assert_eq!(std::env::var("RAINREMOTE_ISOLATED_BUS").as_deref(), Ok("1"));
    assert_eq!(
        std::env::var("DBUS_SESSION_BUS_ADDRESS").as_deref(),
        Ok("unix:path=/dev/null/rainremote-test-bus")
    );
    for read_only in [true, false] {
        let mut desktop = NativeDesktop::portal(|| true);
        let peer = Peer::new("isolated", Access::Control).unwrap();
        let req = OpenSession {
            read_only,
            decoders: vec![Codec::Jpeg.into()],
            ..Default::default()
        };
        let Opening::Pending(state) = desktop.open(&peer, &req).unwrap() else {
            panic!("unexpected desktop")
        };
        assert!(state.requires_consent && state.initializing);
        assert!(desktop.input().is_none());
        let deadline = Instant::now() + Duration::from_secs(5);
        while !desktop.portal_ready() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(desktop.open(&peer, &req).is_err());
        assert!(desktop.input().is_none());
        desktop.close().unwrap();
        assert!(!desktop.portal_ready());
    }
}

#[cfg(feature = "h264")]
#[test]
#[ignore = "requires scripts/portal-fixture.py: private D-Bus and synthetic PipeWire source"]
fn private_portal_roundtrip() {
    use rainremote::{
        Client, ConsentDecision, Endpoint, Error, Host,
        desktop::{DecodePolicy, GstEncoder, GstViewer, IdlePolicy},
        proto::{Key, KeyframeRequest, PointerMove},
    };
    use std::{
        env, fs,
        path::PathBuf,
        thread,
        time::{Duration, Instant},
    };

    fn pump(host: &mut dyn Endpoint, client: &mut dyn Endpoint) {
        for _ in 0..5 {
            while let Some(chunk) = host.next_chunk() {
                client.receive(&chunk).unwrap();
            }
            while let Some(chunk) = client.next_chunk() {
                host.receive(&chunk).unwrap();
            }
        }
    }
    fn wait_for(test: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !test() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
    }

    let root = PathBuf::from(env::var_os("RAINREMOTE_PORTAL_FIXTURE").unwrap());
    assert!(root.is_absolute() && root.join("bus.conf").is_file());
    assert_eq!(
        env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(),
        format!("unix:path={}/bus", root.display())
    );
    assert_eq!(
        PathBuf::from(env::var_os("PIPEWIRE_RUNTIME_DIR").unwrap()),
        root
    );
    assert!(env::var_os("DISPLAY").is_none() && env::var_os("WAYLAND_DISPLAY").is_none());

    let host = Host::new();
    for (read_only, window) in [(true, false), (false, false), (true, true)] {
        let order = [Codec::H264];
        let encoder = GstEncoder::new(&order).unwrap();
        let live = || true;
        let desktop = if window {
            NativeDesktop::portal_window_with_encoder(live, encoder)
        } else {
            NativeDesktop::portal_with_encoder(live, encoder)
        }
        .with_idle_policy(IdlePolicy::SkipUnchanged);
        let mut session = host.accept(Peer::new("fixture", Access::Control).unwrap(), desktop);
        let mut shown = 0;
        let viewer = GstViewer::new(&order, DecodePolicy::Software, |rgb| {
            assert_eq!(rgb.dimensions(), (640, 480));
            assert!(rgb.get_pixel(120, 120)[2] > 200);
            shown += 1;
            Ok(())
        })
        .unwrap();
        let request = OpenSession {
            decoders: viewer.decoders(),
            read_only,
            ..Default::default()
        };
        let mut client = Client::new(viewer, request).unwrap();
        pump(&mut session, &mut client);
        let id = session.pending_consent().unwrap().id.clone();
        session.respond(&id, ConsentDecision::Allow).unwrap();
        assert!(session.platform_pending());
        wait_for(|| session.platform().portal_ready());
        session.resume().unwrap();
        pump(&mut session, &mut client);
        assert_eq!(client.ready().unwrap().read_only, read_only);
        assert!(client.ready().unwrap().cursor_embedded);
        assert_eq!(session.platform_mut().input().is_none(), read_only);
        assert!(session.capture(0).unwrap());
        pump(&mut session, &mut client);
        session.advance(Duration::from_millis(100)).unwrap();
        client.advance(Duration::from_millis(100)).unwrap();
        assert!(!session.capture(0).unwrap());
        client.send(KeyframeRequest::default()).unwrap();
        pump(&mut session, &mut client);
        assert!(session.capture(0).unwrap());
        pump(&mut session, &mut client);
        if !read_only {
            let desktop_epoch = client.ready().unwrap().desktop_epoch;
            client
                .send(PointerMove {
                    x: 1.,
                    y: 1.,
                    desktop_epoch,
                    stream_id: 0,
                })
                .unwrap();
            for pressed in [true, false] {
                client
                    .send(Key {
                        evdev_code: 30,
                        pressed,
                        desktop_epoch,
                    })
                    .unwrap();
            }
            pump(&mut session, &mut client);
        }
        // Have the simulated OS revoke the grant while the video source is still live.
        fs::write(root.join("revoke"), []).unwrap();
        wait_for(|| !session.platform().authorized());
        assert!(matches!(session.capture(0), Err(Error::Denied)));
        drop(client);
        assert_eq!(shown, 2);
        assert!(!host.fenced());
    }

    // A monitor, missing type, or multiple sources must fail before opening PipeWire.
    for _ in 0..3 {
        let mut desktop = NativeDesktop::portal_window(|| true);
        let peer = Peer::new("fixture", Access::Control).unwrap();
        let req = OpenSession {
            read_only: true,
            decoders: vec![Codec::Jpeg.into()],
            ..Default::default()
        };
        assert!(matches!(
            desktop.open(&peer, &req).unwrap(),
            rainremote::Opening::Pending(_)
        ));
        wait_for(|| desktop.portal_ready());
        assert_eq!(
            desktop.open(&peer, &req).unwrap_err().kind(),
            std::io::ErrorKind::InvalidData
        );
        desktop.close().unwrap();
    }
}
