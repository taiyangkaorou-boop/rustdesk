//! Loopback integration tests for the `quinn` QUIC dual-plane transport.

use std::thread;
use std::time::Duration;

use bytes::Bytes;
use protocol::{
    ControlMessage, CursorPosition, DisplayConfig, FeatureFlags, InputEvent, MediaPayloadType,
    MouseButton, PingMessage, SessionErrorCode, VideoCodec,
};
use transport::{
    ClientHandshakeConfig, FrameReassembler, HostHandshakeConfig, MediaPacketizer, PacketTransport,
    QuicClientConfig, QuicServerEndpoint, TlsVerificationMode, TransportError, VideoPacketMetadata,
    decode_cursor_datagram,
};

fn sample_display() -> DisplayConfig {
    DisplayConfig {
        monitor_id: 0,
        width: 1920,
        height: 1080,
        dpi_x: 96,
        dpi_y: 96,
        refresh_hz: 60,
    }
}

fn host_handshake(token: &str) -> HostHandshakeConfig {
    HostHandshakeConfig {
        auth_token: token.to_owned(),
        supported_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
        features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
        display: sample_display(),
    }
}

fn client_handshake(token: &str) -> ClientHandshakeConfig {
    ClientHandshakeConfig {
        auth_token: token.to_owned(),
        preferred_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
        features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
        display_hint: sample_display(),
    }
}

fn run_echo_server(
    server: QuicServerEndpoint,
) -> Result<transport::TransportStats, TransportError> {
    let Some(mut conn) = server.accept_timeout(Duration::from_secs(5))? else {
        return Err(TransportError::Timeout);
    };
    let session =
        conn.perform_host_handshake(&host_handshake("lan-token"), Duration::from_secs(5))?;
    assert_eq!(session.codec, VideoCodec::Hevc);

    for expected in 0u64..50 {
        let Some(msg) = conn.recv_control_timeout(Duration::from_secs(5))? else {
            return Err(TransportError::Timeout);
        };
        assert_eq!(
            msg,
            ControlMessage::Ping(PingMessage {
                seq: expected,
                sent_ts_us: expected * 10,
            })
        );
    }

    let mut packetizer = MediaPacketizer::new(conn.media_sender().max_datagram_payload());
    let frame_bytes: Vec<u8> = (0..12_500usize).map(|i| (i % 251) as u8).collect();
    let mut shards = Vec::new();
    packetizer.packetize_video(
        VideoPacketMetadata {
            codec: VideoCodec::Hevc,
            frame_id: 1,
            capture_ts_us: 42_000,
            is_keyframe: true,
            is_intra_refresh: false,
        },
        Bytes::from(frame_bytes),
        &mut shards,
    )?;
    assert!(shards.len() > 1);
    for shard in shards {
        conn.send_media(shard)?;
    }
    let cursor = CursorPosition {
        x_norm: 32_768,
        y_norm: 16_384,
        visible: true,
        shape_hash: 0xABCD,
    };
    let cursor_dg = packetizer.packetize_cursor(2, 43_000, cursor)?;
    conn.send_media(cursor_dg)?;
    thread::sleep(Duration::from_millis(100));
    Ok(conn.stats())
}

#[test]
fn quic_loopback_handshake_control_order_and_multishard_media() {
    let server = QuicServerEndpoint::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let fp = server.cert_fingerprint();
    let server_thread = thread::spawn(move || run_echo_server(server));

    let mut client = transport::QuicTransport::connect(QuicClientConfig {
        server_addr: addr,
        server_name: "localhost".to_owned(),
        tls_mode: TlsVerificationMode::PinnedFingerprint(fp),
        connect_timeout: Duration::from_secs(5),
    })
    .unwrap();
    let session = client
        .perform_client_handshake(&client_handshake("lan-token"), Duration::from_secs(5))
        .unwrap();
    assert_eq!(session.codec, VideoCodec::Hevc);

    for seq in 0u64..50 {
        client
            .send_control(ControlMessage::Ping(PingMessage {
                seq,
                sent_ts_us: seq * 10,
            }))
            .unwrap();
    }

    let mut reassembler = FrameReassembler::default();
    let mut got_video = None;
    let mut got_cursor = None;
    for _ in 0..100 {
        if got_video.is_some() && got_cursor.is_some() {
            break;
        }
        let Some(dg) = client.recv_media_timeout(Duration::from_secs(2)).unwrap() else {
            break;
        };
        if dg.header().payload_type == MediaPayloadType::CursorPosition {
            got_cursor = Some(decode_cursor_datagram(&dg).unwrap());
        } else if let Some(frame) = reassembler.push_datagram(dg, 50_000).frame {
            got_video = Some(frame);
        }
    }

    let video = got_video.expect("reassembled video frame");
    let expected_bytes: Vec<u8> = (0..12_500usize).map(|i| (i % 251) as u8).collect();
    assert_eq!(video.payload.as_ref(), expected_bytes.as_slice());
    assert_eq!(video.capture_ts_us, 42_000);
    assert_eq!(
        got_cursor,
        Some(CursorPosition {
            x_norm: 32_768,
            y_norm: 16_384,
            visible: true,
            shape_hash: 0xABCD,
        })
    );

    let host_stats = server_thread.join().unwrap().unwrap();
    assert!(host_stats.media_sent > 1);
    assert_eq!(host_stats.control_received, 51); // Hello + 50 Pings
}

