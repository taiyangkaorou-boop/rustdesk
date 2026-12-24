//! Embedded lightweight HLSL dual-plane NV12 vertex/pixel shaders compiled via `D3DCompile`.

use std::ffi::c_void;
use std::slice;

use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows_core::s;

use crate::RenderError;

const NV12_SHADER_HLSL: &[u8] = br#"
cbuffer RenderParams : register(b0)
{
    uint  color_space;
    uint  _pad0;
    float uv_scale_x;
    float uv_scale_y;
};

Texture2DArray<float>  tex_y  : register(t0);
Texture2DArray<float2> tex_uv : register(t1);
SamplerState           linear_sampler : register(s0);

struct VsOut
{
    float4 pos : SV_Position;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint vertex_id : SV_VertexID)
{
    VsOut output;
    float2 texcoord = float2((vertex_id << 1) & 2, vertex_id & 2);
    output.pos = float4(texcoord * float2(2.0, -2.0) + float2(-1.0, 1.0), 0.0, 1.0);
    output.uv  = texcoord * float2(uv_scale_x, uv_scale_y);
    return output;
}

float3 yuv_to_rgb_bt709_limited(float y, float2 uv)
{
    float y_l = 1.16438356 * max(y - 0.0627451, 0.0);
    float u   = uv.x - 0.50196078;
    float v   = uv.y - 0.50196078;
    float r   = y_l + 1.79274107 * v;
    float g   = y_l - 0.21324861 * u - 0.53290933 * v;
    float b   = y_l + 2.11240179 * u;
    return saturate(float3(r, g, b));
}

float3 yuv_to_rgb_bt709_full(float y, float2 uv)
{
    float u = uv.x - 0.5;
    float v = uv.y - 0.5;
    float r = y + 1.5748 * v;
    float g = y - 0.18732427 * u - 0.46812427 * v;
    float b = y + 1.8556 * u;
    return saturate(float3(r, g, b));
}

float4 ps_main(VsOut input) : SV_Target
{
    float3 sample_coord = float3(input.uv, 0.0);
    float  y  = tex_y.Sample(linear_sampler, sample_coord);
    float2 uv = tex_uv.Sample(linear_sampler, sample_coord);

    float3 rgb;
    if (color_space == 1)
    {
        rgb = yuv_to_rgb_bt709_full(y, uv);
    }
    else if (color_space == 2)
    {
        rgb = saturate(float3(y, uv.x, uv.y));
    }
    else
    {
        rgb = yuv_to_rgb_bt709_limited(y, uv);
    }
    return float4(rgb, 1.0);
}
"#;

/// Compiles the embedded vertex and pixel shaders into DXBC bytecode.
pub(crate) fn compile_nv12_shaders() -> Result<(Vec<u8>, Vec<u8>), RenderError> {
    let vs = compile_stage(s!("vs_main"), s!("vs_5_0"))?;
    let ps = compile_stage(s!("ps_main"), s!("ps_5_0"))?;
    Ok((vs, ps))
}

/// Verifies that the embedded dual-plane NV12 HLSL shaders compile cleanly via `D3DCompile`.
///
/// # Errors
/// Returns [`RenderError::Platform`] if shader compilation fails.
pub fn verify_nv12_shaders_compile() -> Result<(), RenderError> {
    let _ = compile_nv12_shaders()?;
    Ok(())
}

fn compile_stage(
    entry: windows_core::PCSTR,
    target: windows_core::PCSTR,
) -> Result<Vec<u8>, RenderError> {
    let mut code: Option<ID3DBlob> = None;
    let mut errors: Option<ID3DBlob> = None;
    // SAFETY: `NV12_SHADER_HLSL` is a static byte slice and entry/target are static ASCII strings.
    let res = unsafe {
        D3DCompile(
            NV12_SHADER_HLSL.as_ptr().cast::<c_void>(),
            NV12_SHADER_HLSL.len(),
            s!("nv12_render.hlsl"),
            None,
            None,
            entry,
            target,
            0,
            0,
            &mut code,
            Some(&mut errors),
        )
    };
    if let Err(err) = res {
        if let Some(blob) = errors {
            let msg = blob_to_string(&blob);
            tracing::error!(hlsl_error = %msg, "HLSL shader compilation failed");
        }
        return Err(RenderError::Platform {
            code: err.code().0,
            context: "D3DCompile(nv12_render.hlsl)",
        });
    }
    let blob = code.ok_or(RenderError::Platform {
        code: -1,
        context: "D3DCompile returned null bytecode blob",
    })?;
    // SAFETY: `blob` is a valid compiled shader buffer.
    let ptr = unsafe { blob.GetBufferPointer() }.cast::<u8>();
    // SAFETY: `GetBufferSize` returns the exact readable byte count for `ptr`.
    let len = unsafe { blob.GetBufferSize() };
    if ptr.is_null() || len == 0 {
        return Err(RenderError::Platform {
            code: -1,
            context: "D3DCompile produced empty bytecode",
        });
    }
    // SAFETY: `ptr` is valid for `len` bytes until `blob` is dropped.
    let bytes = unsafe { slice::from_raw_parts(ptr, len) }.to_vec();
    Ok(bytes)
}

fn blob_to_string(blob: &ID3DBlob) -> String {
    // SAFETY: Error blob holds UTF-8/ASCII diagnostic text.
    let ptr = unsafe { blob.GetBufferPointer() }.cast::<u8>();
    // SAFETY: Returns the exact byte length of the error blob.
    let len = unsafe { blob.GetBufferSize() };
    if ptr.is_null() || len == 0 {
        return String::new();
    }
    // SAFETY: `ptr` is readable for `len` bytes while `blob` is alive.
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    String::from_utf8_lossy(bytes).into_owned()
}
