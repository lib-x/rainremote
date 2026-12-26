use crate::{
    Error, Packet,
    adaptive::Adaptive,
    endpoint::{Link, micros},
    platform::{Capture, CaptureRequest},
    proto::{Codec, FrameAck, Size, VideoConfig, VideoFrame},
    validation,
    wire::SentFrame,
};
use std::{collections::VecDeque, time::Duration};

#[derive(Default)]
struct Stream {
    config: Option<VideoConfig>,
    seq: u64,
    sent: u64,
    retired: u64,
    pending: VecDeque<(u64, Duration)>,
    keyframe: bool,
    due: Duration,
}

impl Stream {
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
    pub fn request_key(&mut self, stream: usize, discard: u64) -> Result<(), Error> {
        let s = &mut self.streams[stream];
        if discard == 0 || s.retire(discard)?.is_some() {
            s.keyframe = true;
        }
        Ok(())
    }
    pub fn reset(&mut self) {
        for stream in &mut self.streams {
            stream.keyframe = true;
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
    ) -> Result<bool, Error> {
        let q = policy.quality();
        let s = &mut self.streams[stream];
        if s.seq - s.retired >= u64::from(q.window)
            || link.now < self.next_send
            || link.now < s.due
            || !link.tx.video_space()
        {
            return Ok(false);
        }
        let keyframe = s.keyframe || s.config.is_none();
        let request = CaptureRequest {
            stream_id: stream as u32,
            codec: self.codec,
            keyframe,
            quality: q,
            max_size: self.size,
        };
        let Some(frame) = platform.capture(request)? else {
            return Ok(false);
        };
        let reconfigure = s
            .config
            .is_none_or(|c| c.size != Some(frame.size) || c.codec() != self.codec);
        if !validation::size(&frame.size)
            || frame.data.is_empty()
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
        let bits = frame.data.len() as u64 * 8;
        let packet = Packet::VideoFrame(VideoFrame {
            config_id: config.config_id,
            seq,
            pts_us: micros(link.now),
            key: frame.key,
            data: frame.data,
            refresh: false,
        });
        link.tx.push(packet, Some(SentFrame { stream, seq }))?;
        s.seq = seq;
        s.keyframe = false;
        // Keep the phase across timer rounding, but never build up missed frame credit.
        let period = Duration::from_nanos(1_000_000_000 / u64::from(q.fps));
        s.due = s
            .due
            .max(link.now.saturating_sub(period / 2))
            .saturating_add(period);
        // One period of shared burst tolerance, with debt charged on actual encoded bytes.
        let cost = Duration::from_nanos((bits * 1_000_000_000).div_ceil(q.bitrate_bps.into()));
        self.next_send = self
            .next_send
            .max(link.now.saturating_sub(period))
            .saturating_add(cost);
        Ok(true)
    }
}
