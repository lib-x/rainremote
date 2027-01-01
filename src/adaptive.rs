use crate::proto::{NetworkFeedback, Strategy, VideoPreference};
use std::time::Duration;

/// Selection of the per-stream ACK window within negotiated and congestion limits.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum WindowPolicy {
    /// Use the full allowed window unless congestion or a strategy reduces it.
    #[default]
    Ceiling,
    /// Start with up to four frames. Estimate the frames needed for one presentation
    /// round trip from ACKs, or from transport/heartbeat RTT before ACKs arrive.
    Adaptive,
}

/// How temporary congestion affects the capture detail targets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum DetailPolicy {
    /// Adapt scale and JPEG quality to the current bitrate budget.
    #[default]
    Adaptive,
    /// Keep the negotiated scale and JPEG quality targets and reduce FPS instead.
    /// Explicit preferences and strategy limits still apply. Does not guarantee
    /// native resolution or lossless video.
    Preserve,
}

/// Hard local ceilings. Client preferences may lower but never raise these limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Limits {
    /// Shared encoded video bitrate across streams.
    pub bitrate_bps: u32,
    /// Maximum frames per second per stream.
    pub fps: u32,
    /// Maximum outstanding frames per stream, capped at 64.
    pub window: u32,
}

impl Limits {
    /// Construct a per-connection ceiling. Validated by [`crate::Host::with_limits`].
    #[must_use]
    pub const fn new(bitrate_bps: u32, fps: u32, window: u32) -> Self {
        Self {
            bitrate_bps,
            fps,
            window,
        }
    }
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            bitrate_bps: 8_000_000,
            fps: 30,
            window: 4,
        }
    }
}

/// Effective encoder targets for this instant, not guaranteed network throughput.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Quality {
    /// Aggregate pacing budget in bits per second.
    pub bitrate_bps: u32,
    /// Maximum capture rate per stream.
    pub fps: u32,
    /// Current ACK window per stream.
    pub window: u32,
    /// Suggested JPEG quality, 1–100.
    pub jpeg_quality: u8,
    /// Suggested linear image size relative to the native resolution.
    pub scale_percent: u8,
}

// Each decrease applies at most once per second, even when four streams all ACK.
const COOLDOWN: Duration = Duration::from_secs(1);
const RECOVERY: Duration = Duration::from_secs(3);

// Require two consecutive samples from the same source and of the same kind.
#[derive(Default)]
struct Pressure(bool);

impl Pressure {
    fn persistent(&mut self, bad: bool) -> bool {
        let previous = std::mem::replace(&mut self.0, bad);
        previous && bad
    }
}

// Each source has its own time base: never compare transport RTT to frame turnaround.
#[derive(Default)]
struct Delay {
    baseline: Option<(Duration, Duration)>,
    pressure: Pressure,
}

impl Delay {
    fn elevated(&mut self, now: Duration, sample: Duration) -> bool {
        let (at, base) = self.baseline.get_or_insert((now, sample));
        if now.saturating_sub(*at) >= Duration::from_secs(30) || sample < *base {
            (*at, *base) = (now, sample);
        }
        sample.saturating_sub(*base) > (*base / 3).max(Duration::from_millis(25))
    }
}

pub(crate) struct Adaptive {
    window_policy: WindowPolicy,
    detail_policy: DetailPolicy,
    render_time: Duration,
    ceiling: Limits,
    requested: Limits,
    strategy: Strategy,
    current: Limits,
    last_report: u64,
    last_cut: Option<Duration>,
    healthy_since: Option<Duration>,
    last_sample: Option<Duration>,
    heartbeat: Delay,
    transport: Delay,
    reported_queue: Pressure,
    turnaround: Delay,
    renderer: Pressure,
}

