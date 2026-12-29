//! Incremental framing, with independent partial messages for interleaved lanes.
use crate::{
    Error, Packet,
    proto::{MessageType, PointerMove},
};
use prost::Message;
use std::{collections::VecDeque, mem, time::Duration};
use zeroize::Zeroize;

const MAGIC: &[u8; 4] = b"RRP1";
const MORE: u8 = 0x80;
const FRAGMENT: usize = 16 * 1024;
const MIB: usize = 1024 * 1024;
const MAX_BUFFER: usize = 64 * MIB;
const CONTROL_LIMIT: usize = 64 * 1024;

pub(crate) fn limit(tag: u8) -> usize {
    match MessageType::try_from(i32::from(tag)) {
        Ok(MessageType::VideoFrame) => 32 * MIB,
        Ok(MessageType::Clipboard) => 9 * MIB,
        Ok(MessageType::CursorShape) => MIB,
        _ => CONTROL_LIMIT,
    }
}

#[derive(Default)]
struct Partial {
    bytes: Vec<u8>,
    started: Duration,
}

pub(crate) struct Decoder {
    magic: usize,
    header: [u8; 5],
    filled: usize,
    remaining: usize,
    partials: [Partial; 128],
    buffered: usize,
}

impl Default for Decoder {
    fn default() -> Self {
        Self {
            magic: 0,
            header: [0; 5],
            filled: 0,
            remaining: 0,
            partials: std::array::from_fn(|_| Partial::default()),
            buffered: 0,
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        self.partials[MessageType::Login as usize].bytes.zeroize();
    }
}
impl Decoder {
    pub fn has_magic(&self) -> bool {
        self.magic == MAGIC.len()
    }

    pub fn incomplete(&self) -> bool {
        !self.has_magic() || self.filled != 0 || self.buffered != 0
    }

    pub fn read(
        &mut self,
        input: &mut &[u8],
        negotiated: bool,
        now: Duration,
    ) -> Result<Option<(Packet, Duration)>, Error> {
        while !input.is_empty() {
            if !self.has_magic() {
                if input[0] != MAGIC[self.magic] {
                    return Err(Error::Version);
                }
                self.magic += 1;
                *input = &input[1..];
                continue;
            }
            if self.filled < 5 {
                let n = (5 - self.filled).min(input.len());
                self.header[self.filled..self.filled + n].copy_from_slice(&input[..n]);
                self.filled += n;
                *input = &input[n..];
                if self.filled < 5 {
                    return Ok(None);
                }
                let [kind, a, b, c, d] = self.header;
                let len = u32::from_be_bytes([a, b, c, d]) as usize;
                let tag = kind & !MORE;
                let partial = &mut self.partials[usize::from(tag)];
                let max = if negotiated {
                    limit(tag)
                } else {
                    CONTROL_LIMIT
                };
                if len > MIB || partial.bytes.len() + len > max || self.buffered + len > MAX_BUFFER
                {
                    return Err(Error::TooLarge);
                }
                if len == 0 && kind & MORE != 0 {
                    return Err(Error::Protocol("empty continuation"));
                }
                if partial.bytes.is_empty() {
                    partial.started = now;
                }
                self.remaining = len;
                self.buffered += len;
            }
            let tag = self.header[0] & !MORE;
            let partial = &mut self.partials[usize::from(tag)];
            let n = self.remaining.min(input.len());
            partial.bytes.extend_from_slice(&input[..n]);
            *input = &input[n..];
            self.remaining -= n;
            if self.remaining != 0 {
                return Ok(None);
            }
            self.filled = 0;
            if self.header[0] & MORE == 0 {
                let mut data = mem::take(&mut partial.bytes);
                self.buffered -= data.len();
                let decoded = Packet::decode(tag, &data);
                if tag == MessageType::Login as u8 {
                    data.zeroize();
                }
                if let Some(packet) = decoded? {
                    return Ok(Some((packet, now.saturating_sub(partial.started))));
                }
            }
        }
        Ok(None)
    }
}

#[derive(Clone, Copy)]
pub(crate) struct SentFrame {
    pub stream: usize,
    pub seq: u64,
}

struct Pending {
    tag: u8,
    bytes: Vec<u8>,
    pos: usize,
    sent: Option<SentFrame>,
}

impl Drop for Pending {
    fn drop(&mut self) {
        if self.tag == MessageType::Login as u8 {
            self.bytes.zeroize();
        }
    }
}

#[derive(Default)]
pub(crate) struct Outbox {
    prefaced: bool,
    queues: [VecDeque<Pending>; 4],
    buffered: usize,
    trailing_motion: Option<(u64, u32)>,
}

impl Outbox {
    pub fn clear(&mut self) {
        for q in &mut self.queues {
            q.clear();
        }
        self.buffered = 0;
        self.trailing_motion = None;
    }

