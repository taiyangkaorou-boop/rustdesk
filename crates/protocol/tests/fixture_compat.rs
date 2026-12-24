//! File-based golden compatibility and malformed-input robustness tests.

use std::fs;
use std::path::PathBuf;

use bytes::{Bytes, BytesMut};
use protocol::{
    CURRENT_PROTOCOL_VERSION, ControlMessage, CursorPixelFormat, CursorShape,
    CursorShapeDescriptor, DisplayConfig, FeatureFlags, HelloMessage, InputEvent,
    MAX_CONTROL_MESSAGE_BYTES, MediaDatagram, MediaFlags, MediaHeader, MediaPayloadType,
    PROTOCOL_MAGIC, ProtocolError, QosFeedback, VideoCodec, compute_cursor_shape_hash,
};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../testdata/protocol")
        .join(name)
}

fn read_fixture(name: &str) -> Vec<u8> {
    let path = fixture_path(name);
    fs::read(&path).unwrap_or_else(|err| panic!("failed to read fixture {}: {err}", path.display()))
}

fn expected_display() -> DisplayConfig {
    DisplayConfig {
        monitor_id: 0,
        width: 1920,
        height: 1080,
        dpi_x: 96,
        dpi_y: 96,
        refresh_hz: 60,
    }
}

#[test]
fn golden_media_datagram_v1_round_trips_byte_exact() {
    let raw = read_fixture("golden_media_datagram_v1.bin");
    let decoded = MediaDatagram::decode(Bytes::from(raw.clone())).unwrap();
    let payload = Bytes::from_static(b"\x00\x00\x00\x01\x26\x01hevc-idr");
    let expected = MediaDatagram::new(
        MediaHeader {
            version_major: CURRENT_PROTOCOL_VERSION.major,
            flags: MediaFlags::KEYFRAME.union(MediaFlags::END_OF_FRAME),
            payload_type: MediaPayloadType::VideoHevc,
            frame_id: 42,
            shard_index: 0,
            data_shards: 1,
            parity_shards: 0,
            payload_len: payload.len() as u16,
            capture_ts_us: 1_234_567_890,
        },
        payload,
    )
    .unwrap();

    assert_eq!(decoded, expected);
    assert_eq!(decoded.encode().unwrap().as_ref(), raw.as_slice());
}

#[test]
fn golden_control_hello_v1_round_trips_byte_exact() {
    let raw = read_fixture("golden_control_hello_v1.bin");
    let decoded = ControlMessage::decode(&raw).unwrap();
    let expected = ControlMessage::Hello(HelloMessage {
        min_version: CURRENT_PROTOCOL_VERSION,
        max_version: CURRENT_PROTOCOL_VERSION,
        preferred_codecs: vec![VideoCodec::Hevc, VideoCodec::Av1, VideoCodec::H264],
        features: FeatureFlags::INTRA_REFRESH
            .union(FeatureFlags::FEC)
            .union(FeatureFlags::CURSOR_SHAPE),
        display: expected_display(),
        auth_token: "session-v1-test".to_owned(),
    });

    assert_eq!(decoded, expected);
    assert_eq!(decoded.encode().unwrap().as_ref(), raw.as_slice());
}

#[test]
fn golden_control_input_key_v1_round_trips_byte_exact() {
    let raw = read_fixture("golden_control_input_key_v1.bin");
    let decoded = ControlMessage::decode(&raw).unwrap();
    let expected = ControlMessage::Input(InputEvent::Keyboard {
        scancode: 0x1E,
        extended: false,
        pressed: true,
    });

    assert_eq!(decoded, expected);
    assert_eq!(decoded.encode().unwrap().as_ref(), raw.as_slice());
}

#[test]
fn golden_control_cursor_shape_v1_round_trips_byte_exact() {
    let raw = read_fixture("golden_control_cursor_shape_v1.bin");
    let decoded = ControlMessage::decode(&raw).unwrap();
    let descriptor = CursorShapeDescriptor {
        format: CursorPixelFormat::Color32Bgra,
        width: 2,
        height: 2,
        hotspot_x: 0,
        hotspot_y: 0,
    };
    let bitmap: [u8; 16] = [
        0xFF, 0x00, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0xFF, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
        0x80,
    ];
    let expected = ControlMessage::CursorShape(CursorShape {
        shape_hash: compute_cursor_shape_hash(descriptor, &bitmap),
        descriptor,
        bitmap: Bytes::copy_from_slice(&bitmap),
    });

    assert_eq!(decoded, expected);
    assert_eq!(decoded.encode().unwrap().as_ref(), raw.as_slice());
}

#[test]
fn golden_control_qos_v1_round_trips_byte_exact() {
    let raw = read_fixture("golden_control_qos_v1.bin");
    let decoded = ControlMessage::decode(&raw).unwrap();
    let expected = ControlMessage::QosFeedback(QosFeedback {
        rtt_us: 4_500,
        loss_rate_ppm: 1_250,
        recv_bitrate_kbps: 8_000,
        decode_time_us: 2_300,
        jitter_us: 600,
        last_rendered_frame_id: 99,
    });

    assert_eq!(decoded, expected);
    assert_eq!(decoded.encode().unwrap().as_ref(), raw.as_slice());
}

#[test]
fn malformed_bad_magic_returns_invalid_magic() {
    let raw = read_fixture("malformed_bad_magic.bin");
    assert_eq!(
        MediaDatagram::decode(Bytes::from(raw)),
        Err(ProtocolError::InvalidMagic { found: *b"BAD!" })
    );
}

#[test]
fn malformed_truncated_header_returns_unexpected_eof() {
    let raw = read_fixture("malformed_truncated_header.bin");
    assert_eq!(
        MediaDatagram::decode(Bytes::from(raw)),
        Err(ProtocolError::UnexpectedEof {
            needed: 32,
            remaining: 12,
        })
    );
}

#[test]
fn malformed_oversized_control_returns_payload_too_large_immediately() {
    let raw = read_fixture("malformed_oversized_control.bin");
    let mut stream = BytesMut::from(raw.as_slice());
    assert_eq!(
        ControlMessage::try_decode_stream(&mut stream),
        Err(ProtocolError::PayloadTooLarge {
            size: 0x7FFF_FFFF,
            max: MAX_CONTROL_MESSAGE_BYTES,
        })
    );
}

#[test]
fn malformed_unknown_codec_returns_unknown_codec_id() {
    let raw = read_fixture("malformed_unknown_codec.bin");
    assert_eq!(raw[..4], PROTOCOL_MAGIC);
    assert_eq!(
        MediaDatagram::decode(Bytes::from(raw)),
        Err(ProtocolError::UnknownCodecId { id: 0xFE })
    );
}
