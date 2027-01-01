//! Linux XDG Desktop Portal adapter. One cancellable D-Bus connection per attempt.
//! A read-only request never instantiates the RemoteDesktop portal.
use super::{
    RgbImage,
    media::Pipeline,
    native::{Device, Switch},
};
use crate::proto::Size;
use ashpd::{
    desktop::{
        PersistMode, Session, SessionPortal,
        remote_desktop::{Axis, DeviceType, KeyState, RemoteDesktop, SelectDevicesOptions},
        screencast::{CursorMode, Screencast, SelectSourcesOptions, SourceType, Stream},
    },
    zbus,
};
use futures_util::StreamExt;
use std::{
    io,
    os::fd::{AsRawFd, OwnedFd},
    sync::mpsc as sync,
    thread,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

const INPUT_TIMEOUT: Duration = Duration::from_millis(500);

pub(super) struct Portal {
    source: SourceType,
    worker: Option<Worker>,
    screen: Option<Screen>,
}
struct Screen {
    pipeline: Pipeline,
    // The pipeline borrows the portal's restricted file descriptor. Drop it first.
    _fd: OwnedFd,
    last: RgbImage,
    fresh: bool,
}
struct Worker {
    control: bool,
    result: mpsc::Receiver<io::Result<Screen>>,
    input: mpsc::Sender<Command>,
    // Dropping this sender cancels the prompt or the ongoing session.
    _cancel: oneshot::Sender<()>,
    uncertain: bool,
}
struct Command {
    action: Action,
    reply: sync::SyncSender<()>,
}
enum Action {
    Move(f64, f64),
    Key(i32, KeyState),
    Button(i32, KeyState),
    Scroll(Axis, i32),
}
impl Worker {
    fn start(control: bool, source: SourceType) -> io::Result<Self> {
        let (cancel, stop) = oneshot::channel();
        let (tx, result) = mpsc::channel(1);
        let (input, mut rx) = mpsc::channel(1);
        thread::Builder::new()
            .name("rainremote-portal".into())
            .spawn(move || {
                let run = || {
                    let rt = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()?;
                    rt.block_on(async {
                        let result = tokio::select! {
                            biased;
                            _ = stop => Ok(()),
                            result = authorize(control, source, &tx, &mut rx) => result,
                        };
                        rx.close();
                        result
                    })
                };
                if let Err(error) = run() {
                    let _ = tx.try_send(Err(error));
                }
            })?;
        Ok(Self {
            control,
            result,
            input,
            _cancel: cancel,
            uncertain: false,
        })
    }
    fn send(&mut self, action: Action) -> io::Result<()> {
        if !self.control || self.uncertain {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let (reply, done) = sync::sync_channel(1);
        self.input
            .try_send(Command { action, reply })
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        if done.recv_timeout(INPUT_TIMEOUT).is_err() {
            // A missing reply does not mean no OS side effect. Never retry or hand off.
            self.uncertain = true;
            return Err(io::ErrorKind::TimedOut.into());
        }
        Ok(())
    }
}
impl Portal {
    pub fn monitor() -> Self {
        Self {
            source: SourceType::MONITOR,
            worker: None,
            screen: None,
        }
    }
    pub fn window() -> Self {
        Self {
            source: SourceType::WINDOW,
            ..Self::monitor()
        }
    }
    pub fn ready(&self) -> bool {
        self.screen.is_none()
            && self
                .worker
                .as_ref()
                .is_some_and(|w| !w.result.is_empty() || w.result.is_closed())
    }
    pub fn live(&self) -> bool {
        self.screen.as_ref().is_none_or(|s| {
            s.pipeline.live()
                && self
                    .worker
                    .as_ref()
                    .is_some_and(|w| !w.input.is_closed() && !w.uncertain)
        })
    }
    pub fn open(&mut self, control: bool) -> io::Result<Option<Size>> {
        if control && self.source != SourceType::MONITOR {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let Some(worker) = &mut self.worker else {
            self.worker = Some(Worker::start(control, self.source)?);
            return Ok(None);
        };
        if self.screen.is_some() || worker.control != control {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let screen = match worker.result.try_recv() {
            Ok(result) => result?,
            Err(mpsc::error::TryRecvError::Empty) => return Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
        };
        let size = Size {
            width: screen.last.width(),
            height: screen.last.height(),
            scale: 1.,
        };
        self.screen = Some(screen);
        if !self.live() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        Ok(Some(size))
    }
    pub fn close(&mut self) -> io::Result<()> {
        let unknown = self.worker.take().is_some_and(|w| w.uncertain);
        self.screen = None;
        if unknown {
            return Err(io::Error::other("portal input outcome unknown"));
        }
        Ok(())
    }
    pub fn capture(&mut self, keyframe: bool) -> io::Result<Option<&RgbImage>> {
        if !self.live() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let screen = self.screen.as_mut().ok_or(io::ErrorKind::NotConnected)?;
        if !screen.pipeline.latest(&mut screen.last)? && !keyframe && !screen.fresh {
            return Ok(None);
        }
        screen.fresh = false;
        Ok(Some(&screen.last))
    }
    fn send(&mut self, action: Action) -> io::Result<()> {
        if self.screen.is_none() {
            return Err(io::ErrorKind::NotConnected.into());
        }
        self.worker
            .as_mut()
            .ok_or(io::ErrorKind::NotConnected)?
            .send(action)
    }
}
impl Device for Portal {
    fn position(&mut self, x: f64, y: f64) -> io::Result<()> {
        self.send(Action::Move(x, y))
    }
    fn toggle(&mut self, switch: Switch, pressed: bool) -> io::Result<()> {
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        self.send(match switch {
            Switch::Key(code @ 1..=767) => Action::Key(code as i32, state),
            Switch::Button(button @ 0..=2) => {
                Action::Button([272, 274, 273][button as usize], state)
            }
            _ => return Err(io::ErrorKind::Unsupported.into()),
        })
    }
    fn scroll(&mut self, horizontal: bool, steps: i32) -> io::Result<()> {
        self.send(Action::Scroll(
            if horizontal {
                Axis::Horizontal
            } else {
                Axis::Vertical
            },
            steps,
        ))
    }
    fn text(&mut self, _text: &str) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}
fn portal_error(e: ashpd::Error) -> io::Error {
    if matches!(e, ashpd::Error::Response(_)) {
        io::ErrorKind::PermissionDenied.into()
    } else {
        io::Error::other(e)
    }
}
fn sources(source: SourceType) -> SelectSourcesOptions {
    // Persistence defaults to off. With a RemoteDesktop session, this option
    // belongs exclusively to SelectDevices, not ScreenCast.SelectSources.
    SelectSourcesOptions::default()
        .set_sources(source)
        .set_cursor_mode(CursorMode::EMBEDDED)
        .set_multiple(false)
}
async fn observe<T: SessionPortal>(
    session: &Session<T>,
    operation: impl Future<Output = io::Result<()>>,
) -> io::Result<()> {
    let closed = session.receive_closed().await.map_err(portal_error)?;
    tokio::pin!(closed);
    tokio::select! {
        biased;
        _=closed.next()=>Err(io::ErrorKind::PermissionDenied.into()),
        result=operation=>result,
    }
}
async fn authorize(
    control: bool,
    source: SourceType,
    tx: &mpsc::Sender<io::Result<Screen>>,
    rx: &mut mpsc::Receiver<Command>,
) -> io::Result<()> {
    gstreamer::init().map_err(io::Error::other)?;
    for name in ["pipewiresrc", "videoconvert", "appsink"] {
        if gstreamer::ElementFactory::find(name).is_none() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, name));
        }
    }
    let conn = zbus::Connection::session()
        .await
        .map_err(io::Error::other)?;
    let cast = Screencast::with_connection(conn.clone())
        .await
        .map_err(portal_error)?;
    if !control {
        let session = cast
            .create_session(Default::default())
            .await
            .map_err(portal_error)?;
        return observe(&session, async {
            cast.select_sources(&session, sources(source))
                .await
                .map_err(portal_error)?
                .response()
                .map_err(portal_error)?;
            let response = cast
                .start(&session, None, Default::default())
                .await
                .map_err(portal_error)?
                .response()
                .map_err(portal_error)?;
            let stream = selected_stream(response.streams(), source)?;
            let fd = cast
                .open_pipe_wire_remote(&session, Default::default())
                .await
                .map_err(portal_error)?;
            publish(tx, stream, fd).await?;
            // Keep the revocation subscription alive. No input is allowed.
            let _ = rx.recv().await;
            Ok(())
        })
        .await;
    }
    let remote = RemoteDesktop::with_connection(conn)
        .await
        .map_err(portal_error)?;
    let session = remote
        .create_session(Default::default())
        .await
        .map_err(portal_error)?;
    observe(&session, async {
        let devices = DeviceType::KEYBOARD | DeviceType::POINTER;
        let options = SelectDevicesOptions::default()
            .set_devices(devices)
            .set_persist_mode(PersistMode::DoNot);
        remote
            .select_devices(&session, options)
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        cast.select_sources(&session, sources(source))
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        let response = remote
            .start(&session, None, Default::default())
            .await
            .map_err(portal_error)?
            .response()
            .map_err(portal_error)?;
        if !response.devices().contains(devices) {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        let stream = selected_stream(response.streams(), source)?;
        let (width, height) = stream
            .size()
            .filter(|(w, h)| *w > 0 && *h > 0)
            .ok_or(io::ErrorKind::Unsupported)?;
        let fd = cast
            .open_pipe_wire_remote(&session, Default::default())
            .await
            .map_err(portal_error)?;
        publish(tx, stream, fd).await?;
        while let Some(cmd) = rx.recv().await {
            let result = match cmd.action {
                Action::Move(x, y) => {
                    remote
                        .notify_pointer_motion_absolute(
                            &session,
                            stream.pipe_wire_node_id(),
                            x * f64::from(width - 1),
                            y * f64::from(height - 1),
                            Default::default(),
                        )
                        .await
                }
                Action::Key(code, state) => {
                    remote
                        .notify_keyboard_keycode(&session, code, state, Default::default())
                        .await
                }
                Action::Button(button, state) => {
                    remote
                        .notify_pointer_button(&session, button, state, Default::default())
                        .await
                }
                Action::Scroll(axis, steps) => {
                    remote
                        .notify_pointer_axis_discrete(&session, axis, steps, Default::default())
                        .await
                }
            };
            result.map_err(portal_error)?;
            cmd.reply.send(()).map_err(|_| io::ErrorKind::BrokenPipe)?;
        }
        Ok(())
    })
    .await
}
fn selected_stream(streams: &[Stream], expected: SourceType) -> io::Result<&Stream> {
    let [stream] = streams else {
        return Err(io::ErrorKind::InvalidData.into());
    };
    // Legacy portals may omit the type for monitors. A window must be explicit.
    if stream.source_type().unwrap_or(SourceType::MONITOR) != expected
        || matches!(stream.pipe_wire_node_id(), 0 | u32::MAX)
    {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(stream)
}
async fn publish(
    tx: &mpsc::Sender<io::Result<Screen>>,
    stream: &Stream,
    fd: OwnedFd,
) -> io::Result<()> {
    // Use a non-reusable serial on newer portals. A legacy id is scoped to this fd.
    let target = stream.pipewire_serial().map_or_else(
        || format!("path={}", stream.pipe_wire_node_id()),
        |n| format!("target-object={n}"),
    );
    let pipeline = Pipeline::screen(&format!(
        "pipewiresrc fd={} {target} ! videoconvert ! video/x-raw,format=RGB",
        fd.as_raw_fd()
    ))?;
    let last = tokio::time::timeout(Duration::from_secs(10), async {
        let mut frame = RgbImage::default();
        loop {
            if pipeline.latest(&mut frame)? {
                break Ok::<_, io::Error>(frame);
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .map_err(|_| io::ErrorKind::TimedOut)??;
    tx.try_send(Ok(Screen {
        pipeline,
        _fd: fd,
        last,
        fresh: true,
    }))
    .map_err(|_| io::ErrorKind::BrokenPipe.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    type Channels = (
        Worker,
        mpsc::Sender<io::Result<Screen>>,
        mpsc::Receiver<Command>,
        oneshot::Receiver<()>,
    );
    fn channels() -> Channels {
        let (input, rx) = mpsc::channel(1);
        let (tx, result) = mpsc::channel(1);
        let (cancel, stop) = oneshot::channel();
        (
            Worker {
                control: true,
                result,
                input,
                _cancel: cancel,
                uncertain: false,
            },
            tx,
            rx,
            stop,
        )
    }
    #[test]
    fn unknown_input_fences_without_replay() {
        let (mut worker, _tx, mut rx, _stop) = channels();
        let consumer = thread::spawn(move || {
            let cmd = rx.blocking_recv().unwrap();
            assert!(matches!(cmd.action, Action::Key(30, KeyState::Pressed)));
            drop(cmd.reply);
            assert!(rx.blocking_recv().is_none());
        });
        assert!(worker.send(Action::Key(30, KeyState::Pressed)).is_err());
        assert!(worker.send(Action::Key(30, KeyState::Pressed)).is_err());
        let mut portal = Portal {
            worker: Some(worker),
            ..Portal::monitor()
        };
        assert!(portal.close().is_err());
        consumer.join().unwrap();
    }
    #[test]
    fn pending_scope_never_changes_and_close_cancels_prompt() {
        let (worker, tx, _rx, stop) = channels();
        let mut portal = Portal {
            worker: Some(worker),
            ..Portal::monitor()
        };
        assert!(!portal.ready());
        assert!(portal.open(true).unwrap().is_none());
        assert!(portal.open(false).is_err());
        assert!(portal.capture(true).is_err());
        assert!(portal.position(0.1, 0.2).is_err());
        portal.close().unwrap();
        assert!(stop.blocking_recv().is_err());
        assert!(tx.is_closed());
    }
    #[test]
    #[ignore = "requires GStreamer videotestsrc, no real desktop"]
    fn real_media_portal_cache_is_inaccessible_after_revocation() {
        gstreamer::init().unwrap();
        let (worker, tx, rx, _stop) = channels();
        let pipeline = Pipeline::screen(
            "videotestsrc is-live=true pattern=red ! video/x-raw,format=RGB,width=162,height=96,framerate=1/30",
        )
        .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut last = RgbImage::default();
        while !pipeline.latest(&mut last).unwrap() {
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(5));
        }
        let fd = std::fs::File::open("/dev/null").unwrap().into();
        let mut portal = Portal {
            worker: Some(worker),
            ..Portal::monitor()
        };
        assert!(
            tx.try_send(Ok(Screen {
                pipeline,
                _fd: fd,
                last,
                fresh: true
            }))
            .is_ok()
        );
        assert!(portal.ready());
        assert_eq!(portal.open(true).unwrap().unwrap().width, 162);
        assert!(!portal.ready());
        assert!(portal.capture(false).unwrap().unwrap().get_pixel(0, 0)[0] > 200);
        assert!(portal.capture(false).unwrap().is_none());
        assert!(portal.capture(true).unwrap().is_some());
        drop(rx);
        assert!(!portal.live());
        assert!(portal.capture(true).is_err());
        portal.close().unwrap();
    }
}
