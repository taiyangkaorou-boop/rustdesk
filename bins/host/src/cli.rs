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
        match arg.as_str() {
            "--bind" => {
                let raw = iter.next().context("--bind requires an <ip:port> value")?;
                let addr: SocketAddr = raw
                    .parse()
                    .with_context(|| format!("invalid --bind socket address: {raw}"))?;
                opts.bind = Some(addr);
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
            "--bitrate" => {
                if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
                    opts.bitrate_kbps = val.max(100);
                }
            }
            "--min-bitrate" => {
                if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
                    opts.min_bitrate_kbps = val.max(100);
                }
            }
            "--max-bitrate" => {
                if let Some(val) = iter.next().and_then(|s| s.parse::<u32>().ok()) {
                    opts.max_bitrate_kbps = val.max(100);
                }
            }
            "--no-fec" => opts.fec_enabled = false,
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
            "--once" => opts.once = true,
            _ => {}
        }
    }
    Ok(opts)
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
