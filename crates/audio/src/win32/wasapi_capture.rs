//! WASAPI shared-mode loopback capturer encoding system audio into Opus datagrams.

use std::collections::VecDeque;
use std::slice;

use protocol::monotonic_now_us;
use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_LOOPBACK, IAudioCaptureClient, IAudioClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

use crate::opus_codec::{
    AudioOpusEncoder, OPUS_FRAME_SAMPLES, OPUS_SAMPLE_RATE_HZ, OpusEncoderConfig,
    PcmFrameAccumulator,
};
use crate::win32::MixFormatGuard;
use crate::{AudioCapturer, AudioError, AudioFormat, AudioPacket};

/// Captures system loopback audio via WASAPI and emits Opus-encoded [`AudioPacket`]s.
pub struct WasapiLoopbackCapturer {
    _audio_client: IAudioClient,
    capture_client: IAudioCaptureClient,
    _mix_fmt: MixFormatGuard,
    src_channels: u16,
    is_float: bool,
    bits_per_sample: u16,
    accumulator: PcmFrameAccumulator,
    encoder: AudioOpusEncoder,
    pcm_scratch: Vec<f32>,
    ready_frames: Vec<Vec<f32>>,
    pending_packets: VecDeque<AudioPacket>,
}

impl WasapiLoopbackCapturer {
    /// Opens the default console render device in WASAPI loopback mode.
    ///
    /// # Errors
    /// Returns [`AudioError`] if no active audio endpoint exists or WASAPI setup fails.
    pub fn new(config: OpusEncoderConfig) -> Result<Self, AudioError> {
        // SAFETY: Instantiates standard Windows MMDeviceEnumerator on a COM-initialized thread.
        let enumerator: IMMDeviceEnumerator = unsafe {
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }
        .map_err(|err| AudioError::Platform {
            code: err.code().0,
            context: "CoCreateInstance(MMDeviceEnumerator)",
        })?;
        // SAFETY: Queries the default playback endpoint for loopback recording.
        let device =
            unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }.map_err(|err| {
                AudioError::Platform {
                    code: err.code().0,
                    context: "GetDefaultAudioEndpoint(loopback)",
                }
            })?;
        // SAFETY: Activates `IAudioClient` for the default render endpoint.
        let audio_client: IAudioClient =
            unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IMMDevice::Activate(IAudioClient)",
            })?;
        // SAFETY: Returns a COM-allocated mix format freed by `MixFormatGuard`.
        let mix_ptr =
            unsafe { audio_client.GetMixFormat() }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IAudioClient::GetMixFormat",
            })?;
        let mix_fmt = MixFormatGuard::new(mix_ptr);
        let (src_rate, src_channels, is_float, bits_per_sample) = mix_fmt.parse_basic();

        // 40 ms shared-mode loopback ring buffer (in 100 ns units).
        // SAFETY: Initializes shared-mode loopback capture using the endpoint's native mix format.
        unsafe {
            audio_client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_LOOPBACK,
                400_000,
                0,
                mix_fmt.as_ptr(),
                None,
            )
        }
        .map_err(|err| AudioError::Platform {
            code: err.code().0,
            context: "IAudioClient::Initialize(loopback)",
        })?;

        // SAFETY: Retrieves the capture client interface after initialization.
        let capture_client: IAudioCaptureClient =
            unsafe { audio_client.GetService() }.map_err(|err| AudioError::Platform {
                code: err.code().0,
                context: "IAudioClient::GetService(IAudioCaptureClient)",
            })?;
        // SAFETY: Begins loopback audio capture.
        unsafe { audio_client.Start() }.map_err(|err| AudioError::Platform {
            code: err.code().0,
            context: "IAudioClient::Start(loopback)",
        })?;

        let encoder = AudioOpusEncoder::new(config)?;
        let accumulator = PcmFrameAccumulator::new(
            src_rate,
            src_channels,
            OPUS_SAMPLE_RATE_HZ,
            OPUS_FRAME_SAMPLES,
        );
        tracing::info!(
            src_rate,
            src_channels,
            is_float,
            bits_per_sample,
            "WASAPI loopback audio capturer started"
        );
        Ok(Self {
            _audio_client: audio_client,
            capture_client,
            _mix_fmt: mix_fmt,
            src_channels,
            is_float,
            bits_per_sample,
            accumulator,
            encoder,
            pcm_scratch: Vec::with_capacity(4096),
            ready_frames: Vec::with_capacity(4),
            pending_packets: VecDeque::with_capacity(8),
        })
    }

    fn drain_hardware_packets(&mut self) -> Result<(), AudioError> {
        loop {
            // SAFETY: Queries next available captured packet frame count.
            let packet_frames =
                unsafe { self.capture_client.GetNextPacketSize() }.map_err(map_wasapi_error)?;
            if packet_frames == 0 {
                break;
            }
            let mut data_ptr = std::ptr::null_mut();
            let mut frames_read = 0u32;
            let mut flags = 0u32;
            // SAFETY: Receives a borrowed pointer valid until matching `ReleaseBuffer`.
            unsafe {
                self.capture_client.GetBuffer(
                    &mut data_ptr,
                    &mut frames_read,
                    &mut flags,
                    None,
                    None,
                )
            }
            .map_err(map_wasapi_error)?;

            let total_samples = (frames_read as usize) * usize::from(self.src_channels);
            self.pcm_scratch.clear();
            if (flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data_ptr.is_null() {
                self.pcm_scratch.resize(total_samples, 0.0);
            } else {
                convert_bytes_to_f32(
                    data_ptr,
                    total_samples,
                    self.is_float,
                    self.bits_per_sample,
                    &mut self.pcm_scratch,
                );
            }
            // SAFETY: Matches the successful `GetBuffer` call above.
            let _ = unsafe { self.capture_client.ReleaseBuffer(frames_read) };

            self.ready_frames.clear();
            self.accumulator
                .push_interleaved(&self.pcm_scratch, &mut self.ready_frames);
            let ts = monotonic_now_us();
            for frame in self.ready_frames.drain(..) {
                if let Some(packet) = self.encoder.encode_frame(&frame, ts)? {
                    if self.pending_packets.len() >= 8 {
                        let _ = self.pending_packets.pop_front();
                    }
                    self.pending_packets.push_back(packet);
                }
            }
        }
        Ok(())
    }
}

