//! Headless integration tests verifying the GUI wrapper's public logic APIs.

use std::fs;
use std::net::SocketAddr;

use gui::invite::{InviteError, InviteUri, ParsedConnectInput, parse_connect_input};
use gui::log_parser::{
    BoundedLogBuffer, HostLogEvent, LogEntry, LogLevel, LogSource, parse_host_log_line,
};
use gui::process_mgr::{
    ClientLaunchSpec, HostLaunchSpec, LoopbackLaunchSpec, build_client_args, build_host_args,
    build_loopback_args,
};
use gui::profiles::{
    CodecChoice, DeviceProfile, GuiConfig, HostPreset, NetworkSettings, load_from_path,
    save_to_path, unix_now_secs,
};

#[test]
fn invite_uri_round_trip_and_invalid_inputs_return_errors() {
    let addr: SocketAddr = "10.0.0.5:9443".parse().unwrap();
    let invite = InviteUri {
        addr,
        token: "A+B=C&D%E".to_owned(),
        cert_fingerprint: Some("0f".repeat(32)),
        rendezvous: Some("198.51.100.2:21116".parse().unwrap()),
        peer_id: Some("desk-01".to_owned()),
        relay: Some("198.51.100.3:21117".parse().unwrap()),
    };
    let encoded = invite.format();
    let parsed = parse_connect_input(&encoded).unwrap();
    assert_eq!(parsed, ParsedConnectInput::Invite(invite));
    assert_eq!(
        InviteUri::parse("https://10.0.0.5:9443?token=x"),
        Err(InviteError::InvalidScheme)
    );
    assert_eq!(
        InviteUri::parse("rdx://10.0.0.5:9443?token=x&fp=zz"),
        Err(InviteError::InvalidFingerprint)
    );
}

#[test]
fn host_log_parser_extracts_listening_stun_and_error_with_ansi() {
    let fp = "cd".repeat(32);
    let listen = format!(
        "\x1b[32mINFO\x1b[0m host: host QUIC server listening addr=0.0.0.0:9443 cert_fingerprint={fp}"
    );
    assert_eq!(
        parse_host_log_line(&listen),
        Some(HostLogEvent::Listening {
            addr: "0.0.0.0:9443".parse().unwrap(),
            cert_fingerprint: fp,
        })
    );
    let stun = "\x1b[32mINFO\x1b[0m host: STUN discovered reflexive address reflexive_addr=203.0.113.9:41000";
    assert_eq!(
        parse_host_log_line(stun),
        Some(HostLogEvent::ReflexiveAddr(
            "203.0.113.9:41000".parse().unwrap()
        ))
    );
    let err = "\x1b[33mWARN\x1b[0m host: host session ended with error error=timeout";
    assert!(matches!(
        parse_host_log_line(err),
        Some(HostLogEvent::SessionError(_))
    ));
}

#[test]
fn process_arg_builders_generate_valid_host_client_and_loopback_flags() {
    let host_args = build_host_args(&HostLaunchSpec {
        preset: HostPreset {
            bind_port: 9444,
            token: "sec".to_owned(),
            codec: CodecChoice::Av1,
            bitrate_kbps: 10_000,
            min_bitrate_kbps: 800,
            max_bitrate_kbps: 24_000,
            target_fps: 120,
            output_index: 2,
            fec_enabled: false,
            audio_enabled: true,
        },
        network: NetworkSettings {
            stun_server: "1.1.1.1:3478".to_owned(),
            rendezvous_server: "2.2.2.2:21116".to_owned(),
            peer_id: "pc-1".to_owned(),
            relay_server: "3.3.3.3:21117".to_owned(),
        },
    });
    assert!(
        host_args
            .windows(2)
            .any(|w| w == ["--bind", "0.0.0.0:9444"])
    );
    assert!(host_args.windows(2).any(|w| w == ["--codec", "av1"]));
    assert!(host_args.contains(&"--no-fec".to_owned()));
    assert!(!host_args.contains(&"--no-audio".to_owned()));
    assert!(
        host_args
            .windows(2)
            .any(|w| w == ["--relay", "3.3.3.3:21117"])
    );

    let client_args = build_client_args(&ClientLaunchSpec {
        connect_addr: "192.168.1.5:9444".to_owned(),
        token: "sec".to_owned(),
        cert_fingerprint: String::new(),
        insecure: true,
        codec: CodecChoice::H264,
        vsync: true,
        audio_enabled: false,
        network: NetworkSettings::default(),
    });
    assert!(client_args.contains(&"--insecure".to_owned()));
    assert!(client_args.contains(&"--vsync".to_owned()));
    assert!(client_args.contains(&"--no-audio".to_owned()));

    let loopback_args = build_loopback_args(&LoopbackLaunchSpec {
        codec: CodecChoice::Hevc,
        bitrate_kbps: 8_000,
        target_fps: 60,
        output_index: 0,
        vsync: false,
    });
    assert!(loopback_args.contains(&"--loopback".to_owned()));
    assert!(!loopback_args.contains(&"--vsync".to_owned()));
}

#[test]
fn gui_config_persists_profiles_and_redacts_unremembered_token() {
    let dir = std::env::temp_dir().join(format!("rdx_gui_it_{}", unix_now_secs()));
    let path = dir.join("config.json");
    let mut cfg = GuiConfig::default();
    cfg.upsert_device(DeviceProfile {
        id: "a".to_owned(),
        name: "Remembered".to_owned(),
        address: "10.0.0.1:9443".to_owned(),
        token: "KEEP-ME".to_owned(),
        remember_token: true,
        cert_fingerprint: "ab".repeat(32),
        insecure: false,
        codec: CodecChoice::Hevc,
        vsync: false,
        audio_enabled: true,
        last_used_unix: 20,
    });
    cfg.upsert_device(DeviceProfile {
        id: "b".to_owned(),
        name: "Ephemeral".to_owned(),
        address: "10.0.0.2:9443".to_owned(),
        token: "DROP-ME".to_owned(),
        remember_token: false,
        cert_fingerprint: String::new(),
        insecure: true,
        codec: CodecChoice::H264,
        vsync: true,
        audio_enabled: false,
        last_used_unix: 10,
    });
    save_to_path(&path, &cfg).unwrap();
    let loaded = load_from_path(&path);
    assert_eq!(loaded.devices.len(), 2);
    assert_eq!(loaded.devices[0].token, "KEEP-ME");
    assert!(loaded.devices[1].token.is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bounded_log_buffer_drops_oldest_entries_when_full() {
    let mut buf = BoundedLogBuffer::new(3);
    for i in 0..5 {
        buf.push(LogEntry {
            timestamp: format!("12:00:0{i}"),
            source: LogSource::Client(i),
            level: LogLevel::Info,
            message: format!("entry {i}"),
        });
    }
    let snap = buf.snapshot();
    assert_eq!(snap.len(), 3);
    assert_eq!(snap[0].source, LogSource::Client(2));
    assert_eq!(snap[2].source, LogSource::Client(4));
}