#[test]
fn quic_loopback_wrong_fingerprint_rejects_tls_connection() {
    let server = QuicServerEndpoint::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let bad_fp = [0xAAu8; 32];
    let server_thread = thread::spawn(move || {
        let _ = server.accept_timeout(Duration::from_secs(3));
    });

    let result = transport::QuicTransport::connect(QuicClientConfig {
        server_addr: addr,
        server_name: "localhost".to_owned(),
        tls_mode: TlsVerificationMode::PinnedFingerprint(bad_fp),
        connect_timeout: Duration::from_secs(3),
    });
    assert!(matches!(result, Err(TransportError::Tls { .. })));
    let _ = server_thread.join();
}

#[test]
fn quic_loopback_wrong_auth_token_returns_unauthorized() {
    let server = QuicServerEndpoint::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let fp = server.cert_fingerprint();

    let server_thread = thread::spawn(move || {
        let mut conn = server
            .accept_timeout(Duration::from_secs(5))
            .unwrap()
            .expect("accepted connection");
        conn.perform_host_handshake(&host_handshake("expected"), Duration::from_secs(5))
    });

    let mut client = transport::QuicTransport::connect(QuicClientConfig {
        server_addr: addr,
        server_name: "localhost".to_owned(),
        tls_mode: TlsVerificationMode::PinnedFingerprint(fp),
        connect_timeout: Duration::from_secs(5),
    })
    .unwrap();
    let client_res =
        client.perform_client_handshake(&client_handshake("wrong"), Duration::from_secs(5));
    assert!(matches!(
        client_res,
        Err(TransportError::HandshakeRejected {
            code: SessionErrorCode::Unauthorized,
            ..
        })
    ));
    let host_res = server_thread.join().unwrap();
    assert!(matches!(
        host_res,
        Err(TransportError::HandshakeRejected {
            code: SessionErrorCode::Unauthorized,
            ..
        })
    ));
}

#[test]
fn simulated_lossy_reordered_channel_triggers_pli_and_recovers_on_idr() {
    let packetizer = MediaPacketizer::new(4);
    let mut f1 = Vec::new();
    let mut f2 = Vec::new();
    let mut f3 = Vec::new();
    packetizer
        .packetize_video(
            VideoPacketMetadata {
                codec: VideoCodec::Hevc,
                frame_id: 1,
                capture_ts_us: 1000,
                is_keyframe: true,
                is_intra_refresh: false,
            },
            Bytes::from_static(b"11112222"),
            &mut f1,
        )
        .unwrap();
    packetizer
        .packetize_video(
            VideoPacketMetadata {
                codec: VideoCodec::Hevc,
                frame_id: 2,
                capture_ts_us: 2000,
                is_keyframe: false,
                is_intra_refresh: true,
            },
            Bytes::from_static(b"aaaabbbb"),
            &mut f2,
        )
        .unwrap();
    packetizer
        .packetize_video(
            VideoPacketMetadata {
                codec: VideoCodec::Hevc,
                frame_id: 3,
                capture_ts_us: 3000,
                is_keyframe: true,
                is_intra_refresh: false,
            },
            Bytes::from_static(b"ccccdddd"),
            &mut f3,
        )
        .unwrap();

    let mut reassembler = FrameReassembler::new(2);
    // Out-of-order IDR frame 1 completes cleanly.
    assert!(reassembler.push_datagram(f1[1].clone(), 10).frame.is_none());
    let r1 = reassembler.push_datagram(f1[0].clone(), 11);
    assert_eq!(r1.frame.unwrap().frame_id, 1);

    // Drop shard 1 of frame 2; frame 3 arrives out-of-order and triggers recovery.
    assert!(reassembler.push_datagram(f2[0].clone(), 20).frame.is_none());
    assert!(reassembler.push_datagram(f3[1].clone(), 30).frame.is_none());
    let r3 = reassembler.push_datagram(f3[0].clone(), 31);
    assert_eq!(r3.frame.unwrap().payload.as_ref(), b"ccccdddd");
    assert_eq!(r3.dropped_frames, 1);
}

