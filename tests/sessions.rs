use rainremote::{
    proto::{self as p, Capability as Cap, Code, Codec},
    *,
};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const MS: Duration = Duration::from_millis(1);
fn size() -> p::Size {
    p::Size {
        width: 1280,
        height: 720,
        scale: 1.,
    }
}
fn request() -> p::OpenSession {
    p::OpenSession {
        decoders: vec![Codec::H264.into(), Codec::Jpeg.into()],
        ..Default::default()
    }
}
fn peer() -> Peer {
    Peer::new("verified", Access::Control)
        .unwrap()
        .with_capabilities(u64::MAX)
}
fn packet(p: impl Into<Packet>) -> Vec<u8> {
    let p = p.into();
    let payload = p.encode();
    let mut buf = vec![p.tag()];
    buf.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    buf.extend(payload);
    buf
}
fn transfer(from: &mut dyn Endpoint, to: &mut dyn Endpoint) -> Result<usize, Error> {
    let mut count = 0;
    while let Some(chunk) = from.next_chunk() {
        for buf in chunk.chunks(7) {
            to.receive(buf)?;
        }
        count += 1;
    }
    Ok(count)
}
fn pump(a: &mut dyn Endpoint, b: &mut dyn Endpoint) {
    for _ in 0..12 {
        if transfer(a, b).unwrap() + transfer(b, a).unwrap() == 0 {
            return;
        }
    }
    panic!("protocol failed to quiesce")
}
#[derive(Default)]
struct Desktop {
    still: bool,
    refresh_quality: Option<u8>,
    opened: usize,
    closed: usize,
    released: usize,
    failed: bool,
    blocked: bool,
    pending: bool,
    view_only: bool,
    closing: Option<Box<dyn FnOnce() + Send>>,
    frames: Vec<CaptureRequest>,
    inputs: Vec<Packet>,
    events: Vec<Packet>,
    bytes: usize,
}
impl Capture for Desktop {
    fn capture(&mut self, r: CaptureRequest) -> io::Result<Option<Frame>> {
        self.frames.push(r);
        if self.still && !r.keyframe {
            return Ok(None);
        }
        Ok(Some(Frame {
            size: r.max_size.unwrap_or_else(size),
            key: r.keyframe || r.codec == Codec::Jpeg,
            data: vec![0; self.bytes.max(1)],
        }))
    }

