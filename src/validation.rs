use crate::{
    Error, Packet,
    proto::{self, Capability as C, Codec, DesktopMode, Strategy, TouchPhase},
};

pub(crate) fn identity(identity: &str) -> Result<(), Error> {
    if identity.len() > 1024 || identity.trim().is_empty() || identity.chars().any(char::is_control)
    {
        Err(Error::Denied)
    } else {
        Ok(())
    }
}

pub(crate) fn budget(request: u32, local: u32) -> u32 {
    if request == 0 {
        local
    } else {
        request.min(local)
    }
}

fn check(valid: bool) -> Result<(), Error> {
    valid
        .then_some(())
        .ok_or(Error::Protocol("invalid message fields"))
}

pub(crate) fn size(s: &proto::Size) -> bool {
    (1..=8192).contains(&s.width)
        && (1..=8192).contains(&s.height)
        && s.scale.is_finite()
        && s.scale >= 0.0
}

pub(crate) fn stream(id: u32, caps: u64) -> Result<usize, Error> {
    check(id < 4)?;
    if id != 0 {
        require(caps, C::MultiStream)?;
    }
    Ok(id as usize)
}

fn require(mask: u64, cap: C) -> Result<(), Error> {
    if mask & cap.mask() == 0 {
        return Err(Error::Unsupported);
    }
    Ok(())
}

fn codecs(list: &[i32]) -> bool {
    (1..=32).contains(&list.len()) && list.iter().any(|&id| id > 0 && Codec::try_from(id).is_ok())
}

pub(crate) fn open(o: &proto::OpenSession) -> Result<(), Error> {
    check(
        o.max_in_flight <= 64
            && o.max_fps <= 480
            && codecs(&o.decoders)
            && o.viewport.as_ref().is_none_or(size)
            && Strategy::try_from(o.strategy).is_ok()
            && DesktopMode::try_from(o.desktop).is_ok()
            && o.output
                .as_ref()
                .is_none_or(|s| !s.is_empty() && s.len() <= 1024)
            && (!o.standby || (o.desktop() == DesktopMode::Virtual && o.output.is_none())),
    )
}

pub(crate) fn access(o: &proto::OpenSession) -> Result<(), Error> {
    if o.read_only && (o.standby || o.desktop() == DesktopMode::Virtual || o.output.is_some()) {
        return Err(Error::Denied);
    }
    Ok(())
}

pub(crate) fn ready(r: &proto::SessionReady, o: &proto::OpenSession) -> Result<Codec, Error> {
    check(
        r.picture.as_ref().is_some_and(size)
            && r.desktop_epoch != 0
            && (1..=budget(o.max_in_flight, 64)).contains(&r.frame_window)
            && (1..=budget(o.max_fps, 480)).contains(&r.max_fps)
            && (1..=budget(o.max_bitrate_bps, u32::MAX)).contains(&r.max_bitrate_bps)
            && DesktopMode::try_from(r.desktop).is_ok()
            && (o.desktop == r.desktop
                || (o.desktop() == DesktopMode::Unspecified
                    && r.desktop() == DesktopMode::Physical))
            && (!o.read_only || r.read_only)
            && (!r.read_only || (!r.standby && r.desktop() != DesktopMode::Virtual))
            && codecs(&r.encoders)
            && (!r.standby || o.standby),
    )?;
    o.decoders
        .iter()
        .filter(|id| r.encoders.contains(id))
        .filter_map(|&id| Codec::try_from(id).ok())
        .find(|codec| *codec != Codec::Unspecified)
        .ok_or(Error::Unsupported)
}

fn point(x: f64, y: f64) -> bool {
    (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)
}

pub(crate) fn input_epoch(packet: &Packet) -> Option<u64> {
    use Packet::*;
    Some(match packet {
        PointerMove(e) => e.desktop_epoch,
        PointerDelta(e) => e.desktop_epoch,
        PointerButton(e) => e.desktop_epoch,
        Key(e) => e.desktop_epoch,
        KeyChord(e) => e.desktop_epoch,
        Wheel(e) => e.desktop_epoch,
        Text(e) => e.desktop_epoch,
        Pen(e) => e.desktop_epoch,
        Touch(e) => e.desktop_epoch,
        Gamepad(e) => e.desktop_epoch,
        _ => return None,
    })
}

