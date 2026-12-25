//! Media Foundation hardware video encoder (HEVC preferred, automatic H.264 fallback).

use std::slice;
use std::time::{Duration, Instant};

use bytes::BytesMut;
use protocol::{VideoCodec, monotonic_now_us};
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMaxBitRate, CODECAPI_AVEncCommonMeanBitRate,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame,
    CODECAPI_AVEncVideoGradualIntraRefresh, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFMediaEventGenerator, IMFMediaType, IMFSample, IMFTransform, METransformHaveOutput,
    METransformNeedInput, MF_E_NO_EVENTS_AVAILABLE, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_EVENT_FLAG_NO_WAIT, MF_EVENT_TYPE, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC,
    MF_TRANSFORM_ASYNC_UNLOCK, MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFSampleExtension_CleanPoint,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_END_STREAMING, MFT_MESSAGE_NOTIFY_START_OF_STREAM,
    MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO,
    MFVideoFormat_NV12, MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_LowDelayVBR,
    eAVEncCommonRateControlMode_PeakConstrainedVBR,
};
use windows_core::Interface;

use crate::nalu::{align_even_dimension, is_keyframe_bitstream};
use crate::win32::mf_util::{
    DxgiDeviceManagerGuard, MfSessionGuard, MftOutputBufferGuard, codec_to_mf_guid,
    enumerate_encoder_mfts_for_device, mft_friendly_name, pack_u32_pair, variant_bool, variant_u32,
};
use crate::{CodecError, EncodeInput, EncodedFrame, EncoderConfig, VideoEncoder};

/// Low-latency Media Foundation hardware encoder operating on GPU NV12 textures.
pub struct MfVideoEncoder {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    activate: IMFActivate,
    _dxgi_manager: DxgiDeviceManagerGuard,
    // Declared last so `MFShutdown`/`CoUninitialize` runs after all COM interfaces drop.
    _session: MfSessionGuard,
    output_provides_samples: bool,
    pending_need_input: usize,
    config: EncoderConfig,
    next_frame_id: u32,
    pending_keyframe: bool,
    scratch: BytesMut,
}