    fn refresh_jpeg(&mut self, request: CaptureRequest) -> io::Result<Option<Frame>> {
        assert!(self.still);
        assert_eq!(request.codec, Codec::Jpeg);
        self.refresh_quality = Some(request.quality.jpeg_quality);
        Ok(Some(Frame {
            size: size(),
            key: true,
            data: vec![1; 128],
        }))
    }
}
impl Input for Desktop {
    fn apply(&mut self, p: &Packet) -> io::Result<()> {
        self.inputs.push(p.clone());
        Ok(())
    }
    fn release_all(&mut self) -> io::Result<()> {
        self.released += 1;
        if self.failed {
            Err(io::Error::other("held"))
        } else {
            Ok(())
        }
    }
}
impl HostPlatform for Desktop {
    fn capabilities(&self) -> u64 {
        u64::MAX
    }
    fn open(&mut self, _: &Peer, _: &p::OpenSession) -> io::Result<Opening> {
        self.opened += 1;
        if std::mem::take(&mut self.pending) {
            return Ok(Opening::Pending(p::SessionState {
                requires_consent: true,
                ..Default::default()
            }));
        }
        Ok(Opening::Ready(p::SessionReady {
            picture: Some(size()),
            read_only: self.view_only,
            encoders: request().decoders,
            ..Default::default()
        }))
    }
    fn authorized(&self) -> bool {
        !self.blocked
    }
    fn input(&mut self) -> Option<&mut dyn Input> {
        Some(self)
    }
    fn event(&mut self, p: Packet) -> io::Result<Option<Packet>> {
        self.events.push(p);
        Ok(None)
    }
    fn close(&mut self) -> io::Result<()> {
        if let Some(inspect) = self.closing.take() {
            inspect();
        }
        self.closed += 1;
        Ok(())
    }
}
#[derive(Default)]
struct Viewer {
    frames: Vec<(p::VideoConfig, p::VideoFrame)>,
    events: Vec<Packet>,
    outcome: Option<Presentation>,
    closed: bool,
    closing: Option<Box<dyn FnOnce() + Send>>,
}
impl ClientPlatform for Viewer {
    fn capabilities(&self) -> u64 {
        u64::MAX
    }
    fn present(&mut self, c: &p::VideoConfig, f: p::VideoFrame) -> io::Result<Presentation> {
        self.frames.push((*c, f));
        Ok(self.outcome.unwrap_or(Presentation::Presented(MS)))
    }
    fn event(&mut self, p: Packet) -> io::Result<()> {
        self.events.push(p);
        Ok(())
    }
    fn close(&mut self) {
        if let Some(inspect) = self.closing.take() {
            inspect();
        }
        self.closed = true;
    }
}
fn viewer() -> Client<Viewer> {
    Client::new(Viewer::default(), request()).unwrap()
}
fn direct() -> Host {
    Host::new().with_consent(ConsentMode::Unattended)
}
fn accept_file(h: &mut HostSession<Desktop>, c: &mut Client<Viewer>) {
    pump(c, h);
    let id = h.pending_file().unwrap().id.clone();
    h.respond_file(&id, FileDecision::Accept).unwrap();
    pump(h, c);
}
fn pair(host: &Host) -> (HostSession<Desktop>, Client<Viewer>) {
    let mut h = host.accept(peer(), Desktop::default());
    let mut c = viewer();
    pump(&mut c, &mut h);
    (h, c)
}
fn key(epoch: u64) -> p::Key {
    p::Key {
        evdev_code: 30,
        pressed: true,
        desktop_epoch: epoch,
    }
}
#[test]
fn pending_then_ready_and_exclusive_control() {
    let host = direct();
    let mut a = host.accept(
        peer(),
        Desktop {
            pending: true,
            ..Default::default()
        },
    );
    let mut b = viewer();
    pump(&mut b, &mut a);
    assert!(b.ready().is_none());
    assert!(matches!(a.capture(0), Err(Error::NotReady)));
    let (mut other, mut wait) = pair(&host);
    assert!(wait.busy());
    assert_eq!(other.platform().opened, 0);
    wait.retry(p::OpenSession {
        takeover: true,
        ..request()
    })
    .unwrap();
    pump(&mut wait, &mut other);
    assert!(wait.busy());
    a.resume().unwrap();
    pump(&mut a, &mut b);
    let epoch = b.ready().unwrap().desktop_epoch;
    assert!(b.send(key(epoch + 1)).is_err());
    a.receive(&packet(key(epoch + 1))).unwrap();
    b.send(key(epoch)).unwrap();
    pump(&mut b, &mut a);
    assert_eq!(a.platform().inputs.len(), 1);
    a.revoke().unwrap();
    pump(&mut a, &mut b);
    assert_eq!(b.closed(), Some(Code::Replaced));
    assert!(b.platform().closed);
    assert_eq!(a.platform().released, 1);
    assert_eq!(a.platform().closed, 1);
    wait.retry(request()).unwrap();
    pump(&mut wait, &mut other);
    assert!(wait.ready().unwrap().desktop_epoch > epoch);
    other.receive(&packet(key(epoch))).unwrap();
    assert!(other.platform().inputs.is_empty());
}
#[test]
fn failed_release_fences_all_clones() {
    let host = direct();
    let (mut s, _) = pair(&host);
    s.platform_mut().failed = true;
    assert!(matches!(s.close(), Err(Error::Cleanup)));
    assert!(host.fenced());
    s.close().unwrap();
    assert_eq!(s.platform().released, 1);
    let mut denied = host.clone().accept(peer(), Desktop::default());
    let mut c = viewer();
    transfer(&mut c, &mut denied).unwrap();
    transfer(&mut denied, &mut c).unwrap();
    assert!(matches!(transfer(&mut c, &mut denied), Err(Error::Cleanup)));
    assert_eq!(denied.platform().opened, 0);
}
#[test]
fn concurrent_acquisition_has_one_winner() {
    let host = direct();
    let start = Arc::new(std::sync::Barrier::new(8));
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let host = host.clone();
            let start = start.clone();
            std::thread::spawn(move || {
                start.wait();
                pair(&host).0
            })
        })
        .collect();
    let sessions: Vec<_> = workers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(sessions.iter().filter(|s| s.ready().is_some()).count(), 1);
    drop(sessions);
    assert!(pair(&host).0.ready().is_some());
}
#[test]
fn untrusted_input_is_checked_on_host() {
    let host = direct();
    let mut h = host.accept(Peer::new("view", Access::View).unwrap(), Desktop::default());
    let mut c = viewer();
    pump(&mut c, &mut h);
    let r = c.ready().unwrap();
    assert!(r.read_only);
    let k = key(r.desktop_epoch);
    assert!(matches!(c.send(k), Err(Error::Denied)));
    h.receive(&packet(k)).unwrap();
    pump(&mut h, &mut c);
    assert!(matches!(c.platform().events.last(),Some(Packet::Error(v)) if v.code()==Code::Denied));
    assert!(h.platform().inputs.is_empty());
    let (mut h, _) = pair(&host);
    let epoch = h.ready().unwrap().desktop_epoch;
    for bad in [
        packet(p::PointerMove {
            x: f64::NAN,
            desktop_epoch: epoch,
            ..Default::default()
        }),
        packet(p::Wheel {
            dy: f64::INFINITY,
            desktop_epoch: epoch,
            ..Default::default()
        }),
        packet(p::KeyChord {
            evdev_codes: vec![5, 5],
            desktop_epoch: epoch,
        }),
    ] {
        h.receive(&bad).unwrap();
    }
    assert!(h.platform().inputs.is_empty());
}
#[test]
fn permission_loss_purges_queued_video() {
    let (mut h, mut c) = pair(&direct());
    h.capture(0).unwrap();
    h.platform_mut().blocked = true;
    pump(&mut h, &mut c);
    assert_eq!(c.closed(), Some(Code::Denied));
    assert!(c.platform().frames.is_empty());
    assert_eq!(h.platform().released, 1);
}
#[test]
fn handshake_timeout_truncation_and_heartbeats() {
    let mut c = viewer();
    assert!(matches!(c.advance(MS * 5000), Err(Error::Timeout)));
    for bad in [
        &b"LRP1"[..],
        b"RRP1\x81\0\0\0\0",
        b"RRP1\x01\0\x10\0\x01",
        b"RRP1\x01\0\0\0\x01\x80",
    ] {
        let mut h = direct().accept(peer(), Desktop::default());
        assert!(h.receive(bad).is_err());
    }
    let (mut h, mut c) = pair(&direct());
    for _ in 0..30 {
        c.advance(MS * 1000).unwrap();
        h.advance(MS * 1000).unwrap();
        pump(&mut h, &mut c);
    }
    h.receive(&[0xf0, 0, 0, 0, 1, 42]).unwrap();
    assert!(h.eof().is_err());
    assert_eq!(h.platform().released, 1);
    let (mut h, _) = pair(&direct());
    assert!(matches!(h.advance(MS * 5000), Err(Error::Timeout)));
    assert_eq!(h.platform().released, 1);
}
#[test]
fn high_refresh_with_eighty_ms_rtt() {
    for fps in [60, 90, 120, 144, 165, 240, 360, 480] {
        let host = Host::with_limits(Limits::new(80_000_000, 480, 64))
            .unwrap()
            .with_consent(ConsentMode::Unattended);
        let mut h = host.accept(peer(), Desktop::default());
        let mut c = Client::new(
            Viewer::default(),
            p::OpenSession {
                max_fps: fps,
                max_bitrate_bps: 40_000_000,
                max_in_flight: 48,
                ..request()
            },
        )
        .unwrap();
        pump(&mut c, &mut h);
        assert_eq!(c.ready().unwrap().max_fps, fps);
        assert_eq!(h.quality().window, 48);
        let mut up = VecDeque::new();
        let mut down = VecDeque::new();
        for tick in 0..2000 {
            while matches!(up.front(),Some((at,_)) if *at<=tick) {
                let (_, b): (_, Vec<u8>) = up.pop_front().unwrap();
                h.receive(&b).unwrap();
            }
            while matches!(down.front(),Some((at,_)) if *at<=tick) {
                let (_, b): (_, Vec<u8>) = down.pop_front().unwrap();
                c.receive(&b).unwrap();
            }
            h.capture(0).unwrap();
            while let Some(b) = h.next_chunk() {
                down.push_back((tick + 40, b));
            }
            while let Some(b) = c.next_chunk() {
                up.push_back((tick + 40, b));
            }
            c.advance(MS).unwrap();
            h.advance(MS).unwrap();
        }
        assert_eq!(h.platform().frames.len(), fps as usize * 2, "{fps} Hz");
        assert!(c.platform().frames.len() >= fps as usize * 19 / 10);
        assert!(
            c.platform()
                .frames
                .windows(2)
                .all(|w| w[0].1.pts_us < w[1].1.pts_us)
        );
    }
}
#[test]
fn two_streams_share_byte_budget_without_starvation() {
    let (mut h, mut c) = pair(
        &Host::with_limits(Limits::new(800_000, 120, 8))
            .unwrap()
            .with_consent(ConsentMode::Unattended),
    );
    h.platform_mut().bytes = 10_000;
    let mut sent = [0; 2];
    for _ in 0..1000 {
        if let Some(id) = h.capture_next(2).unwrap() {
            sent[id as usize] += 1;
        }
        pump(&mut h, &mut c);
        h.advance(MS).unwrap();
        c.advance(MS).unwrap();
    }
    assert_eq!(sent, [5, 5]);
    assert_eq!(c.platform().frames.len(), 10);
}
#[test]
fn deferred_ack_and_decoder_recovery_unblock_full_window() {
    let (mut h, mut c) = pair(
        &Host::with_limits(Limits::new(8_000_000, 100, 2))
            .unwrap()
            .with_consent(ConsentMode::Unattended),
    );
    c.platform_mut().outcome = Some(Presentation::Deferred);
    for _ in 0..2 {
        assert!(h.capture(0).unwrap());
        pump(&mut h, &mut c);
        h.advance(10 * MS).unwrap();
    }
    assert!(!h.capture(0).unwrap());
    assert_eq!(h.platform().frames.len(), 2);
    assert!(!c.platform().frames[1].1.key);
    assert!(c.presented(0, 3, MS).is_err());
    c.presented(0, 2, MS).unwrap();
    assert!(c.presented(0, 1, MS).is_err());
    pump(&mut c, &mut h);
    c.platform_mut().outcome = Some(Presentation::NeedKeyframe);
    assert!(h.capture(0).unwrap());
    pump(&mut h, &mut c);
    c.platform_mut().outcome = None;
    h.advance(10 * MS).unwrap();
    assert!(h.capture(0).unwrap());
    pump(&mut h, &mut c);
    assert!(c.platform().frames.last().unwrap().1.key);
    let ack = p::FrameAck {
        seq: 4,
        ..Default::default()
    };
    h.receive(&packet(ack)).unwrap();
    assert!(h.receive(&packet(p::FrameAck { seq: 5, ..ack })).is_err());
}
#[test]
fn ack_cannot_retire_a_frame_still_in_outbox() {
    let (mut h, _) = pair(&direct());
    assert!(h.capture(0).unwrap());
    assert!(
        h.receive(&packet(p::FrameAck {
            seq: 1,
            ..Default::default()
        }))
        .is_err()
    );
}
#[test]
fn ack_silence_is_not_healthy_even_with_heartbeats() {
    let (mut h, mut c) = pair(&direct());
    c.platform_mut().outcome = Some(Presentation::Deferred);
    h.capture(0).unwrap();
    pump(&mut h, &mut c);
    for _ in 0..14 {
        c.advance(MS * 1000).unwrap();
        h.advance(MS * 1000).unwrap();
        pump(&mut c, &mut h);
    }
    assert!(matches!(h.advance(MS * 1000), Err(Error::Timeout)));
}
#[test]
fn fragmented_video_allows_control_and_ordered_reconfiguration() {
    let (mut h, mut c) = pair(&direct());
    h.platform_mut().bytes = 48_000;
    h.capture(0).unwrap();
    for _ in 0..2 {
        c.receive(&h.next_chunk().unwrap()).unwrap();
    }
    h.send(p::Error {
        code: Code::Unavailable.into(),
        ..Default::default()
    })
    .unwrap();
    let control = h.next_chunk().unwrap();
    assert_eq!(control[0], 9);
    c.receive(&control).unwrap();
    c.send(p::VideoPreference {
        decoders: vec![Codec::Jpeg.into()],
        max_fps: 10,
        max_size: Some(p::Size {
            width: 400,
            height: 300,
            scale: 1.,
        }),
        ..Default::default()
    })
    .unwrap();
    transfer(&mut c, &mut h).unwrap();
    h.advance(MS * 100).unwrap();
    h.capture(0).unwrap();
    pump(&mut h, &mut c);
    let frames = &c.platform().frames;
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0].0.codec(), Codec::H264);
    assert_eq!(frames[1].0.codec(), Codec::Jpeg);
    assert_eq!(frames[1].0.first_seq, 2);
    assert!(frames[1].1.key);
}
#[test]
fn video_preferences_preserve_the_chain_until_format_changes_or_resync() {
    let (mut h, mut c) = pair(&direct());
    assert!(h.capture(0).unwrap());
    pump(&mut h, &mut c);
    let smaller = Some(p::Size {
        width: 640,
        height: 360,
        scale: 1.,
    });
    for (window, max_size, resync, key) in [
        (4, None, false, false),
        (2, None, false, false),
        (2, smaller, false, true),
        (2, smaller, false, false),
        (2, smaller, true, true),
        (2, None, false, true),
    ] {
        if resync {
            c.send(p::KeyframeRequest::default()).unwrap();
        }
        c.send(p::VideoPreference {
            decoders: vec![Codec::H264.into()],
            max_in_flight: window,
            max_size,
            ..Default::default()
        })
        .unwrap();
        pump(&mut c, &mut h);
        assert_eq!(h.quality().window, window);
        h.advance(40 * MS).unwrap();
        assert!(h.capture(0).unwrap());
        pump(&mut h, &mut c);
        let (cfg, frame) = c.platform().frames.last().unwrap();
        assert_eq!(cfg.size, max_size.or(Some(size())));
        assert_eq!(frame.key, key, "seq {}", frame.seq);
    }
}

