//! Headless end-to-end M3 integration test over real `127.0.0.1` QUIC transport.

use std::thread;
use std::time::Duration;

use bytes::Bytes;
use input::InputStateTracker;
use protocol::{
    ControlMessage, CursorPixelFormat, CursorPosition, CursorShape, CursorShapeDescriptor,
    DisplayConfig, FeatureFlags, InputEvent, KeyFrameRequest, MediaPayloadType, MouseButton,
    PingMessage, PliReason, PongMessage, VideoCodec, compute_cursor_shape_hash,
};
use transport::{
    ClientHandshakeConfig, FrameReassembler, HostHandshakeConfig, MediaPacketizer, PacketTransport,
    QuicClientConfig, QuicServerEndpoint, QuicTransport, TlsVerificationMode, TransportError,
    VideoPacketMetadata, decode_cursor_datagram,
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

fn send_host_cursor(
    conn: &mut QuicTransport,
    packetizer: &mut MediaPacketizer,
) -> Result<(), TransportError> {
    let desc = CursorShapeDescriptor {
        format: CursorPixelFormat::Color32Bgra,
        width: 1,
        height: 1,
        hotspot_x: 0,
        hotspot_y: 0,
    };
    let bitmap = Bytes::from_static(&[0xFF, 0x00, 0x00, 0xFF]);
    let hash = compute_cursor_shape_hash(desc, &bitmap);
    conn.send_control(ControlMessage::CursorShape(CursorShape {
        shape_hash: hash,
        descriptor: desc,
        bitmap,
    }))?;
    let pos_dg = packetizer.packetize_cursor(
        0,
        10_000,
        CursorPosition {
            x_norm: 20_000,
            y_norm: 30_000,
            visible: true,
            shape_hash: hash,
        },
    )?;
    conn.send_media(pos_dg)
}

fn send_host_idr(
    conn: &mut QuicTransport,
    packetizer: &MediaPacketizer,
) -> Result<(), TransportError> {
    let idr = Bytes::from(vec![0x26u8; 10_500]);
    let mut shards = Vec::new();
    packetizer.packetize_video(
        VideoPacketMetadata {
            codec: VideoCodec::Hevc,
            frame_id: 1,
            capture_ts_us: 20_000,
            is_keyframe: true,
            is_intra_refresh: false,
        },
        idr,
        &mut shards,
    )?;
    for shard in shards {
        conn.send_media(shard)?;
    }
    Ok(())
}

fn run_mock_host(server: QuicServerEndpoint) -> Result<(usize, bool), TransportError> {
    let Some(mut conn) = server.accept_timeout(Duration::from_secs(5))? else {
        return Err(TransportError::Timeout);
    };
    let hs = HostHandshakeConfig {
        auth_token: "e2e-token".to_owned(),
        supported_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
        features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
        display: sample_display(),
    };
    let _session = conn.perform_host_handshake(&hs, Duration::from_secs(5))?;

    let mut packetizer = MediaPacketizer::new(conn.media_sender().max_datagram_payload());
    send_host_cursor(&mut conn, &mut packetizer)?;

    let mut tracker = InputStateTracker::new();
    let (mut saw_pli, mut saw_release_all, mut got_ping) = (false, false, false);
    for _ in 0..10 {
        if saw_pli && saw_release_all && got_ping {
            break;
        }
        let Some(msg) = conn.recv_control_timeout(Duration::from_secs(2))? else {
            break;
        };
        match msg {
            ControlMessage::KeyFrameRequest(_) => {
                saw_pli = true;
                send_host_idr(&mut conn, &packetizer)?;
            }
            ControlMessage::Input(InputEvent::ReleaseAllInputs) => {
                saw_release_all = true;
                let _ = tracker.drain_release_events();
            }
            ControlMessage::Input(ev) => tracker.record(ev),
            ControlMessage::Ping(ping) => {
                got_ping = true;
                conn.send_control(ControlMessage::Pong(PongMessage {
                    seq: ping.seq,
                    echoed_sent_ts_us: ping.sent_ts_us,
                    responder_ts_us: ping.sent_ts_us + 50,
                }))?;
            }
            _ => {}
        }
    }
    thread::sleep(Duration::from_millis(80));
    Ok((
        tracker.held_key_count(),
        saw_pli && saw_release_all && got_ping,
    ))
}

fn client_send_control_burst(client: &mut QuicTransport) -> Result<(), TransportError> {
    client.send_control(ControlMessage::KeyFrameRequest(KeyFrameRequest {
        reason: PliReason::Initial,
        last_good_frame_id: 0,
    }))?;
    client.send_control(ControlMessage::Input(InputEvent::Keyboard {
        scancode: 0x1E,
        extended: false,
        pressed: true,
    }))?;
    client.send_control(ControlMessage::Input(InputEvent::MouseButton {
        button: MouseButton::Left,
        pressed: true,
    }))?;
    client.send_control(ControlMessage::Input(InputEvent::ReleaseAllInputs))?;
    client.send_control(ControlMessage::Ping(PingMessage {
        seq: 7,
        sent_ts_us: 100,
    }))
}

fn client_receive_media(client: &mut QuicTransport) -> Result<(bool, bool), TransportError> {
    let mut reassembler = FrameReassembler::default();
    let (mut got_video, mut got_cursor) = (false, false);
    for _ in 0..80 {
        if got_video && got_cursor {
            break;
        }
        let Some(dg) = client.recv_media_timeout(Duration::from_secs(2))? else {
            break;
        };
        if dg.header().payload_type == MediaPayloadType::CursorPosition {
            assert_eq!(decode_cursor_datagram(&dg)?.x_norm, 20_000);
            got_cursor = true;
        } else if let Some(frame) = reassembler.push_datagram(dg, 25_000).frame {
            assert!(frame.flags.is_keyframe());
            assert_eq!(frame.payload.len(), 10_500);
            got_video = true;
        }
    }
    Ok((got_video, got_cursor))
}

#[test]
fn remote_e2e_quic_media_cursor_pli_and_input_round_trip() {
    let server = QuicServerEndpoint::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = server.local_addr().unwrap();
    let fp = server.cert_fingerprint();
    let host_thread = thread::spawn(move || run_mock_host(server));

    let mut client = QuicTransport::connect(QuicClientConfig {
        server_addr: addr,
        server_name: "localhost".to_owned(),
        tls_mode: TlsVerificationMode::PinnedFingerprint(fp),
        connect_timeout: Duration::from_secs(5),
    })
    .unwrap();
    let hs = ClientHandshakeConfig {
        auth_token: "e2e-token".to_owned(),
        preferred_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
        features: FeatureFlags::INTRA_REFRESH.union(FeatureFlags::CURSOR_SHAPE),
        display_hint: sample_display(),
    };
    let negotiated = client
        .perform_client_handshake(&hs, Duration::from_secs(5))
        .unwrap();
    assert_eq!(negotiated.codec, VideoCodec::Hevc);

    client_send_control_burst(&mut client).unwrap();
    let (got_video, got_cursor) = client_receive_media(&mut client).unwrap();
    assert!(got_video && got_cursor);

    let (mut got_shape, mut got_pong) = (false, false);
    for _ in 0..10 {
        if got_shape && got_pong {
            break;
        }
        let Some(msg) = client.recv_control_timeout(Duration::from_secs(2)).unwrap() else {
            break;
        };
        match msg {
            ControlMessage::CursorShape(_) => got_shape = true,
            ControlMessage::Pong(p) if p.seq == 7 => got_pong = true,
            _ => {}
        }
    }
    assert!(got_shape && got_pong);

    let (remaining_keys, flags_ok) = host_thread.join().unwrap().unwrap();
    assert_eq!(remaining_keys, 0);
    assert!(flags_ok);
}

fn verify_fec_recovery() -> Result<(), TransportError> {
    let packetizer = MediaPacketizer::new(64);
    let payload = Bytes::from((0..300u32).map(|i| (i % 251) as u8).collect::<Vec<_>>());
    let mut shards = Vec::new();
    packetizer.packetize_video_with_fec(
        VideoPacketMetadata {
            codec: VideoCodec::Hevc,
            frame_id: 1,
            capture_ts_us: 1_000,
            is_keyframe: true,
            is_intra_refresh: false,
        },
        payload.clone(),
        2,
        &mut shards,
    )?;
    let mut reassembler = FrameReassembler::default();
    let mut recovered = None;
    for (idx, shard) in shards.into_iter().enumerate() {
        if idx == 0 || idx == 2 {
            continue;
        }
        let out = reassembler.push_datagram(shard, 2_000 + idx as u64);
        assert!(!out.needs_pli);
        if let Some(frame) = out.frame {
            assert!(out.fec_recovered);
            recovered = Some(frame);
        }
    }
    let frame = recovered.ok_or(TransportError::Timeout)?;
    assert_eq!(frame.payload, payload);
    Ok(())
}

#[test]
fn remote_m4_weaknet_abr_fec_pli_and_cursor_closed_loop() {
    use codec::{AbrConfig, AbrController, RecoveryConfig, RecoveryController};
    use protocol::QosFeedback;
    use render::{ViewportF32, compute_cursor_ndc_rect, convert_cursor_to_bgra};

    verify_fec_recovery().unwrap();

    let mut abr = AbrController::new(AbrConfig::default()).unwrap();
    let high_loss = QosFeedback {
        rtt_us: 40_000,
        loss_rate_ppm: 120_000,
        recv_bitrate_kbps: 4_000,
        decode_time_us: 3_000,
        jitter_us: 2_000,
        last_rendered_frame_id: 1,
    };
    let reduced = abr.on_feedback(&high_loss, 1_000_000);
    assert!(reduced.bitrate_changed && reduced.target_bitrate_kbps < 8_000);

    let mut recovery = RecoveryController::new(RecoveryConfig::default());
    assert!(recovery.on_pli_request(
        KeyFrameRequest {
            reason: PliReason::Initial,
            last_good_frame_id: 0,
        },
        0
    ));
    assert!(recovery.take_force_idr(0));
    assert!(!recovery.on_pli_request(
        KeyFrameRequest {
            reason: PliReason::PacketLoss,
            last_good_frame_id: 1,
        },
        10_000
    ));
    assert!(!recovery.take_force_idr(50_000));
    assert!(recovery.take_force_idr(300_000));

    let shape = CursorShape {
        shape_hash: 7,
        descriptor: CursorShapeDescriptor {
            format: CursorPixelFormat::Monochrome,
            width: 8,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
        },
        bitmap: Bytes::from_static(&[0b0111_1111, 0b1000_0000]),
    };
    let bgra = convert_cursor_to_bgra(&shape).unwrap();
    let vp = ViewportF32 {
        x: 0.0,
        y: 0.0,
        width: 1920.0,
        height: 1080.0,
    };
    let pos = CursorPosition {
        x_norm: 32_768,
        y_norm: 32_768,
        visible: true,
        shape_hash: 7,
    };
    assert!(compute_cursor_ndc_rect((1920, 1080), vp, (1920, 1080), pos, &bgra).is_some());
}
