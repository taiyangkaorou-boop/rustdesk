//! Media Foundation DXVA hardware video decoder outputting zero-copy NV12 GPU textures.

use std::ffi::c_void;
use std::slice;

use protocol::monotonic_now_us;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate, IMFDXGIBuffer, IMFMediaType, IMFSample,
    IMFTransform, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY,
    MF_MT_FRAME_SIZE, MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MFCreateMediaType,
    MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFT_MESSAGE_COMMAND_FLUSH,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_REGISTER_TYPE_INFO,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive,
};
use windows_core::Interface;

use crate::nalu::align_even_dimension;
use crate::win32::mf_util::{
    DxgiDeviceManagerGuard, MfSessionGuard, MftOutputBufferGuard, codec_to_mf_guid,
    enumerate_decoder_mfts, mft_friendly_name, pack_u32_pair, variant_bool,
};
use crate::{CodecError, DecodedFrame, DecoderConfig, EncodedFrame, VideoDecoder};

/// Zero-copy DXVA decoded NV12 texture keeping its backing `IMFSample` alive until rendered.
#[derive(Clone)]
pub struct DecodedGpuTexture {
    texture: ID3D11Texture2D,
    subresource_index: u32,
    _sample_guard: IMFSample,
}

// SAFETY: `ID3D11Texture2D` (on a multithread-protected `ID3D11Device`) and `IMFSample` are
// agile COM interfaces safe to transfer across threads so the decode worker can hand off the
// decoded GPU surface to the render UI thread without CPU readback.
unsafe impl Send for DecodedGpuTexture {}

impl DecodedGpuTexture {
    /// Returns the borrowed D3D11 NV12 texture (may be a `Texture2DArray`).
    #[must_use]
    pub const fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }

    /// Returns the texture array slice index holding the decoded frame.
    #[must_use]
    pub const fn subresource_index(&self) -> u32 {
        self.subresource_index
    }
}

