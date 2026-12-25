//! Windows WASAPI loopback audio capture and low-latency render playback.

mod wasapi_capture;
mod wasapi_render;

use std::ffi::c_void;

use windows::Win32::Media::Audio::WAVEFORMATEX;
use windows::Win32::System::Com::CoTaskMemFree;

pub use wasapi_capture::WasapiLoopbackCapturer;
pub use wasapi_render::WasapiAudioPlayer;

/// RAII guard releasing COM-allocated `WAVEFORMATEX` buffers returned by `GetMixFormat`.
pub(crate) struct MixFormatGuard {
    ptr: *mut WAVEFORMATEX,
}

impl MixFormatGuard {
    pub(crate) const fn new(ptr: *mut WAVEFORMATEX) -> Self {
        Self { ptr }
    }

    pub(crate) const fn as_ptr(&self) -> *const WAVEFORMATEX {
        self.ptr
    }

    pub(crate) fn parse_basic(&self) -> (u32, u16, bool, u16) {
        // SAFETY: `self.ptr` was returned by a successful `IAudioClient::GetMixFormat`.
        let fmt = unsafe { &*self.ptr };
        let sample_rate = fmt.nSamplesPerSec;
        let channels = fmt.nChannels;
        let bits = fmt.wBitsPerSample;
        let is_float = fmt.wFormatTag == 3 || (fmt.wFormatTag == 0xFFFE && bits == 32);
        (sample_rate, channels, is_float, bits)
    }
}

impl Drop for MixFormatGuard {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: Matches COM allocation returned by `GetMixFormat`.
            unsafe { CoTaskMemFree(Some(self.ptr.cast::<c_void>())) };
        }
    }
}
