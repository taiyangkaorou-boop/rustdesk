//! Shared multithread-protected D3D11 device initialization and DPI awareness setup.

#[cfg(target_os = "windows")]
use anyhow::{Context, Result};
#[cfg(target_os = "windows")]
use windows::Win32::Foundation::HMODULE;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
#[cfg(target_os = "windows")]
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
    D3D11CreateDevice, ID3D11Device, ID3D11Multithread,
};
#[cfg(target_os = "windows")]
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
#[cfg(target_os = "windows")]
use windows_core::Interface;

/// Enables Per-Monitor V2 DPI awareness before any windows or DXGI outputs are queried.
pub fn enable_per_monitor_v2_dpi() {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: Process-wide DPI configuration called before creating UI objects.
        let _ =
            unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    }
}

/// Creates the single shared hardware `ID3D11Device` with multithread protection enabled.
#[cfg(target_os = "windows")]
pub fn create_shared_d3d11_device() -> Result<ID3D11Device> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let mut device = None;
    let mut active_level = D3D_FEATURE_LEVEL_11_0;
    // SAFETY: Standard hardware D3D11 device creation into stack-local output slots.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut active_level),
            None,
        )
    }
    .context("D3D11CreateDevice failed (hardware BGRA+VIDEO device required)")?;
    let device = device.context("D3D11CreateDevice returned null device")?;

    let mt10: ID3D10Multithread = device
        .cast()
        .context("failed to query ID3D10Multithread on shared device")?;
    // SAFETY: Enables thread-safe concurrent use across capture, codec, and render threads.
    let _ = unsafe { mt10.SetMultithreadProtected(true) };
    if let Ok(mt11) = device.cast::<ID3D11Multithread>() {
        // SAFETY: Mirrors multithread protection on `ID3D11Multithread` when exposed.
        let _ = unsafe { mt11.SetMultithreadProtected(true) };
    }

    tracing::info!(feature_level = ?active_level, "created shared multithread-protected D3D11 device");
    Ok(device)
}