impl MfVideoEncoder {
    /// Creates a hardware encoder for `config.codec` bound to the shared `ID3D11Device`.
    ///
    /// # Errors
    /// Returns [`CodecError`] if no hardware MFT matches or stream negotiation fails.
    pub fn new(device: ID3D11Device, mut config: EncoderConfig) -> Result<Self, CodecError> {
        config.validate()?;
        config.width = align_even_dimension(config.width);
        config.height = align_even_dimension(config.height);

        let session = MfSessionGuard::new()?;
        let dxgi_manager = DxgiDeviceManagerGuard::new(&device)?;
        let out_guid = codec_to_mf_guid(config.codec)?;
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: out_guid,
        };
        let activates = enumerate_encoder_mfts_for_device(&device, &out_info)?;
        let mut last_err = None;
        for activate in activates {
            let name = mft_friendly_name(&activate);
            match try_init_encoder_candidate(&activate, &dxgi_manager, &config, out_guid) {
                Ok(parts) => {
                    tracing::info!(
                        encoder = %name,
                        codec = ?config.codec,
                        "initialized Media Foundation video encoder"
                    );
                    return Ok(Self {
                        _session: session,
                        _dxgi_manager: dxgi_manager,
                        activate,
                        transform: parts.transform,
                        codec_api: parts.codec_api,
                        event_gen: parts.event_gen,
                        output_provides_samples: parts.output_provides_samples,
                        pending_need_input: 0,
                        config,
                        next_frame_id: 0,
                        pending_keyframe: true,
                        scratch: BytesMut::with_capacity(256 * 1024),
                    });
                }
                Err(err) => {
                    tracing::warn!(
                        encoder = %name,
                        codec = ?config.codec,
                        error = %err,
                        "encoder MFT candidate failed; trying next"
                    );
                    // SAFETY: Releases any partially activated COM object before moving on.
                    let _ = unsafe { activate.ShutdownObject() };
                    last_err = Some(err);
                }
            }
        }
        Err(last_err.unwrap_or(CodecError::UnsupportedCodec(config.codec)))
    }

    /// Creates a hardware encoder, automatically falling back from HEVC to H.264 when needed.
    ///
    /// # Errors
    /// Returns [`CodecError`] if neither the requested codec nor H.264 fallback succeeds.
    pub fn new_with_fallback(
        device: ID3D11Device,
        config: EncoderConfig,
    ) -> Result<(Self, VideoCodec), CodecError> {
        match Self::new(device.clone(), config) {
            Ok(enc) => Ok((enc, config.codec)),
            Err(err) if config.codec == VideoCodec::Hevc => {
                tracing::info!(
                    error = %err,
                    "HEVC hardware encoder unavailable; falling back to H.264"
                );
                let mut fallback = config;
                fallback.codec = VideoCodec::H264;
                let enc = Self::new(device, fallback)?;
                Ok((enc, VideoCodec::H264))
            }
            Err(err) => Err(err),
        }
    }

    fn apply_force_keyframe(&mut self, force: bool) {
        if !(force || self.pending_keyframe) {
            return;
        }
        self.pending_keyframe = false;
        if let Some(api) = &self.codec_api {
            let val = variant_u32(1);
            // SAFETY: `CODECAPI_AVEncVideoForceKeyFrame` expects a `VT_UI4` variant value `1`.
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncVideoForceKeyFrame, &val) };
        }
    }

    fn create_input_sample(
        &self,
        texture: &ID3D11Texture2D,
        capture_ts_us: u64,
    ) -> Result<IMFSample, CodecError> {
        // SAFETY: Wraps the caller's VRAM NV12 texture directly with zero CPU staging copy.
        let buffer = unsafe { MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false) }
            .map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "MFCreateDXGISurfaceBuffer",
            })?;
        // SAFETY: Creates a fresh Media Foundation sample container.
        let sample = unsafe { MFCreateSample() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "MFCreateSample",
        })?;
        let duration_100ns = 10_000_000i64 / i64::from(self.config.target_fps.max(1));
        let pts_100ns = i64::try_from(capture_ts_us.saturating_mul(10)).unwrap_or(0);
        // SAFETY: Attaches the DXGI surface buffer and monotonic timestamps to `sample`.
        unsafe {
            sample
                .AddBuffer(&buffer)
                .map_err(|err| CodecError::Platform {
                    code: err.code().0,
                    context: "IMFSample::AddBuffer",
                })?;
            let _ = sample.SetSampleTime(pts_100ns);
            let _ = sample.SetSampleDuration(duration_100ns);
        }
        Ok(sample)
    }

    fn drain_output(&mut self, capture_ts_us: u64) -> Result<Option<EncodedFrame>, CodecError> {
        let mut out_guard = MftOutputBufferGuard::new(0);
        if !self.output_provides_samples {
            let sample = allocate_output_sample(self.config.width, self.config.height)?;
            out_guard.inner.pSample = std::mem::ManuallyDrop::new(Some(sample));
        }
        let mut status = 0u32;
        // SAFETY: `out_guard` owns any sample returned or provided and drops it safely.
        let res = unsafe {
            self.transform
                .ProcessOutput(0, slice::from_mut(&mut out_guard.inner), &mut status)
        };
        match res {
            Ok(()) => {}
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
            Err(err) => {
                return Err(CodecError::Platform {
                    code: err.code().0,
                    context: "encoder ProcessOutput",
                });
            }
        }
        let Some(sample) = out_guard.take_sample() else {
            return Ok(None);
        };
        let payload = copy_sample_to_bytes(&sample, &mut self.scratch)?;
        // SAFETY: Reads the optional clean-point attribute indicating an IDR sample.
        let clean_point = unsafe { sample.GetUINT32(&MFSampleExtension_CleanPoint) }.unwrap_or(0);
        let is_keyframe = clean_point != 0 || is_keyframe_bitstream(self.config.codec, &payload);
        let frame_id = self.next_frame_id;
        self.next_frame_id = self.next_frame_id.wrapping_add(1);
        Ok(Some(EncodedFrame {
            codec: self.config.codec,
            frame_id,
            capture_ts_us,
            encode_done_ts_us: monotonic_now_us(),
            is_keyframe,
            is_intra_refresh: self.config.intra_refresh && !is_keyframe,
            payload,
        }))
    }
}

impl VideoEncoder for MfVideoEncoder {
    type InputTexture = ID3D11Texture2D;