impl AsRef<ID3D11Texture2D> for DecodedGpuTexture {
    fn as_ref(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

/// Low-latency Media Foundation DXVA hardware decoder bound to a shared `ID3D11Device`.
pub struct MfVideoDecoder {
    transform: IMFTransform,
    activate: IMFActivate,
    _dxgi_manager: DxgiDeviceManagerGuard,
    // Declared last so `MFShutdown`/`CoUninitialize` runs after all COM interfaces drop.
    _session: MfSessionGuard,
    _config: DecoderConfig,
}

impl MfVideoDecoder {
    /// Creates a hardware decoder for `config.codec` bound to the shared `ID3D11Device`.
    ///
    /// # Errors
    /// Returns [`CodecError`] if no hardware decoder MFT is available or negotiation fails.
    pub fn new(device: ID3D11Device, mut config: DecoderConfig) -> Result<Self, CodecError> {
        config.validate()?;
        config.width = align_even_dimension(config.width);
        config.height = align_even_dimension(config.height);

        let session = MfSessionGuard::new()?;
        let dxgi_manager = DxgiDeviceManagerGuard::new(&device)?;
        let in_guid = codec_to_mf_guid(config.codec)?;
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: in_guid,
        };
        let activates = enumerate_decoder_mfts(Some(&in_info))?;
        let mut last_err = None;
        for activate in activates {
            let name = mft_friendly_name(&activate);
            match try_init_decoder_candidate(&activate, &dxgi_manager, &config, in_guid) {
                Ok(transform) => {
                    tracing::info!(
                        decoder = %name,
                        codec = ?config.codec,
                        "initialized Media Foundation video decoder"
                    );
                    return Ok(Self {
                        _session: session,
                        _dxgi_manager: dxgi_manager,
                        activate,
                        transform,
                        _config: config,
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        decoder = %name,
                        codec = ?config.codec,
                        error = %err,
                        "decoder MFT candidate failed; trying next"
                    );
                    // SAFETY: Releases any partially activated COM object before moving on.
                    let _ = unsafe { activate.ShutdownObject() };
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or(CodecError::UnsupportedCodec(config.codec)))
    }

    fn pull_output(
        &mut self,
        frame: &EncodedFrame,
    ) -> Result<Option<DecodedFrame<DecodedGpuTexture>>, CodecError> {
        for _ in 0..2 {
            let mut out_guard = MftOutputBufferGuard::new(0);
            let mut status = 0u32;
            // SAFETY: DXVA decoder provides its own GPU texture samples.
            let res = unsafe {
                self.transform
                    .ProcessOutput(0, slice::from_mut(&mut out_guard.inner), &mut status)
            };
            match res {
                Ok(()) => {
                    let Some(sample) = out_guard.take_sample() else {
                        return Ok(None);
                    };
                    let gpu_tex = extract_dxgi_texture(sample)?;
                    return Ok(Some(DecodedFrame {
                        frame_id: frame.frame_id,
                        capture_ts_us: frame.capture_ts_us,
                        decode_done_ts_us: monotonic_now_us(),
                        subresource_index: gpu_tex.subresource_index,
                        texture: gpu_tex,
                    }));
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    select_nv12_output_type(&self.transform)?;
                }
                Err(err) => {
                    return Err(CodecError::Platform {
                        code: err.code().0,
                        context: "decoder ProcessOutput",
                    });
                }
            }
        }
        Ok(None)
    }
}

impl VideoDecoder for MfVideoDecoder {
    type OutputTexture = DecodedGpuTexture;

    fn decode(
        &mut self,
        frame: &EncodedFrame,
    ) -> Result<Option<DecodedFrame<Self::OutputTexture>>, CodecError> {
        let sample = create_bitstream_sample(&frame.payload, frame.capture_ts_us)?;
        // SAFETY: Feeds an encoded Annex-B frame sample into decoder stream 0.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(|err| {
            CodecError::Platform {
                code: err.code().0,
                context: "decoder ProcessInput",
            }
        })?;
        self.pull_output(frame)
    }

    fn reset(&mut self) -> Result<(), CodecError> {
        // SAFETY: Flushes queued reference frames inside the decoder MFT.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0)
                .map_err(|err| CodecError::Platform {
                    code: err.code().0,
                    context: "decoder flush",
                })
        }
    }
}

impl Drop for MfVideoDecoder {
    fn drop(&mut self) {
        // SAFETY: Ends streaming and releases hardware decoder COM resources cleanly.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

fn try_init_decoder_candidate(
    activate: &IMFActivate,
    dxgi_manager: &DxgiDeviceManagerGuard,
    config: &DecoderConfig,
    in_guid: windows_core::GUID,
) -> Result<IMFTransform, CodecError> {
    // SAFETY: Activates the decoder COM object returned by `MFTEnumEx`.
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "IMFActivate::ActivateObject(decoder)",
        })?;
    enable_low_latency(&transform);
    let manager_ptr = dxgi_manager.raw().as_raw() as usize;
    // SAFETY: `dxgi_manager` remains alive inside `MfVideoDecoder` for the lifetime of `transform`.
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager_ptr) };
    // MF decoders MUST configure input type before output type.
    configure_decoder_input(&transform, config, in_guid)?;
    select_nv12_output_type(&transform)?;
    // SAFETY: Transitions the decoder MFT into active streaming state.
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }
    Ok(transform)
}

fn enable_low_latency(transform: &IMFTransform) {
    // SAFETY: Queries attributes handle to configure low-latency mode if supported.
    if let Ok(attrs) = unsafe { transform.GetAttributes() } {
        // SAFETY: `MF_LOW_LATENCY` accepts a `u32` boolean (`1` = true).
        let _ = unsafe { attrs.SetUINT32(&MF_LOW_LATENCY, 1) };
    }
    if let Ok(api) = transform.cast::<ICodecAPI>() {
        let low = variant_bool(true);
        // SAFETY: `CODECAPI_AVLowLatencyMode` expects a `VT_BOOL` value.
        let _ = unsafe { api.SetValue(&CODECAPI_AVLowLatencyMode, &low) };
    }
}

fn configure_decoder_input(
    transform: &IMFTransform,
    config: &DecoderConfig,
    input_guid: windows_core::GUID,
) -> Result<(), CodecError> {
    let frame_size = pack_u32_pair(config.width, config.height);
    // SAFETY: Creates and configures the compressed video input media type.
    let in_type: IMFMediaType =
        unsafe { MFCreateMediaType() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "MFCreateMediaType(decoder_input)",
        })?;
    // SAFETY: Populates valid elementary stream attributes.
    unsafe {
        let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &input_guid);
        let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size);
        transform.SetInputType(0, &in_type, 0)
    }
    .map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "decoder SetInputType",
    })
}

