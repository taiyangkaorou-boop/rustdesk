//! Shared Media Foundation helpers, RAII guards, VARIANT builders, and MFT probing.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;

use protocol::VideoCodec;
use windows::Win32::Foundation::{RPC_E_CHANGED_MODE, VARIANT_BOOL};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, IMFDXGIDeviceManager, MF_VERSION, MFCreateDXGIDeviceManager, MFMediaType_Video,
    MFSTARTUP_LITE, MFShutdown, MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_CATEGORY_VIDEO_ENCODER,
    MFT_ENUM_FLAG_ASYNCMFT, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_OUTPUT_DATA_BUFFER,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_HEVC,
};
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree, CoUninitialize,
};
use windows::Win32::System::Variant::{
    VARIANT, VARIANT_0, VARIANT_0_0, VARIANT_0_0_0, VT_BOOL, VT_UI4,
};
use windows_core::GUID;

use crate::CodecError;

/// Ensures COM MTA and Media Foundation are started on the calling worker thread.
pub struct MfSessionGuard {
    should_uninit_com: bool,
}

impl MfSessionGuard {
    /// Starts COM MTA (if not already initialized) and calls `MFStartup(MF_VERSION, MFSTARTUP_LITE)`.
    ///
    /// # Errors
    /// Returns [`CodecError::Platform`] if initialization fails.
    pub fn new() -> Result<Self, CodecError> {
        // SAFETY: Standard thread-local COM MTA initialization with null reserved pointer.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let should_uninit_com = if hr.is_ok() {
            true
        } else if hr == RPC_E_CHANGED_MODE {
            false
        } else {
            return Err(CodecError::Platform {
                code: hr.0,
                context: "CoInitializeEx(COINIT_MULTITHREADED)",
            });
        };

        // SAFETY: `MFStartup` initializes Media Foundation reference count for this process.
        let mf_res = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) };
        if let Err(err) = mf_res {
            if should_uninit_com {
                // SAFETY: Roll back COM initialization performed immediately above.
                unsafe { CoUninitialize() };
            }
            return Err(CodecError::Platform {
                code: err.code().0,
                context: "MFStartup",
            });
        }
        Ok(Self { should_uninit_com })
    }
}

impl Drop for MfSessionGuard {
    fn drop(&mut self) {
        // SAFETY: Matches the successful `MFStartup` call in `MfSessionGuard::new`.
        let _ = unsafe { MFShutdown() };
        if self.should_uninit_com {
            // SAFETY: Matches the successful `CoInitializeEx` call in `MfSessionGuard::new`.
            unsafe { CoUninitialize() };
        }
    }
}

/// Wrapper around `IMFDXGIDeviceManager` bound to the workspace's shared `ID3D11Device`.
pub(crate) struct DxgiDeviceManagerGuard {
    manager: IMFDXGIDeviceManager,
}

impl DxgiDeviceManagerGuard {
    pub(crate) fn new(device: &ID3D11Device) -> Result<Self, CodecError> {
        let mut reset_token = 0u32;
        let mut manager = None;
        // SAFETY: `reset_token` and `manager` are valid stack out-parameters.
        unsafe { MFCreateDXGIDeviceManager(&mut reset_token, &mut manager) }.map_err(|err| {
            CodecError::Platform {
                code: err.code().0,
                context: "MFCreateDXGIDeviceManager",
            }
        })?;
        let manager = manager.ok_or(CodecError::Platform {
            code: -1,
            context: "MFCreateDXGIDeviceManager returned null",
        })?;
        // SAFETY: `device` is a valid multithread-protected `ID3D11Device` matching `reset_token`.
        unsafe { manager.ResetDevice(device, reset_token) }.map_err(|err| {
            CodecError::Platform {
                code: err.code().0,
                context: "IMFDXGIDeviceManager::ResetDevice",
            }
        })?;
        Ok(Self { manager })
    }

    pub(crate) fn raw(&self) -> &IMFDXGIDeviceManager {
        &self.manager
    }
}

/// RAII wrapper ensuring `MFT_OUTPUT_DATA_BUFFER` COM references are never leaked.
pub(crate) struct MftOutputBufferGuard {
    pub(crate) inner: MFT_OUTPUT_DATA_BUFFER,
}

impl MftOutputBufferGuard {
    pub(crate) fn new(stream_id: u32) -> Self {
        Self {
            inner: MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: stream_id,
                ..Default::default()
            },
        }
    }

    pub(crate) fn take_sample(
        &mut self,
    ) -> Option<windows::Win32::Media::MediaFoundation::IMFSample> {
        // SAFETY: `pSample` is owned by this guard and will be replaced with `None`.
        unsafe { ManuallyDrop::take(&mut self.inner.pSample) }
    }
}

impl Drop for MftOutputBufferGuard {
    fn drop(&mut self) {
        // SAFETY: Drops any sample or event collection returned by `IMFTransform::ProcessOutput`.
        unsafe {
            ManuallyDrop::drop(&mut self.inner.pSample);
            ManuallyDrop::drop(&mut self.inner.pEvents);
        }
    }
}

