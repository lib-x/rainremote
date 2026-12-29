//! End-to-end codec check with synthetic pictures only. No desktop or network access.
//! `cargo run --features h264,hwdecode --example codec_probe -- h264 prefer-decode`
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
mod common;
#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
#[path = "codec_probe/session.rs"]
mod session;

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
fn main() -> Result<(), &'static str> {
    Err("the GStreamer adapter requires Linux, Windows or macOS")
}

#[cfg(any(target_os = "linux", target_os = "windows", target_os = "macos"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    use rainremote::{
        desktop::{DecodePolicy, EncodePolicy},
        proto::Codec,
    };
    let mut args = std::env::args().skip(1);
    let codec = match args.next().as_deref() {
        Some("h264") => Codec::H264,
        Some("h265") => Codec::H265,
        _ => return Err("expected h264 or h265 and a mode".into()),
    };
    // Isolate one device at a time. Never treat an unavailable mode as success.
    let (encode, decode) = match args.next().as_deref() {
        Some("software") => (EncodePolicy::Software, DecodePolicy::Software),
        #[cfg(feature = "hwencode")]
        Some("prefer-encode") => (EncodePolicy::PreferHardware, DecodePolicy::Software),
        #[cfg(feature = "hwencode")]
        Some("strict-encode") => (EncodePolicy::HardwareOnly, DecodePolicy::Software),
        #[cfg(feature = "hwdecode")]
        Some("prefer-decode") => (EncodePolicy::Software, DecodePolicy::PreferHardware),
        #[cfg(feature = "hwdecode")]
        Some("strict-decode") => (EncodePolicy::Software, DecodePolicy::HardwareOnly),
        _ => return Err("expected software, prefer-encode/strict-encode (needs hwencode), or prefer-decode/strict-decode (needs hwdecode)".into()),
    };
    if args.next().is_some() {
        return Err("expected exactly one codec and one mode".into());
    }
    session::run(codec, encode, decode)
}
