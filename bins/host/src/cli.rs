//! Lightweight CLI parsing for the `host` binary.

use std::net::SocketAddr;

use anyhow::{Context, Result};
use protocol::VideoCodec;

/// Parsed runtime options for the host server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostOptions {
    /// Start the QUIC server when `Some`, otherwise print readiness diagnostics and exit.
    pub bind: Option<SocketAddr>,
    /// Shared session authentication token required from clients.
    pub token: String,
    /// Preferred video codec (`Hevc` with automatic `H264` fallback).
    pub codec: VideoCodec,
    /// Target encoder bitrate in kilobits per second.
    pub bitrate_kbps: u32,
    /// Minimum ABR target bitrate in kilobits per second.
    pub min_bitrate_kbps: u32,
    /// Maximum ABR target bitrate in kilobits per second.
    pub max_bitrate_kbps: u32,
    /// Enable adaptive Cauchy Reed-Solomon FEC parity shards.
    pub fec_enabled: bool,
    /// Enable WASAPI loopback + Opus audio streaming.
    pub audio_enabled: bool,
    /// Optional STUN server address for NAT reflexive address discovery.
    pub stun_server: Option<SocketAddr>,
    /// Optional rendezvous signaling server address for P2P registration.
    pub rendezvous_server: Option<SocketAddr>,
    /// Optional peer identifier registered on the rendezvous server.
    pub peer_id: Option<String>,
    /// Optional UDP relay server address for Symmetric NAT fallback.
    pub relay_server: Option<SocketAddr>,
    /// Run as a Windows Service under SCM (Session 0).
    pub service_mode: bool,
    /// Internal flag indicating active-console worker spawned by Session 0.
    pub session_worker: bool,
    /// Install Windows Service and exit.
    pub install_service: bool,
    /// Uninstall Windows Service and exit.
    pub uninstall_service: bool,
    /// Target capture/encode frame rate.
    pub target_fps: u32,
    /// DXGI monitor output index.
    pub output_index: u32,
    /// Exit after serving a single client session.
    pub once: bool,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self {
            bind: None,
            token: "rustdesk-dev".to_owned(),
            codec: VideoCodec::Hevc,
            bitrate_kbps: 8_000,
            min_bitrate_kbps: 500,
            max_bitrate_kbps: 20_000,
            fec_enabled: true,
            audio_enabled: true,
            stun_server: None,
            rendezvous_server: None,
            peer_id: None,
            relay_server: None,
            service_mode: false,
            session_worker: false,
            install_service: false,
            uninstall_service: false,
            target_fps: 60,
            output_index: 0,
            once: false,
        }
    }
}

/// Parses command-line arguments into [`HostOptions`].
///
/// # Errors
/// Returns an error if `--bind` is missing or not a valid `ip:port` socket address.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<HostOptions> {
    let mut opts = HostOptions::default();
    let mut iter = args.into_iter().skip(1);
    while let Some(arg) = iter.next() {
        apply_arg(&mut opts, arg.as_str(), &mut iter)?;
    }
    Ok(opts)
}

fn apply_arg<I: Iterator<Item = String>>(
    opts: &mut HostOptions,
    arg: &str,
    iter: &mut I,
) -> Result<()> {
    match arg {
        "--bind" => {
            let raw = iter.next().context("--bind requires an <ip:port> value")?;
            opts.bind = Some(
                raw.parse()
                    .with_context(|| format!("invalid --bind socket address: {raw}"))?,
            );
        }
        "--token" => {
            if let Some(val) = iter.next() {
                opts.token = val;
            }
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
        "--bitrate" => parse_u32_flag(iter, |v| opts.bitrate_kbps = v.max(100)),
        "--min-bitrate" => parse_u32_flag(iter, |v| opts.min_bitrate_kbps = v.max(100)),
        "--max-bitrate" => parse_u32_flag(iter, |v| opts.max_bitrate_kbps = v.max(100)),
        "--fps" => parse_u32_flag(iter, |v| opts.target_fps = v.clamp(1, 240)),
        "--output" => parse_u32_flag(iter, |v| opts.output_index = v),
        "--no-fec" => opts.fec_enabled = false,
        "--no-audio" => opts.audio_enabled = false,
        "--service" => opts.service_mode = true,
        "--session-worker" => opts.session_worker = true,
        "--install-service" => opts.install_service = true,
        "--uninstall-service" => opts.uninstall_service = true,
        "--once" => opts.once = true,
        "--peer-id" => opts.peer_id = iter.next(),
        "--stun" => opts.stun_server = parse_addr_flag(iter, "--stun")?,
        "--rendezvous" => opts.rendezvous_server = parse_addr_flag(iter, "--rendezvous")?,
        "--relay" => opts.relay_server = parse_addr_flag(iter, "--relay")?,
        _ => {}
    }
    Ok(())
}

fn parse_u32_flag<I: Iterator<Item = String>, F: FnOnce(u32)>(iter: &mut I, apply: F) {
    if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
        apply(val);
    }
}

fn parse_addr_flag<I: Iterator<Item = String>>(
    iter: &mut I,
    flag: &str,
) -> Result<Option<SocketAddr>> {
    let Some(raw) = iter.next() else {
        return Ok(None);
    };
    let addr = raw
        .parse()
        .with_context(|| format!("invalid {flag}: {raw}"))?;
    Ok(Some(addr))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_args_parses_host_flags_and_clamps_bounds() {
        let args = [
            "host",
            "--bind",
            "127.0.0.1:9443",
            "--token",
            "secret",
            "--codec",
            "h264",
            "--bitrate",
            "50",
            "--min-bitrate",
            "300",
            "--max-bitrate",
            "15000",
            "--no-fec",
            "--fps",
            "500",
            "--output",
            "1",
            "--once",
        ]
        .into_iter()
        .map(str::to_owned);
        let opts = parse_args(args).unwrap();
        assert_eq!(opts.bind, Some("127.0.0.1:9443".parse().unwrap()));
        assert_eq!(opts.token, "secret");
        assert_eq!(opts.codec, VideoCodec::H264);
        assert_eq!(opts.bitrate_kbps, 100);
        assert_eq!(opts.min_bitrate_kbps, 300);
        assert_eq!(opts.max_bitrate_kbps, 15_000);
        assert!(!opts.fec_enabled);
        assert_eq!(opts.target_fps, 240);
        assert_eq!(opts.output_index, 1);
        assert!(opts.once);
    }
}