#[test]
fn feedback_requires_persistent_pressure_of_the_same_kind() {
    for network_last in [false, true] {
        let (mut h, mut c) = pair(&direct());
        let original = h.quality();
        for (report_id, network) in [(1, !network_last), (2, network_last), (3, network_last)] {
            c.send(p::NetworkFeedback {
                report_id,
                queue_us: Some(if network { 0 } else { 100_000 }),
                loss_per_mille: Some(if network { 30 } else { 0 }),
                ..Default::default()
            })
            .unwrap();
            pump(&mut c, &mut h);
            if report_id < 3 {
                assert_eq!(h.quality(), original);
            }
        }
        let reduced = h.quality();
        assert!(reduced.fps < original.fps);
        assert_eq!(reduced.bitrate_bps < original.bitrate_bps, network_last);
    }
}

#[test]
fn preserve_detail_trades_fps_for_scale_without_overriding_preferences() {
    for preserve in [false, true] {
        let mut host = Host::new().with_consent(ConsentMode::Unattended);
        if preserve {
            host = host.with_detail_policy(DetailPolicy::Preserve);
        }
        let (mut h, mut c) = pair(&host);
        let initial = h.quality();
        for report_id in 1..=2 {
            c.send(p::NetworkFeedback {
                report_id,
                goodput_bps: Some(1_000_000),
                ..Default::default()
            })
            .unwrap();
            pump(&mut c, &mut h);
        }
        let weak = h.quality();
        assert_eq!(weak.bitrate_bps, 800_000);
        assert!(weak.window < initial.window);
        assert_eq!(weak.scale_percent == initial.scale_percent, preserve);
        assert_eq!(weak.jpeg_quality == initial.jpeg_quality, preserve);
        assert_eq!(weak.fps, if preserve { 3 } else { 21 });
        assert!(h.capture(0).unwrap());
        assert_eq!(h.platform().frames.last().unwrap().quality, weak);
        pump(&mut h, &mut c);

        for report_id in 3..=6 {
            c.advance(MS * 1000).unwrap();
            h.advance(MS * 1000).unwrap();
            c.send(p::NetworkFeedback {
                report_id,
                loss_per_mille: Some(0),
                ..Default::default()
            })
            .unwrap();
            pump(&mut c, &mut h);
        }
        assert!(h.quality().fps > weak.fps);
        assert!(h.quality().bitrate_bps > weak.bitrate_bps);
        c.send(p::VideoPreference {
            strategy: p::Strategy::DataSaver.into(),
            max_bitrate_bps: 700_000,
            max_fps: 2,
            ..Default::default()
        })
        .unwrap();
        pump(&mut c, &mut h);
        let saver = h.quality();
        assert_eq!((saver.scale_percent, saver.jpeg_quality), (40, 32));
        assert_eq!((saver.bitrate_bps, saver.fps), (700_000, 2));
    }
}

#[test]
fn feedback_uses_baselines_persistence_and_monotone_ids() {
    let (mut h, mut c) = pair(
        &Host::with_limits(Limits::new(20_000_000, 240, 32))
            .unwrap()
            .with_consent(ConsentMode::Unattended),
    );
    let original = h.quality();
    for id in 1..=10 {
        c.send(p::NetworkFeedback {
            report_id: id,
            rtt_us: Some(250_000),
            loss_per_mille: Some(if id == 4 { 100 } else { 0 }),
            ..Default::default()
        })
        .unwrap();
        pump(&mut c, &mut h);
    }
    assert_eq!(h.quality(), original);
    for id in [11, 11, 8] {
        c.send(p::NetworkFeedback {
            report_id: id,
            goodput_bps: Some(1_000_000),
            ..Default::default()
        })
        .unwrap();
        pump(&mut c, &mut h);
    }
    assert_eq!(h.quality(), original);
    c.send(p::NetworkFeedback {
        report_id: 12,
        goodput_bps: Some(1_000_000),
        ..Default::default()
    })
    .unwrap();
    pump(&mut c, &mut h);
    let weak = h.quality();
    assert!(weak.bitrate_bps <= 1_000_000 && weak.fps < original.fps);
    for id in 13..18 {
        c.advance(MS * 1000).unwrap();
        h.advance(MS * 1000).unwrap();
        c.send(p::NetworkFeedback {
            report_id: id,
            loss_per_mille: Some(0),
            ..Default::default()
        })
        .unwrap();
        pump(&mut c, &mut h);
    }
    assert!(h.quality().bitrate_bps > weak.bitrate_bps);
}
#[test]
fn slow_presentation_reduces_fps_not_network_budget() {
    let (mut h, mut c) = pair(
        &Host::with_limits(Limits::new(20_000_000, 240, 32))
            .unwrap()
            .with_consent(ConsentMode::Unattended),
    );
    c.platform_mut().outcome = Some(Presentation::Presented(12 * MS));
    for _ in 0..2 {
        h.capture(0).unwrap();
        pump(&mut h, &mut c);
        h.advance(MS * 6).unwrap();
    }
    assert!(h.quality().fps < 240);
    assert_eq!(h.quality().bitrate_bps, 20_000_000);
}

