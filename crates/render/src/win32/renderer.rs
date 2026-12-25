//! Native D3D11 Flip-Model renderer with waitable swap chain and dual-plane NV12 HLSL shader.

use std::mem::size_of;

use protocol::{CursorPosition, CursorShape, monotonic_now_us};
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC,
    D3D11_COMPARISON_NEVER, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_SAMPLER_DESC,
    D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0, D3D11_TEX2D_SRV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIEWPORT,
    ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11PixelShader, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8G8_UNORM,
    DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_FEATURE_PRESENT_ALLOW_TEARING,
    DXGI_PRESENT, DXGI_PRESENT_ALLOW_TEARING, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_CHAIN_FLAG, DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING,
    DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT, DXGI_SWAP_EFFECT_FLIP_DISCARD,
    DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2, IDXGIFactory5, IDXGISwapChain1,
    IDXGISwapChain2,
};
use windows::Win32::System::Threading::WaitForSingleObjectEx;
use windows_core::Interface;

use crate::layout::{CursorShapeCache, compute_letterbox_viewport};
use crate::win32::cursor_overlay::CursorOverlay;
use crate::win32::shader::compile_nv12_shaders;
use crate::{
    ColorSpace, PresentMode, PresentStats, RenderConfig, RenderError, RenderFrame, VideoRenderer,
};

#[repr(C)]
#[derive(Clone, Copy)]
struct RenderParams {
    color_space: u32,
    _pad0: u32,
    uv_scale_x: f32,
    uv_scale_y: f32,
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() && !self.0.0.is_null() {
            // SAFETY: Handle was returned by `GetFrameLatencyWaitableObject` and owned by us.
            let _ = unsafe { CloseHandle(self.0) };
        }
    }
}

struct CopyNv12Cache {
    width: u32,
    height: u32,
    texture: ID3D11Texture2D,
    srv_y: ID3D11ShaderResourceView,
    srv_uv: ID3D11ShaderResourceView,
}

/// Zero-copy D3D11 Flip-Model renderer using a dual-plane NV12 HLSL Pixel Shader.
pub struct D3d11Renderer {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    swap_chain_flags: DXGI_SWAP_CHAIN_FLAG,
    waitable_handle: OwnedHandle,
    allow_tearing: bool,
    present_mode: PresentMode,
    width: u32,
    height: u32,
    rtv: Option<ID3D11RenderTargetView>,
    vertex_shader: ID3D11VertexShader,
    pixel_shader: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    params_buffer: ID3D11Buffer,
    nv12_copy_cache: Option<CopyNv12Cache>,
    cursor_overlay: CursorOverlay,
    cursor_cache: CursorShapeCache,
    last_cursor_pos: Option<CursorPosition>,
    last_frame_color_space: ColorSpace,
    cursor_dirty: bool,
}

impl D3d11Renderer {
    /// Creates a waitable Flip-Model swap chain and NV12 shader pipeline on `device`.
    ///
    /// # Errors
    /// Returns [`RenderError`] if configuration is invalid or D3D11/DXGI setup fails.
    pub fn new(
        device: ID3D11Device,
        hwnd: HWND,
        config: RenderConfig,
    ) -> Result<Self, RenderError> {
        config.validate()?;
        // SAFETY: `device` is a valid multithread-protected `ID3D11Device`.
        let context: ID3D11DeviceContext =
            unsafe { device.GetImmediateContext() }.map_err(|err| RenderError::Platform {
                code: err.code().0,
                context: "GetImmediateContext",
            })?;

        let (swap_chain, flags, allow_tearing) = create_swap_chain(&device, hwnd, &config)?;
        let waitable_handle = configure_max_latency_one(&swap_chain)?;
        let rtv = create_back_buffer_rtv(&device, &swap_chain)?;

        let (vs_bytes, ps_bytes) = compile_nv12_shaders()?;
        let (vertex_shader, pixel_shader) = create_shaders(&device, &vs_bytes, &ps_bytes)?;
        let sampler = create_linear_sampler(&device)?;
        let params_buffer = create_params_buffer(&device)?;
        let cursor_overlay = CursorOverlay::new(&device)?;
        clear_rtv_black(&context, &rtv);
        let _ = present_with_mode(&swap_chain, config.present_mode, allow_tearing);

        Ok(Self {
            device,
            context,
            swap_chain,
            swap_chain_flags: flags,
            waitable_handle,
            allow_tearing,
            present_mode: config.present_mode,
            width: config.width,
            height: config.height,
            rtv: Some(rtv),
            vertex_shader,
            pixel_shader,
            sampler,
            params_buffer,
            nv12_copy_cache: None,
            cursor_overlay,
            cursor_cache: CursorShapeCache::default(),
            last_cursor_pos: None,
            last_frame_color_space: config.color_space,
            cursor_dirty: false,
        })
    }

