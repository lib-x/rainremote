//! Deterministic session simulation. No OS display, network, encoder or decoder.
use rainremote::{
    Access, Capture, CaptureRequest, Client, ClientPlatform, ConsentDecision, Endpoint, Frame,
    Host, HostPlatform, Limits, Opening, Peer, Presentation, WindowPolicy,
    proto::{Codec, OpenSession, SessionReady, Size, VideoConfig, VideoFrame},
};
use std::{
    collections::VecDeque,
    hint::black_box,
    io,
    time::{Duration, Instant},
};

const SIZE: Size = Size {
    width: 1280,
    height: 720,
    scale: 1.0,
};
const MS: Duration = Duration::from_millis(1);

struct Source {
    tick: u32,
    interval: u32,
    next: u32,
    bytes: usize,
}
impl Capture for Source {
    fn capture(&mut self, req: CaptureRequest) -> io::Result<Option<Frame>> {
        if !req.keyframe && self.tick < self.next {
            return Ok(None);
        }
        self.next = self.tick.saturating_add(self.interval);
        Ok(Some(Frame {
            size: SIZE,
            key: req.keyframe,
            data: vec![0; self.bytes],
        }))
    }
}
impl HostPlatform for Source {
    fn open(&mut self, _: &Peer, _: &OpenSession) -> io::Result<Opening> {
        Ok(Opening::Ready(SessionReady {
            read_only: true,
            encoders: vec![Codec::H264.into()],
            picture: Some(SIZE),
            ..Default::default()
        }))
    }
}
#[derive(Default)]
struct Viewer {
    displayed: u32,
}
impl ClientPlatform for Viewer {
    fn present(&mut self, _: &VideoConfig, frame: VideoFrame) -> io::Result<Presentation> {
        black_box(&frame.data);
        self.displayed += 1;
        Ok(Presentation::Presented(Duration::ZERO))
    }
}

#[derive(Default)]
struct Path(VecDeque<(u32, Vec<u8>)>);
impl Path {
    fn drain(&mut self, from: &mut dyn Endpoint, arrival: u32) {
        while let Some(bytes) = from.next_chunk() {
            self.0.push_back((arrival, bytes));
        }
    }
    fn deliver(&mut self, to: &mut dyn Endpoint, tick: u32) {
        while self.0.front().is_some_and(|(at, _)| *at <= tick) {
            let (_, bytes) = self.0.pop_front().unwrap();
            to.receive(&bytes).unwrap();
        }
    }
}

fn run(label: &str, interval: u32, bytes: usize, rtt: u32, cap: u32, policy: WindowPolicy) -> u32 {
    let host = Host::with_limits(Limits::new(8_000_000, 30, cap))
        .unwrap()
        .with_window_policy(policy);
    let mut h = host.accept(
        Peer::new("benchmark", Access::View).unwrap(),
        Source {
            tick: 0,
            interval,
            next: 0,
            bytes,
        },
    );
    let mut c = Client::new(
        Viewer::default(),
        OpenSession {
            read_only: true,
            decoders: vec![Codec::H264.into()],
            ..Default::default()
        },
    )
    .unwrap();
    let (mut down, mut up) = (Path::default(), Path::default());
    for _ in 0..6 {
        up.drain(&mut c, 0);
        up.deliver(&mut h, 0);
        if let Some(prompt) = h.pending_consent() {
            let id = prompt.id.clone();
            h.respond(&id, ConsentDecision::Allow).unwrap();
        }
        down.drain(&mut h, 0);
        down.deliver(&mut c, 0);
    }
    assert!(c.ready().unwrap().read_only);
    let start = Instant::now();
    let mut warmup = 0;
    for tick in 0..10_000 {
        if tick == 2_000 {
            warmup = c.platform().displayed;
        }
        up.deliver(&mut h, tick);
        down.deliver(&mut c, tick);
        h.platform_mut().tick = tick;
        h.capture(0).unwrap();
        down.drain(&mut h, tick + rtt / 2);
        up.drain(&mut c, tick + rtt / 2);
        c.advance(MS).unwrap();
        h.advance(MS).unwrap();
    }
    let elapsed = start.elapsed();
    let stats = h.stream_stats(0).unwrap();
    let displayed = c.platform().displayed - warmup;
    println!(
        "{label:14} RTT {rtt:3} ms | window {:2}/{cap:2} | polls {:3} | queued {:3} | {:8} B | steady {:6.3} fps | wall {elapsed:?}",
        h.quality().window,
        stats.polls,
        stats.queued,
        stats.encoded_bytes,
        f64::from(displayed) / 8.0
    );
    assert!(stats.polls <= 300 && h.quality().window <= cap);
    if interval == u32::MAX {
        assert_eq!(stats.queued, 1);
    }
    displayed
}

fn main() {
    use WindowPolicy::{Adaptive, Ceiling};
    run("static", u32::MAX, 12_000, 20, 4, Ceiling);
    assert_eq!(run("editing", 200, 12_000, 20, 4, Ceiling), 8 * 5);
    assert_eq!(run("scrolling", 0, 12_000, 20, 4, Ceiling), 8 * 30);
    run("short/adaptive", 0, 12_000, 20, 16, Adaptive);
    run("byte-limited", 0, 60_000, 20, 4, Ceiling);
    let fixed = run("long/ceiling", 0, 12_000, 240, 4, Ceiling);
    assert_eq!(run("long/capped", 0, 12_000, 240, 4, Adaptive), fixed);
    let sized = run("long/sized", 0, 12_000, 240, 8, Ceiling);
    let adaptive = run("long/adaptive", 0, 12_000, 240, 16, Adaptive);
    assert_eq!(adaptive, sized);
    assert_eq!(adaptive, 8 * 30);
    assert!(adaptive > fixed);
}