impl Adaptive {
    pub fn new(ceiling: Limits, window_policy: WindowPolicy, detail_policy: DetailPolicy) -> Self {
        Self {
            window_policy,
            detail_policy,
            render_time: Duration::ZERO,
            ceiling,
            requested: ceiling,
            current: ceiling,
            strategy: Strategy::Unspecified,
            last_report: 0,
            last_cut: None,
            healthy_since: None,
            last_sample: None,
            heartbeat: Delay::default(),
            transport: Delay::default(),
            reported_queue: Pressure::default(),
            turnaround: Delay::default(),
            renderer: Pressure::default(),
        }
    }

    pub fn configure(&mut self, ceiling: Limits, strategy: Strategy) {
        *self = Self::new(ceiling, self.window_policy, self.detail_policy);
        self.strategy = strategy;
        self.current = self.target();
    }

    fn target(&self) -> Limits {
        let mut max = self.requested;
        match self.strategy {
            Strategy::LowLatency => max.window = max.window.min(2),
            Strategy::DataSaver => {
                max.bitrate_bps = max.bitrate_bps.min(1_500_000);
                max.fps = max.fps.min(15);
                max.window = max.window.min(2);
            }
            Strategy::QualityFirst => max.fps = max.fps.min(24),
            _ => (),
        }
        max
    }

    pub fn preference(&mut self, pref: &VideoPreference) {
        if pref.max_in_flight > 0 {
            self.requested.window = pref.max_in_flight.min(self.ceiling.window);
        }
        if pref.max_bitrate_bps > 0 {
            self.requested.bitrate_bps = pref.max_bitrate_bps.min(self.ceiling.bitrate_bps);
        }
        if pref.max_fps > 0 {
            self.requested.fps = pref.max_fps.min(self.ceiling.fps);
        }
        self.strategy = pref.strategy();
        let max = self.target();
        if self.last_cut.is_none() {
            self.current = max;
        }
        self.current.window = self.current.window.min(max.window);
        self.current.fps = self.current.fps.min(max.fps);
        self.current.bitrate_bps = self.current.bitrate_bps.min(max.bitrate_bps);
        self.limit_detail_fps();
    }

    fn limit_detail_fps(&mut self) {
        if self.detail_policy == DetailPolicy::Preserve {
            // Preserve the target bits per frame as far as the 1 fps floor allows.
            let target = self.target();
            let fps = u64::from(target.fps) * u64::from(self.current.bitrate_bps)
                / u64::from(target.bitrate_bps);
            self.current.fps = self.current.fps.min(fps.max(1) as u32);
        }
    }

    fn window(&self) -> u32 {
        let cap = self.current.window;
        if self.window_policy == WindowPolicy::Ceiling {
            return cap;
        }
        // ACK turnaround already covers both directions. Never add RTT a second time
        // or grow the window to chase transient queuing delay.
        let Some((_, base)) = self
            .turnaround
            .baseline
            .or(self.transport.baseline)
            .or(self.heartbeat.baseline)
        else {
            return cap.min(4);
        };
        let round_trip = base.saturating_add(self.render_time);
        let frames = (round_trip.as_nanos() * u128::from(self.current.fps)).div_ceil(1_000_000_000);
        frames.max(2).min(u128::from(cap)) as u32
    }

    pub fn quality(&self) -> Quality {
        let limits = self.current;
        let quality_bias = match self.strategy {
            Strategy::QualityFirst => 8,
            Strategy::RefreshFirst | Strategy::DataSaver => -8,
            _ => 0,
        };
        let detail_budget = match self.detail_policy {
            DetailPolicy::Adaptive => limits.bitrate_bps,
            DetailPolicy::Preserve => self.target().bitrate_bps,
        };
        let (quality, scale) = match detail_budget {
            ..=750_000 => (40, 40),
            750_001..=2_000_000 => (55, 60),
            2_000_001..=4_000_000 => (68, 80),
            _ => (80, 100),
        };
        Quality {
            bitrate_bps: limits.bitrate_bps,
            fps: limits.fps,
            window: self.window(),
            jpeg_quality: (quality + quality_bias) as u8,
            scale_percent: scale,
        }
    }

    fn render_limit(&self) -> Duration {
        Duration::from_micros(1_500_000 / u64::from(self.current.fps))
    }