/// Packs two 32-bit integers into the 64-bit format used by `MF_MT_FRAME_SIZE` / `MF_MT_FRAME_RATE`.
pub(crate) const fn pack_u32_pair(high: u32, low: u32) -> u64 {
    ((high as u64) << 32) | (low as u64)
}

/// Maps a [`VideoCodec`] to its Media Foundation subtype GUID.
pub(crate) fn codec_to_mf_guid(codec: VideoCodec) -> Result<GUID, CodecError> {
    match codec {
        VideoCodec::Hevc => Ok(MFVideoFormat_HEVC),
        VideoCodec::H264 => Ok(MFVideoFormat_H264),
        VideoCodec::Av1 => Err(CodecError::UnsupportedCodec(VideoCodec::Av1)),
    }
}

/// Constructs a `VT_BOOL` `VARIANT` without allocating.
pub(crate) fn variant_bool(value: bool) -> VARIANT {
    let bool_val = VARIANT_BOOL(if value { -1 } else { 0 });
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_BOOL,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { boolVal: bool_val },
            }),
        },
    }
}

/// Constructs a `VT_UI4` `VARIANT` without allocating.
pub(crate) fn variant_u32(value: u32) -> VARIANT {
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(VARIANT_0_0 {
                vt: VT_UI4,
                wReserved1: 0,
                wReserved2: 0,
                wReserved3: 0,
                Anonymous: VARIANT_0_0_0 { ulVal: value },
            }),
        },
    }
}

/// Enumerates hardware Media Foundation transforms matching the requested category and media types.
pub(crate) fn enumerate_hardware_mfts(
    category: GUID,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>, CodecError> {
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    enumerate_mfts_with_flags(category, flags, input, output)
}

/// Enumerates video decoder MFTs preferring Windows inbox DXVA sync decoders, with hardware async
/// fallback.
pub(crate) fn enumerate_decoder_mfts(
    input: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>, CodecError> {
    let sync_flags = MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let sync = enumerate_mfts_with_flags(MFT_CATEGORY_VIDEO_DECODER, sync_flags, input, None)?;
    if !sync.is_empty() {
        return Ok(sync);
    }
    enumerate_hardware_mfts(MFT_CATEGORY_VIDEO_DECODER, input, None)
}

fn enumerate_mfts_with_flags(
    category: GUID,
    flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
    input: Option<&MFT_REGISTER_TYPE_INFO>,
    output: Option<&MFT_REGISTER_TYPE_INFO>,
) -> Result<Vec<IMFActivate>, CodecError> {
    let mut raw_array: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;

    // SAFETY: `raw_array` and `count` are valid out-parameters; Media Foundation allocates
    // `raw_array` via `CoTaskMemAlloc` and we free it below with `CoTaskMemFree`.
    unsafe {
        MFTEnumEx(
            category,
            flags,
            input.map(ptr::from_ref),
            output.map(ptr::from_ref),
            &mut raw_array,
            &mut count,
        )
    }
    .map_err(|err| CodecError::Platform {
        code: err.code().0,
        context: "MFTEnumEx",
    })?;

    let mut result = Vec::with_capacity(count as usize);
    if !raw_array.is_null() && count > 0 {
        // SAFETY: `raw_array` contains `count` valid initialized `Option<IMFActivate>` elements.
        let slice = unsafe { std::slice::from_raw_parts_mut(raw_array, count as usize) };
        for slot in slice {
            if let Some(activate) = slot.take() {
                result.push(activate);
            }
        }
    }
    if !raw_array.is_null() {
        // SAFETY: Frees the buffer allocated by `MFTEnumEx` using the matching allocator.
        unsafe { CoTaskMemFree(Some(raw_array.cast::<c_void>())) };
    }
    Ok(result)
}

/// Probes available hardware video encoders ordered by default preference (`HEVC`, `H264`).
#[must_use]
pub fn probe_hardware_encoders() -> Vec<VideoCodec> {
    let Ok(_session) = MfSessionGuard::new() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        let Ok(guid) = codec_to_mf_guid(codec) else {
            continue;
        };
        let out_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: guid,
        };
        if let Ok(mfts) = enumerate_hardware_mfts(MFT_CATEGORY_VIDEO_ENCODER, None, Some(&out_info))
            && !mfts.is_empty()
        {
            found.push(codec);
        }
    }
    found
}

/// Probes available hardware video decoders ordered by default preference (`HEVC`, `H264`).
#[must_use]
pub fn probe_hardware_decoders() -> Vec<VideoCodec> {
    let Ok(_session) = MfSessionGuard::new() else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for codec in [VideoCodec::Hevc, VideoCodec::H264] {
        let Ok(guid) = codec_to_mf_guid(codec) else {
            continue;
        };
        let in_info = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: guid,
        };
        if let Ok(mfts) = enumerate_decoder_mfts(Some(&in_info))
            && !mfts.is_empty()
        {
            found.push(codec);
        }
    }
    found
}
