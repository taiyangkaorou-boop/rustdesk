//! GPU-only D3D11 VideoProcessor BGRA-to-NV12 color converter with a reusable texture pool.

use std::mem::ManuallyDrop;

use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_SPEED, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC};
use windows_core::Interface;

use crate::nalu::align_even_dimension;
use crate::{CodecError, ColorConverter};

struct OutputSlot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

/// Hardware fixed-function BGRA→NV12 converter operating strictly in GPU memory.
pub struct D3d11ColorConverter {
    video_device: ID3D11VideoDevice,
    context: ID3D11DeviceContext,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pool: Vec<OutputSlot>,
    next_slot: usize,
    width: u32,
    height: u32,
}

impl D3d11ColorConverter {
    /// Creates a new converter on the shared `ID3D11Device`.
    ///
    /// # Errors
    /// Returns [`CodecError`] if video processor creation or NV12 pool allocation fails.
    pub fn new(
        device: ID3D11Device,
        width: u32,
        height: u32,
        pool_size: usize,
    ) -> Result<Self, CodecError> {
        let aligned_w = align_even_dimension(width);
        let aligned_h = align_even_dimension(height);
        let video_device: ID3D11VideoDevice =
            device.cast().map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "cast ID3D11VideoDevice",
            })?;
        // SAFETY: `device` is a valid initialized `ID3D11Device`.
        let context: ID3D11DeviceContext =
            unsafe { device.GetImmediateContext() }.map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "GetImmediateContext",
            })?;
        let video_context: ID3D11VideoContext =
            context.cast().map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "cast ID3D11VideoContext",
            })?;

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: aligned_w,
            InputHeight: aligned_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: aligned_w,
            OutputHeight: aligned_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        // SAFETY: `content_desc` is a valid stack descriptor for progressive BGRA->NV12 conversion.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content_desc) }
            .map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "CreateVideoProcessorEnumerator",
            })?;
        // SAFETY: `enumerator` was just created on `video_device`.
        let processor =
            unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }.map_err(|err| {
                CodecError::Platform {
                    code: err.code().0,
                    context: "CreateVideoProcessor",
                }
            })?;

        let mut pool = Vec::with_capacity(pool_size.max(2));
        for _ in 0..pool_size.max(2) {
            pool.push(create_nv12_slot(
                &device,
                &video_device,
                &enumerator,
                aligned_w,
                aligned_h,
            )?);
        }

        Ok(Self {
            video_device,
            context,
            video_context,
            enumerator,
            processor,
            pool,
            next_slot: 0,
            width: aligned_w,
            height: aligned_h,
        })
    }

    /// Returns the even-aligned output NV12 width in pixels.
    #[must_use]
    pub const fn output_width(&self) -> u32 {
        self.width
    }

    /// Returns the even-aligned output NV12 height in pixels.
    #[must_use]
    pub const fn output_height(&self) -> u32 {
        self.height
    }
}

impl ColorConverter for D3d11ColorConverter {
    type InputTexture = ID3D11Texture2D;
    type OutputTexture = ID3D11Texture2D;

    fn convert(&mut self, input: &Self::InputTexture) -> Result<Self::OutputTexture, CodecError> {
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view = None;
        // SAFETY: `input` lives on the shared device and `input_view` is a valid out-parameter.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                input,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "CreateVideoProcessorInputView",
        })?;
        let input_view = input_view.ok_or(CodecError::Platform {
            code: -1,
            context: "CreateVideoProcessorInputView returned null",
        })?;

        let slot = &self.pool[self.next_slot];
        self.next_slot = (self.next_slot + 1) % self.pool.len();

        let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: ManuallyDrop::new(Some(input_view)),
            ..Default::default()
        };

        // RGB full-range (Usage=0, RGB_Range=0) -> YCbCr BT.709 studio-range (Usage=0, Nominal_Range=1, YCbCr_Matrix=1).
        let stream_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE { _bitfield: 0 };
        let output_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
            _bitfield: (1 << 2) | (1 << 4),
        };
        // SAFETY: Color-space hints and `VideoProcessorBlt` operate strictly on valid views
        // created from the shared device.
        let blt_res = unsafe {
            self.video_context
                .VideoProcessorSetStreamColorSpace(&self.processor, 0, &stream_cs);
            self.video_context
                .VideoProcessorSetOutputColorSpace(&self.processor, &output_cs);
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &slot.output_view,
                0,
                std::slice::from_ref(&stream),
            )
        };
        // SAFETY: Releases the input view reference owned by `stream.pInputSurface`.
        unsafe { ManuallyDrop::drop(&mut stream.pInputSurface) };

        blt_res.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "VideoProcessorBlt",
        })?;
        // Flush so cross-context NVENC via `IMFDXGIDeviceManager` observes the completed NV12 blt.
        // SAFETY: `self.context` is the immediate context of the shared multithread D3D11 device.
        unsafe { self.context.Flush() };
        Ok(slot.texture.clone())
    }
}

fn create_nv12_slot(
    device: &ID3D11Device,
    video_device: &ID3D11VideoDevice,
    enumerator: &ID3D11VideoProcessorEnumerator,
    width: u32,
    height: u32,
) -> Result<OutputSlot, CodecError> {
    let tex_desc = D3D11_TEXTURE2D_DESC {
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
        BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    // SAFETY: `tex_desc` is a valid default-usage NV12 texture descriptor.
    unsafe { device.CreateTexture2D(&tex_desc, None, Some(&mut texture)) }.map_err(|err| {
        CodecError::Platform {
            code: err.code().0,
            context: "CreateTexture2D(NV12_pool)",
        }
    })?;
    let texture = texture.ok_or(CodecError::Platform {
        code: -1,
        context: "CreateTexture2D(NV12_pool) returned null",
    })?;

    let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
        ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
        },
    };
    let mut output_view = None;
    // SAFETY: `texture` was just created with `D3D11_BIND_RENDER_TARGET` on `device`.
    unsafe {
        video_device.CreateVideoProcessorOutputView(
            &texture,
            enumerator,
            &view_desc,
            Some(&mut output_view),
        )
    }
    .map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "CreateVideoProcessorOutputView",
    })?;
    let output_view = output_view.ok_or(CodecError::Platform {
        code: -1,
        context: "CreateVideoProcessorOutputView returned null",
    })?;

    Ok(OutputSlot {
        texture,
        output_view,
    })
}