    fn encode(
        &mut self,
        input: &EncodeInput<Self::InputTexture>,
    ) -> Result<Option<EncodedFrame>, CodecError> {
        self.apply_force_keyframe(input.force_keyframe);
        let sample = self.create_input_sample(&input.texture, input.capture_ts_us)?;

        if let Some(event_gen) = self.event_gen.clone() {
            return encode_async(self, &event_gen, &sample, input.capture_ts_us);
        }
        // SAFETY: Synchronous MFT receives a valid input sample on stream 0.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(|err| {
            CodecError::Platform {
                code: err.code().0,
                context: "encoder ProcessInput",
            }
        })?;
        self.drain_output(input.capture_ts_us)
    }

    fn update_bitrate(&mut self, bitrate_kbps: u32) -> Result<(), CodecError> {
        if bitrate_kbps == 0 {
            return Err(CodecError::InvalidConfig {
                reason: "bitrate_kbps must be non-zero".to_owned(),
            });
        }
        self.config.bitrate_kbps = bitrate_kbps;
        if let Some(api) = &self.codec_api {
            let val = variant_u32(bitrate_kbps.saturating_mul(1_000));
            let max_val = variant_u32(bitrate_kbps.saturating_mul(1_250));
            // SAFETY: `CODECAPI_AVEncCommonMeanBitRate` expects a `VT_UI4` bits-per-second value.
            unsafe { api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &val) }.map_err(|err| {
                CodecError::Platform {
                    code: err.code().0,
                    context: "ICodecAPI::SetValue(MeanBitRate)",
                }
            })?;
            // SAFETY: Best-effort peak-bitrate clamp so VBR encoders react quickly under ABR backoff.
            let _ = unsafe { api.SetValue(&CODECAPI_AVEncCommonMaxBitRate, &max_val) };
        }
        Ok(())
    }

    fn request_keyframe(&mut self) -> Result<(), CodecError> {
        self.pending_keyframe = true;
        Ok(())
    }
}

impl Drop for MfVideoEncoder {
    fn drop(&mut self) {
        // SAFETY: Notifies MFT end of stream and shuts down hardware resources cleanly.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            let _ = self.activate.ShutdownObject();
        }
    }
}

struct InitEncoderParts {
    transform: IMFTransform,
    codec_api: Option<ICodecAPI>,
    event_gen: Option<IMFMediaEventGenerator>,
    output_provides_samples: bool,
}

fn try_init_encoder_candidate(
    activate: &IMFActivate,
    dxgi_manager: &DxgiDeviceManagerGuard,
    config: &EncoderConfig,
    out_guid: windows_core::GUID,
) -> Result<InitEncoderParts, CodecError> {
    // SAFETY: Activates the encoder COM object returned by `MFTEnum2`/`MFTEnumEx`.
    let transform: IMFTransform =
        unsafe { activate.ActivateObject() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "IMFActivate::ActivateObject(encoder)",
        })?;
    let event_gen = unlock_async_if_needed(&transform)?;
    let manager_ptr = dxgi_manager.raw().as_raw() as usize;
    // SAFETY: `dxgi_manager` remains alive inside `MfVideoEncoder` for the lifetime of `transform`.
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager_ptr) };
    let codec_api: Option<ICodecAPI> = transform.cast().ok();
    if let Some(api) = &codec_api {
        configure_low_latency(api, config);
    }
    // MF encoders MUST configure output type before input type.
    configure_encoder_types(&transform, config, out_guid)?;
    let output_provides_samples = query_provides_samples(&transform)?;
    // SAFETY: Transitions the MFT into active streaming state.
    unsafe {
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
        let _ = transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
    }
    Ok(InitEncoderParts {
        transform,
        codec_api,
        event_gen,
        output_provides_samples,
    })
}

