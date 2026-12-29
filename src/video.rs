use crate::{
    Error, Packet,
    adaptive::Adaptive,
    endpoint::{Link, micros},
    platform::{Capture, CaptureRequest, Frame},
    proto::{Codec, FrameAck, Size, VideoConfig, VideoFrame},
    validation,
    wire::SentFrame,
};
use std::{collections::VecDeque, time::Duration};

/// Result of one [`crate::HostSession::capture_status`] call, not a delivery receipt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum CaptureOutcome {
    /// A new access unit is ready for transport.
    Queued,
    /// The backend was polled but had no new image to send.
    NoFrame,
    /// The stream's next capture opportunity has not arrived yet.
    FramePaced,
    /// The connection is paying down earlier encoded bytes across streams.
    BitrateLimited,
    /// Waiting for acknowledgements or explicit retirement of outstanding frames.
    WindowFull,
    /// The transport must drain the local outbox first.
    Backpressured,
}

/// Local, content-free counters for one display stream in this session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct StreamStats {
    /// Actual backend polls, including those that returned no image.
    pub polls: u64,
    /// Access units queued since opening, including frames still in the outbox.
    pub queued: u64,
    /// Independently decodable frames queued (all frames for JPEG).
    pub keyframes: u64,
    /// Idle JPEG re-encodes included in `queued` and `keyframes`.
    pub refreshes: u64,
    /// Encoded payload bytes queued, excluding protocol and transport overhead.
    pub encoded_bytes: u64,
    /// Frames queued but not yet cumulatively acknowledged or discarded.
    pub in_flight: u64,
}

#[derive(Default)]
struct Stream {
    config: Option<VideoConfig>,
    seq: u64,
    sent: u64,
    retired: u64,
    pending: VecDeque<(u64, Duration)>,
    keyframe: bool,
    due: Duration,
    poll_due: Duration,
    refresh_due: Option<Duration>,
    polls: u64,
    keyframes: u64,
    refreshes: u64,
    encoded_bytes: u64,
}

impl Stream {
    fn request_key(&mut self) {
        self.keyframe = true;
        self.refresh_due = None;
        // Wake an idle source, without borrowing frame or byte credit.
        self.poll_due = Duration::ZERO;
    }

    fn poll(
        &mut self,
        platform: &mut dyn Capture,
        mut request: CaptureRequest,
        now: Duration,
    ) -> Result<Option<(Frame, bool)>, Error> {
        self.polls = self.polls.saturating_add(1);
        if let Some(frame) = platform.capture(request)? {
            self.refresh_due = (request.codec == Codec::Jpeg)
                .then(|| now.saturating_add(Duration::from_millis(350)));
            return Ok(Some((frame, false)));
        }
        if self.seq == self.retired && self.refresh_due.is_some_and(|due| now >= due) {
            self.refresh_due = None;
            request.quality.jpeg_quality = (request.quality.jpeg_quality + 12).min(95);
            return Ok(platform.refresh_jpeg(request)?.map(|frame| (frame, true)));
        }
        Ok(None)
    }

    fn retire(&mut self, seq: u64) -> Result<Option<Duration>, Error> {
        if seq == 0 || seq > self.sent {
            return Err(Error::Protocol("ACK ahead of sent video"));
        }
        if seq <= self.retired {
            return Ok(None);
        }
        self.retired = seq;
        let mut at = None;
        while self.pending.front().is_some_and(|(id, _)| *id <= seq) {
            at = self.pending.pop_front().map(|(_, time)| time);
        }
        Ok(at)
    }
}

#[derive(Default)]
pub(crate) struct Video {
    streams: [Stream; 4],
    config_id: u32,
    next_send: Duration,
    pub codec: Codec,
    pub size: Option<Size>,
}

impl Video {
    pub fn stats(&self, stream: usize) -> StreamStats {
        let s = &self.streams[stream];
        StreamStats {
            polls: s.polls,
            queued: s.seq,
            keyframes: s.keyframes,
            refreshes: s.refreshes,
            encoded_bytes: s.encoded_bytes,
            in_flight: s.seq - s.retired,
        }
    }