impl AudioCapturer for WasapiLoopbackCapturer {
    fn format(&self) -> AudioFormat {
        self.encoder.format()
    }

    fn try_capture(&mut self) -> Result<Option<AudioPacket>, AudioError> {
        self.drain_hardware_packets()?;
        Ok(self.pending_packets.pop_front())
    }
}

fn convert_bytes_to_f32(
    ptr: *const u8,
    sample_count: usize,
    is_float: bool,
    bits_per_sample: u16,
    dst: &mut Vec<f32>,
) {
    if is_float && bits_per_sample == 32 {
        // SAFETY: `ptr` points to `sample_count` readable `f32` samples while buffer is locked.
        let bytes = unsafe { slice::from_raw_parts(ptr, sample_count * 4) };
        for chunk in bytes.as_chunks::<4>().0 {
            dst.push(f32::from_le_bytes(*chunk));
        }
    } else if bits_per_sample == 16 {
        // SAFETY: `ptr` points to `sample_count` readable `i16` samples while buffer is locked.
        let bytes = unsafe { slice::from_raw_parts(ptr, sample_count * 2) };
        for chunk in bytes.as_chunks::<2>().0 {
            dst.push(f32::from(i16::from_le_bytes(*chunk)) / 32_768.0);
        }
    } else {
        dst.resize(sample_count, 0.0);
    }
}

fn map_wasapi_error(err: windows_core::Error) -> AudioError {
    if err.code() == AUDCLNT_E_DEVICE_INVALIDATED {
        AudioError::DeviceLost
    } else {
        AudioError::Platform {
            code: err.code().0,
            context: "WASAPI loopback capture",
        }
    }
}