    /// A receipt cannot refer to a message still queued here, even its last fragment.
    pub fn queued(&self, kind: MessageType) -> bool {
        self.queues.iter().flatten().any(|p| p.tag == kind as u8)
    }

    pub fn video_space(&self) -> bool {
        self.buffered < 31 * MIB && self.queues[2].len() <= 510
    }

    pub fn capacity(&self, packet: &Packet) -> Result<usize, Error> {
        let len = packet.len();
        if len > limit(packet.tag()) {
            return Err(Error::TooLarge);
        }
        let (lane, count) = match packet {
            Packet::AudioPacket(_) | Packet::MicPacket(_) => (1, usize::MAX),
            Packet::VideoConfig(_) | Packet::VideoFrame(_) => (2, 512),
            Packet::FileStart(_)
            | Packet::FileData(_)
            | Packet::FileEntry(_)
            | Packet::FileEnd(_)
            | Packet::Clipboard(_) => (3, 4),
            _ => (0, 1024),
        };
        if self.queues[lane].len() >= count || self.buffered + len > MAX_BUFFER {
            return Err(if lane == 0 {
                Error::ControlFull
            } else {
                Error::Backpressure
            });
        }
        Ok(lane)
    }

    /// Only the tail of the control lane is eligible, before any of it has been sent.
    pub fn replace_motion(&mut self, position: &PointerMove) -> bool {
        if self.trailing_motion != Some((position.desktop_epoch, position.stream_id)) {
            return false;
        }
        let Some(last) = self.queues[0].back_mut() else {
            return false;
        };
        let buffered = self.buffered - last.bytes.len() + position.encoded_len();
        if last.pos != 0 || buffered > MAX_BUFFER {
            return false;
        }
        last.bytes.clear();
        position.encode_raw(&mut last.bytes);
        self.buffered = buffered;
        true
    }

    pub fn push(&mut self, packet: Packet, sent: Option<SentFrame>) -> Result<(), Error> {
        let lane = self.capacity(&packet)?;
        if lane == 0 {
            self.trailing_motion = match &packet {
                Packet::PointerMove(p) => Some((p.desktop_epoch, p.stream_id)),
                _ => None,
            };
        }
        let queue = &mut self.queues[lane];
        if lane == 1 && queue.len() == 16 {
            // Never discard the tail of a message already on the wire.
            let oldest = usize::from(queue.front().is_some_and(|p| p.pos != 0));
            if let Some(old) = queue.remove(oldest) {
                self.buffered -= old.bytes.len();
            }
        }
        let bytes = packet.encode();
        self.buffered += bytes.len();
        queue.push_back(Pending {
            tag: packet.tag(),
            bytes,
            pos: 0,
            sent,
        });
        Ok(())
    }

    pub fn pop(&mut self) -> Option<(Vec<u8>, Option<SentFrame>)> {
        if !self.prefaced {
            self.prefaced = true;
            return Some((MAGIC.to_vec(), None));
        }
        let queue = self.queues.iter_mut().find(|q| !q.is_empty())?;
        let pending = queue.front_mut()?;
        let n = (pending.bytes.len() - pending.pos).min(FRAGMENT);
        let end = pending.pos + n;
        let more = end != pending.bytes.len();
        let mut chunk = Vec::with_capacity(5 + n);
        chunk.push(pending.tag | if more { MORE } else { 0 });
        chunk.extend_from_slice(&(n as u32).to_be_bytes());
        chunk.extend_from_slice(&pending.bytes[pending.pos..end]);
        pending.pos = end;
        let sent = if more {
            None
        } else {
            self.buffered -= pending.bytes.len();
            queue.pop_front()?.sent
        };
        Some((chunk, sent))
    }
}