    pub fn report(&mut self, now: Duration, report: &NetworkFeedback) {
        if report.report_id <= self.last_report {
            return;
        }
        self.last_report = report.report_id;
        let delayed = report.rtt_us.is_some_and(|us| {
            self.transport
                .elevated(now, Duration::from_micros(us.into()))
        });
        let network = delayed
            || report.loss_per_mille.is_some_and(|n| n >= 30)
            || report.jitter_us.is_some_and(|n| n >= 45_000)
            || report
                .goodput_bps
                .is_some_and(|n| n < self.current.bitrate_bps);
        let slow = report
            .queue_us
            .is_some_and(|n| Duration::from_micros(n.into()) > self.render_limit());
        let backlogged = self.transport.pressure.persistent(network);
        if self.reported_queue.persistent(slow) || backlogged {
            self.reduce(now, backlogged, report.goodput_bps);
        } else if network || slow {
            self.healthy_since = None;
        } else if report.rtt_us.is_some()
            || report.goodput_bps.is_some()
            || report.loss_per_mille.is_some()
        {
            self.healthy(now);
        }
    }

    pub fn rtt(&mut self, now: Duration, rtt: Duration) {
        let delayed = self.heartbeat.elevated(now, rtt);
        if self.heartbeat.pressure.persistent(delayed) {
            self.reduce(now, true, None);
        }
    }

    pub fn ack(&mut self, now: Duration, age: Duration, render: Duration, receive: Option<u32>) {
        let slow = render > self.render_limit();
        if !slow && !age.is_zero() {
            self.render_time = render.min(age);
        }
        let elapsed = age.saturating_sub(render);
        let network = (!elapsed.is_zero() && self.turnaround.elevated(now, elapsed))
            || receive.is_some_and(|us| {
                Duration::from_micros(us.into())
                    > self.render_limit().max(Duration::from_millis(25))
            });
        let backlogged = self.turnaround.pressure.persistent(network);
        if self.renderer.persistent(slow) || backlogged {
            self.reduce(now, backlogged, None);
        } else if network || slow {
            self.healthy_since = None;
        } else if !age.is_zero() {
            self.healthy(now);
        }
    }

    fn reduce(&mut self, now: Duration, network: bool, goodput: Option<u32>) {
        self.healthy_since = None;
        self.last_sample = Some(now);
        if self
            .last_cut
            .is_some_and(|last| now.saturating_sub(last) < COOLDOWN)
        {
            return;
        }
        self.last_cut = Some(now);
        let window = self.window();
        let q = &mut self.current;
        if network {
            let budget = goodput.map_or(u32::MAX, |n| n / 10 * 8);
            let floor = q.bitrate_bps.min(128_000);
            q.bitrate_bps = (q.bitrate_bps / 10 * 7).min(budget).max(floor);
        }
        let factor =
            if network && matches!(self.strategy, Strategy::Smooth | Strategy::RefreshFirst) {
                9
            } else {
                7
            };
        q.fps = (q.fps * factor / 10).max(q.fps.min(3));
        q.window = window.saturating_sub(1).max(1);
        self.limit_detail_fps();
    }

    fn healthy(&mut self, now: Duration) {
        if self
            .last_sample
            .is_none_or(|last| now.saturating_sub(last) > COOLDOWN * 2)
        {
            self.healthy_since = None;
        }
        self.last_sample = Some(now);
        if now.saturating_sub(*self.healthy_since.get_or_insert(now)) < RECOVERY {
            return;
        }
        self.healthy_since = Some(now);
        let ceiling = self.target();
        let q = &mut self.current;
        q.bitrate_bps = q
            .bitrate_bps
            .saturating_add((ceiling.bitrate_bps / 16).max(1))
            .min(ceiling.bitrate_bps);
        q.fps = (q.fps + (ceiling.fps / 10).max(2)).min(ceiling.fps);
        q.window = (q.window + (ceiling.window / 10).max(1)).min(ceiling.window);
        self.limit_detail_fps();
    }
}