#[test]
fn login_does_not_leak_in_hello_or_allow_downgrade() {
    let secret = "untrusted-login-material";
    let credentials = Credentials::token(secret).unwrap();
    assert!(!format!("{credentials:?}").contains(secret));
    let mut c = Client::with_login(Viewer::default(), request(), credentials).unwrap();
    assert_eq!(c.next_chunk().unwrap(), b"RRP1");
    let hello = c.next_chunk().unwrap();
    assert!(!hello.windows(secret.len()).any(|w| w == secret.as_bytes()));
    assert!(c.next_chunk().is_none());
    c.receive(b"RRP1").unwrap();
    assert!(matches!(
        c.receive(&packet(p::ServerHello {
            version: 1,
            ..Default::default()
        })),
        Err(Error::Denied)
    ));
    assert_eq!(c.next_chunk().unwrap()[0], 3);
    let mut h = direct().require_login(
        BearerToken::new(secret, peer()).unwrap(),
        Desktop::default(),
    );
    assert!(matches!(
        transfer(&mut viewer(), &mut h),
        Err(Error::Denied)
    ));
    assert_eq!(h.platform().opened, 0);
    let mut c = Client::with_login(
        Viewer::default(),
        request(),
        Credentials::password("", secret).unwrap(),
    )
    .unwrap();
    c.receive(b"RRP1").unwrap();
    assert!(matches!(
        c.receive(&packet(p::LoginContinue {
            method: p::LoginMethod::Bearer.into()
        })),
        Err(Error::Denied)
    ));
}
#[test]
fn bearer_failure_and_expiry_never_grant_control() {
    let secret = "test-token-for-transport";
    let auth = BearerToken::new(
        secret,
        Peer::new("readonly", Access::View)
            .unwrap()
            .valid_for(MS * 1500),
    )
    .unwrap();
    let host = direct();
    let mut h = host.require_login(auth.clone(), Desktop::default());
    let mut c = Client::with_login(
        Viewer::default(),
        request(),
        Credentials::token("wrong").unwrap(),
    )
    .unwrap();
    transfer(&mut c, &mut h).unwrap();
    transfer(&mut h, &mut c).unwrap();
    assert!(matches!(transfer(&mut c, &mut h), Err(Error::Denied)));
    assert_eq!(h.platform().opened, 0);
    transfer(&mut h, &mut c).unwrap();
    assert_eq!(c.closed(), Some(Code::Denied));
    let mut h = host.require_login(auth, Desktop::default());
    let mut c = Client::with_login(
        Viewer::default(),
        request(),
        Credentials::token(secret).unwrap(),
    )
    .unwrap();
    pump(&mut c, &mut h);
    assert!(h.ready().unwrap().read_only);
    assert_eq!(h.capabilities() & Cap::FilesDownload.mask(), 0);
    h.advance(MS * 1000).unwrap();
    c.advance(MS * 1000).unwrap();
    pump(&mut c, &mut h);
    assert!(matches!(h.advance(MS * 500), Err(Error::Denied)));
    assert_eq!(h.platform().closed, 1);
}
#[test]
fn fixed_password_validates_local_phc_not_peer_supplied_hash() {
    use argon2::{Argon2, PasswordHasher, password_hash::SaltString};
    let salt = SaltString::encode_b64(&[7u8; 16]).unwrap();
    let phc = Argon2::default()
        .hash_password(b"local fixture", &salt)
        .unwrap()
        .to_string();
    assert!(FixedPassword::from_phc("plaintext", peer()).is_err());
    let mut auth = FixedPassword::from_phc(phc, peer()).unwrap();
    assert!(
        auth.authenticate(&Credentials::password("", "not the secret").unwrap())
            .is_none()
    );
    let mut h = direct().require_login(auth, Desktop::default());
    let mut c = Client::with_login(
        Viewer::default(),
        request(),
        Credentials::password("", "local fixture").unwrap(),
    )
    .unwrap();
    pump(&mut c, &mut h);
    assert!(!c.ready().unwrap().read_only);
}
#[test]
fn custom_auth_revocation_blocks_queued_input() {
    struct Policy(Arc<AtomicBool>);
    impl Authenticator for Policy {
        fn supports(&self, m: p::LoginMethod) -> bool {
            m == p::LoginMethod::Bearer
        }
        fn authenticate(&mut self, c: &Credentials) -> Option<Peer> {
            (c.secret() == b"fixture").then(peer)
        }
        fn still_valid(&self, _: &Peer) -> bool {
            self.0.load(Ordering::Acquire)
        }
    }
    let flag = Arc::new(AtomicBool::new(true));
    let mut h = direct().require_login(Policy(flag.clone()), Desktop::default());
    let mut c = Client::with_login(
        Viewer::default(),
        request(),
        Credentials::token("fixture").unwrap(),
    )
    .unwrap();
    pump(&mut c, &mut h);
    c.send(key(c.ready().unwrap().desktop_epoch)).unwrap();
    flag.store(false, Ordering::Release);
    assert!(matches!(transfer(&mut c, &mut h), Err(Error::Denied)));
    assert!(h.platform().inputs.is_empty());
    assert_eq!(h.platform().released, 1);
}
#[test]
fn file_commit_requires_receipt_and_cancel_filters_inflight_data() {
    let (mut h, mut c) = pair(&direct());
    let start = p::FileStart {
        id: 1,
        total: 3,
        count: 1,
        to_clipboard: false,
    };
    c.send(start).unwrap();
    accept_file(&mut h, &mut c);
    c.send(p::FileEntry {
        id: 1,
        path: "name".into(),
        size: 3,
        ..Default::default()
    })
    .unwrap();
    assert!(
        c.send(p::FileEnd {
            id: 1,
            error: String::new()
        })
        .is_err()
    );
    c.send(p::FileData {
        id: 1,
        data: vec![1, 2],
    })
    .unwrap();
    c.send(p::FileData {
        id: 1,
        data: vec![3],
    })
    .unwrap();
    c.send(p::FileEnd {
        id: 1,
        error: String::new(),
    })
    .unwrap();
    assert!(matches!(
        c.send(p::FileStart { id: 2, ..start }),
        Err(Error::Backpressure)
    ));
    h.receive(&c.next_chunk().unwrap()).unwrap();
    assert!(
        h.send(p::FileResult {
            id: 1,
            error: String::new()
        })
        .is_err()
    );
    pump(&mut c, &mut h);
    assert!(c.send(p::FileStart { id: 2, ..start }).is_err());
    h.send(p::FileResult {
        id: 1,
        error: String::new(),
    })
    .unwrap();
    pump(&mut h, &mut c);
    assert!(c.send(start).is_err());
    c.send(p::FileStart { id: 2, ..start }).unwrap();
    accept_file(&mut h, &mut c);
    c.send(p::FileEntry {
        id: 2,
        path: "data".into(),
        size: 3,
        ..Default::default()
    })
    .unwrap();
    c.send(p::FileData {
        id: 2,
        data: vec![1, 2, 3],
    })
    .unwrap();
    let n = h.platform().events.len();
    h.send(p::FileResult {
        id: 2,
        error: "no space".into(),
    })
    .unwrap();
    pump(&mut h, &mut c);
    assert_eq!(n, h.platform().events.len());
    c.send(p::FileStart { id: 3, ..start }).unwrap();
    pump(&mut c, &mut h);
}
#[test]
fn clipboard_paste_ids_are_not_reusable() {
    let (mut h, mut c) = pair(&direct());
    let data = p::Clipboard {
        desktop_epoch: c.ready().unwrap().desktop_epoch,
        id: 88,
        paste: true,
        text: "example".into(),
        ..Default::default()
    };
    c.send(data.clone()).unwrap();
    pump(&mut c, &mut h);
    h.send(p::ClipboardResult {
        id: 88,
        error: String::new(),
    })
    .unwrap();
    pump(&mut h, &mut c);
    assert!(c.send(data.clone()).is_err());
    assert!(h.receive(&packet(data)).is_err());
    assert_eq!(h.platform().events.len(), 1);
}
#[test]
fn portable_paths_and_parents() {
    for name in [
        "", "/etc", "a//b", "a/../b", "CON.txt", "c:\\hi", "c:hi", "foo/aux", "a. ", "a.", "COM¹",
        "a\0b", "./f",
    ] {
        assert!(validate_path(name).is_err(), "{name}");
    }
    validate_path("docs/说明.md").unwrap();
    assert!(validate_path(&"x".repeat(256)).is_err());
    let (mut h, mut c) = pair(&direct());
    c.send(p::FileStart {
        id: 1,
        total: 0,
        count: 2,
        to_clipboard: false,
    })
    .unwrap();
    accept_file(&mut h, &mut c);
    let nested = p::FileEntry {
        id: 1,
        path: "a/b".into(),
        ..Default::default()
    };
    assert!(c.send(nested.clone()).is_err());
    c.send(p::FileEntry {
        id: 1,
        path: "a".into(),
        dir: true,
        ..Default::default()
    })
    .unwrap();
    c.send(nested).unwrap();
}
#[test]
fn optional_services_are_directional_and_negotiated() {
    let (mut h, mut c) = pair(&direct());
    assert_eq!(
        h.capabilities()
            & (Cap::Datagram.mask() | Cap::RemoteAuth.mask() | Cap::SecureAttention.mask()),
        0
    );
    assert!(
        h.send(p::CursorPosition {
            shape_id: 3,
            visible: true,
            ..Default::default()
        })
        .is_err()
    );
    assert!(
        h.send(p::ViewportResult {
            id: 5,
            actual: Some(size()),
            ..Default::default()
        })
        .is_err()
    );
    c.send(p::ViewportRequest {
        id: 5,
        size: Some(size()),
        restore: false,
    })
    .unwrap();
    pump(&mut c, &mut h);
    h.send(p::ViewportResult {
        id: 5,
        actual: Some(size()),
        ..Default::default()
    })
    .unwrap();
    pump(&mut h, &mut c);
    let audio = p::AudioPacket {
        pts_us: 1,
        opus: vec![1],
    };
    assert!(h.send(audio.clone()).is_err());
    c.send(p::AudioControl {
        enabled: true,
        microphone: true,
    })
    .unwrap();
    pump(&mut c, &mut h);
    for t in 1..=18 {
        h.send(p::AudioPacket {
            pts_us: t,
            ..audio.clone()
        })
        .unwrap();
    }
    pump(&mut h, &mut c);
    assert_eq!(
        c.platform()
            .events
            .iter()
            .filter(|p| matches!(p, Packet::AudioPacket(_)))
            .count(),
        16
    );
    assert!(c.send(audio).is_err());
}

