use rainremote::{Client, ClientPlatform, Connection, Endpoint, Error, Presentation, proto::*};
use std::{
    io::{self, Read, Write},
    time::Duration,
};

struct Viewer;
impl ClientPlatform for Viewer {
    fn present(&mut self, _: &VideoConfig, _: VideoFrame) -> io::Result<Presentation> {
        unreachable!()
    }
}
fn client() -> Client<Viewer> {
    Client::new(
        Viewer,
        OpenSession {
            decoders: vec![Codec::Jpeg.into()],
            ..Default::default()
        },
    )
    .unwrap()
}
#[derive(Default)]
struct Stream {
    sent: Vec<u8>,
    input: &'static [u8],
    eof: bool,
    stopped: bool,
    writes: usize,
    flushes: usize,
    flushing: bool,
}
impl Write for Stream {
    fn write(&mut self, b: &[u8]) -> io::Result<usize> {
        self.writes += 1;
        if self.stopped || self.writes.is_multiple_of(3) {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.sent.push(b[0]);
        Ok(1)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.flushes += 1;
        if self.flushing || self.flushes.is_multiple_of(3) {
            Err(io::ErrorKind::WouldBlock.into())
        } else {
            Ok(())
        }
    }
}
impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.input.is_empty() && !self.eof {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        self.input.read(&mut buf[..1])
    }
}
const TICK: Duration = Duration::from_millis(1);
#[test]
fn fragmented_nonblocking_writes_and_flushes_preserve_order() {
    let mut io = Connection::new(
        client(),
        Stream {
            input: b"RRP1",
            ..Default::default()
        },
    );
    let mut reference = client();
    reference.receive(b"RRP1").unwrap();
    let mut bytes = vec![];
    while let Some(chunk) = reference.next_chunk() {
        bytes.extend(chunk);
    }
    for _ in 0..150 {
        assert!(!io.step(TICK).unwrap());
    }
    assert_eq!(io.stream().sent, bytes);
    io.endpoint().close().unwrap();
    reference.close().unwrap();
    bytes.extend(reference.next_chunk().unwrap());
    for _ in 0..20 {
        if io.step(TICK).unwrap() {
            break;
        }
    }
    assert!(io.step(TICK).unwrap());
    assert_eq!(io.stream().sent, bytes);
}
#[test]
fn never_finish_a_cancelled_fragment() {
    let mut io = Connection::new(
        client(),
        Stream {
            input: b"RRP1",
            ..Default::default()
        },
    );
    assert!(!io.step(TICK).unwrap());
    assert_eq!(io.stream().sent, b"RR");
    io.endpoint().close().unwrap();
    assert!(io.step(TICK).unwrap());
    assert_eq!(io.stream().sent, b"RR");
}
#[test]
fn stalled_write_and_flush_terminate_and_cleanup() {
    for flushing in [true, false] {
        let mut io = Connection::new(
            client(),
            Stream {
                flushing,
                stopped: !flushing,
                ..Default::default()
            },
        );
        assert!(!io.step(TICK).unwrap());
        assert!(
            matches!(io.step(Duration::from_secs(5)), Err(Error::Transport(e)) if e.kind()==io::ErrorKind::TimedOut)
        );
        assert!(io.endpoint().closed().is_some());
        assert!(io.step(TICK).unwrap());
    }
}
#[test]
fn truncated_input_fails_even_at_eof() {
    let mut io = Connection::new(
        client(),
        Stream {
            input: b"RRP1\x02\0",
            eof: true,
            ..Default::default()
        },
    );
    assert!(matches!(io.step(TICK), Err(Error::Protocol(_))));
    assert_eq!(io.endpoint().closed(), Some(Code::Protocol));
}
