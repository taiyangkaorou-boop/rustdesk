//! Integration tests for STUN discovery, rendezvous signaling, UDP hole punch, and relay.

use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use protocol::{DisplayConfig, FeatureFlags, VideoCodec};
use transport::{
    ClientHandshakeConfig, HostHandshakeConfig, NatType, PunchConfig, QuicClientConfig,
    QuicServerEndpoint, QuicTransport, RendezvousServer, TlsVerificationMode, UdpRelayServer,
    classify_nat, encode_binding_response, punch_udp_hole, register_relay_peer,
    rendezvous_lookup_peer, rendezvous_register_host,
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

fn spawn_mock_stun(
    reported: SocketAddr,
    stop: Arc<AtomicBool>,
) -> std::io::Result<(SocketAddr, thread::JoinHandle<()>)> {
    let sock = UdpSocket::bind("127.0.0.1:0")?;
    let addr = sock.local_addr()?;
    let _ = sock.set_read_timeout(Some(Duration::from_millis(50)));
    let handle = thread::spawn(move || {
        let mut buf = [0u8; 128];
        while !stop.load(Ordering::Acquire) {
            let Ok((n, src)) = sock.recv_from(&mut buf) else {
                continue;
            };
            if n >= 20 {
                let mut tx_id = [0u8; 12];
                tx_id.copy_from_slice(&buf[8..20]);
                let resp = encode_binding_response(tx_id, reported);
                let _ = sock.send_to(&resp, src);
            }
        }
    });
    Ok((addr, handle))
}

#[test]
fn stun_client_discovers_reflexive_address_and_detects_symmetric_nat() {
    let stop = Arc::new(AtomicBool::new(false));
    let (s1, h1) =
        spawn_mock_stun("203.0.113.10:40000".parse().unwrap(), Arc::clone(&stop)).unwrap();
    let (s2, h2) =
        spawn_mock_stun("203.0.113.10:40000".parse().unwrap(), Arc::clone(&stop)).unwrap();
    let (s3, h3) =
        spawn_mock_stun("203.0.113.10:40001".parse().unwrap(), Arc::clone(&stop)).unwrap();

    let client = UdpSocket::bind("127.0.0.1:0").unwrap();
    let (mapped, nat_cone) = classify_nat(&client, s1, s2, Duration::from_millis(500)).unwrap();
    assert_eq!(mapped, "203.0.113.10:40000".parse().unwrap());
    assert_eq!(nat_cone, NatType::DirectOrCone);

    let (_, nat_sym) = classify_nat(&client, s1, s3, Duration::from_millis(500)).unwrap();
    assert_eq!(nat_sym, NatType::Symmetric);

    stop.store(true, Ordering::Release);
    let _ = h1.join();
    let _ = h2.join();
    let _ = h3.join();
}

#[test]
fn rendezvous_and_udp_hole_punch_establish_real_quic_session() {
    let relay = UdpRelayServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let sig =
        RendezvousServer::bind("127.0.0.1:0".parse().unwrap(), Some(relay.local_addr())).unwrap();
    let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let host_addr = host_sock.local_addr().unwrap();
    let client_addr = client_sock.local_addr().unwrap();

    let server_thread = thread::spawn(move || {
        let peer = punch_udp_hole(
            &host_sock,
            &PunchConfig {
                peer_candidates: vec![client_addr],
                timeout: Duration::from_secs(3),
                probe_interval: Duration::from_millis(30),
            },
        )
        .unwrap();
        assert_eq!(peer, client_addr);
        let server = QuicServerEndpoint::from_udp_socket(host_sock).unwrap();
        let mut conn = server
            .accept_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("accepted connection");
        let hs = HostHandshakeConfig {
            auth_token: "p2p".to_owned(),
            supported_codecs: vec![VideoCodec::Hevc],
            features: FeatureFlags::AUDIO_OPUS.union(FeatureFlags::MULTI_MONITOR),
            display: sample_display(),
        };
        let codec = conn
            .perform_host_handshake(&hs, Duration::from_secs(3))
            .unwrap()
            .codec;
        conn.flush_control(Duration::from_millis(200));
        thread::sleep(Duration::from_millis(80));
        codec
    });

    rendezvous_register_host(
        sig.local_addr(),
        "demo-peer",
        &[host_addr],
        [0x11u8; 32],
        Duration::from_secs(2),
    )
    .unwrap();
    let matched =
        rendezvous_lookup_peer(sig.local_addr(), "demo-peer", Duration::from_secs(2)).unwrap();
    assert_eq!(matched.host_candidates, vec![host_addr]);
    assert_eq!(matched.relay_addr, Some(relay.local_addr()));

    let punched = punch_udp_hole(
        &client_sock,
        &PunchConfig {
            peer_candidates: matched.host_candidates,
            timeout: Duration::from_secs(3),
            probe_interval: Duration::from_millis(30),
        },
    )
    .unwrap();
    assert_eq!(punched, host_addr);

    let mut client = QuicTransport::connect_with_udp_socket(
        client_sock,
        QuicClientConfig {
            server_addr: punched,
            server_name: "localhost".to_owned(),
            tls_mode: TlsVerificationMode::InsecureSkipVerify,
            connect_timeout: Duration::from_secs(3),
        },
    )
    .unwrap();
    let hs = ClientHandshakeConfig {
        auth_token: "p2p".to_owned(),
        preferred_codecs: vec![VideoCodec::Hevc],
        features: FeatureFlags::AUDIO_OPUS.union(FeatureFlags::MULTI_MONITOR),
        display_hint: sample_display(),
    };
    let session = client
        .perform_client_handshake(&hs, Duration::from_secs(3))
        .unwrap();
    assert_eq!(session.codec, VideoCodec::Hevc);
    assert_eq!(server_thread.join().unwrap(), VideoCodec::Hevc);
}

#[test]
fn udp_relay_forwards_encrypted_quic_session_for_symmetric_nat() {
    let relay = UdpRelayServer::bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let relay_addr = relay.local_addr();
    let host_sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    let client_sock = UdpSocket::bind("127.0.0.1:0").unwrap();

    register_relay_peer(&host_sock, relay_addr, 777, true, Duration::from_secs(2)).unwrap();
    register_relay_peer(&client_sock, relay_addr, 777, false, Duration::from_secs(2)).unwrap();

    let server_thread = thread::spawn(move || {
        let server = QuicServerEndpoint::from_udp_socket(host_sock).unwrap();
        let mut conn = server
            .accept_timeout(Duration::from_secs(3))
            .unwrap()
            .expect("accepted relayed connection");
        let hs = HostHandshakeConfig {
            auth_token: "relayed".to_owned(),
            supported_codecs: vec![VideoCodec::H264],
            features: FeatureFlags::AUDIO_OPUS,
            display: sample_display(),
        };
        let codec = conn
            .perform_host_handshake(&hs, Duration::from_secs(3))
            .unwrap()
            .codec;
        conn.flush_control(Duration::from_millis(200));
        thread::sleep(Duration::from_millis(80));
        codec
    });

    let mut client = QuicTransport::connect_with_udp_socket(
        client_sock,
        QuicClientConfig {
            server_addr: relay_addr,
            server_name: "localhost".to_owned(),
            tls_mode: TlsVerificationMode::InsecureSkipVerify,
            connect_timeout: Duration::from_secs(3),
        },
    )
    .unwrap();
    let hs = ClientHandshakeConfig {
        auth_token: "relayed".to_owned(),
        preferred_codecs: vec![VideoCodec::H264],
        features: FeatureFlags::AUDIO_OPUS,
        display_hint: sample_display(),
    };
    let session = client
        .perform_client_handshake(&hs, Duration::from_secs(3))
        .unwrap();
    assert_eq!(session.codec, VideoCodec::H264);
    assert_eq!(server_thread.join().unwrap(), VideoCodec::H264);
}