fn poll_next_event(
    event_gen: &IMFMediaEventGenerator,
    deadline: Instant,
) -> Result<Option<MF_EVENT_TYPE>, CodecError> {
    loop {
        // SAFETY: Non-blocking event poll on the async MFT's event generator.
        match unsafe { event_gen.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
            Ok(event) => {
                // SAFETY: Reads the event type tag from the valid event object.
                let event_type =
                    unsafe { event.GetType() }.map_err(|err| CodecError::Platform {
                        code: err.code().0,
                        context: "IMFMediaEvent::GetType",
                    })?;
                return Ok(Some(MF_EVENT_TYPE(event_type as i32)));
            }
            Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => {
                if Instant::now() >= deadline {
                    return Ok(None);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(err) => {
                return Err(CodecError::Platform {
                    code: err.code().0,
                    context: "encoder GetEvent",
                });
            }
        }
    }
}

fn encode_async(
    encoder: &mut MfVideoEncoder,
    event_gen: &IMFMediaEventGenerator,
    sample: &IMFSample,
    capture_ts_us: u64,
) -> Result<Option<EncodedFrame>, CodecError> {
    let mut fed_input = false;
    let mut produced: Option<EncodedFrame> = None;
    if encoder.pending_need_input > 0 {
        encoder.pending_need_input -= 1;
        // SAFETY: Honors a previously queued `METransformNeedInput` from the async MFT.
        unsafe { encoder.transform.ProcessInput(0, sample, 0) }.map_err(|err| {
            CodecError::Platform {
                code: err.code().0,
                context: "async encoder ProcessInput",
            }
        })?;
        fed_input = true;
    }
    let deadline = Instant::now() + Duration::from_millis(120);
    for _ in 0..16 {
        let Some(kind) = poll_next_event(event_gen, deadline)? else {
            break;
        };
        if kind == METransformNeedInput {
            if !fed_input {
                // SAFETY: Submits the NV12 DXGI surface sample when the MFT requests input.
                unsafe { encoder.transform.ProcessInput(0, sample, 0) }.map_err(|err| {
                    CodecError::Platform {
                        code: err.code().0,
                        context: "async encoder ProcessInput",
                    }
                })?;
                fed_input = true;
            } else {
                encoder.pending_need_input += 1;
                break;
            }
        } else if kind == METransformHaveOutput {
            if let Some(frame) = encoder.drain_output(capture_ts_us)? {
                produced = Some(frame);
            }
            if fed_input && produced.is_some() {
                break;
            }
        }
    }
    Ok(produced)
}

fn unlock_async_if_needed(
    transform: &IMFTransform,
) -> Result<Option<IMFMediaEventGenerator>, CodecError> {
    // SAFETY: Queries transform attributes to detect async hardware MFTs.
    let Ok(attrs) = (unsafe { transform.GetAttributes() }) else {
        return Ok(None);
    };
    // SAFETY: Reads `MF_TRANSFORM_ASYNC` flag.
    let is_async = unsafe { attrs.GetUINT32(&MF_TRANSFORM_ASYNC) }.unwrap_or(0) != 0;
    if !is_async {
        return Ok(None);
    }
    // SAFETY: Unlocks async MFT operation as required by Microsoft Media Foundation docs.
    unsafe { attrs.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) }.map_err(|err| {
        CodecError::Platform {
            code: err.code().0,
            context: "SetUINT32(MF_TRANSFORM_ASYNC_UNLOCK)",
        }
    })?;
    let event_gen: IMFMediaEventGenerator =
        transform.cast().map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "cast IMFMediaEventGenerator",
        })?;
    Ok(Some(event_gen))
}

fn configure_low_latency(api: &ICodecAPI, config: &EncoderConfig) {
    let low_latency = variant_bool(true);
    let zero_b_frames = variant_u32(0);
    let rc_low_delay = variant_u32(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32);
    let rc_vbr = variant_u32(eAVEncCommonRateControlMode_PeakConstrainedVBR.0 as u32);
    let bitrate = variant_u32(config.bitrate_kbps.saturating_mul(1_000));
    let gop = variant_u32(10_000);
    let intra_refresh = variant_u32(u32::from(config.intra_refresh));

    // SAFETY: Each `VARIANT` matches the documented `ICodecAPI` property type.
    unsafe {
        let _ = api.SetValue(&CODECAPI_AVLowLatencyMode, &low_latency);
        let _ = api.SetValue(&CODECAPI_AVEncMPVDefaultBPictureCount, &zero_b_frames);
        if api
            .SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_low_delay)
            .is_err()
        {
            let _ = api.SetValue(&CODECAPI_AVEncCommonRateControlMode, &rc_vbr);
        }
        let _ = api.SetValue(&CODECAPI_AVEncCommonMeanBitRate, &bitrate);
        let _ = api.SetValue(&CODECAPI_AVEncMPVGOPSize, &gop);
        if config.intra_refresh
            && api
                .SetValue(&CODECAPI_AVEncVideoGradualIntraRefresh, &intra_refresh)
                .is_err()
        {
            tracing::info!("hardware encoder does not expose GradualIntraRefresh; continuing");
        }
    }
}