#[test]
fn default_prompt_can_be_narrowed_without_reserving_control() {
    let host = Host::new();
    let (mut a, mut ca) = pair(&host);
    let (mut b, mut cb) = pair(&host);
    let ask = a.pending_consent().unwrap().clone();
    assert_eq!(ask.identity, "verified");
    assert_eq!(ask.access(), Access::Control);
    assert!(ask.capabilities() & Cap::FilesDownload.mask() != 0);
    assert_eq!(a.platform().opened, 0);
    assert!(matches!(a.resume(), Err(Error::NotReady)));
    assert!(matches!(a.capture(0), Err(Error::NotReady)));
    assert_eq!(
        ca.status(),
        ClientStatus::AwaitingApproval {
            remaining: MS * 30_000
        }
    );
    assert!(matches!(
        b.respond(&ask.id, ConsentDecision::Allow),
        Err(Error::StaleConsent)
    ));
    let id = b.pending_consent().unwrap().id.clone();
    b.respond(&id, ConsentDecision::Allow).unwrap();
    pump(&mut b, &mut cb);
    assert!(!cb.ready().unwrap().read_only);
    a.respond(&ask.id, ConsentDecision::ViewOnly).unwrap();
    pump(&mut a, &mut ca);
    assert!(ca.ready().unwrap().read_only);
    assert_eq!(ca.capabilities(), Cap::Adaptive.mask());
    assert!(matches!(
        ca.send(p::ClipboardRequest { id: 1 }),
        Err(Error::Unsupported)
    ));
    assert!(matches!(
        a.respond(&ask.id, ConsentDecision::Allow),
        Err(Error::StaleConsent)
    ));
    a.receive(&packet(key(a.ready().unwrap().desktop_epoch)))
        .unwrap();
    assert!(a.platform().inputs.is_empty());
}
#[test]
fn race_after_user_approval_requires_a_fresh_decision() {
    let host = Host::new();
    let (mut a, mut ca) = pair(&host);
    let (mut b, mut cb) = pair(&host);
    let first = a.pending_consent().unwrap().id.clone();
    let second = b.pending_consent().unwrap().id.clone();
    a.respond(&first, ConsentDecision::Allow).unwrap();
    b.respond(&second, ConsentDecision::Allow).unwrap();
    pump(&mut a, &mut ca);
    pump(&mut b, &mut cb);
    assert_eq!(cb.status(), ClientStatus::Busy);
    assert_eq!(b.platform().opened, 0);
    a.revoke().unwrap();
    cb.retry(request()).unwrap();
    pump(&mut cb, &mut b);
    assert!(matches!(
        b.respond(&second, ConsentDecision::Allow),
        Err(Error::StaleConsent)
    ));
    let fresh = b.pending_consent().unwrap().id.clone();
    b.respond(&fresh, ConsentDecision::Deny).unwrap();
    pump(&mut b, &mut cb);
    assert_eq!(cb.status(), ClientStatus::Closed(Code::ApprovalDenied));
    assert_eq!(b.platform().opened, 0);
}
#[test]
fn cancel_timeout_and_expiry_invalidate_prompts_without_opening_os() {
    let host = Host::new().with_consent(ConsentMode::Ask(MS * 2000));
    let (mut h, mut c) = pair(&host);
    let id = h.pending_consent().unwrap().id.clone();
    h.advance(MS * 1000).unwrap();
    c.advance(MS * 1000).unwrap();
    pump(&mut h, &mut c);
    assert_eq!(h.consent_remaining(), Some(MS * 1000));
    assert!(matches!(h.advance(MS * 1000), Err(Error::ApprovalTimeout)));
    pump(&mut h, &mut c);
    assert_eq!(c.status(), ClientStatus::Closed(Code::ApprovalTimeout));
    assert!(matches!(
        h.respond(&id, ConsentDecision::Allow),
        Err(Error::StaleConsent)
    ));
    assert_eq!(h.platform().opened, 0);
    let (mut h, mut c) = pair(&host);
    let id = h.pending_consent().unwrap().id.clone();
    c.close().unwrap();
    pump(&mut c, &mut h);
    assert!(matches!(
        h.respond(&id, ConsentDecision::Allow),
        Err(Error::StaleConsent)
    ));
    assert_eq!(h.platform().opened, 0);
    let mut h = host.accept(peer().valid_for(MS * 100), Desktop::default());
    pump(&mut viewer(), &mut h);
    assert!(matches!(h.advance(MS * 100), Err(Error::Denied)));
    assert!(h.pending_consent().is_none());
    assert_eq!(h.platform().opened, 0);
}
#[test]
fn policy_selects_unattended_only_for_authorized_scope() {
    let host =
        Host::new().with_consent(
            |r: &ConsentRequest| match (r.identity.as_str(), r.access()) {
                ("managed", Access::View) => ConsentMode::Unattended,
                ("managed", Access::Control) => ConsentMode::default(),
                _ => ConsentMode::Deny,
            },
        );
    let (unknown, c) = pair(&host);
    assert_eq!(unknown.platform().opened, 0);
    assert_eq!(c.closed(), Some(Code::ApprovalDenied));
    let mut h = host.accept(
        Peer::new("managed", Access::View).unwrap(),
        Desktop::default(),
    );
    let mut c = viewer();
    pump(&mut c, &mut h);
    assert!(c.ready().unwrap().read_only);
    let mut h = host.accept(
        Peer::new("managed", Access::Control)
            .unwrap()
            .with_capabilities(u64::MAX),
        Desktop {
            pending: true,
            ..Default::default()
        },
    );
    let mut c = Client::new(
        Viewer::default(),
        p::OpenSession {
            capabilities: Some(Cap::Audio.mask() | Cap::Stats.mask()),
            audio: true,
            ..request()
        },
    )
    .unwrap();
    pump(&mut c, &mut h);
    let r = h.pending_consent().unwrap().clone();
    assert_eq!(r.capabilities(), Cap::Audio.mask() | Cap::Stats.mask());
    h.respond(
        &r.id,
        ConsentDecision::Restrict {
            access: Access::Control,
            capabilities: Cap::Stats.mask() | Cap::FilesUpload.mask(),
        },
    )
    .unwrap();
    pump(&mut h, &mut c);
    assert!(matches!(c.status(), ClientStatus::Platform(_)));
    assert!(h.platform_pending());
    h.resume().unwrap();
    pump(&mut h, &mut c);
    assert_eq!(c.capabilities(), Cap::Stats.mask());
    assert_eq!(h.capabilities(), c.capabilities());
    assert!(matches!(c.status(), ClientStatus::Ready(_)));
}
#[test]
fn file_prompt_binds_session_and_rejects_data_before_acceptance() {
    let (mut h, mut c) = pair(&direct());
    let start = p::FileStart {
        id: 1,
        count: 1,
        ..Default::default()
    };
    let entry = p::FileEntry {
        id: 1,
        path: "public.txt".into(),
        ..Default::default()
    };
    c.send(start).unwrap();
    assert!(c.send(entry.clone()).is_err());
    pump(&mut c, &mut h);
    let id = h.pending_file().unwrap().id.clone();
    h.respond_file(&id, FileDecision::Decline).unwrap();
    pump(&mut h, &mut c);
    assert!(c.send(entry.clone()).is_err());
    let (mut h, mut c) = pair(&direct());
    c.send(start).unwrap();
    pump(&mut c, &mut h);
    assert!(matches!(
        h.respond_file(&id, FileDecision::Accept),
        Err(Error::StaleConsent)
    ));
    assert!(h.receive(&packet(entry)).is_err());
    assert_eq!(h.platform().events.len(), 1);
}
#[test]
fn premature_success_cannot_commit_queued_data() {
    let (mut h, mut c) = pair(&direct());
    c.send(p::FileStart {
        id: 1,
        count: 1,
        ..Default::default()
    })
    .unwrap();
    accept_file(&mut h, &mut c);
    c.send(p::FileEntry {
        id: 1,
        path: "empty".into(),
        ..Default::default()
    })
    .unwrap();
    c.send(p::FileEnd {
        id: 1,
        error: String::new(),
    })
    .unwrap();
    assert!(
        c.receive(&packet(p::FileResult {
            id: 1,
            error: String::new()
        }))
        .is_err()
    );
    assert!(
        !c.platform()
            .events
            .iter()
            .any(|p| matches!(p, Packet::FileResult(_)))
    );
}
#[test]
fn overflowing_control_queue_fails_closed_but_oversize_local_payload_does_not() {
    let (mut h, mut c) = pair(&direct());
    let k = key(c.ready().unwrap().desktop_epoch);
    assert!(matches!(
        c.send(p::Error {
            message: "X".repeat(70000),
            ..Default::default()
        }),
        Err(Error::TooLarge)
    ));
    for _ in 0..1024 {
        c.send(k).unwrap();
    }
    assert!(matches!(c.send(k), Err(Error::ControlFull)));
    pump(&mut c, &mut h);
    assert!(h.platform().inputs.is_empty());
    assert_eq!(h.platform().released, 1);
}
#[test]
fn input_cannot_be_pipelined_before_ready_or_instead_of_approval() {
    for host in [direct(), Host::new()] {
        let mut h = host.accept(peer(), Desktop::default());
        let mut c = viewer();
        transfer(&mut c, &mut h).unwrap();
        transfer(&mut h, &mut c).unwrap();
        let mut bytes = c.next_chunk().unwrap();
        bytes.extend(packet(key(1)));
        assert!(matches!(h.receive(&bytes), Err(Error::Protocol(_))));
        assert!(h.platform().inputs.is_empty());
    }
}
#[test]
fn clipboard_subscription_requires_local_opt_in_and_matches_request_ids() {
    let (mut h, mut c) = pair(&direct());
    let clip = p::Clipboard {
        id: 1,
        text: "fixture".into(),
        ..Default::default()
    };
    assert!(matches!(h.send(clip.clone()), Err(Error::Denied)));
    c.send(p::ClipboardRequest { id: 1 }).unwrap();
    pump(&mut c, &mut h);
    assert!(
        h.send(p::Clipboard {
            response_to: 2,
            ..clip.clone()
        })
        .is_err()
    );
    h.send(p::Clipboard {
        response_to: 1,
        ..clip.clone()
    })
    .unwrap();
    pump(&mut h, &mut c);
    c.send(p::ClipboardResult {
        id: 1,
        error: String::new(),
    })
    .unwrap();
    c.send(p::ClipboardMirror { enabled: true }).unwrap();
    pump(&mut c, &mut h);
    h.send(p::Clipboard { id: 2, ..clip }).unwrap();
    c.send(p::ClipboardMirror { enabled: false }).unwrap();
    pump(&mut h, &mut c);
    assert_eq!(
        c.platform()
            .events
            .iter()
            .filter(|e| matches!(e, Packet::Clipboard(_)))
            .count(),
        1
    );
    assert!(
        h.platform()
            .events
            .iter()
            .any(|e| matches!(e, Packet::ClipboardResult(v) if v.id==2 && !v.error.is_empty()))
    );
}
#[test]
fn bearer_login_still_requires_user_when_not_preapproved() {
    let secret = "fixture-token-over-secure-stream";
    let mut h = Host::new().require_login(
        BearerToken::new(secret, peer()).unwrap(),
        Desktop::default(),
    );
    let mut c = Client::with_login(
        Viewer::default(),
        request(),
        Credentials::token(secret).unwrap(),
    )
    .unwrap();
    pump(&mut c, &mut h);
    let prompt = h.pending_consent().unwrap().clone();
    assert_eq!(prompt.method, p::LoginMethod::Bearer);
    assert!(!format!("{prompt:?}").contains(secret));
    h.respond(&prompt.id, ConsentDecision::Deny).unwrap();
    pump(&mut h, &mut c);
    assert_eq!(c.closed(), Some(Code::ApprovalDenied));
    assert_eq!(h.platform().opened, 0);
}
#[test]
fn unknown_interleaved_fragments_never_reach_platform() {
    let mut h = Host::new().accept(peer(), Desktop::default());
    let bytes =
        b"RRP1\x81\0\0\0\x02\x08\x01\xff\0\0\0\x01\xff\x01\0\0\0\x02\x10\x01\x7f\0\0\0\x01\xff";
    for byte in bytes {
        h.receive(&[*byte]).unwrap();
    }
    assert_eq!(h.next_chunk().unwrap(), b"RRP1");
    assert_eq!(h.next_chunk().unwrap()[0], 2);
    assert!(h.next_chunk().is_none());
    h.eof().unwrap();
    assert_eq!(h.platform().opened, 0);
}