    /// Re-presents the cached GPU desktop texture with the updated cursor overlay (zero CPU
    /// readback and zero video re-encoding on mouse movement).
    ///
    /// # Errors
    /// Returns [`RenderError`] on device loss or swap-chain present failure.
    pub fn present_cursor_only(&mut self) -> Result<bool, RenderError> {
        if !self.cursor_dirty {
            return Ok(false);
        }
        let Some(cache) = &self.nv12_copy_cache else {
            return Ok(false);
        };
        let rtv = self.rtv.as_ref().ok_or(RenderError::SwapChainOutOfDate)?;
        self.draw_nv12(
            rtv,
            [cache.srv_y.clone(), cache.srv_uv.clone()],
            (cache.width, cache.height),
            self.last_frame_color_space,
        );
        self.draw_cursor_if_visible(rtv, (cache.width, cache.height));
        self.present_back_buffer()?;
        self.cursor_dirty = false;
        Ok(true)
    }

    fn draw_cursor_if_visible(&self, rtv: &ID3D11RenderTargetView, frame_size: (u32, u32)) {
        let Some(pos) = self.last_cursor_pos else {
            return;
        };
        let video_vp =
            compute_letterbox_viewport(self.width, self.height, frame_size.0, frame_size.1);
        self.cursor_overlay.draw(
            &self.context,
            rtv,
            &self.sampler,
            (self.width, self.height),
            video_vp,
            frame_size,
            pos,
        );
    }

    fn present_back_buffer(&self) -> Result<(), RenderError> {
        present_with_mode(&self.swap_chain, self.present_mode, self.allow_tearing)
    }

    /// Returns the most recently reported cursor position, if any.
    #[must_use]
    pub const fn last_cursor_position(&self) -> Option<CursorPosition> {
        self.last_cursor_pos
    }

    /// Returns the number of cached cursor shapes.
    #[must_use]
    pub fn cached_cursor_count(&self) -> usize {
        self.cursor_cache.len()
    }

    /// Returns `true` when the remote cursor overlay is visible and has a matching uploaded shape.
    #[must_use]
    pub fn is_remote_cursor_visible(&self) -> bool {
        self.last_cursor_pos
            .is_some_and(|pos| pos.visible && self.cursor_overlay.is_active_for(pos.shape_hash))
    }

    fn cache_nv12_frame(
        &mut self,
        src_tex: &ID3D11Texture2D,
        subresource_index: u32,
    ) -> Result<(ID3D11ShaderResourceView, ID3D11ShaderResourceView, u32, u32), RenderError> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: Queries dimensions and bind flags of the valid source texture.
        unsafe { src_tex.GetDesc(&mut desc) };

