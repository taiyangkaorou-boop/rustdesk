//! Host binary orchestrating capture, encoding, transport, and input injection.

mod cli;
mod d3d11_init;
mod service;
mod session;

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, OnceLock};

use anyhow::{Context, Result};
use codec::EncoderConfig;
use input::ViewportRect;
use protocol::{
    CURRENT_PROTOCOL_VERSION, DEFAULT_CODEC_PREFERENCE, VideoCodec, negotiate_video_codec,
};
use tracing_subscriber::EnvFilter;

static STOP_FLAG: OnceLock<Arc<AtomicBool>> = OnceLock::new();

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

#[cfg(target_os = "windows")]
fn install_ctrl_c_handler() -> Arc<AtomicBool> {
    use std::sync::atomic::Ordering;
    use windows::Win32::System::Console::SetConsoleCtrlHandler;

    let stop = STOP_FLAG
        .get_or_init(|| Arc::new(AtomicBool::new(false)))
        .clone();
    unsafe extern "system" fn handler(_ctrl_type: u32) -> windows_core::BOOL {
        if let Some(flag) = STOP_FLAG.get() {
            flag.store(true, Ordering::Release);
        }
        windows_core::BOOL(1)
    }
    // SAFETY: Registers a static, signal-safe console control handler that sets an AtomicBool.
    let _ = unsafe { SetConsoleCtrlHandler(Some(handler), true) };
    stop
}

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
    d3d11_init::enable_per_monitor_v2_dpi();
    init_tracing();

    let options = cli::parse_args(std::env::args())?;
    #[cfg(target_os = "windows")]
    if options.install_service {
        return service::win32_scm::install_service(&[]);
    }
    #[cfg(target_os = "windows")]
    if options.uninstall_service {
        return service::win32_scm::uninstall_service();
    }
    #[cfg(target_os = "windows")]
    if options.service_mode {
        return service::win32_scm::run_service_dispatcher(options);
    }
    #[cfg(target_os = "windows")]
    if options.session_worker {
        let _ = service::desktop::attach_thread_to_active_input_desktop();
    }
    #[cfg(target_os = "windows")]
    if let Some(bind_addr) = options.bind {
        let stop = install_ctrl_c_handler();
        return session::run_host(bind_addr, options, stop);
    }

    let supported = probe_supported_codecs();
    let selected = negotiate_video_codec(&supported, &DEFAULT_CODEC_PREFERENCE)
        .context("failed to negotiate default video codec")?;

    let encoder_cfg = EncoderConfig {
        codec: selected,
        width: 1920,
        height: 1080,
        target_fps: options.target_fps,
        bitrate_kbps: options.bitrate_kbps,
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
        "host M3 ready (pass --bind <ip:port> --token <secret> to start remote session server)"
    );
    let _ = (
        capture::CaptureError::Timeout,
        transport::TransportStats::default(),
    );
    Ok(())
}
