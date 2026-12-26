//! Transfer validation happens before platform callbacks; this module never opens a path.
use crate::{
    ConsentId, Error, Packet,
    proto::{FileAccept, FileResult, FileStart, MessageType},
    wire::Outbox,
};
use std::collections::HashMap;

/// Validate an RRP relative path, including Windows device names on all platforms.
/// This is lexical validation only. A storage backend must also prevent symlink traversal,
/// collisions after filesystem normalization and overwriting existing entries.
///
/// # Errors
/// Returns a protocol error on any unsafe or non-portable component.
pub fn validate_path(path: &str) -> Result<(), Error> {
    if path.len() > 2048 {
        return Err(Error::TooLarge);
    }
    for (depth, part) in path.split('/').enumerate() {
        let base = part
            .split('.')
            .next()
            .unwrap_or_default()
            .trim_end()
            .to_ascii_uppercase();
        let device = matches!(
            base.as_str(),
            "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
        ) || base
            .strip_prefix("COM")
            .or_else(|| base.strip_prefix("LPT"))
            .is_some_and(|n| {
                matches!(
                    n,
                    "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            });
        if depth >= 48
            || part.is_empty()
            || part.len() > 255
            || part.ends_with([' ', '.'])
            || device
            || part.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
            || part.chars().any(char::is_control)
        {
            return Err(Error::Protocol("invalid file path"));
        }
    }
    Ok(())
}

#[derive(Default)]
struct Transfer {
    remaining: u64,
    entry_remaining: u64,
    count: u32,
    entries: HashMap<String, bool>,
    accepted: bool,
    ended: bool,
    aborted: bool,
}

#[derive(Default)]
struct Lane {
    id: u32,
    active: Option<Transfer>,
    cancelled: bool,
}

impl Lane {
    fn current(&mut self, id: u32) -> Result<&mut Transfer, Error> {
        self.active
            .as_mut()
            .filter(|t| id == self.id && t.accepted && !t.ended)
            .ok_or(Error::Protocol("invalid transfer sequence"))
    }
    fn message(&mut self, p: &Packet) -> Result<bool, Error> {
        if self.cancelled
            && match p {
                Packet::FileEntry(v) => v.id == self.id,
                Packet::FileData(v) => v.id == self.id,
                Packet::FileEnd(v) => v.id == self.id,
                _ => false,
            }
        {
            return Ok(false);
        }
        match p {
            Packet::FileStart(v) => {
                if self.active.is_some()
                    || v.id <= self.id
                    || !(1..=4096).contains(&v.count)
                    || v.total > 64 << 30
                {
                    return Err(Error::Protocol("invalid transfer start"));
                }
                self.id = v.id;
                self.cancelled = false;
                self.active = Some(Transfer {
                    remaining: v.total,
                    count: v.count,
                    ..Default::default()
                });
            }
            Packet::FileAccept(v) => {
                let transfer = self
                    .active
                    .as_mut()
                    .filter(|t| v.id == self.id && !t.accepted)
                    .ok_or(Error::Protocol("unexpected file acceptance"))?;
                transfer.accepted = true;
            }
            Packet::FileEntry(v) => {
                let t = self.current(v.id)?;
                validate_path(&v.path)?;
                if t.entry_remaining != 0
                    || t.count == 0
                    || v.size > t.remaining
                    || v.dir && v.size != 0
                    || v.mode > 0o777
                    || t.entries.contains_key(&v.path)
                    || v.path
                        .rsplit_once('/')
                        .is_some_and(|(parent, _)| t.entries.get(parent) != Some(&true))
                {
                    return Err(Error::Protocol("invalid file entry"));
                }
                t.entries.insert(v.path.clone(), v.dir);
                t.entry_remaining = v.size;
                t.remaining -= v.size;
                t.count -= 1;
            }
            Packet::FileData(v) => {
                let t = self.current(v.id)?;
                if !(1..=16_000).contains(&v.data.len()) || v.data.len() as u64 > t.entry_remaining
                {
                    return Err(Error::Protocol("file data exceeds announced length"));
                }
                t.entry_remaining -= v.data.len() as u64;
            }
            Packet::FileEnd(v) => {
                let t = self.current(v.id)?;
                if v.error.is_empty()
                    && (t.entry_remaining != 0 || t.remaining != 0 || t.count != 0)
                {
                    return Err(Error::Protocol("incomplete file transfer"));
                }
                t.ended = true;
                t.aborted = !v.error.is_empty();
            }
            Packet::FileResult(v) => {
                if v.id != self.id
                    || self
                        .active
                        .as_ref()
                        .is_none_or(|t| v.error.is_empty() && (!t.ended || t.aborted))
                {
                    return Err(Error::Protocol("invalid transfer receipt"));
                }
                self.cancelled = !v.error.is_empty();
                self.active = None;
            }
            _ => (),
        }
        Ok(true)
    }
}

// One in-flight operation per direction and service. Never deliver the same paste twice.
#[derive(Default)]
struct Receipt {
    id: u64,
    pending: bool,
}
impl Receipt {
    fn start(&mut self, id: u64) -> Result<(), Error> {
        if self.pending || id <= self.id {
            return Err(Error::Protocol("operation already pending or replayed"));
        }
        self.id = id;
        self.pending = true;
        Ok(())
    }
    fn finish(&mut self, id: u64) -> Result<(), Error> {
        if !self.pending || self.id != id {
            return Err(Error::Protocol("unexpected receipt"));
        }
        self.pending = false;
        Ok(())
    }
}

#[derive(Default)]
struct Direction {
    files: Lane,
    clipboard: Receipt,
    request: Receipt,
    viewport: Receipt,
    cursor: u64,
}
impl Direction {
    fn observe(&mut self, reverse: &mut Self, p: &Packet) -> Result<bool, Error> {
        match p {
            Packet::FileAccept(_) | Packet::FileResult(_) => return reverse.files.message(p),
            Packet::Clipboard(v) => {
                if v.response_to != 0
                    && (!reverse.request.pending || v.response_to != reverse.request.id)
                {
                    return Err(Error::Protocol("unsolicited clipboard response"));
                }
                self.clipboard.start(v.id)?;
                if v.response_to != 0 {
                    reverse.request.finish(v.response_to)?;
                }
            }
            Packet::ClipboardResult(v) => reverse.clipboard.finish(v.id)?,
            Packet::ClipboardRequest(v) => self.request.start(v.id)?,
            Packet::Error(v) if v.request_id != 0 => reverse.request.finish(v.request_id)?,
            Packet::ViewportRequest(v) => self.viewport.start(v.id)?,
            Packet::ViewportResult(v) => reverse.viewport.finish(v.id)?,
            Packet::CursorShape(v) => self.cursor = v.id,
            Packet::CursorPosition(v)
                if v.visible && !v.baked && (v.shape_id == 0 || v.shape_id != self.cursor) =>
            {
                return Err(Error::Protocol("unknown cursor shape"));
            }
            _ => return self.files.message(p),
        }
        Ok(true)
    }
}

/// An inbound file offer, before any paths or data. Use its local ID for asynchronous UI.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct FileOffer {
    /// Unique local prompt ID, not the reusable wire transfer number.
    pub id: ConsentId,
    /// Untrusted number of entries, total bytes and clipboard intent.
    pub file: FileStart,
}
/// Local response to a file offer. Neither response is a storage commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileDecision {
    /// A storage sink is available and policy allows this transfer.
    Accept,
    /// Refuse without disclosing local filesystem details.
    Decline,
}

#[derive(Default)]
pub(crate) struct Transfers {
    pub offer: Option<FileOffer>,
    inbound: Direction,
    outbound: Direction,
}
impl Transfers {
    pub fn response(&self, id: &ConsentId, decision: FileDecision) -> Result<Packet, Error> {
        let id = self
            .offer
            .as_ref()
            .filter(|o| o.id == *id)
            .ok_or(Error::StaleConsent)?
            .file
            .id;
        Ok(match decision {
            FileDecision::Accept => FileAccept { id }.into(),
            FileDecision::Decline => FileResult {
                id,
                error: "declined".into(),
            }
            .into(),
        })
    }
    pub fn receive(&mut self, p: &Packet, tx: &Outbox) -> Result<bool, Error> {
        use MessageType as M;
        let prerequisite = match p {
            Packet::FileAccept(_) => Some(M::FileStart),
            Packet::FileEntry(_) | Packet::FileData(_) | Packet::FileEnd(_) => Some(M::FileAccept),
            Packet::FileResult(v) if v.error.is_empty() => Some(M::FileEnd),
            Packet::FileResult(_) => Some(M::FileStart),
            Packet::ClipboardResult(_) => Some(M::Clipboard),
            Packet::Clipboard(v) if v.response_to != 0 => Some(M::ClipboardRequest),
            Packet::Error(v) if v.request_id != 0 => Some(M::ClipboardRequest),
            Packet::ViewportResult(_) => Some(M::ViewportRequest),
            _ => None,
        };
        if prerequisite.is_some_and(|tag| tx.queued(tag)) {
            return Err(Error::Protocol("response precedes request"));
        }
        let deliver = self.inbound.observe(&mut self.outbound, p)?;
        if let Packet::FileStart(file) = p {
            self.offer = Some(FileOffer {
                id: ConsentId::fresh(),
                file: *file,
            });
        }
        Ok(deliver)
    }
    pub fn send(&mut self, p: &Packet) -> Result<(), Error> {
        if self.outbound.observe(&mut self.inbound, p)? {
            if matches!(p, Packet::FileAccept(_) | Packet::FileResult(_)) {
                self.offer = None;
            }
            Ok(())
        } else {
            Err(Error::Protocol("transfer cancelled"))
        }
    }
}