        // GPU-only VRAM copy releases the DXVA decoder surface immediately and allows static
        // desktop re-compositing whenever the cursor moves.
        let needs_recreate = match &self.nv12_copy_cache {
            Some(cache) => cache.width != desc.Width || cache.height != desc.Height,
            None => true,
        };
        if needs_recreate {
            self.nv12_copy_cache = Some(create_nv12_copy_cache(
                &self.device,
                desc.Width,
                desc.Height,
            )?);
        }
        let Some(cache) = &self.nv12_copy_cache else {
            return Err(RenderError::Platform {
                code: -1,
                context: "NV12 copy cache missing",
            });
        };
        // SAFETY: Copies slice `subresource_index` into an identically sized GPU NV12 texture.
        unsafe {
            self.context.CopySubresourceRegion(
                &cache.texture,
                0,
                0,
                0,
                0,
                src_tex,
                subresource_index,
                None,
            );
        }
        Ok((
            cache.srv_y.clone(),
            cache.srv_uv.clone(),
            cache.width,
            cache.height,
        ))
    }

    fn draw_nv12(
        &self,
        rtv: &ID3D11RenderTargetView,
        srvs: [ID3D11ShaderResourceView; 2],
        frame_size: (u32, u32),
        color_space: ColorSpace,
    ) {
        let vp = compute_letterbox_viewport(self.width, self.height, frame_size.0, frame_size.1);
        let pipeline = Nv12DrawPipeline {
            context: &self.context,
            vertex_shader: &self.vertex_shader,
            pixel_shader: &self.pixel_shader,
            sampler: &self.sampler,
            params_buffer: &self.params_buffer,
        };
        execute_nv12_draw(&pipeline, rtv, srvs, vp, color_space);
    }
}

struct Nv12DrawPipeline<'a> {
    context: &'a ID3D11DeviceContext,
    vertex_shader: &'a ID3D11VertexShader,
    pixel_shader: &'a ID3D11PixelShader,
    sampler: &'a ID3D11SamplerState,
    params_buffer: &'a ID3D11Buffer,
}

fn clear_rtv_black(context: &ID3D11DeviceContext, rtv: &ID3D11RenderTargetView) {
    let black = [0.0f32, 0.0, 0.0, 1.0];
    // SAFETY: `rtv` is a valid render target view on the same device as `context`.
    unsafe { context.ClearRenderTargetView(rtv, &black) };
}

fn present_with_mode(
    swap_chain: &IDXGISwapChain1,
    present_mode: PresentMode,
    allow_tearing: bool,
) -> Result<(), RenderError> {
    let (sync_interval, flags) = match present_mode {
        PresentMode::LowLatencyTearing if allow_tearing => (0, DXGI_PRESENT_ALLOW_TEARING),
        PresentMode::LowLatencyTearing => (0, DXGI_PRESENT(0)),
        PresentMode::Vsync => (1, DXGI_PRESENT(0)),
    };
    // SAFETY: Presents back buffer 0 with configured tearing/vsync mode.
    let hr = unsafe { swap_chain.Present(sync_interval, flags) };
    if hr.is_err() {
        return Err(map_dxgi_error(hr, "IDXGISwapChain::Present"));
    }
    Ok(())
}

fn execute_nv12_draw(
    p: &Nv12DrawPipeline<'_>,
    rtv: &ID3D11RenderTargetView,
    srvs: [ID3D11ShaderResourceView; 2],
    vp: crate::layout::ViewportF32,
    color_space: ColorSpace,
) {
    let params = RenderParams {
        color_space: match color_space {
            ColorSpace::Bt709Limited => 0,
            ColorSpace::Bt709Full => 1,
            ColorSpace::Srgb => 2,
        },
        _pad0: 0,
        uv_scale_x: 1.0,
        uv_scale_y: 1.0,
    };
    let d3d_vp = D3D11_VIEWPORT {
        TopLeftX: vp.x,
        TopLeftY: vp.y,
        Width: vp.width,
        Height: vp.height,
        MinDepth: 0.0,
        MaxDepth: 1.0,
    };
    let black = [0.0f32, 0.0, 0.0, 1.0];
    let rtvs = [Some(rtv.clone())];
    let srvs = [Some(srvs[0].clone()), Some(srvs[1].clone())];
    let empty_srvs = [None, None];
    let samplers = [Some(p.sampler.clone())];
    let cbuffers = [Some(p.params_buffer.clone())];

    // SAFETY: All pipeline objects live on the same device and remain alive for the draw call.
    // Bind `b0` on BOTH VS (for `uv_scale_*`) and PS (for `color_space`), then unbind SRVs
    // immediately so DXVA decoder surfaces are never held past Present.
    unsafe {
        p.context.UpdateSubresource(
            p.params_buffer,
            0,
            None,
            std::ptr::from_ref(&params).cast(),
            0,
            0,
        );
        p.context.ClearRenderTargetView(rtv, &black);
        p.context.OMSetRenderTargets(Some(&rtvs), None);
        p.context
            .RSSetViewports(Some(std::slice::from_ref(&d3d_vp)));
        p.context
            .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
        p.context.VSSetShader(p.vertex_shader, None);
        p.context.VSSetConstantBuffers(0, Some(&cbuffers));
        p.context.PSSetShader(p.pixel_shader, None);
        p.context.PSSetConstantBuffers(0, Some(&cbuffers));
        p.context.PSSetSamplers(0, Some(&samplers));
        p.context.PSSetShaderResources(0, Some(&srvs));
        p.context.Draw(3, 0);
        p.context.PSSetShaderResources(0, Some(&empty_srvs));
    }
}