fn configure_encoder_types(
    transform: &IMFTransform,
    config: &EncoderConfig,
    output_guid: windows_core::GUID,
) -> Result<(), CodecError> {
    let frame_size = pack_u32_pair(config.width, config.height);
    let frame_rate = pack_u32_pair(config.target_fps, 1);

    // SAFETY: Creates and populates an output media type before selecting the NV12 input type.
    let out_type: IMFMediaType =
        unsafe { MFCreateMediaType() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "MFCreateMediaType(output)",
        })?;
    // SAFETY: Sets required elementary video output attributes.
    unsafe {
        let _ = out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = out_type.SetGUID(&MF_MT_SUBTYPE, &output_guid);
        let _ = out_type.SetUINT32(
            &MF_MT_AVG_BITRATE,
            config.bitrate_kbps.saturating_mul(1_000),
        );
        let _ = out_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        let _ = out_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size);
        let _ = out_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate);
        transform.SetOutputType(0, &out_type, 0)
    }
    .map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "encoder SetOutputType",
    })?;

    // SAFETY: Creates and populates the NV12 input media type matching the output geometry.
    let in_type: IMFMediaType =
        unsafe { MFCreateMediaType() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "MFCreateMediaType(input)",
        })?;
    // SAFETY: Sets required NV12 video input attributes.
    unsafe {
        let _ = in_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = in_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
        let _ = in_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32);
        let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, frame_size);
        let _ = in_type.SetUINT64(&MF_MT_FRAME_RATE, frame_rate);
        transform.SetInputType(0, &in_type, 0)
    }
    .map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "encoder SetInputType",
    })
}

fn query_provides_samples(transform: &IMFTransform) -> Result<bool, CodecError> {
    // SAFETY: Queries stream 0 output allocation flags.
    let info = unsafe { transform.GetOutputStreamInfo(0) }.map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "encoder GetOutputStreamInfo",
    })?;
    Ok((info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0)
}

fn allocate_output_sample(width: u32, height: u32) -> Result<IMFSample, CodecError> {
    let bytes = width.saturating_mul(height).max(256 * 1024);
    // SAFETY: Allocates a reusable memory buffer and sample for MFTs that do not self-allocate.
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes).map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "MFCreateMemoryBuffer",
        })?;
        let sample = MFCreateSample().map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "MFCreateSample(output)",
        })?;
        sample
            .AddBuffer(&buffer)
            .map_err(|err| CodecError::Platform {
                code: err.code().0,
                context: "IMFSample::AddBuffer(output)",
            })?;
        Ok(sample)
    }
}

fn copy_sample_to_bytes(
    sample: &IMFSample,
    scratch: &mut BytesMut,
) -> Result<bytes::Bytes, CodecError> {
    // SAFETY: Flattens sample into a single contiguous readable media buffer.
    let buffer =
        unsafe { sample.ConvertToContiguousBuffer() }.map_err(|err| CodecError::Platform {
            code: err.code().0,
            context: "ConvertToContiguousBuffer",
        })?;
    let mut ptr = std::ptr::null_mut();
    let mut current_len = 0u32;
    // SAFETY: `Lock` returns a valid pointer readable for `current_len` bytes until `Unlock`.
    unsafe { buffer.Lock(&mut ptr, None, Some(&mut current_len)) }.map_err(|err| {
        CodecError::Platform {
            code: err.code().0,
            context: "IMFMediaBuffer::Lock",
        }
    })?;
    scratch.clear();
    if !ptr.is_null() && current_len > 0 {
        // SAFETY: `ptr` is valid for `current_len` bytes while locked.
        let bytes = unsafe { slice::from_raw_parts(ptr, current_len as usize) };
        scratch.extend_from_slice(bytes);
    }
    // SAFETY: Matches the successful `Lock` call above.
    let _ = unsafe { buffer.Unlock() };
    Ok(scratch.split().freeze())
}