fn select_nv12_output_type(transform: &IMFTransform) -> Result<(), CodecError> {
    for index in 0..32 {
        // SAFETY: Iterates available output media types until `MFVideoFormat_NV12` is found.
        let Ok(candidate) = (unsafe { transform.GetOutputAvailableType(0, index) }) else {
            break;
        };
        // SAFETY: Queries subtype GUID from the returned media type.
        let subtype = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.ok();
        if subtype == Some(MFVideoFormat_NV12) {
            // SAFETY: Selects the hardware-advertised NV12 output media type.
            unsafe { transform.SetOutputType(0, &candidate, 0) }.map_err(|err| {
                CodecError::Platform {
                    code: err.code().0,
                    context: "decoder SetOutputType(NV12)",
                }
            })?;
            return Ok(());
        }
    }
    Err(CodecError::DecodeFailed {
        context: "hardware decoder did not advertise NV12 output",
    })
}

fn create_bitstream_sample(payload: &[u8], capture_ts_us: u64) -> Result<IMFSample, CodecError> {
    let len = u32::try_from(payload.len()).map_err(|_| CodecError::DecodeFailed {
        context: "encoded frame exceeds u32 size",
    })?;
    // SAFETY: Allocates a Media Foundation memory buffer sized exactly to `payload`.
    let buffer = unsafe { MFCreateMemoryBuffer(len) }.map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "MFCreateMemoryBuffer(decoder_input)",
    })?;
    let mut dst_ptr = std::ptr::null_mut();
    // SAFETY: `Lock` grants mutable access to `len` bytes until `Unlock`.
    unsafe { buffer.Lock(&mut dst_ptr, None, None) }.map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "IMFMediaBuffer::Lock(decoder_input)",
    })?;
    if !dst_ptr.is_null() && !payload.is_empty() {
        // SAFETY: Destination has capacity `len == payload.len()`.
        unsafe { std::ptr::copy_nonoverlapping(payload.as_ptr(), dst_ptr, payload.len()) };
    }
    // SAFETY: Unlocks and records valid byte length.
    unsafe {
        let _ = buffer.Unlock();
        let _ = buffer.SetCurrentLength(len);
    }
    // SAFETY: Wraps the buffer in a fresh sample with monotonic timestamp.
    let sample = unsafe { MFCreateSample() }.map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "MFCreateSample(decoder_input)",
    })?;
    let pts_100ns = i64::try_from(capture_ts_us.saturating_mul(10)).unwrap_or(0);
    // SAFETY: Attaches the populated buffer and sample time.
    unsafe {
        sample
            .AddBuffer(&buffer)
            .map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "IMFSample::AddBuffer(decoder_input)",
            })?;
        let _ = sample.SetSampleTime(pts_100ns);
    }
    Ok(sample)
}

fn extract_dxgi_texture(sample: IMFSample) -> Result<DecodedGpuTexture, CodecError> {
    // SAFETY: DXVA decoders return buffer 0 backed by `IMFDXGIBuffer`.
    let buffer = unsafe { sample.GetBufferByIndex(0) }.map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "IMFSample::GetBufferByIndex(0)",
    })?;
    let dxgi_buf: IMFDXGIBuffer = buffer.cast().map_err(|_| CodecError::DecodeFailed {
        context: "decoded output buffer is not backed by IMFDXGIBuffer",
    })?;
    let mut raw_ptr: *mut c_void = std::ptr::null_mut();
    // SAFETY: `raw_ptr` is initialized to null and receives an owned COM reference on success.
    unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_ptr) }.map_err(|err| {
        CodecError::Platform {
            code: err.code().0,
            context: "IMFDXGIBuffer::GetResource",
        }
    })?;
    if raw_ptr.is_null() {
        return Err(CodecError::DecodeFailed {
            context: "IMFDXGIBuffer::GetResource returned null texture",
        });
    }
    // SAFETY: `GetResource` succeeded with a non-null `ID3D11Texture2D` reference owned by us.
    let texture = unsafe { ID3D11Texture2D::from_raw(raw_ptr) };
    // SAFETY: Queries the texture array slice index containing this frame.
    let subresource_index = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
    Ok(DecodedGpuTexture {
        texture,
        subresource_index,
        _sample_guard: sample,
    })
}