/// Validate before dispatching to the OS, even if the client already validated locally.
pub(crate) fn from_client(p: &Packet, caps: u64, ready: &proto::SessionReady) -> Result<(), Error> {
    use Packet::*;
    let exclusive = input_epoch(p).is_some()
        || matches!(
            p,
            ReleaseAll(_)
                | Clipboard(_)
                | SelectDisplay(_)
                | ViewportRequest(_)
                | FileStart(_)
                | FileEntry(_)
                | FileData(_)
                | FileEnd(_)
                | MicPacket(_)
        )
        || matches!(p, AudioControl(a) if a.microphone);
    if exclusive && ready.read_only {
        return Err(crate::Error::Denied);
    }
    match p {
        PointerMove(v) => {
            stream(v.stream_id, caps)?;
            check(point(v.x, v.y))
        }
        PointerDelta(_) => require(caps, C::PointerDelta),
        PointerButton(v) => check(v.button < 3),
        Key(v) => check((1..=767).contains(&v.evdev_code)),
        KeyChord(v) => check(
            (1..=8).contains(&v.evdev_codes.len())
                && v.evdev_codes
                    .iter()
                    .enumerate()
                    .all(|(i, k)| (1..=767).contains(k) && !v.evdev_codes[..i].contains(k)),
        ),
        Wheel(v) => check(v.dx.abs() <= 1000.0 && v.dy.abs() <= 1000.0),
        Text(v) => check(
            v.text.len() <= 16 * 1024
                && v.text
                    .chars()
                    .all(|c| !c.is_control() || matches!(c, '\n' | '\r' | '\t')),
        ),
        ReleaseAll(_) => Ok(()),
        Gamepad(v) => {
            require(caps, C::Gamepad)?;
            check(
                v.pad < 4
                    && match v.kind {
                        0 => v.index < 17 && (0.0..=1.0).contains(&v.value),
                        1 => v.index < 4 && v.value.abs() <= 1.0,
                        2 => v.value == 0.0 || v.value == 1.0,
                        _ => false,
                    },
            )
        }
        Pen(v) => {
            require(caps, C::Pen)?;
            check(
                (0.0..=1.0).contains(&v.pressure)
                    && v.tilt_x.unsigned_abs() <= 90
                    && v.tilt_y.unsigned_abs() <= 90
                    && (0.0..=359.0).contains(&v.twist),
            )
        }
        Touch(v) => {
            require(caps, C::Touch)?;
            stream(v.stream_id, caps)?;
            check(v.contact_id < 16 && v.phase() != TouchPhase::Unspecified && point(v.x, v.y))
        }
        SelectDisplay(v) => {
            require(caps, C::Displays)?;
            displays(&v.ids, caps)
        }
        ViewportRequest(v) => {
            require(caps, C::Viewport)?;
            check(v.id != 0 && (v.restore || v.size.as_ref().is_some_and(size)))
        }
        Clipboard(v) if v.response_to != 0 => {
            Err(crate::Error::Protocol("unexpected clipboard response"))
        }
        ClipboardRequest(v) => {
            require(caps, C::Clipboard)?;
            check(v.id != 0)
        }
        ClipboardMirror(_) => {
            require(caps, C::Clipboard)?;
            require(caps, C::ClipboardMirror)
        }
        AudioControl(v) => {
            require(caps, C::Audio)?;
            if v.microphone {
                require(caps, C::Microphone)?;
            }
            Ok(())
        }
        MicPacket(v) => {
            require(caps, C::Microphone)?;
            check(!v.opus.is_empty() && v.pts_us >= 0)
        }
        ViewerStats(v) => {
            require(caps, C::Stats)?;
            check(v.refresh_hz <= 480)
        }
        NetworkFeedback(v) => {
            require(caps, C::Adaptive)?;
            check(v.report_id != 0 && v.loss_per_mille.is_none_or(|n| n <= 1000))
        }
        VideoPreference(v) => check(
            v.max_size.as_ref().is_none_or(size)
                && v.max_in_flight <= 64
                && v.max_fps <= 480
                && Strategy::try_from(v.strategy).is_ok()
                && (v.decoders.is_empty() || codecs(&v.decoders)),
        ),
        KeyframeRequest(v) => stream(v.stream_id, caps).map(|_| ()),
        _ => common(p, caps, C::FilesUpload, C::FilesDownload),
    }
}

