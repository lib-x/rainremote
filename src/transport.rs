use crate::{Endpoint, Error};
use std::{
    fmt,
    io::{self, Read, Write},
    time::Duration,
};
use zeroize::Zeroizing;

const BATCH: usize = 16;
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// Adapter for a caller-supplied, authenticated **nonblocking** `Read + Write` stream.
///
/// `WouldBlock` preserves one unwritten fragment. No network listener is created;
/// pass TLS or another authenticated and encrypted channel for off-device traffic.
/// Async/message-oriented applications can instead drive [`Endpoint`] directly.
pub struct Connection<E, T> {
    endpoint: E,
    stream: T,
    pending: Zeroizing<Vec<u8>>,
    offset: usize,
    terminal: bool,
    flushing: bool,
    blocked: Duration,
    done: bool,
}

impl<E, T> fmt::Debug for Connection<E, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("pending_bytes", &(self.pending.len() - self.offset))
            .finish_non_exhaustive()
    }
}

impl<E: Endpoint, T: Read + Write> Connection<E, T> {
    /// Attach an endpoint and take ownership of its ordered byte stream.
    pub fn new(endpoint: E, stream: T) -> Self {
        Self {
            endpoint,
            stream,
            pending: Zeroizing::default(),
            offset: 0,
            terminal: false,
            flushing: false,
            blocked: Duration::ZERO,
            done: false,
        }
    }
    /// Session control, including capture, input and local shutdown.
    pub fn endpoint(&mut self) -> &mut E {
        &mut self.endpoint
    }
    /// Transport access for readiness registration and socket options, not direct I/O.
    pub fn stream(&self) -> &T {
        &self.stream
    }

    /// Drive once with elapsed monotonic time. Repeat on readiness and timer ticks, even
    /// during prompts. A batch is bounded; call again if work may remain. `true` means
    /// discard the connection, not that the remote peer received a final Bye.
    ///
    /// # Errors
    /// On protocol error call again to drain Bye. On transport failure discard the stream.
    /// A write or flush stalled for five seconds is a transport failure.
    pub fn step(&mut self, elapsed: Duration) -> Result<bool, Error> {
        if self.done {
            return Ok(true);
        }
        if self.flushing || self.offset < self.pending.len() {
            self.blocked = self.blocked.saturating_add(elapsed);
            if self.blocked >= WRITE_TIMEOUT {
                return self.disconnected(io::ErrorKind::TimedOut.into());
            }
        }
        if self.endpoint.closed().is_none() {
            self.endpoint.advance(elapsed)?;
            let mut buf = Zeroizing::new([0; 16 * 1024]);
            for _ in 0..BATCH {
                match self.stream.read(&mut buf[..]) {
                    Ok(0) => self.endpoint.eof()?,
                    Ok(n) => self.endpoint.receive(&buf[..n])?,
                    Err(e) if stalled(&e) => break,
                    Err(e) => return self.disconnected(e),
                }
                if self.endpoint.closed().is_some() {
                    break;
                }
            }
        }
        if self.endpoint.closed().is_some()
            && !self.terminal
            && (self.offset < self.pending.len() || self.flushing)
        {
            // The transport may already hold half a header or a sensitive message. Do not
            // resume stale input/media or splice a Bye into a partially written frame.
            self.done = true;
            self.pending = Zeroizing::default();
            self.offset = 0;
            return Ok(true);
        }
        if self.flushing && !self.flush()? {
            return Ok(false);
        }
        let mut drained = false;
        for _ in 0..BATCH {
            if self.offset == self.pending.len() {
                let Some(chunk) = self.endpoint.next_chunk() else {
                    drained = true;
                    break;
                };
                self.terminal = self.endpoint.closed().is_some();
                self.pending = Zeroizing::new(chunk);
                self.offset = 0;
            }
            match self.stream.write(&self.pending[self.offset..]) {
                Ok(0) => return self.disconnected(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.blocked = Duration::ZERO;
                    self.offset += n;
                    if self.offset == self.pending.len() {
                        self.pending = Zeroizing::default();
                        self.offset = 0;
                    }
                }
                Err(e) if stalled(&e) => break,
                Err(e) => return self.disconnected(e),
            }
        }
        self.done = self.flush()? && drained && self.endpoint.closed().is_some();
        Ok(self.done)
    }
    fn flush(&mut self) -> Result<bool, Error> {
        match self.stream.flush() {
            Ok(()) => {
                self.flushing = false;
                if self.offset == self.pending.len() {
                    self.blocked = Duration::ZERO;
                }
                Ok(true)
            }
            Err(e) if stalled(&e) => {
                self.flushing = true;
                Ok(false)
            }
            Err(e) => self.disconnected(e),
        }
    }
    fn disconnected(&mut self, cause: io::Error) -> Result<bool, Error> {
        self.done = true;
        self.pending = Zeroizing::default();
        self.offset = 0;
        self.endpoint.close()?;
        Err(Error::Transport(cause))
    }
}

fn stalled(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}
