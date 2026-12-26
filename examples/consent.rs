//! Exercise both approval paths using a private in-process stream and a synthetic canvas.
//! No network listener, system capture, input device, credential, or GUI is required.
use rainremote::{
    Access, Capture, CaptureRequest, ClientStatus, ConsentDecision, ConsentMode, ConsentRequest,
    Endpoint, Error, Frame, Host, HostPlatform, Opening, Peer,
    desktop::{JpegViewer, RgbImage},
    proto::{Capability, Codec, OpenSession, SessionReady, Size},
};
use std::io;

const SIZE: Size = Size {
    width: 320,
    height: 180,
    scale: 1.0,
};
struct Canvas;
impl HostPlatform for Canvas {
    fn open(&mut self, _: &Peer, request: &OpenSession) -> io::Result<Opening> {
        if !request.read_only || !request.decoders.contains(&i32::from(Codec::Jpeg)) {
            return Err(io::ErrorKind::Unsupported.into());
        }
        Ok(Opening::Ready(SessionReady {
            picture: Some(SIZE),
            encoders: vec![Codec::Jpeg.into()],
            read_only: true,
            ..Default::default()
        }))
    }
}
impl Capture for Canvas {
    fn capture(&mut self, request: CaptureRequest) -> io::Result<Option<Frame>> {
        let image = RgbImage::from_fn(SIZE.width, SIZE.height, |x, y| {
            image::Rgb([(x / 2) as u8, y as u8, 95])
        });
        let mut data = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, request.quality.jpeg_quality)
            .encode_image(&image)
            .map_err(io::Error::other)?;
        Ok(Some(Frame {
            size: SIZE,
            key: true,
            data,
        }))
    }
}

// The in-memory channel is synchronous. In a real event loop use advance(delta) on
// both endpoints and keep processing I/O even when the user has not answered.
fn exchange(a: &mut dyn Endpoint, b: &mut dyn Endpoint) -> Result<(), Error> {
    loop {
        let mut idle = true;
        while let Some(bytes) = a.next_chunk() {
            b.receive(&bytes)?;
            idle = false;
        }
        while let Some(bytes) = b.next_chunk() {
            a.receive(&bytes)?;
            idle = false;
        }
        if idle {
            return Ok(());
        }
    }
}
fn main() -> Result<(), Error> {
    let authority = Host::new().with_consent(|r: &ConsentRequest| {
        if r.identity == "local-wall-display"
            && r.access() == Access::View
            && r.capabilities() & !Capability::Adaptive.mask() == 0
        {
            ConsentMode::Unattended
        } else {
            ConsentMode::default()
        }
    });
    // Two different simulated surfaces. Reuse each authority across all its connections.
    let viewer_desktop = Host::new();
    // Identity is known locally here. On a network bind both identities to the verified
    // channel or use require_login / client_with_login on a server-authenticated channel.
    for name in ["local-reviewer", "local-wall-display"] {
        let mut session = authority.accept(Peer::new(name, Access::View)?, Canvas);
        let mut client = viewer_desktop.context().client(
            "local-canvas",
            JpegViewer::new(|rgb| {
                println!("presented {}×{}", rgb.width(), rgb.height());
                Ok(())
            }),
            OpenSession {
                read_only: true,
                decoders: vec![Codec::Jpeg.into()],
                capabilities: Some(Capability::Adaptive.mask()),
                ..Default::default()
            },
        )?;
        exchange(&mut client, &mut session)?;
        if let Some(prompt) = session.pending_consent().cloned() {
            assert_eq!(name, "local-reviewer");
            assert!(matches!(
                client.status(),
                ClientStatus::AwaitingApproval { .. }
            ));
            println!(
                "{} requests {:?}; simulate a local view-only click",
                prompt.identity,
                prompt.access()
            );
            // In an app: post the snapshot to the UI, later pass the ORIGINAL id back.
            session.respond(&prompt.id, ConsentDecision::ViewOnly)?;
            exchange(&mut session, &mut client)?;
        } else {
            assert_eq!(name, "local-wall-display");
            println!("pre-approved view-only display");
        }
        assert!(client.ready().is_some_and(|r| r.read_only));
        let local = viewer_desktop.context().snapshot();
        assert_eq!(local.sessions[0].identity.as_ref(), "local-canvas");
        assert_eq!(local.controlling().next(), None);
        assert_eq!(authority.context().snapshot().controlled_by(), None);
        assert!(session.capture(0)?);
        exchange(&mut session, &mut client)?;
        client.close()?;
        exchange(&mut client, &mut session)?;
        assert!(authority.context().snapshot().sessions.is_empty());
        assert!(viewer_desktop.context().snapshot().sessions.is_empty());
    }
    Ok(())
}