impl VideoRenderer for D3d11Renderer {
    type InputTexture = ID3D11Texture2D;

    fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidSize { width, height });
        }
        // Release RTV before resizing swap-chain buffers (DXGI requirement).
        self.rtv = None;
        // SAFETY: All outstanding back-buffer references have been dropped above.
        unsafe {
            self.swap_chain.ResizeBuffers(
                0,
                width,
                height,
                DXGI_FORMAT_UNKNOWN,
                self.swap_chain_flags,
            )
        }
        .map_err(|err| map_dxgi_error(err.code(), "IDXGISwapChain::ResizeBuffers"))?;
        self.width = width;
        self.height = height;
        let rtv = create_back_buffer_rtv(&self.device, &self.swap_chain)?;
        if self.nv12_copy_cache.is_none() {
            clear_rtv_black(&self.context, &rtv);
            let _ = present_with_mode(&self.swap_chain, self.present_mode, self.allow_tearing);
        }
        self.rtv = Some(rtv);
        self.cursor_dirty = true;
        Ok(())
    }

    fn render_frame(
        &mut self,
        frame: &RenderFrame<Self::InputTexture>,
    ) -> Result<PresentStats, RenderError> {
        if !self.waitable_handle.0.is_invalid() && !self.waitable_handle.0.0.is_null() {
            // SAFETY: Waits briefly for the swap chain latency slot to minimize queued frames.
            let _ = unsafe { WaitForSingleObjectEx(self.waitable_handle.0, 50, false) };
        }
        let (srv_y, srv_uv, fw, fh) =
            self.cache_nv12_frame(&frame.texture, frame.subresource_index)?;
        self.last_frame_color_space = frame.color_space;
        let rtv = self.rtv.as_ref().ok_or(RenderError::SwapChainOutOfDate)?;
        self.draw_nv12(rtv, [srv_y, srv_uv], (fw, fh), frame.color_space);
        self.draw_cursor_if_visible(rtv, (fw, fh));
        self.present_back_buffer()?;
        self.cursor_dirty = false;
        Ok(PresentStats {
            frame_id: frame.frame_id,
            present_ts_us: monotonic_now_us(),
        })
    }

    fn update_cursor_shape(&mut self, shape: &CursorShape) -> Result<(), RenderError> {
        self.cursor_cache.insert(shape.clone());
        let _ = self
            .cursor_overlay
            .ensure_shape_uploaded(&self.device, shape);
        self.cursor_dirty = true;
        Ok(())
    }

    fn update_cursor_position(&mut self, pos: CursorPosition) -> Result<(), RenderError> {
        self.last_cursor_pos = Some(pos);
        if let Some(cached) = self.cursor_cache.get(pos.shape_hash).cloned() {
            let _ = self
                .cursor_overlay
                .ensure_shape_uploaded(&self.device, &cached);
        }
        self.cursor_dirty = true;
        Ok(())
    }
}

