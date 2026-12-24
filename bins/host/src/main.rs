//! Host binary orchestrating capture, encoding, transport, and input injection.

use anyhow::{Context, Result};
use codec::EncoderConfig;
use input::ViewportRect;
use protocol::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CODEC_PREFERENCE, VideoCodec, negotiate_video_codec,
};
use tracing_subscriber::EnvFilter;

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[cfg(target_os = "windows")]
fn enable_per_monitor_v2_dpi() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: Configures process-wide DPI awareness early at startup before creating windows.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

#[cfg(not(target_os = "windows"))]
fn enable_per_monitor_v2_dpi() {}

fn probe_supported_codecs() -> Vec<VideoCodec> {
    #[cfg(target_os = "windows")]
    {
        let probed = codec::probe_hardware_encoders();
        if !probed.is_empty() {
            return probed;
        }
    }
    vec![VideoCodec::Hevc, VideoCodec::H264]
}

fn main() -> Result<()> {
    enable_per_monitor_v2_dpi();
    init_tracing();

    let supported = probe_supported_codecs();
    let selected = negotiate_video_codec(&supported, &DEFAULT_CODEC_PREFERENCE)
        .context("failed to negotiate default video codec")?;

    let encoder_cfg = EncoderConfig {
        codec: selected,
        width: 1920,
        height: 1080,
        target_fps: 60,
        bitrate_kbps: 8_000,
        intra_refresh: true,
    };
    encoder_cfg
        .validate()
        .context("invalid default encoder configuration")?;

    let viewport = ViewportRect {
        left: 0,
        top: 0,
        width: encoder_cfg.width,
        height: encoder_cfg.height,
    };

    tracing::info!(
        version = format_args!(
            "{}.{}",
            CURRENT_PROTOCOL_VERSION.major, CURRENT_PROTOCOL_VERSION.minor
        ),
        probed_encoders = ?supported,
        codec = ?selected,
        viewport_valid = viewport.is_valid(),
        "host M2 ready (network transport and input injection scheduled for M3)"
    );
    let _ = (
        capture::CaptureError::Timeout,
        transport::TransportStats::default(),
    );
    Ok(())
}
