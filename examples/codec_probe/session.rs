use super::common::exchange;
use rainremote::{
    Access, Capture, CaptureOutcome, CaptureRequest, Client, ClientPlatform, ConsentDecision,
    Endpoint, Frame, Host, HostPlatform, Opening, Peer,
    desktop::{DecodePolicy, EncodePolicy, GstEncoder, GstViewer, RgbEncoder, RgbImage},
    proto::{Codec, OpenSession, SessionReady, Size, VideoPreference},
};
use std::{cell::Cell, io, time::Duration};

const SIZE: Size = Size {
    width: 1280,
    height: 720,
    scale: 1.0,
};
// Twelve distinct colors catch repeated and out-of-order pictures even with lossy codecs.
fn color(index: u64) -> image::Rgb<u8> {
    let i = index as u8;
    image::Rgb([
        40 + 80 * (i % 3),
        60 + 120 * (i / 3 % 2),
        60 + 120 * (i / 6),
    ])
}

struct Canvas {
    encoder: GstEncoder,
    index: u64,
}
impl HostPlatform for Canvas {
    fn open(&mut self, _: &Peer, _: &OpenSession) -> io::Result<Opening> {
        Ok(Opening::Ready(SessionReady {
            picture: Some(SIZE),
            encoders: self
                .encoder
                .encoders()
                .iter()
                .copied()
                .map(i32::from)
                .collect(),
            read_only: true,
            ..Default::default()
        }))
    }
    fn close(&mut self) -> io::Result<()> {
        self.encoder.reset();
        Ok(())
    }
}
impl Capture for Canvas {
    fn capture(&mut self, req: CaptureRequest) -> io::Result<Option<Frame>> {
        let pixels = RgbImage::from_pixel(SIZE.width, SIZE.height, color(self.index));
        let frame = self.encoder.encode_owned(req, pixels)?;
        self.index += 1;
        Ok(Some(frame))
    }
}

pub(super) fn run(
    codec: Codec,
    policy: EncodePolicy,
    decode: DecodePolicy,
) -> Result<(), Box<dyn std::error::Error>> {
    let encoder = GstEncoder::with_policy(&[codec], policy).map_err(|e| {
        format!("{codec:?} {policy:?} encoder: {e}; check the codec feature, GStreamer plugins and device access")
    })?;
    let shown = Cell::new(0);
    let viewer = GstViewer::new(&[codec], decode, |rgb| {
        let index = shown.get();
        if rgb.dimensions() != (SIZE.width, SIZE.height)
            || rgb
                .get_pixel(100, 100)
                .0
                .into_iter()
                .zip(color(index).0)
                .any(|(a, b)| a.abs_diff(b) > 25)
        {
            return Err(io::Error::other(format!(
                "wrong picture at frame {}",
                index + 1
            )));
        }
        shown.set(index + 1);
        Ok(())
    })
    .map_err(|e| format!("{codec:?} {decode:?} decoder: {e}; check the codec feature, GStreamer plugins and device access"))?;
    let request = OpenSession {
        read_only: true,
        decoders: viewer.decoders(),
        ..Default::default()
    };
    let mut client = Client::new(viewer, request)?;
    let mut host = Host::new().accept(
        Peer::new("local-synthetic", Access::View)?,
        Canvas { encoder, index: 0 },
    );
    exchange(&mut client, &mut host)?;
    let prompt = host
        .pending_consent()
        .ok_or("expected local consent")?
        .id
        .clone();
    host.respond(&prompt, ConsentDecision::ViewOnly)?;
    exchange(&mut host, &mut client)?;

    println!("{codec:?} | synthetic 1280x720 | encode={policy:?} decode={decode:?}");
    let mut keys = 0;
    for seq in 1..=12 {
        // Simulated time for the session pacer. This is not a throughput benchmark.
        host.advance(Duration::from_millis(100))?;
        client.advance(Duration::from_millis(100))?;
        if seq == 4 {
            client.send(VideoPreference {
                max_bitrate_bps: 5_000_000,
                ..Default::default()
            })?;
        } else if seq == 7 {
            // Drop the decoder and all parameter sets before requesting a fresh IDR.
            client.platform_mut().close();
            client.resync(0)?;
        }
        exchange(&mut client, &mut host)?;
        let rate = host.quality().bitrate_bps;
        let outcome = host.capture_status(0)?;
        if outcome != CaptureOutcome::Queued {
            return Err(format!("frame {seq}: {outcome:?}").into());
        }
        let info = host
            .platform()
            .encoder
            .active_encoder()
            .ok_or("no encoder")?;
        #[cfg(feature = "hwencode")]
        if policy == EncodePolicy::HardwareOnly && !info.hardware {
            return Err("strict mode selected a software encoder".into());
        }
        exchange(&mut host, &mut client)?;
        let decoder = client
            .platform()
            .active_decoder()
            .ok_or("no picture displayed")?;
        #[cfg(feature = "hwdecode")]
        if decode == DecodePolicy::HardwareOnly && !decoder.hardware {
            return Err("strict mode selected a software decoder".into());
        }
        let stats = host.stream_stats(0)?;
        let key = stats.keyframes > keys;
        if shown.get() != seq
            || stats.queued != seq
            || stats.in_flight != 0
            || (matches!(seq, 1 | 7) && !key)
        {
            return Err(
                format!("frame {seq}: invalid resync, presentation or ACK: {stats:?}").into(),
            );
        }
        keys = stats.keyframes;
        println!(
            "frame={seq:2} encoder={} (hardware={}) decoder={} (hardware={}) bps={rate} key={key} ACK",
            info.name, info.hardware, decoder.name, decoder.hardware
        );
    }
    client.close()?;
    exchange(&mut client, &mut host)?;
    println!("12/12 pictures decoded in order and acknowledged");
    Ok(())
}