#[test]
fn platform_deadline_expires_despite_heartbeats_and_frees_controller() {
    let host = direct();
    let mut h = host.accept(
        peer(),
        Desktop {
            pending: true,
            ..Desktop::default()
        },
    );
    let mut c = viewer();
    pump(&mut c, &mut h);
    for _ in 1..120 {
        h.advance(Duration::from_secs(1)).unwrap();
        c.advance(Duration::from_secs(1)).unwrap();
        pump(&mut h, &mut c);
    }
    assert!(matches!(c.status(), ClientStatus::Platform(_)));
    assert!(matches!(
        h.advance(Duration::from_secs(1)),
        Err(Error::Timeout)
    ));
    pump(&mut h, &mut c);
    assert_eq!(c.closed(), Some(Code::Timeout));
    assert_eq!(h.platform().closed, 1);
    assert_eq!(h.platform().released, 0);
    assert!(matches!(h.resume(), Err(Error::NotReady)));
    assert!(pair(&host).1.ready().is_some());
}

#[cfg(not(target_family = "wasm"))]
#[test]
fn loopback_connection_drives_prompt_media_input_and_close() -> Result<(), Error> {
    use std::{
        net::{Ipv4Addr, TcpListener, TcpStream},
        time::Instant,
    };
    // One pre-bound pair of local sockets, a synthetic desktop and no secrets.
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let client = TcpStream::connect(listener.local_addr()?)?;
    let (server, source) = listener.accept()?;
    assert_eq!(source, client.local_addr()?);
    drop(listener);
    for socket in [&client, &server] {
        socket.set_nonblocking(true)?;
        socket.set_nodelay(true)?;
    }
    let host = Host::new();
    let mut h = Connection::new(
        host.accept(
            peer(),
            Desktop {
                bytes: 90_000,
                ..Desktop::default()
            },
        ),
        server,
    );
    let mut c = Connection::new(viewer(), client);
    let start = Instant::now();
    let mut last = start;
    let mut captured = false;
    let mut input_sent = false;
    loop {
        let now = Instant::now();
        assert!(
            now.duration_since(start) < Duration::from_secs(5),
            "stalled loopback"
        );
        let dt = now.duration_since(last);
        last = now;
        let client_done = c.step(dt)?;
        let host_done = h.step(dt)?;
        if client_done && host_done {
            break;
        }
        if matches!(c.endpoint().status(), ClientStatus::AwaitingApproval { .. })
            && let Some(r) = h.endpoint().pending_consent().cloned()
        {
            assert_eq!(h.endpoint().platform().opened, 0);
            h.endpoint().respond(&r.id, ConsentDecision::Allow)?;
        }
        if !captured && h.endpoint().ready().is_some() {
            captured = h.endpoint().capture(0)?;
        }
        if !input_sent && !c.endpoint().platform().frames.is_empty() {
            let epoch = c.endpoint().ready().ok_or(Error::NotReady)?.desktop_epoch;
            c.endpoint().send(key(epoch))?;
            input_sent = true;
        }
        if !h.endpoint().platform().inputs.is_empty() && c.endpoint().closed().is_none() {
            c.endpoint().close()?;
        }
        std::thread::sleep(MS);
    }
    assert_eq!(h.endpoint().closed(), Some(Code::Normal));
    assert_eq!(h.endpoint().platform().released, 1);
    assert_eq!(h.endpoint().platform().inputs.len(), 1);
    assert_eq!(c.endpoint().platform().frames[0].1.data.len(), 90_000);
    Ok(())
}

#[test]
fn local_revocation_cancels_platform_prompt_before_resume() {
    let host = direct();
    let mut h = host.accept(
        peer(),
        Desktop {
            pending: true,
            ..Default::default()
        },
    );
    let mut c = viewer();
    pump(&mut c, &mut h);
    assert!(h.platform_pending());
    h.platform_mut().blocked = true;
    assert!(matches!(
        h.advance(Duration::from_millis(1)),
        Err(Error::Denied)
    ));
    assert_eq!((h.platform().opened, h.platform().closed), (1, 1));
    assert!(matches!(h.resume(), Err(Error::NotReady)));
    assert!(pair(&host).1.ready().is_some());
}

fn outgoing(host: &Host, target: &str, read_only: bool) -> Result<Client<Viewer>, Error> {
    host.context().client(
        target,
        Viewer::default(),
        p::OpenSession {
            read_only,
            ..request()
        },
    )
}
fn incoming(host: &Host, source: &str) -> HostSession<Desktop> {
    host.accept(
        Peer::new(source, Access::Control).unwrap(),
        Desktop::default(),
    )
}

#[test]
fn desktop_context_blocks_reverse_and_third_hop_even_for_viewers() {
    let (a, b) = (direct(), direct());
    let mut ab = outgoing(&a, "verified-B", false).unwrap();
    let mut at_b = incoming(&b, "verified-A");
    assert_eq!(a.context().snapshot().controlling().next(), None);
    pump(&mut ab, &mut at_b);
    let on_a = a.clone().context().snapshot();
    let on_b = b.context().snapshot();
    assert_eq!(on_a.controlling().collect::<Vec<_>>(), ["verified-B"]);
    assert_eq!(on_a.controlled_by(), None);
    assert_eq!(on_b.controlled_by(), Some("verified-A"));
    assert_eq!(on_b.controlling().next(), None);
    assert_eq!(on_a.sessions[0].direction, Direction::Outgoing);
    assert_eq!(on_b.sessions[0].direction, Direction::Incoming);
    assert_eq!(Some(on_a.sessions[0].id), ab.session_id());
    assert_eq!(Some(on_b.sessions[0].id), at_b.session_id());
    assert_eq!(
        on_a.sessions[0].phase,
        DesktopPhase::Ready {
            desktop_epoch: ab.ready().unwrap().desktop_epoch
        }
    );
    assert!(!format!("{on_a:?} {on_b:?}").contains("verified-"));
    for target in ["verified-A", "unrelated-C"] {
        for read_only in [true, false] {
            assert!(matches!(
                outgoing(&b.clone(), target, read_only),
                Err(Error::DesktopBusy)
            ));
        }
    }
    for _ in 0..3 {
        ab.send(key(ab.ready().unwrap().desktop_epoch)).unwrap();
        pump(&mut ab, &mut at_b);
    }
    assert_eq!(at_b.platform().inputs.len(), 3);
    // Even an independent/legacy client attempting the reverse direction is refused on A.
    let mut at_a = incoming(&a, "verified-B");
    let mut legacy = viewer();
    pump(&mut legacy, &mut at_a);
    assert!(legacy.busy());
    legacy
        .retry(p::OpenSession {
            read_only: true,
            ..request()
        })
        .unwrap();
    pump(&mut legacy, &mut at_a);
    assert!(legacy.busy());
    assert_eq!(at_a.platform().opened, 0);
    assert!(at_a.platform().inputs.is_empty());
    at_b.revoke().unwrap();
    assert_eq!(at_b.platform().released, 1);
    pump(&mut at_b, &mut ab);
    assert!(a.context().snapshot().sessions.is_empty());
    assert!(b.context().snapshot().sessions.is_empty());
    assert_eq!(ab.session_id(), None);
    let mut ba = outgoing(&b, "verified-A", false).unwrap();
    let mut back = incoming(&a, "verified-B");
    pump(&mut ba, &mut back);
    assert_eq!(a.context().snapshot().controlled_by(), Some("verified-B"));
}

#[test]
fn desktop_context_simultaneous_dial_busy_retries_and_self_connect() {
    let (a, b) = (direct(), direct());
    let mut ab = outgoing(&a, "B", false).unwrap();
    let mut ba = outgoing(&b, "A", false).unwrap();
    let mut at_a = incoming(&a, "B");
    let mut at_b = incoming(&b, "A");
    // Both receive Open before either observes the other's Busy.
    for _ in 0..2 {
        transfer(&mut ab, &mut at_b).unwrap();
        transfer(&mut ba, &mut at_a).unwrap();
        transfer(&mut at_a, &mut ba).unwrap();
        transfer(&mut at_b, &mut ab).unwrap();
    }
    assert!(ab.busy() && ba.busy());
    assert_eq!(at_a.platform().opened + at_b.platform().opened, 0);
    assert_eq!(b.context().snapshot().sessions[0].phase, DesktopPhase::Busy);
    ab.retry(request()).unwrap();
    pump(&mut ab, &mut at_b);
    assert!(ab.ready().is_some());
    assert!(matches!(ba.retry(request()), Err(Error::DesktopBusy)));
    assert!(ba.busy() && ba.next_chunk().is_none());
    ab.close().unwrap();
    pump(&mut ab, &mut at_b);
    ba.retry(p::OpenSession {
        read_only: true,
        ..request()
    })
    .unwrap();
    pump(&mut ba, &mut at_a);
    assert!(ba.ready().unwrap().read_only);
    assert!(matches!(outgoing(&a, "B", true), Err(Error::DesktopBusy)));
    let mut self_view = outgoing(&b, "another-alias-of-B", true).unwrap();
    let mut self_host = incoming(&b, "B");
    pump(&mut self_view, &mut self_host);
    assert!(self_view.busy());
    assert_eq!(self_host.platform().opened, 0);
}

