//! Lightweight CLI parsing supporting both M2 `--loopback` and M3 `--connect` modes.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use protocol::VideoCodec;
use render::PresentMode;

use crate::loopback::LoopbackOptions;

/// Parsed CLI options for the client binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientOptions {
    /// Run local M2 GPU loopback mode.
    pub loopback: bool,
    /// Connect to a remote host QUIC address in M3 mode.
    pub connect: Option<SocketAddr>,
    /// Shared authentication token presented in `Hello`.
    pub token: String,
    /// Expected SHA-256 hex fingerprint of the host TLS certificate.
    pub cert_fingerprint: Option<String>,
    /// Explicitly skip TLS certificate verification (LAN dev testing only).
    pub insecure: bool,
    /// Enable Opus audio playback.
    pub audio_enabled: bool,
    /// Optional STUN server address.
    pub stun_server: Option<SocketAddr>,
    /// Optional rendezvous server address for P2P lookup.
    pub rendezvous_server: Option<SocketAddr>,
    /// Optional remote peer identifier for rendezvous lookup.
    pub peer_id: Option<String>,
    /// Optional UDP relay override for Symmetric NAT fallback.
    pub relay_server: Option<SocketAddr>,
    /// Preferred video codec.
    pub codec: VideoCodec,
    /// Target bitrate for loopback mode.
    pub bitrate_kbps: u32,
    /// Target frame rate for loopback mode.
    pub target_fps: u32,
    /// DXGI monitor output index for loopback mode.
    pub output_index: u32,
    /// Presentation sync mode.
    pub present_mode: PresentMode,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            loopback: false,
            connect: None,
            token: "rustdesk-dev".to_owned(),
            cert_fingerprint: None,
            insecure: false,
            audio_enabled: true,
            stun_server: None,
            rendezvous_server: None,
            peer_id: None,
            relay_server: None,
            codec: VideoCodec::Hevc,
            bitrate_kbps: 8_000,
            target_fps: 60,
            output_index: 0,
            present_mode: PresentMode::LowLatencyTearing,
        }
    }
}

impl ClientOptions {
    /// Converts relevant flags into M2 [`LoopbackOptions`].
    #[must_use]
    pub const fn to_loopback_options(&self) -> LoopbackOptions {
        LoopbackOptions {
            enabled: self.loopback,
            codec: self.codec,
            bitrate_kbps: self.bitrate_kbps,
            target_fps: self.target_fps,
            output_index: self.output_index,
            present_mode: self.present_mode,
        }
    }
}

/// Parses command-line flags into [`ClientOptions`].
///
/// # Errors
/// Returns an error if `--connect` is missing or not a valid `ip:port` socket address.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<ClientOptions> {
    let mut opts = ClientOptions::default();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--loopback" => opts.loopback = true,
            "--vsync" => opts.present_mode = PresentMode::Vsync,
            "--insecure" => opts.insecure = true,
            "--no-audio" => opts.audio_enabled = false,
            "--peer-id" => {
                opts.peer_id = iter.next();
            }
            "--stun" => {
                if let Some(raw) = iter.next() {
                    opts.stun_server = Some(
                        raw.parse()
                            .with_context(|| format!("invalid --stun: {raw}"))?,
                    );
                }
            }
            "--rendezvous" => {
                if let Some(raw) = iter.next() {
                    opts.rendezvous_server = Some(
                        raw.parse()
                            .with_context(|| format!("invalid --rendezvous: {raw}"))?,
                    );
                }
            }
            "--relay" => {
                if let Some(raw) = iter.next() {
                    opts.relay_server = Some(
                        raw.parse()
                            .with_context(|| format!("invalid --relay: {raw}"))?,
                    );
                }
            }
            "--connect" => {
                let raw = iter
                    .next()
                    .context("--connect requires an <ip:port> value")?;
                let addr: SocketAddr = raw
                    .parse()
                    .with_context(|| format!("invalid --connect socket address: {raw}"))?;
                opts.connect = Some(addr);
            }
            "--token" => {
                if let Some(val) = iter.next() {
                    opts.token = val;
                }
            }
            "--cert-fingerprint" => {
                opts.cert_fingerprint = iter.next();
            }
            "--codec" => {
                if let Some(val) = iter.next() {
                    opts.codec = match val.to_ascii_lowercase().as_str() {
                        "h264" => VideoCodec::H264,
                        "av1" => VideoCodec::Av1,
                        _ => VideoCodec::Hevc,
                    };
                }
            }
            "--bitrate" => {
                if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
                    opts.bitrate_kbps = val.max(100);
                }
            }
            "--fps" => {
                if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
                    opts.target_fps = val.clamp(1, 240);
                }
            }
            "--output" => {
                if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
                    opts.output_index = val;
                }
            }
            _ => {}
        }
    }
    Ok(opts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_supports_remote_connect_and_tls_flags() {
        let args = [
            "client",
            "--connect",
            "192.168.1.10:9443",
            "--token",
            "abc",
            "--cert-fingerprint",
            "deadbeef",
            "--vsync",
        ]
        .into_iter()
        .map(str::to_owned);
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.connect, Some("192.168.1.10:9443".parse().unwrap()));
        assert_eq!(opts.token, "abc");
        assert_eq!(opts.cert_fingerprint.as_deref(), Some("deadbeef"));
        assert_eq!(opts.present_mode, PresentMode::Vsync);
        assert!(!opts.insecure);
    }
}
