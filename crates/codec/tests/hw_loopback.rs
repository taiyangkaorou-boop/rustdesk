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
fn create_test_d3d11_device() -> windows::Win32::Graphics::Direct3D11::ID3D11Device {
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
    let res = unsafe {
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
    };
    assert!(res.is_ok(), "D3D11CreateDevice failed: {res:?}");
    let Some(device) = device else {
        panic!("D3D11CreateDevice returned null device");
    };
    if let Ok(mt) = device.cast::<ID3D10Multithread>() {
        // SAFETY: Enables multithread protection for Media Foundation.
        let _ = unsafe { mt.SetMultithreadProtected(true) };
    }
    device
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn mf_encoder_and_decoder_instantiate_on_local_gpu() {
    use codec::{DecoderConfig, EncoderConfig, MfVideoDecoder, MfVideoEncoder};
    use protocol::VideoCodec;

    let device = create_test_d3d11_device();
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

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn mf_gpu_encode_decode_fifteen_frames_without_crash() {
    use codec::{
        ColorConverter, D3d11ColorConverter, DecoderConfig, EncodeInput, EncoderConfig,
        MfVideoDecoder, MfVideoEncoder, VideoDecoder, VideoEncoder,
    };
    use protocol::VideoCodec;
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let device = create_test_d3d11_device();
    let (w, h) = (1280u32, 720u32);
    let tex_desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut bgra = None;
    // SAFETY: Creates a valid GPU BGRA texture matching converter input format.
    unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut bgra)) }.unwrap();
    let bgra = bgra.unwrap();

    let mut converter = D3d11ColorConverter::new(device.clone(), w, h, 3).unwrap();
    let (mut encoder, active_codec) = MfVideoEncoder::new_with_fallback(
        device.clone(),
        EncoderConfig {
            codec: VideoCodec::H264,
            width: w,
            height: h,
            target_fps: 60,
            bitrate_kbps: 4_000,
            intra_refresh: true,
        },
    )
    .unwrap();
    let mut decoder = MfVideoDecoder::new(
        device,
        DecoderConfig {
            codec: active_codec,
            width: w,
            height: h,
        },
    )
    .unwrap();

    let mut encoded_count = 0usize;
    let mut decoded_count = 0usize;
    for idx in 0..15u64 {
        let nv12 = converter.convert(&bgra).unwrap();
        let input = EncodeInput {
            capture_ts_us: idx * 16_667,
            force_keyframe: idx == 0,
            texture: nv12,
        };
        if let Some(frame) = encoder.encode(&input).unwrap() {
            encoded_count += 1;
            if decoder.decode(&frame).unwrap().is_some() {
                decoded_count += 1;
            }
        }
    }
    assert!(
        encoded_count > 0,
        "expected at least 1 encoded frame, got 0"
    );
    assert!(
        decoded_count > 0,
        "expected at least 1 decoded GPU frame, got 0 (encoded={encoded_count})"
    );
}
