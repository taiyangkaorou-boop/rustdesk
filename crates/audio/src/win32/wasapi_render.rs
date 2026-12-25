//! WASAPI shared-mode audio render player decoding Opus packets with low latency.

use std::slice;

use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED, IAudioClient, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use crate::opus_codec::{AudioOpusDecoder, OPUS_CHANNELS, OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE_HZ};
use crate::win32::MixFormatGuard;
use crate::{AudioError, AudioPacket, AudioPlayer};

/// Decodes incoming Opus packets and renders them to the default Windows audio output device.
pub struct WasapiAudioPlayer {
    audio_client: IAudioClient,
    render_client: IAudioRenderClient,
    _mix_fmt: MixFormatGuard,
    buffer_frame_count: u32,
    dst_channels: u16,
    is_float: bool,
    bits_per_sample: u16,
    decoder: AudioOpusDecoder,
    pcm_scratch: Vec<f32>,
}

impl WasapiAudioPlayer {
    /// Opens the default console render endpoint with a 30 ms shared-mode buffer.
    ///
    /// # Errors
    /// Returns [`AudioError`] if no output endpoint exists or WASAPI setup fails.
    pub fn new() -> Result<Self, AudioError> {
        // SAFETY: Instantiates standard Windows MMDeviceEnumerator on a COM-initialized thread.
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| AudioError::Platform {
            code: err.code().0,
            context: "CoCreateInstance(MMDeviceEnumerator)",
        })?;
        // SAFETY: Queries the default playback endpoint.
        let device =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|err| {
                AudioError::Platform {
                    code: err.code().0,
                    context: "GetDefaultAudioEndpoint(render)",
                }
            })?;
        // SAFETY: Activates `IAudioClient` for playback.
        let audio_client: IAudioClient =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IMMDevice::Activate(IAudioClient render)",
            })?;
        // SAFETY: Returns a COM-allocated mix format owned by `MixFormatGuard`.
        let mix_ptr =
            unsafe { audio_client.GetMixFormat() }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IAudioClient::GetMixFormat(render)",
            })?;
        let mix_fmt = MixFormatGuard::new(mix_ptr);
        let (_dst_rate, dst_channels, is_float, bits_per_sample) = mix_fmt.parse_basic();

        // 30 ms shared-mode render buffer.
        // SAFETY: Initializes shared-mode playback using the device's native mix format.
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                0,
                300_000,
                0,
                mix_fmt.as_ptr(),
                None,
            )
        }
        .map_err(|err| AudioError::Platform {
            code: err.code().0,
            context: "IAudioClient::Initialize(render)",
        })?;
        // SAFETY: Queries exact allocated frame capacity.
        let buffer_frame_count =
            unsafe { audio_client.GetBufferSize() }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IAudioClient::GetBufferSize",
            })?;
        // SAFETY: Retrieves render client interface after initialization.
        let render_client: IAudioRenderClient =
            unsafe { audio_client.GetService() }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IAudioClient::GetService(IAudioRenderClient)",
            })?;
        // SAFETY: Starts playback stream.
        unsafe { audio_client.Start() }.map_err(|err| AudioError::Platform {
            code: err.code().0,
            context: "IAudioClient::Start(render)",
        })?;

        let decoder =
            AudioOpusDecoder::new(OPUS_SAMPLE_RATE_HZ, OPUS_CHANNELS, OPUS_FRAME_SAMPLES)?;
        Ok(Self {
            audio_client,
            render_client,
            _mix_fmt: mix_fmt,
            buffer_frame_count,
            dst_channels,
            is_float,
            bits_per_sample,
            decoder,
            pcm_scratch: vec![0.0f32; OPUS_FRAME_SAMPLES * usize::from(OPUS_CHANNELS)],
        })
    }

    fn write_decoded_pcm(&self, frames: usize) -> Result<(), AudioError> {
        // SAFETY: Queries frames currently queued in the WASAPI render ring buffer.
        let padding = unsafe { self.audio_client.GetCurrentPadding() }.map_err(map_wasapi_error)?;
        let available = self.buffer_frame_count.saturating_sub(padding) as usize;
        let to_write = frames.min(available);
        if to_write == 0 {
            return Ok(());
        }
        // SAFETY: Allocates `to_write` frames in the render buffer valid until `ReleaseBuffer`.
        let out_ptr =
            unsafe { self.render_client.GetBuffer(to_write as u32) }.map_err(map_wasapi_error)?;
        self.write_f32_to_bytes(to_write, out_ptr);
        // SAFETY: Releases the exact frame count written above.
        unsafe { self.render_client.ReleaseBuffer(to_write as u32, 0) }.map_err(map_wasapi_error)
    }
    fn write_f32_to_bytes(&self, frames: usize, dst_ptr: *mut u8) {
        let dst_channels = usize::from(self.dst_channels);
        let total_samples = frames * dst_channels;
        if self.is_float && self.bits_per_sample == 32 {
            // SAFETY: `dst_ptr` holds `total_samples * 4` writable bytes until `ReleaseBuffer`.
            let out = unsafe { slice::from_raw_parts_mut(dst_ptr, total_samples * 4) };
            for f in 0..frames {
                let l = self.pcm_scratch.get(f * 2).copied().unwrap_or(0.0);
                let r = self.pcm_scratch.get(f * 2 + 1).copied().unwrap_or(l);
                for ch in 0..dst_channels {
                    let val = if ch == 0 {
                        l
                    } else if ch == 1 {
                        r
                    } else {
                        0.0
                    };
                    let off = (f * dst_channels + ch) * 4;
                    out[off..off + 4].copy_from_slice(&val.to_le_bytes());
                }
            }
        } else if self.bits_per_sample == 16 {
            // SAFETY: `dst_ptr` holds `total_samples * 2` writable bytes until `ReleaseBuffer`.
            let out = unsafe { slice::from_raw_parts_mut(dst_ptr, total_samples * 2) };
            for f in 0..frames {
                let l = self
                    .pcm_scratch
                    .get(f * 2)
                    .copied()
                    .unwrap_or(0.0)
                    .clamp(-1.0, 1.0);
                let r = self
                    .pcm_scratch
                    .get(f * 2 + 1)
                    .copied()
                    .unwrap_or(l)
                    .clamp(-1.0, 1.0);
                for ch in 0..dst_channels {
                    let val = if ch == 0 {
                        l
                    } else if ch == 1 {
                        r
                    } else {
                        0.0
                    };
                    let sample = (val * 32_767.0) as i16;
                    let off = (f * dst_channels + ch) * 2;
                    out[off..off + 2].copy_from_slice(&sample.to_le_bytes());
                }
            }
        }
    }
}

impl AudioPlayer for WasapiAudioPlayer {
    fn play(&mut self, packet: &AudioPacket) -> Result<(), AudioError> {
        let frames = self.decoder.decode_packet(packet, &mut self.pcm_scratch)?;
        self.write_decoded_pcm(frames)
    }
}

fn map_wasapi_error(err: windows_core::Error) -> AudioError {
    if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
        AudioError::DeviceLost
    } else {
        AudioError::Platform {
            code: err.code().0,
            context: "WASAPI audio render",
        }
    }
}
