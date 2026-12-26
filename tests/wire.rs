use rainremote::{
    Packet,
    proto::{ClientHello, ReleaseAll},
};

#[test]
fn draft_tags_are_stable() {
    let hello = Packet::from(ClientHello {
        min_version: 1,
        max_version: 1,
        ..Default::default()
    });
    assert_eq!(hello.tag(), 1);
    assert_eq!(hello.encode(), [8, 1, 16, 1]);
    assert_eq!(
        Packet::decode(1, &[8, 1, 16, 1, 0x78, 2]).unwrap(),
        Some(hello)
    );
    assert_eq!(Packet::decode(22, &[]).unwrap(), Some(ReleaseAll {}.into()));
    assert_eq!(Packet::decode(120, &[0xff]).unwrap(), None);
    assert!(Packet::decode(1, &[0x80]).is_err());
}

#[test]
fn interoperable_approval_file_and_video_vectors() {
    use rainremote::proto::{FileAccept, FrameAck, SessionState, VideoFrame};
    for (packet, bytes) in [
        (
            Packet::from(SessionState {
                requires_consent: true,
                approval_timeout_ms: 30000,
                ..Default::default()
            }),
            &b"\x08\x00\x00\x00\x06\x18\x01\x38\xb0\xea\x01"[..],
        ),
        (
            Packet::from(FileAccept { id: 1 }),
            b"\x2c\x00\x00\x00\x02\x08\x01",
        ),
        (
            Packet::from(VideoFrame {
                config_id: 1,
                seq: 1,
                key: true,
                data: vec![0xff],
                ..Default::default()
            }),
            b"\x39\x00\x00\x00\x09\x08\x01\x10\x01\x20\x01\x2a\x01\xff",
        ),
        (
            Packet::from(FrameAck {
                seq: 1,
                ..Default::default()
            }),
            b"\x3a\x00\x00\x00\x02\x08\x01",
        ),
    ] {
        assert_eq!(packet.tag(), bytes[0]);
        assert_eq!(packet.encode(), &bytes[5..]);
        assert_eq!(bytes.len() - 5, usize::from(bytes[4]));
        assert_eq!(Packet::decode(bytes[0], &bytes[5..]).unwrap(), Some(packet));
    }
}
