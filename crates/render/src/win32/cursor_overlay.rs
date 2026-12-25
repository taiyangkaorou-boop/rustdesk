//! GPU-only alpha-blended cursor overlay drawn directly onto the D3D11 swap-chain back buffer.

use std::mem::size_of;

use protocol::{CursorPosition, CursorShape};
use windows::Win32::Graphics::Direct3D::D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BLEND_DESC,
    D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_OP_ADD, D3D11_BLEND_SRC_ALPHA, D3D11_BUFFER_DESC,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_RENDER_TARGET_BLEND_DESC, D3D11_SUBRESOURCE_DATA,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_IMMUTABLE, D3D11_VIEWPORT,
    ID3D11BlendState, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader,
    ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D,
    ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};

use crate::RenderError;
use crate::cursor_bitmap::{ConvertedCursorRgba, compute_cursor_ndc_rect, convert_cursor_to_bgra};
use crate::layout::ViewportF32;
use crate::win32::shader::compile_cursor_shaders;

#[repr(C)]
#[derive(Clone, Copy)]
struct CursorParams {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

struct ActiveCursorTexture {
    shape_hash: u64,
    converted: ConvertedCursorRgba,
    _texture: ID3D11Texture2D,
    srv: ID3D11ShaderResourceView,
}

/// Manages D3D11 cursor overlay shaders, blend state, and active GPU cursor texture.
pub(crate) struct CursorOverlay {
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    params_buffer: ID3D11Buffer,
    active: Option<ActiveCursorTexture>,
}

impl CursorOverlay {
    pub(crate) fn new(device: &ID3D11Device) -> Result<Self, RenderError> {
        let (vs_bytes, ps_bytes) = compile_cursor_shaders()?;
        let mut vs = None;
        // SAFETY: `vs_bytes` is validated DXBC produced by `D3DCompile`.
        unsafe { device.CreateVertexShader(&vs_bytes, None, Some(&mut vs)) }.map_err(|err| {
            RenderError::Platform {
                code: err.code().0,
                context: "CreateVertexShader(cursor)",
            }
        })?;
        let mut ps = None;
        // SAFETY: `ps_bytes` is validated DXBC produced by `D3DCompile`.
        unsafe { device.CreatePixelShader(&ps_bytes, None, Some(&mut ps)) }.map_err(|err| {
            RenderError::Platform {
                code: err.code().0,
                context: "CreatePixelShader(cursor)",
            }
        })?;
        let blend_state = create_alpha_blend_state(device)?;
        let params_buffer = create_cursor_params_buffer(device)?;
        Ok(Self {
            vertex_shader: vs.ok_or(RenderError::Platform {
                code: -1,
                context: "CreateVertexShader(cursor) returned null",
            })?,
            pixel_shader: ps.ok_or(RenderError::Platform {
                code: -1,
                context: "CreatePixelShader(cursor) returned null",
            })?,
            blend_state,
            params_buffer,
            active: None,
        })
    }

    pub(crate) fn is_active_for(&self, shape_hash: u64) -> bool {
        self.active
            .as_ref()
            .is_some_and(|cur| cur.shape_hash == shape_hash)
    }

    pub(crate) fn ensure_shape_uploaded(
        &mut self,
        device: &ID3D11Device,
        shape: &CursorShape,
    ) -> Result<(), RenderError> {
        if self
            .active
            .as_ref()
            .is_some_and(|cur| cur.shape_hash == shape.shape_hash)
        {
            return Ok(());
        }
        let converted = convert_cursor_to_bgra(shape)?;
        let (texture, srv) = upload_cursor_texture(device, &converted)?;
        self.active = Some(ActiveCursorTexture {
            shape_hash: shape.shape_hash,
            converted,
            _texture: texture,
            srv,
        });
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn draw(
        &self,
        context: &ID3D11DeviceContext,
        rtv: &ID3D11RenderTargetView,
        sampler: &ID3D11SamplerState,
        surface: (u32, u32),
        video_vp: ViewportF32,
        remote_frame: (u32, u32),
        pos: CursorPosition,
    ) {
        let Some(active) = &self.active else {
            return;
        };
        if active.shape_hash != pos.shape_hash {
            return;
        }
        let Some(rect) =
            compute_cursor_ndc_rect(surface, video_vp, remote_frame, pos, &active.converted)
        else {
            return;
        };
        let params = CursorParams {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        };
        let full_vp = D3D11_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: surface.0 as f32,
            Height: surface.1 as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };
        let rtvs = [Some(rtv.clone())];
        let srvs = [Some(active.srv.clone())];
        let empty_srvs = [None];
        let samplers = [Some(sampler.clone())];
        let cbuffers = [Some(self.params_buffer.clone())];

        // SAFETY: All D3D11 objects belong to the shared device and remain live for this draw call.
        unsafe {
            context.UpdateSubresource(
                &self.params_buffer,
                0,
                None,
                std::ptr::from_ref(&params).cast(),
                0,
                0,
            );
            context.OMSetRenderTargets(Some(&rtvs), None);
            context.OMSetBlendState(&self.blend_state, None, 0xFFFF_FFFF);
            context.RSSetViewports(Some(std::slice::from_ref(&full_vp)));
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            context.VSSetShader(&self.vertex_shader, None);
            context.PSSetShader(&self.pixel_shader, None);
            context.VSSetConstantBuffers(0, Some(&cbuffers));
            context.PSSetSamplers(0, Some(&samplers));
            context.PSSetShaderResources(0, Some(&srvs));
            context.Draw(6, 0);
            context.PSSetShaderResources(0, Some(&empty_srvs));
            context.OMSetBlendState(None, None, 0xFFFF_FFFF);
        }
    }
}

fn create_alpha_blend_state(device: &ID3D11Device) -> Result<ID3D11BlendState, RenderError> {
    let rt_blend = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D11_BLEND_SRC_ALPHA,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_SRC_ALPHA,
        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0] = rt_blend;
    let mut state = None;
    // SAFETY: Standard straight-alpha blend state descriptor.
    unsafe { device.CreateBlendState(&desc, Some(&mut state)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateBlendState(cursor)",
        }
    })?;
    state.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateBlendState(cursor) returned null",
    })
}

fn create_cursor_params_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer, RenderError> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<CursorParams>() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    // SAFETY: `CursorParams` is 16 bytes as required by D3D11 constant buffers.
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateBuffer(CursorParams)",
        }
    })?;
    buffer.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateBuffer(CursorParams) returned null",
    })
}

fn upload_cursor_texture(
    device: &ID3D11Device,
    cursor: &ConvertedCursorRgba,
) -> Result<(ID3D11Texture2D, ID3D11ShaderResourceView), RenderError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: cursor.width,
        Height: cursor.height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_IMMUTABLE,
        BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
        ..Default::default()
    };
    let init = D3D11_SUBRESOURCE_DATA {
        pSysMem: cursor.bgra_pixels.as_ptr().cast(),
        SysMemPitch: cursor.width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture = None;
    // SAFETY: `cursor.bgra_pixels` has length `width * height * 4` matching `SysMemPitch`.
    unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut texture)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateTexture2D(cursor)",
        }
    })?;
    let texture = texture.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateTexture2D(cursor) returned null",
    })?;
    let mut srv = None;
    // SAFETY: `texture` has `D3D11_BIND_SHADER_RESOURCE`.
    unsafe { device.CreateShaderResourceView(&texture, None, Some(&mut srv)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateShaderResourceView(cursor)",
        }
    })?;
    let srv = srv.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateShaderResourceView(cursor) returned null",
    })?;
    Ok((texture, srv))
}
