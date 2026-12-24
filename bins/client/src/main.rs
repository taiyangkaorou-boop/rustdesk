//! Client binary orchestrating transport, decoding, rendering, and input capture.

mod d3d11_init;
mod loopback;

use anyhow::{Context, Result};
use codec::DecoderConfig;
use protocol::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CODEC_PREFERENCE, VideoCodec, negotiate_video_codec,
};
use render::{ColorSpace, RenderConfig};
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

fn main() -> Result<()> {
    d3d11_init::enable_per_monitor_v2_dpi();
    init_tracing();

    let options = loopback::parse_args(std::env::args());
    #[cfg(target_os = "windows")]
    if options.enabled {
        return loopback::run_loopback(options);
    }

    let supported = [VideoCodec::Hevc, VideoCodec::H264];
    let selected = negotiate_video_codec(&supported, &DEFAULT_CODEC_PREFERENCE)
        .context("failed to negotiate default video codec")?;

    let decoder_cfg = DecoderConfig {
        codec: selected,
        width: 1920,
        height: 1080,
    };
    decoder_cfg
        .validate()
        .context("invalid default decoder configuration")?;

    let render_cfg = RenderConfig {
        width: decoder_cfg.width,
        height: decoder_cfg.height,
        present_mode: options.present_mode,
        color_space: ColorSpace::Bt709Limited,
    };
    render_cfg
        .validate()
        .context("invalid default render configuration")?;

    tracing::info!(
        version = format_args!(
            "{}.{}",
            CURRENT_PROTOCOL_VERSION.major, CURRENT_PROTOCOL_VERSION.minor
        ),
        codec = ?selected,
        present_mode = ?render_cfg.present_mode,
        color_space = ?render_cfg.color_space,
        "client M2 ready (pass --loopback to start local GPU zero-copy pipeline)"
    );
    let _ = (
        capture::CaptureError::Timeout,
        input::ViewportRect {
            left: 0,
            top: 0,
            width: 1,
            height: 1,
        },
        transport::TransportStats::default(),
    );
    Ok(())
}