    pub fn request_key(&mut self, stream: usize, discard: u64) -> Result<(), Error> {
        let s = &mut self.streams[stream];
        if discard == 0 || s.retire(discard)?.is_some() {
            s.request_key();
        }
        Ok(())
    }
    pub fn reset(&mut self) {
        for stream in &mut self.streams {
            stream.request_key();
        }
    }
    pub fn sent(&mut self, frame: SentFrame, now: Duration) {
        let s = &mut self.streams[frame.stream];
        s.sent = frame.seq;
        s.pending.push_back((frame.seq, now));
    }
    pub fn stalled(&self, now: Duration) -> bool {
        self.streams.iter().any(|s| {
            s.pending
                .front()
                .is_some_and(|(_, at)| now.saturating_sub(*at) >= Duration::from_secs(15))
        })
    }
    pub fn acknowledge(
        &mut self,
        stream: usize,
        ack: FrameAck,
        link: &Link,
        policy: &mut Adaptive,
    ) -> Result<(), Error> {
        if let Some(at) = self.streams[stream].retire(ack.seq)? {
            policy.ack(
                link.now,
                link.now.saturating_sub(at),
                Duration::from_micros(ack.viewer_wait_us.into()),
                ack.receive_us,
            );
        }
        Ok(())
    }
    pub fn capture(
        &mut self,
        stream: usize,
        platform: &mut dyn Capture,
        link: &mut Link,
        policy: &Adaptive,
    ) -> Result<CaptureOutcome, Error> {
        let q = policy.quality();
        let s = &mut self.streams[stream];
        if s.seq - s.retired >= u64::from(q.window) {
            return Ok(CaptureOutcome::WindowFull);
        }
        if link.now < self.next_send {
            return Ok(CaptureOutcome::BitrateLimited);
        }
        if link.now < s.due.max(s.poll_due) {
            return Ok(CaptureOutcome::FramePaced);
        }
        if !link.tx.video_space() {
            return Ok(CaptureOutcome::Backpressured);
        }
        let keyframe = s.keyframe || s.config.is_none();
        let request = CaptureRequest {
            stream_id: stream as u32,
            codec: self.codec,
            keyframe,
            quality: q,
            max_size: self.size,
        };
        let period = Duration::from_nanos(1_000_000_000 / u64::from(q.fps));
        // Carry timer rounding across both empty and successful polls. Counting only
        // successful frames here lets intermittent sources spend the idle time twice.
        let next_poll = s
            .due
            .max(s.poll_due)
            .max(link.now.saturating_sub(period / 2))
            .saturating_add(period);
        let Some((frame, refresh)) = s.poll(platform, request, link.now)? else {
            s.poll_due = next_poll;
            return Ok(CaptureOutcome::NoFrame);
        };
        let reconfigure = s
            .config
            .is_none_or(|c| c.size != Some(frame.size) || c.codec() != self.codec);
        if !validation::size(&frame.size)
            || frame.data.is_empty()
            || (refresh && reconfigure)
            || (keyframe || reconfigure || self.codec == Codec::Jpeg) && !frame.key
            || self
                .size
                .is_some_and(|max| frame.size.width > max.width || frame.size.height > max.height)
        {
            return Err(Error::Protocol("backend returned an invalid access unit"));
        }
        let seq = s
            .seq
            .checked_add(1)
            .ok_or(Error::Protocol("video sequence exhausted"))?;
        if reconfigure {
            self.config_id = self
                .config_id
                .checked_add(1)
                .ok_or(Error::Protocol("video configuration exhausted"))?;
            let config = VideoConfig {
                config_id: self.config_id,
                codec: self.codec.into(),
                size: Some(frame.size),
                stream_id: stream as u32,
                first_seq: seq,
            };
            link.send(config)?;
            s.config = Some(config);
        }
        let config = s
            .config
            .ok_or(Error::Protocol("missing video configuration"))?;
        let bytes = frame.data.len() as u64;
        let bits = bytes * 8;
        let packet = Packet::VideoFrame(VideoFrame {
            config_id: config.config_id,
            seq,
            pts_us: micros(link.now),
            key: frame.key,
            data: frame.data,
            refresh,
        });
        link.tx.push(packet, Some(SentFrame { stream, seq }))?;
        s.seq = seq;
        s.keyframes = s.keyframes.saturating_add(u64::from(frame.key));
        s.refreshes = s.refreshes.saturating_add(u64::from(refresh));
        s.encoded_bytes = s.encoded_bytes.saturating_add(bytes);
        s.keyframe = false;
        s.due = next_poll;
        s.poll_due = Duration::ZERO;
        // One period of shared burst tolerance, with debt charged on actual encoded bytes.
        let cost = Duration::from_nanos((bits * 1_000_000_000).div_ceil(q.bitrate_bps.into()));
        self.next_send = self
            .next_send
            .max(link.now.saturating_sub(period))
            .saturating_add(cost);
        Ok(CaptureOutcome::Queued)
    }
}
