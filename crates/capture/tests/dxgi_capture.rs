//! Hardware integration tests for DXGI Desktop Duplication.

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn dxgi_capturer_acquires_desktop_output_metadata() {
    use capture::{ComMtaGuard, DxgiCapturer, DxgiCapturerConfig, ScreenCapturer};
    use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
        D3D11CreateDevice,
    };

    let _com = ComMtaGuard::new().expect("COM MTA init");
    let mut device = None;
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    // SAFETY: Standard D3D11 hardware device creation into a local Option output slot.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .expect("create D3D11 device");
    let device = device.expect("non-null device");
    let capturer =
        DxgiCapturer::new(device, DxgiCapturerConfig::default()).expect("create DXGI capturer");
    let info = capturer.output_info();
    assert!(info.width > 0 && info.height > 0);
}