fn create_swap_chain(
    device: &ID3D11Device,
    hwnd: HWND,
    config: &RenderConfig,
) -> Result<(IDXGISwapChain1, DXGI_SWAP_CHAIN_FLAG, bool), RenderError> {
    let dxgi_device: IDXGIDevice = device.cast().map_err(|err| RenderError::Platform {
        code: err.code().0,
        context: "cast IDXGIDevice",
    })?;
    // SAFETY: Queries adapter and owning DXGI factory for `device`.
    let factory: IDXGIFactory2 = unsafe {
        dxgi_device
            .GetAdapter()
            .and_then(|adapter| adapter.GetParent::<IDXGIFactory2>())
    }
    .map_err(|err| RenderError::Platform {
        code: err.code().0,
        context: "GetParent::<IDXGIFactory2>",
    })?;

    let tearing_supported = check_allow_tearing(&factory);
    let allow_tearing = config.present_mode == PresentMode::LowLatencyTearing && tearing_supported;
    let mut flags = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT;
    if allow_tearing {
        flags |= DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING;
    }

    let desc = DXGI_SWAP_CHAIN_DESC1 {
        Width: config.width,
        Height: config.height,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
        AlphaMode: windows::Win32::Graphics::Dxgi::Common::DXGI_ALPHA_MODE_IGNORE,
        Flags: flags.0 as u32,
    };
    // SAFETY: `hwnd` is a valid window owned by the calling UI thread.
    let swap_chain = unsafe { factory.CreateSwapChainForHwnd(device, hwnd, &desc, None, None) }
        .map_err(|err| RenderError::Platform {
            code: err.code().0,
            context: "CreateSwapChainForHwnd",
        })?;
    Ok((swap_chain, flags, allow_tearing))
}

fn check_allow_tearing(factory: &IDXGIFactory2) -> bool {
    let Ok(factory5) = factory.cast::<IDXGIFactory5>() else {
        return false;
    };
    let mut allow = 0u32;
    // SAFETY: Queries a single `BOOL`/`u32` feature support flag.
    let res = unsafe {
        factory5.CheckFeatureSupport(
            DXGI_FEATURE_PRESENT_ALLOW_TEARING,
            std::ptr::from_mut(&mut allow).cast(),
            size_of::<u32>() as u32,
        )
    };
    res.is_ok() && allow != 0
}

fn configure_max_latency_one(swap_chain: &IDXGISwapChain1) -> Result<OwnedHandle, RenderError> {
    let swap_chain2: IDXGISwapChain2 = swap_chain.cast().map_err(|err| RenderError::Platform {
        code: err.code().0,
        context: "cast IDXGISwapChain2",
    })?;
    // SAFETY: Limits internal swap-chain latency queue to 1 frame.
    unsafe { swap_chain2.SetMaximumFrameLatency(1) }.map_err(|err| RenderError::Platform {
        code: err.code().0,
        context: "SetMaximumFrameLatency(1)",
    })?;
    // SAFETY: Returns a waitable handle owned by the caller.
    let handle = unsafe { swap_chain2.GetFrameLatencyWaitableObject() };
    Ok(OwnedHandle(handle))
}

fn create_back_buffer_rtv(
    device: &ID3D11Device,
    swap_chain: &IDXGISwapChain1,
) -> Result<ID3D11RenderTargetView, RenderError> {
    // SAFETY: Back buffer index 0 always exists on a valid swap chain.
    let back_buffer: ID3D11Texture2D =
        unsafe { swap_chain.GetBuffer(0) }.map_err(|err| RenderError::Platform {
            code: err.code().0,
            context: "IDXGISwapChain::GetBuffer(0)",
        })?;
    let mut rtv = None;
    // SAFETY: Creates a default RTV matching the swap-chain back buffer format.
    unsafe { device.CreateRenderTargetView(&back_buffer, None, Some(&mut rtv)) }.map_err(
        |err| RenderError::Platform {
            code: err.code().0,
            context: "CreateRenderTargetView",
        },
    )?;
    rtv.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateRenderTargetView returned null",
    })
}

