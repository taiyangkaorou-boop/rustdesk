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

#[cfg(target_os = "windows")]
fn sample_nv12_quadrants(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    src_tex: &windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    subresource: u32,
) -> Result<[(u8, u8, u8); 4], windows::core::Error> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_TEXTURE2D_DESC,
        D3D11_USAGE_STAGING,
    };

    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: Queries dimensions and format of the valid GPU NV12 texture.
    unsafe { src_tex.GetDesc(&mut desc) };
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: desc.Width,
        Height: desc.Height,
        MipLevels: 1,
        ArraySize: 1,
        Format: desc.Format,
        SampleDesc: desc.SampleDesc,
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging = None;
    // SAFETY: Test-only staging texture readback allowed by AGENTS.md.
    unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }?;
    let staging = staging.ok_or_else(windows::core::Error::from_thread)?;
    // SAFETY: Gets immediate context for staging copy.
    let ctx = unsafe { device.GetImmediateContext() }?;
    // SAFETY: Copies single subresource into identically sized staging texture.
    unsafe { ctx.CopySubresourceRegion(&staging, 0, 0, 0, 0, src_tex, subresource, None) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: Maps test-only staging texture for CPU read.
    unsafe { ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }?;
    let pitch = mapped.RowPitch as usize;
    let h = desc.Height as usize;
    let base = mapped.pData.cast::<u8>();
    let points = [
        (desc.Width as usize / 4, h / 4),
        (desc.Width as usize * 3 / 4, h / 4),
        (desc.Width as usize / 4, h * 3 / 4),
        (desc.Width as usize * 3 / 4, h * 3 / 4),
    ];
    let mut out = [(0u8, 0u8, 0u8); 4];
    for (i, (x, y)) in points.into_iter().enumerate() {
        // SAFETY: Coordinates lie strictly inside the mapped NV12 Y and UV planes.
        unsafe {
            let yv = *base.add(y * pitch + x);
            let uv_row = base.add((h + y / 2) * pitch);
            let u = *uv_row.add(x & !1);
            let v = *uv_row.add((x & !1) + 1);
            out[i] = (yv, u, v);
        }
    }
    // SAFETY: Unmaps the staging texture before dropping.
    unsafe { ctx.Unmap(&staging, 0) };
    Ok(out)
}

#[cfg(target_os = "windows")]
fn create_quadrant_bgra_texture(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    w: u32,
    h: u32,
) -> Result<windows::Win32::Graphics::Direct3D11::ID3D11Texture2D, windows::core::Error> {
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_SUBRESOURCE_DATA,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

    let mut pixels = vec![0u8; (w * h * 4) as usize];
    for y in 0..h {
        for x in 0..w {
            let bgra: [u8; 4] = match (x >= w / 2, y >= h / 2) {
                (false, false) => [0, 0, 255, 255],
                (true, false) => [0, 255, 0, 255],
                (false, true) => [255, 0, 0, 255],
                (true, true) => [32, 32, 32, 255],
            };
            let off = ((y * w + x) * 4) as usize;
            pixels[off..off + 4].copy_from_slice(&bgra);
        }
    }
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
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: pixels.as_ptr().cast(),
        SysMemPitch: w * 4,
        SysMemSlicePitch: 0,
    };
    let mut bgra = None;
    // SAFETY: Creates a valid GPU BGRA texture initialized with 4 color quadrants.
    unsafe { device.CreateTexture2D(&tex_desc, Some(&init), Some(&mut bgra)) }?;
    bgra.ok_or_else(windows::core::Error::from_thread)
}

#[cfg(target_os = "windows")]
#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn mf_gpu_pipeline_preserves_quadrant_colors() {
    use codec::{
        ColorConverter, D3d11ColorConverter, DecoderConfig, EncodeInput, EncoderConfig,
        MfVideoDecoder, MfVideoEncoder, VideoDecoder, VideoEncoder,
    };
    use protocol::VideoCodec;

    let device = create_test_d3d11_device();
    let (w, h) = (1280u32, 720u32);
    let bgra = create_quadrant_bgra_texture(&device, w, h).unwrap();
    let mut converter = D3d11ColorConverter::new(device.clone(), w, h, 3).unwrap();
    let nv12_first = converter.convert(&bgra).unwrap();
    let stage1 = sample_nv12_quadrants(&device, &nv12_first, 0).unwrap();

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
        device.clone(),
        DecoderConfig {
            codec: active_codec,
            width: w,
            height: h,
        },
    )
    .unwrap();

    let mut last_stage2 = None;
    for idx in 0..15u64 {
        let nv12 = converter.convert(&bgra).unwrap();
        let input = EncodeInput {
            capture_ts_us: idx * 16_667,
            force_keyframe: idx == 0,
            texture: nv12,
        };
        if let Some(frame) = encoder.encode(&input).unwrap()
            && let Some(decoded) = decoder.decode(&frame).unwrap()
        {
            last_stage2 = Some(
                sample_nv12_quadrants(
                    &device,
                    decoded.texture.texture(),
                    decoded.subresource_index,
                )
                .unwrap(),
            );
        }
    }
    let stage2 = last_stage2.expect("expected at least one decoded frame");
    assert!(
        stage2[1].0 > stage2[0].0.saturating_add(40)
            && stage2[1].0 > stage2[3].0.saturating_add(60),
        "decoded quadrant luminance lost contrast: stage1={stage1:?} stage2={stage2:?}"
    );
}
