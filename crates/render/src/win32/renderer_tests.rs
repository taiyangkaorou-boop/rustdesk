//! Real-GPU unit test verifying the NV12 HLSL draw pass preserves all four quadrant colors.

use windows::Win32::Foundation::HMODULE;
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CPU_ACCESS_READ,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_SAMPLE_DESC,
};

use super::{
    Nv12DrawPipeline, create_linear_sampler, create_params_buffer, create_plane_srv,
    create_shaders, execute_nv12_draw,
};
use crate::ColorSpace;
use crate::layout::ViewportF32;
use crate::win32::shader::compile_nv12_shaders;

fn create_test_device() -> (ID3D11Device, ID3D11DeviceContext) {
    let mut device = None;
    let mut context = None;
    // SAFETY: Standard hardware D3D11 device creation in test scope.
    let res = unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
    };
    assert!(res.is_ok(), "D3D11CreateDevice failed: {res:?}");
    let (Some(device), Some(context)) = (device, context) else {
        panic!("D3D11CreateDevice returned null device/context");
    };
    (device, context)
}

fn create_quadrant_nv12_texture(device: &ID3D11Device, size: u32) -> ID3D11Texture2D {
    let half = size as usize / 2;
    let mut data = vec![0u8; (size * size * 3 / 2) as usize];
    let y_plane_bytes = (size * size) as usize;
    for y in 0..size as usize {
        for x in 0..size as usize {
            let (yv, u, v): (u8, u8, u8) = match (x >= half, y >= half) {
                (false, false) => (63, 102, 240), // Red
                (true, false) => (173, 42, 26),   // Green
                (false, true) => (32, 240, 118),  // Blue
                (true, true) => (44, 128, 128),   // Dark gray
            };
            data[y * size as usize + x] = yv;
            if y % 2 == 0 && x % 2 == 0 {
                let uv_idx = y_plane_bytes + (y / 2) * size as usize + x;
                data[uv_idx] = u;
                data[uv_idx + 1] = v;
            }
        }
    }
    let desc = D3D11_TEXTURE2D_DESC {
        Width: size,
        Height: size,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: data.as_ptr().cast(),
        SysMemPitch: size,
        SysMemSlicePitch: 0,
    };
    let mut tex = None;
    // SAFETY: `data` matches NV12 `size x size` layout with row pitch `size`.
    let res = unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) };
    assert!(res.is_ok(), "CreateTexture2D(NV12) failed: {res:?}");
    let Some(tex) = tex else {
        panic!("CreateTexture2D(NV12) returned null");
    };
    tex
}

fn read_quadrant_rgb(
    device: &ID3D11Device,
    ctx: &ID3D11DeviceContext,
    rt_tex: &ID3D11Texture2D,
    size: u32,
) -> [(u8, u8, u8); 4] {
    let staging_desc = D3D11_TEXTURE2D_DESC {
        Width: size,
        Height: size,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        ..Default::default()
    };
    let mut staging = None;
    // SAFETY: Test-only staging readback allowed by AGENTS.md.
    let res = unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) };
    assert!(res.is_ok(), "CreateTexture2D(staging) failed: {res:?}");
    let Some(staging) = staging else {
        panic!("staging texture null");
    };
    // SAFETY: Copies rendered BGRA image into matching staging texture.
    unsafe { ctx.CopyResource(&staging, rt_tex) };
    let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
    // SAFETY: Maps staging texture for CPU read.
    let res = unsafe { ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) };
    assert!(res.is_ok(), "Map failed: {res:?}");
    let pitch = mapped.RowPitch as usize;
    let base = mapped.pData.cast::<u8>();
    let q = size as usize / 4;
    let pts = [(q, q), (q * 3, q), (q, q * 3), (q * 3, q * 3)];
    let mut out = [(0u8, 0u8, 0u8); 4];
    for (i, (x, y)) in pts.into_iter().enumerate() {
        // SAFETY: Coordinates lie strictly inside the mapped `size x size` BGRA buffer.
        unsafe {
            let b = *base.add(y * pitch + x * 4);
            let g = *base.add(y * pitch + x * 4 + 1);
            let r = *base.add(y * pitch + x * 4 + 2);
            out[i] = (r, g, b);
        }
    }
    // SAFETY: Unmaps staging texture before return.
    unsafe { ctx.Unmap(&staging, 0) };
    out
}

#[test]
#[ignore = "requires Windows GPU and interactive desktop session"]
fn nv12_shader_pass_renders_all_four_quadrants_distinctly() {
    let size = 64u32;
    let (device, ctx) = create_test_device();
    let nv12 = create_quadrant_nv12_texture(&device, size);
    let srv_y = create_plane_srv(&device, &nv12, DXGI_FORMAT_R8_UNORM).unwrap();
    let srv_uv = create_plane_srv(&device, &nv12, DXGI_FORMAT_R8G8_UNORM).unwrap();

    let rt_desc = D3D11_TEXTURE2D_DESC {
        Width: size,
        Height: size,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        ..Default::default()
    };
    let mut rt_tex = None;
    // SAFETY: Creates offscreen BGRA render target texture.
    unsafe { device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex)) }.unwrap();
    let rt_tex = rt_tex.unwrap();
    let mut rtv = None;
    // SAFETY: Creates default RTV for the offscreen BGRA texture.
    unsafe { device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv)) }.unwrap();
    let rtv = rtv.unwrap();

    let (vs_bytes, ps_bytes) = compile_nv12_shaders().unwrap();
    let (vs, ps) = create_shaders(&device, &vs_bytes, &ps_bytes).unwrap();
    let sampler = create_linear_sampler(&device).unwrap();
    let params = create_params_buffer(&device).unwrap();
    let pipeline = Nv12DrawPipeline {
        context: &ctx,
        vertex_shader: &vs,
        pixel_shader: &ps,
        sampler: &sampler,
        params_buffer: &params,
    };
    let vp = ViewportF32 {
        x: 0.0,
        y: 0.0,
        width: size as f32,
        height: size as f32,
    };
    execute_nv12_draw(
        &pipeline,
        &rtv,
        [srv_y, srv_uv],
        vp,
        ColorSpace::Bt709Limited,
    );

    let px = read_quadrant_rgb(&device, &ctx, &rt_tex, size);
    assert!(
        px[0].0 > 200 && px[0].1 < 50 && px[0].2 < 50,
        "red quadrant={:?}",
        px[0]
    );
    assert!(
        px[1].1 > 200 && px[1].0 < 50 && px[1].2 < 50,
        "green quadrant={:?}",
        px[1]
    );
    assert!(
        px[2].2 > 200 && px[2].0 < 50 && px[2].1 < 50,
        "blue quadrant={:?}",
        px[2]
    );
    assert!(
        px[3].0 < 60 && px[3].1 < 60 && px[3].2 < 60,
        "gray quadrant={:?}",
        px[3]
    );
}
