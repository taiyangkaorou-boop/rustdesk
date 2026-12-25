//! RustDesk-Next desktop GUI wrapper entrypoint.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod theme;
mod ui_home;
mod ui_panels;

use eframe::egui;
use tracing_subscriber::EnvFilter;

#[cfg(target_os = "windows")]
fn enable_per_monitor_v2_dpi() {
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    // SAFETY: Called once at process startup before creating any windows.
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt().with_env_filter(filter).try_init();
}

fn main() -> eframe::Result {
    #[cfg(target_os = "windows")]
    enable_per_monitor_v2_dpi();
    init_tracing();

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport: egui::ViewportBuilder::default()
            .with_title("RustDesk-Next 远程桌面")
            .with_inner_size([1100.0, 720.0])
            .with_min_inner_size([900.0, 600.0]),
        ..Default::default()
    };

    eframe::run_native(
        "RustDesk-Next",
        options,
        Box::new(|cc| Ok(Box::new(app::RemoteDesktopApp::new(cc)))),
    )
}
