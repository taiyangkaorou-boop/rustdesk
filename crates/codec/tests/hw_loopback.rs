//! Hardware integration tests for D3D11 NV12 conversion and Media Foundation codec loopback.

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn mf_hardware_encoder_and_decoder_probe_runs() {
    let encoders = codec::probe_hardware_encoders();
    let decoders = codec::probe_hardware_decoders();
    assert!(
        !encoders.is_empty() && !decoders.is_empty(),
        "expected both hardware encoders and DXVA decoders: encoders={encoders:?}, decoders={decoders:?}"
    );
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn mf_encoder_and_decoder_instantiate_on_local_gpu() {
    use codec::{DecoderConfig, EncoderConfig, MfVideoDecoder, MfVideoEncoder};
    use protocol::VideoCodec;
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D10::ID3D10Multithread;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
        D3D11CreateDevice,
    };
    use windows::core::Interface;

    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let mut device = None;
    // SAFETY: Standard hardware D3D11 device creation in test scope.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            flags,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
    }
    .unwrap();
    let device = device.unwrap();
    let mt: ID3D10Multithread = device.cast().unwrap();
    // SAFETY: Enables multithread protection for Media Foundation.
    let _ = unsafe { mt.SetMultithreadProtected(true) };

    let (_encoder, active_codec) = MfVideoEncoder::new_with_fallback(
        device.clone(),
        EncoderConfig {
            codec: VideoCodec::H264,
            width: 1280,
            height: 720,
            target_fps: 60,
            bitrate_kbps: 4_000,
            intra_refresh: true,
        },
    )
    .unwrap();
    let _decoder = MfVideoDecoder::new(
        device,
        DecoderConfig {
            codec: active_codec,
            width: 1280,
            height: 720,
        },
    )
    .unwrap();
}