pub(crate) fn from_host(p: &Packet, caps: u64) -> Result<(), Error> {
    use Packet::*;
    match p {
        DesktopList(_) => require(caps, C::DesktopList),
        DisplayList(v) => {
            require(caps, C::Displays)?;
            displays(&v.shown, caps)?;
            check(
                (1..=128).contains(&v.displays.len())
                    && v.displays.iter().enumerate().all(|(i, d)| {
                        !d.id.is_empty()
                            && d.id != "*"
                            && d.mode.as_ref().is_some_and(size)
                            && !v.displays[..i].iter().any(|p| p.id == d.id)
                    })
                    && v.shown
                        .iter()
                        .all(|id| id == "*" || v.displays.iter().any(|d| d.id == *id)),
            )
        }
        ViewportResult(v) => {
            require(caps, C::Viewport)?;
            check(v.id != 0 && (!v.error.is_empty() || v.actual.as_ref().is_some_and(size)))
        }
        HostStats(v) => {
            require(caps, C::Stats)?;
            check(v.capture_fps.is_finite() && v.capture_fps >= 0.0)
        }
        AudioPacket(v) => {
            require(caps, C::Audio)?;
            check(!v.opus.is_empty() && v.pts_us >= 0)
        }
        CursorShape(v) => {
            require(caps, C::Cursor)?;
            check(
                v.id != 0
                    && v.width <= 256
                    && v.height <= 256
                    && v.hot_x < v.width
                    && v.hot_y < v.height
                    && !v.png.is_empty(),
            )
        }
        CursorPosition(v) => {
            require(caps, C::Cursor)?;
            stream(v.stream_id, caps)?;
            check(point(v.x, v.y))
        }
        Clipboard(v) if v.paste || v.desktop_epoch != 0 => Err(crate::Error::Denied),
        _ => common(p, caps, C::FilesDownload, C::FilesUpload),
    }
}

fn displays(ids: &[String], caps: u64) -> Result<(), Error> {
    if ids.len() > 1 {
        require(caps, C::MultiStream)?;
    }
    check(
        (1..=4).contains(&ids.len())
            && ids.iter().enumerate().all(|(i, id)| {
                !id.is_empty() && (ids.len() == 1 || id != "*") && !ids[..i].contains(id)
            }),
    )
}

fn common(p: &Packet, caps: u64, files: C, results: C) -> Result<(), Error> {
    match p {
        Packet::Clipboard(v) => {
            require(caps, C::Clipboard)?;
            if !v.html.is_empty() || !v.png.is_empty() {
                require(caps, C::ClipboardRich)?;
            }
            check(
                v.id != 0
                    && v.text.len() <= 65536
                    && v.html.len() <= 65536
                    && v.png.len() <= 8 * 1024 * 1024,
            )
        }
        Packet::ClipboardResult(v) => {
            require(caps, C::Clipboard)?;
            check(v.id != 0)
        }
        Packet::FileStart(v) => {
            if v.to_clipboard {
                require(caps, C::Clipboard)?;
            }
            require(caps, files)
        }
        Packet::FileEntry(_) | Packet::FileData(_) | Packet::FileEnd(_) => require(caps, files),
        Packet::FileAccept(_) | Packet::FileResult(_) => require(caps, results),
        Packet::Error(_) => Ok(()),
        _ => Err(Error::Protocol("unexpected message type or direction")),
    }
}