fn create_shaders(
    device: &ID3D11Device,
    vs_bytes: &[u8],
    ps_bytes: &[u8],
) -> Result<(ID3D11VertexShader, ID3D11PixelShader), RenderError> {
    let mut vs = None;
    // SAFETY: `vs_bytes` is validated DXBC emitted by `D3DCompile`.
    unsafe { device.CreateVertexShader(vs_bytes, None, Some(&mut vs)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateVertexShader",
        }
    })?;
    let mut ps = None;
    // SAFETY: `ps_bytes` is validated DXBC emitted by `D3DCompile`.
    unsafe { device.CreatePixelShader(ps_bytes, None, Some(&mut ps)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreatePixelShader",
        }
    })?;
    Ok((
        vs.ok_or(RenderError::Platform {
            code: -1,
            context: "CreateVertexShader returned null",
        })?,
        ps.ok_or(RenderError::Platform {
            code: -1,
            context: "CreatePixelShader returned null",
        })?,
    ))
}

fn create_linear_sampler(device: &ID3D11Device) -> Result<ID3D11SamplerState, RenderError> {
    let desc = D3D11_SAMPLER_DESC {
        Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
        AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
        ComparisonFunc: D3D11_COMPARISON_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let mut sampler = None;
    // SAFETY: `desc` is a valid linear clamp sampler descriptor.
    unsafe { device.CreateSamplerState(&desc, Some(&mut sampler)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateSamplerState",
        }
    })?;
    sampler.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateSamplerState returned null",
    })
}

fn create_params_buffer(device: &ID3D11Device) -> Result<ID3D11Buffer, RenderError> {
    let desc = D3D11_BUFFER_DESC {
        ByteWidth: size_of::<RenderParams>() as u32,
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
        ..Default::default()
    };
    let mut buffer = None;
    // SAFETY: `RenderParams` is 16-byte aligned as required by D3D11 constant buffers.
    unsafe { device.CreateBuffer(&desc, None, Some(&mut buffer)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateBuffer(RenderParams)",
        }
    })?;
    buffer.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateBuffer returned null",
    })
}

fn create_plane_srv(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> Result<ID3D11ShaderResourceView, RenderError> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv = None;
    // SAFETY: `texture` has `D3D11_BIND_SHADER_RESOURCE` and `format` matches the NV12 plane.
    unsafe { device.CreateShaderResourceView(texture, Some(&desc), Some(&mut srv)) }.map_err(
        |err| RenderError::Platform {
            code: err.code().0,
            context: "CreateShaderResourceView(NV12_plane)",
        },
    )?;
    srv.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateShaderResourceView returned null",
    })
}

fn create_nv12_copy_cache(
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<CopyNv12Cache, RenderError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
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
    let mut texture = None;
    // SAFETY: Creates a GPU-only NV12 texture supporting `D3D11_BIND_SHADER_RESOURCE`.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(|err| {
        RenderError::Platform {
            code: err.code().0,
            context: "CreateTexture2D(NV12_copy_cache)",
        }
    })?;
    let texture = texture.ok_or(RenderError::Platform {
        code: -1,
        context: "CreateTexture2D(NV12_copy_cache) returned null",
    })?;
    let srv_y = create_plane_srv(device, &texture, DXGI_FORMAT_R8_UNORM)?;
    let srv_uv = create_plane_srv(device, &texture, DXGI_FORMAT_R8G8_UNORM)?;
    Ok(CopyNv12Cache {
        width,
        height,
        texture,
        srv_y,
        srv_uv,
    })
}

fn map_dxgi_error(code: windows_core::HRESULT, context: &'static str) -> RenderError {
    if code == DXGI_ERROR_DEVICE_REMOVED || code == DXGI_ERROR_DEVICE_RESET {
        RenderError::DeviceLost
    } else {
        RenderError::Platform {
            code: code.0,
            context,
        }
    }
}

#[cfg(test)]
#[path = "renderer_tests.rs"]
mod tests;