#[test]
fn desktop_context_approval_does_not_reserve_and_is_rechecked() {
    let a = Host::new();
    let (mut at_a, mut ba) = pair(&a);
    let consent = at_a.pending_consent().unwrap().id.clone();
    assert_eq!(
        a.context().snapshot().sessions[0].phase,
        DesktopPhase::AwaitingConsent
    );
    let outgoing = outgoing(&a, "C", true).unwrap();
    assert_eq!(a.context().snapshot().sessions.len(), 2);
    at_a.respond(&consent, ConsentDecision::Allow).unwrap();
    pump(&mut at_a, &mut ba);
    assert!(ba.busy());
    assert_eq!(at_a.platform().opened, 0);
    assert!(at_a.session_id().is_none());
    drop(outgoing);
    ba.retry(request()).unwrap();
    pump(&mut ba, &mut at_a);
    assert!(matches!(
        at_a.respond(&consent, ConsentDecision::Allow),
        Err(Error::StaleConsent)
    ));
    let fresh = at_a.pending_consent().unwrap().id.clone();
    at_a.respond(&fresh, ConsentDecision::Deny).unwrap();
    assert!(a.context().snapshot().sessions.is_empty());
}

#[test]
fn desktop_context_effective_scope_parallel_targets_and_viewers() {
    let (a, b, c, d) = (direct(), Host::new(), direct(), direct());
    let mut ab = outgoing(&a, "B", false).unwrap();
    let mut ac = outgoing(&a, "C", false).unwrap();
    let mut ad = outgoing(&a, "D", false).unwrap();
    let mut at_b = incoming(&b, "A");
    let mut at_c = incoming(&c, "A");
    let mut at_d = incoming(&d, "A");
    pump(&mut ab, &mut at_b);
    pump(&mut ac, &mut at_c);
    pump(&mut ad, &mut at_d);
    let grant = at_b.pending_consent().unwrap().id.clone();
    at_b.respond(&grant, ConsentDecision::ViewOnly).unwrap();
    pump(&mut at_b, &mut ab);
    let state = a.context().snapshot();
    assert_eq!(state.controlling().collect::<Vec<_>>(), ["C", "D"]);
    assert_eq!(state.sessions[0].access, Access::View);
    assert_eq!(b.context().snapshot().controlled_by(), None);
    assert!(matches!(outgoing(&b, "A", true), Err(Error::DesktopBusy)));
    let mut also_at_c = incoming(&c, "observer");
    let mut also = Client::new(
        Viewer::default(),
        p::OpenSession {
            read_only: true,
            ..request()
        },
    )
    .unwrap();
    pump(&mut also, &mut also_at_c);
    assert_eq!(c.context().snapshot().sessions.len(), 2);
    assert_eq!(c.context().snapshot().controlled_by(), Some("A"));
    ac.eof().unwrap();
    ad.eof().unwrap();
    assert!(pair(&a).1.busy()); // B is still visible on A.
    drop(ab);
    assert!(pair(&a).1.ready().is_some());
}

#[test]
fn desktop_context_login_and_cleanup_fail_closed() {
    let (a, b) = (direct(), direct());
    assert!(matches!(
        outgoing(&a, "untrusted\nname", false),
        Err(Error::Denied)
    ));
    let token = b"in-memory-token-for-tests";
    let auth = BearerToken::new(
        token.to_vec(),
        Peer::new("account-A", Access::Control).unwrap(),
    )
    .unwrap();
    let mut at_b = b.require_login(
        auth,
        Desktop {
            pending: true,
            ..Default::default()
        },
    );
    let mut ab = a
        .context()
        .client_with_login(
            "server-B",
            Viewer::default(),
            request(),
            Credentials::token(token.to_vec()).unwrap(),
        )
        .unwrap();
    pump(&mut ab, &mut at_b);
    let s = b.context().snapshot();
    assert_eq!(s.controlled_by(), None);
    assert_eq!(s.sessions[0].phase, DesktopPhase::Opening);
    assert!(matches!(outgoing(&b, "A", false), Err(Error::DesktopBusy)));
    at_b.resume().unwrap();
    pump(&mut at_b, &mut ab);
    assert_eq!(b.context().snapshot().controlled_by(), Some("account-A"));
    assert_eq!(
        a.context().snapshot().controlling().next(),
        Some("server-B")
    );
    at_b.platform_mut().failed = true;
    assert!(matches!(at_b.revoke(), Err(Error::Cleanup)));
    pump(&mut at_b, &mut ab);
    let s = b.context().snapshot();
    assert!(s.fenced && s.sessions.is_empty());
    assert!(matches!(outgoing(&b, "A", true), Err(Error::Cleanup)));
    assert!(a.context().snapshot().sessions.is_empty());
}

#[test]
fn desktop_context_heartbeats_cannot_renew_opening() {
    let host = direct();
    let mut client = outgoing(&host, "slow", true).unwrap();
    while client.next_chunk().is_some() {}
    client.receive(b"RRP1").unwrap();
    client
        .receive(&packet(p::ServerHello {
            version: 1,
            ..Default::default()
        }))
        .unwrap();
    for i in 1..425 {
        while client.next_chunk().is_some() {}
        client.advance(Duration::from_secs(1)).unwrap();
        client
            .receive(&packet(p::Heartbeat {
                time_us: i * 1_000_000,
                ..Default::default()
            }))
            .unwrap();
        client.receive(&packet(p::SessionState::default())).unwrap();
    }
    assert!(matches!(
        client.advance(Duration::from_secs(1)),
        Err(Error::Timeout)
    ));
    assert!(host.context().snapshot().sessions.is_empty());
    assert!(pair(&host).1.ready().is_some());
}

#[test]
fn desktop_context_concurrent_directions_cannot_both_win() {
    use std::sync::Barrier;
    for _ in 0..32 {
        let host = direct();
        let start = Arc::new(Barrier::new(2));
        let local = host.clone();
        let sync = start.clone();
        let out = std::thread::spawn(move || {
            sync.wait();
            outgoing(&local, "B", true)
        });
        start.wait();
        let (at_a, client) = pair(&host);
        let outgoing = out.join().unwrap();
        assert_eq!(host.context().snapshot().sessions.len(), 1);
        assert_eq!(outgoing.is_ok(), client.busy());
        assert_eq!(at_a.platform().opened, usize::from(outgoing.is_err()));
        assert!(matches!(outgoing, Ok(_) | Err(Error::DesktopBusy)));
    }
}

#[test]
fn desktop_context_holds_direction_across_reentrant_cleanup() {
    let (a, b) = (direct(), direct());
    let mut ab = outgoing(&a, "B", false).unwrap();
    let mut at_b = incoming(&b, "A");
    pump(&mut ab, &mut at_b);
    let host = b.clone();
    at_b.platform_mut().closing = Some(Box::new(move || {
        let state = host.context().snapshot();
        assert_eq!(state.sessions[0].phase, DesktopPhase::Closing);
        assert_eq!(state.controlled_by(), None);
        assert!(pair(&host).1.busy());
        assert!(matches!(
            outgoing(&host, "C", true),
            Err(Error::DesktopBusy)
        ));
    }));
    let host = a.clone();
    ab.platform_mut().closing = Some(Box::new(move || {
        let state = host.context().snapshot();
        assert_eq!(state.sessions[0].phase, DesktopPhase::Closing);
        assert_eq!(state.controlling().next(), None);
        assert!(pair(&host).1.busy());
    }));
    at_b.close().unwrap();
    pump(&mut at_b, &mut ab);
    assert_eq!(at_b.platform().released, 1);
    assert!(ab.platform().closed);
    assert!(outgoing(&b, "A", false).is_ok());
    assert!(pair(&a).1.ready().is_some());
}

#[test]
fn desktop_context_platform_downgrade_only_releases_control() {
    let (a, b) = (direct(), direct());
    let mut ab = outgoing(&a, "B", false).unwrap();
    let mut at_b = incoming(&b, "A");
    at_b.platform_mut().view_only = true;
    pump(&mut ab, &mut at_b);
    assert_eq!(b.context().snapshot().sessions[0].access, Access::View);
    assert_eq!(a.context().snapshot().sessions[0].access, Access::View);
    assert!(pair(&b).1.ready().is_some());
    assert!(matches!(outgoing(&b, "C", true), Err(Error::DesktopBusy)));
    at_b.close().unwrap();
    assert_eq!(at_b.platform().released, 0);
    assert!(outgoing(&b, "C", true).is_ok());
}

fn echo_pair(client: bool, host: bool) -> (HostSession<Desktop>, Client<Viewer>) {
    let echo = 1 << 21;
    let mut r = request();
    r.capabilities = Some(if client { echo } else { 0 });
    let mut c = Client::new(Viewer::default(), r).unwrap();
    let mut h = direct().accept(
        peer().with_capabilities(if host { echo } else { 0 }),
        Desktop::default(),
    );
    pump(&mut c, &mut h);
    (h, c)
}