fn run_large_keyframe_server(
    server: QuicServerEndpoint,
    payload_len: usize,
) -> Result<usize, TransportError> {
    let Some(mut conn) = server.accept_timeout(Duration::from_secs(5))? else {
        return Err(TransportError::Timeout);
    };
    let _session =
        conn.perform_host_handshake(&host_handshake("lan-token"), Duration::from_secs(5))?;
    let packetizer = MediaPacketizer::new(conn.media_sender().max_datagram_payload());
    let frame_bytes: Vec<u8> = (0..payload_len)
        .map(|i| ((i.wrapping_mul(31)) % 251) as u8)
        .collect();
    let mut shards = Vec::new();
    packetizer.packetize_video(
        VideoPacketMetadata {
            codec: VideoCodec::Hevc,
            frame_id: 1,
            capture_ts_us: 100_000,
            is_keyframe: true,
            is_intra_refresh: false,
        },
        Bytes::from(frame_bytes),
        &mut shards,
    )?;
    let shard_count = shards.len();
    for shard in shards {
        conn.send_media(shard)?;
    }
    thread::sleep(Duration::from_millis(250));
    Ok(shard_count)
}

#[test]
fn quic_loopback_transfers_large_300kb_keyframe_without_truncation() {
    const LARGE_IDR_BYTES: usize = 300_000;
    let server = QuicServerEndpoint::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let fp = server.cert_fingerprint();
    let server_thread = thread::spawn(move || run_large_keyframe_server(server, LARGE_IDR_BYTES));

    let mut client = transport::QuicTransport::connect(QuicClientConfig {
        server_addr: addr,
        server_name: "localhost".to_owned(),
        tls_mode: TlsVerificationMode::PinnedFingerprint(fp),
        connect_timeout: Duration::from_secs(5),
    })
    .unwrap();
    let _session = client
        .perform_client_handshake(&client_handshake("lan-token"), Duration::from_secs(5))
        .unwrap();

    let mut reassembler = FrameReassembler::default();
    let mut got_video = None;
    for _ in 0..512 {
        let Some(dg) = client.recv_media_timeout(Duration::from_secs(3)).unwrap() else {
            break;
        };
        if let Some(frame) = reassembler.push_datagram(dg, 110_000).frame {
            got_video = Some(frame);
            break;
        }
    }

    let shard_count = server_thread.join().unwrap().unwrap();
    assert!(
        shard_count > 256,
        "expected >256 shards for 300KB IDR, got {shard_count}"
    );
    let video = got_video.expect("reassembled 300KB IDR keyframe");
    assert!(video.flags.is_keyframe());
    assert_eq!(video.payload.len(), LARGE_IDR_BYTES);
    let expected: Vec<u8> = (0..LARGE_IDR_BYTES)
        .map(|i| ((i.wrapping_mul(31)) % 251) as u8)
        .collect();
    assert_eq!(video.payload.as_ref(), expected.as_slice());
}

fn run_control_burst_server(
    server: QuicServerEndpoint,
    move_count: usize,
) -> Result<usize, TransportError> {
    let Some(mut conn) = server.accept_timeout(Duration::from_secs(5))? else {
        return Err(TransportError::Timeout);
    };
    let _session =
        conn.perform_host_handshake(&host_handshake("lan-token"), Duration::from_secs(5))?;
    // Delay draining so the client's 600-event mouse burst accumulates in the receive path.
    thread::sleep(Duration::from_millis(40));
    let mut received = 0usize;
    for expected_idx in 0..move_count {
        let Some(msg) = conn.recv_control_timeout(Duration::from_secs(5))? else {
            return Err(TransportError::Timeout);
        };
        assert_eq!(
            msg,
            ControlMessage::Input(InputEvent::MouseMove {
                x_norm: expected_idx as u16,
                y_norm: (expected_idx * 2) as u16,
            })
        );
        received += 1;
    }
    let Some(click) = conn.recv_control_timeout(Duration::from_secs(5))? else {
        return Err(TransportError::Timeout);
    };
    assert_eq!(
        click,
        ControlMessage::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        })
    );
    received += 1;
    Ok(received)
}

#[test]
fn quic_loopback_handles_600_mouse_input_burst_without_closing_control() {
    const MOVE_COUNT: usize = 600;
    let server = QuicServerEndpoint::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let fp = server.cert_fingerprint();
    let server_thread = thread::spawn(move || run_control_burst_server(server, MOVE_COUNT));

    let mut client = transport::QuicTransport::connect(QuicClientConfig {
        server_addr: addr,
        server_name: "localhost".to_owned(),
        tls_mode: TlsVerificationMode::PinnedFingerprint(fp),
        connect_timeout: Duration::from_secs(5),
    })
    .unwrap();
    let _session = client
        .perform_client_handshake(&client_handshake("lan-token"), Duration::from_secs(5))
        .unwrap();

    for idx in 0..MOVE_COUNT {
        client
            .send_control(ControlMessage::Input(InputEvent::MouseMove {
                x_norm: idx as u16,
                y_norm: (idx * 2) as u16,
            }))
            .unwrap();
    }
    client
        .send_control(ControlMessage::Input(InputEvent::MouseButton {
            button: MouseButton::Left,
            pressed: true,
        }))
        .unwrap();
    client.flush_control(Duration::from_secs(2));

    let received = server_thread.join().unwrap().unwrap();
    assert_eq!(received, MOVE_COUNT + 1);
}