#[test]
fn heartbeat_one_way_stall_cleans_up_control_only_when_negotiated() {
    for (client, host) in [(true, true), (true, false), (false, true), (false, false)] {
        let (mut h, mut c) = echo_pair(client, host);
        for _ in 0..15 {
            c.advance(MS * 1000).unwrap();
            h.advance(MS * 1000).unwrap();
            pump(&mut h, &mut c);
        }
        // Returning packets stop flowing. The inbound direction stays healthy.
        for sec in 16..=20 {
            h.advance(MS * 1000).unwrap();
            h.receive(&packet(p::Heartbeat {
                time_us: sec * 1_000_000,
                echo_us: 15_000_000,
                held_us: 0,
            }))
            .unwrap();
        }
        h.advance(MS * 999).unwrap();
        let result = h.advance(MS);
        if client && host {
            assert!(matches!(result, Err(Error::Timeout)));
            assert_eq!(h.closed(), Some(Code::Timeout));
            assert_eq!(h.platform().released, 1);
        } else {
            result.unwrap();
            assert_eq!(h.platform().released, 0);
        }
    }
}

#[test]
fn heartbeat_echo_is_not_a_permission_and_only_new_acks_measure_rtt() {
    assert_eq!(Cap::HeartbeatEcho.mask(), 1 << 21);
    for (client, host) in [(true, true), (true, false), (false, true), (false, false)] {
        let (h, c) = echo_pair(client, host);
        for side in [&h as &dyn Endpoint, &c] {
            assert_eq!(side.heartbeat_health().negotiated, client && host);
            assert_eq!(side.capabilities() & Cap::HeartbeatEcho.mask(), 0);
        }
    }
    for (echo_us, held_us) in [(0, 1), (999_999, 0), (2_000_001, 0), (1_000_000, 0)] {
        let (mut h, _c) = echo_pair(true, true);
        h.advance(MS * 1000).unwrap();
        h.advance(MS * 1000).unwrap();
        h.advance(MS * 100).unwrap();
        if echo_us == 1_000_000 {
            // Coalesced acknowledgement covers two probes. A fresh heartbeat
            // repeating this echo is legal, but is not another measurement.
            for time_us in [1, 2] {
                h.receive(&packet(p::Heartbeat {
                    time_us,
                    echo_us: 2_000_000,
                    held_us: 20_000,
                }))
                .unwrap();
                assert_eq!(h.heartbeat_health().rtt, Some(MS * 80));
                h.advance(MS * 100).unwrap();
            }
        }
        assert!(matches!(
            h.receive(&packet(p::Heartbeat {
                time_us: 3,
                echo_us,
                held_us
            })),
            Err(Error::Protocol(_))
        ));
        assert_eq!(h.platform().released, 1);
    }
}

#[test]
fn empty_polls_follow_the_stream_clock_but_resync_can_wake_it() {
    let (mut h, mut c) = pair(&direct());
    assert_eq!(h.capture_status(0).unwrap(), CaptureOutcome::Queued);
    pump(&mut h, &mut c);
    h.platform_mut().still = true;
    for _ in 1..1000 {
        h.advance(MS).unwrap();
        c.advance(MS).unwrap();
        assert!(matches!(
            h.capture_status(0).unwrap(),
            CaptureOutcome::FramePaced | CaptureOutcome::NoFrame
        ));
    }
    let stats = h.stream_stats(0).unwrap();
    assert_eq!(stats.polls, 30);
    assert_eq!(
        (
            stats.queued,
            stats.keyframes,
            stats.encoded_bytes,
            stats.in_flight
        ),
        (1, 1, 1, 0)
    );
    assert_eq!(stats.polls as usize, h.platform().frames.len());
    assert_eq!(h.capture_status(0).unwrap(), CaptureOutcome::FramePaced);
    c.send(p::KeyframeRequest::default()).unwrap();
    pump(&mut c, &mut h);
    assert!(h.capture(0).unwrap());
    assert_eq!(h.stream_stats(0).unwrap().in_flight, 1);
    assert!(h.stream_stats(4).is_err());
}

#[test]
fn capture_status_separates_bitrate_from_ack_and_frame_pacing() {
    let host = Host::with_limits(Limits::new(8_000_000, 30, 1))
        .unwrap()
        .with_consent(ConsentMode::Unattended);
    let (mut h, mut c) = pair(&host);
    h.platform_mut().bytes = 100_000;
    assert!(h.capture(0).unwrap());
    assert_eq!(h.capture_status(0).unwrap(), CaptureOutcome::WindowFull);
    pump(&mut h, &mut c);
    h.advance(40 * MS).unwrap();
    assert_eq!(h.capture_status(0).unwrap(), CaptureOutcome::BitrateLimited);
    h.advance(60 * MS).unwrap();
    assert_eq!(h.capture_status(0).unwrap(), CaptureOutcome::Queued);
    assert_eq!(h.stream_stats(0).unwrap().encoded_bytes, 200_000);
    assert_eq!(h.stream_stats(0).unwrap().polls, 2);
}

#[test]
fn adaptive_window_uses_one_turnaround_and_respects_all_caps() {
    let host = Host::with_limits(Limits::new(8_000_000, 30, 16))
        .unwrap()
        .with_window_policy(WindowPolicy::Adaptive)
        .with_consent(ConsentMode::Unattended);
    let (mut h, mut c) = pair(&host);
    assert_eq!(h.quality().window, 4);
    c.send(p::NetworkFeedback {
        report_id: 1,
        rtt_us: Some(240_000),
        ..Default::default()
    })
    .unwrap();
    pump(&mut c, &mut h);
    assert_eq!(h.quality().window, 8);
    assert!(h.capture(0).unwrap());
    transfer(&mut h, &mut c).unwrap();
    h.advance(240 * MS).unwrap();
    pump(&mut c, &mut h);
    assert_eq!(h.quality().window, 8);
    for (strategy, expected) in [
        (p::Strategy::Smooth, 6),
        (p::Strategy::LowLatency, 2),
        (p::Strategy::DataSaver, 2),
    ] {
        c.send(p::VideoPreference {
            max_in_flight: 6,
            strategy: strategy.into(),
            ..Default::default()
        })
        .unwrap();
        pump(&mut c, &mut h);
        assert_eq!(h.quality().window, expected);
    }
}

#[test]
fn pointer_coalescing_only_replaces_adjacent_unsent_moves_of_one_stream() {
    for enabled in [false, true] {
        let (mut h, c) = pair(&direct());
        let mut c = c.with_pointer_coalescing(enabled);
        let epoch = c.ready().unwrap().desktop_epoch;
        let position = |stream_id, x| p::PointerMove {
            stream_id,
            x,
            y: 0.5,
            desktop_epoch: epoch,
        };
        for n in 1..=500 {
            c.send(position(0, f64::from(n) / 500.)).unwrap();
        }
        assert!(
            c.send(p::PointerMove {
                desktop_epoch: epoch.wrapping_add(1),
                ..position(0, 0.)
            })
            .is_err()
        );
        c.send(key(epoch)).unwrap();
        c.send(position(0, 0.3)).unwrap();
        c.send(position(1, 0.7)).unwrap();
        c.send(position(0, 0.1)).unwrap();
        let count = transfer(&mut c, &mut h).unwrap();
        assert_eq!(count, if enabled { 5 } else { 504 });
        let inputs = &h.platform().inputs;
        assert_eq!(
            &inputs[count - 5..],
            &[
                Packet::from(position(0, 1.)),
                key(epoch).into(),
                position(0, 0.3).into(),
                position(1, 0.7).into(),
                position(0, 0.1).into(),
            ]
        );
    }
}

#[test]
fn replacing_a_move_needs_no_extra_control_slot() {
    let (_h, c) = pair(&direct());
    let mut c = c.with_pointer_coalescing(true);
    let desktop_epoch = c.ready().unwrap().desktop_epoch;
    for _ in 0..1023 {
        c.send(key(desktop_epoch)).unwrap();
    }
    for x in [0., 1., 0., 0.5] {
        c.send(p::PointerMove {
            desktop_epoch,
            x,
            ..Default::default()
        })
        .unwrap();
    }
    assert!(matches!(
        c.send(key(desktop_epoch)),
        Err(Error::ControlFull)
    ));
}

#[test]
fn idle_jpeg_refresh_waits_for_ack_and_runs_once_per_picture() {
    let (mut h, mut c) = pair(&direct());
    c.send(p::VideoPreference {
        decoders: vec![Codec::Jpeg.into()],
        ..Default::default()
    })
    .unwrap();
    pump(&mut c, &mut h);
    c.platform_mut().outcome = Some(Presentation::Deferred);
    assert!(h.capture(0).unwrap());
    pump(&mut h, &mut c);
    h.platform_mut().still = true;
    h.advance(400 * MS).unwrap();
    assert_eq!(h.capture_status(0).unwrap(), CaptureOutcome::NoFrame);
    assert_eq!(h.platform().refresh_quality, None);
    c.presented(0, 1, MS).unwrap();
    pump(&mut c, &mut h);
    c.platform_mut().outcome = None;
    h.advance(40 * MS).unwrap();
    assert!(h.capture(0).unwrap());
    pump(&mut h, &mut c);
    assert!(h.platform().refresh_quality.unwrap() > h.quality().jpeg_quality);
    assert!(c.platform().frames[1].1.refresh);
    assert_eq!(h.stream_stats(0).unwrap().encoded_bytes, 129);
    h.advance(400 * MS).unwrap();
    assert!(!h.capture(0).unwrap());
    c.send(p::KeyframeRequest::default()).unwrap();
    pump(&mut c, &mut h);
    assert!(h.capture(0).unwrap());
    pump(&mut h, &mut c);
    assert!(!c.platform().frames[2].1.refresh);
    assert_eq!(h.stream_stats(0).unwrap().refreshes, 1);
}
