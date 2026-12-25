//! Pure-Rust Opus encoder/decoder wrappers, PCM frame resampling, and silence suppression.

use bytes::Bytes;
use protocol::MAX_DATAGRAM_PAYLOAD;
use rusty_opus::{Application, OpusDecoder, OpusEncoder};

use crate::{AudioError, AudioFormat, AudioPacket};

/// Default Opus stream sample rate in Hertz.
pub const OPUS_SAMPLE_RATE_HZ: u32 = 48_000;

/// Default Opus channel count (stereo).
pub const OPUS_CHANNELS: u16 = 2;

/// Default Opus frame size in samples per channel (20 ms at 48 kHz).
pub const OPUS_FRAME_SAMPLES: usize = 960;

/// Configuration for [`AudioOpusEncoder`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct OpusEncoderConfig {
    /// Target Opus sample rate (typically `48_000`).
    pub sample_rate_hz: u32,
    /// Target channel count (`1` or `2`).
    pub channels: u16,
    /// Target encoder bitrate in bits per second.
    pub bitrate_bps: u32,
    /// Samples per channel per encoded frame (`960` = 20 ms at 48 kHz).
    pub frame_samples: usize,
    /// Peak absolute PCM amplitude below which frames are suppressed as silence.
    pub silence_threshold: f32,
}

impl Default for OpusEncoderConfig {
    fn default() -> Self {
        Self {
            sample_rate_hz: OPUS_SAMPLE_RATE_HZ,
            channels: OPUS_CHANNELS,
            bitrate_bps: 96_000,
            frame_samples: OPUS_FRAME_SAMPLES,
            silence_threshold: 1e-4,
        }
    }
}

/// Returns `true` when every PCM sample's magnitude is at or below `threshold`.
#[must_use]
pub fn is_pcm_silence(samples: &[f32], threshold: f32) -> bool {
    let limit = threshold.max(0.0);
    samples.iter().all(|s| s.abs() <= limit)
}

/// Resamples interleaved `f32` PCM from arbitrary source rate/channels into fixed 48 kHz stereo
/// frames suitable for Opus encoding.
#[derive(Debug)]
pub struct PcmFrameAccumulator {
    src_rate_hz: u32,
    src_channels: usize,
    dst_rate_hz: u32,
    frame_samples: usize,
    src_pos: f64,
    frame_buf: Vec<f32>,
}

impl PcmFrameAccumulator {
    /// Creates an accumulator producing frames of `frame_samples` stereo pairs at `dst_rate_hz`.
    #[must_use]
    pub fn new(
        src_rate_hz: u32,
        src_channels: u16,
        dst_rate_hz: u32,
        frame_samples: usize,
    ) -> Self {
        Self {
            src_rate_hz: src_rate_hz.max(1),
            src_channels: usize::from(src_channels).max(1),
            dst_rate_hz: dst_rate_hz.max(1),
            frame_samples: frame_samples.max(1),
            src_pos: 0.0,
            frame_buf: Vec::with_capacity(frame_samples.max(1) * 2),
        }
    }

    /// Feeds interleaved source PCM samples and emits complete stereo frames into `out`.
    pub fn push_interleaved(&mut self, samples: &[f32], out: &mut Vec<Vec<f32>>) {
        let src_frames = samples.len() / self.src_channels;
        if src_frames == 0 {
            return;
        }
        let step = f64::from(self.src_rate_hz) / f64::from(self.dst_rate_hz);
        let target_len = self.frame_samples * 2;
        while self.src_pos < (src_frames as f64) {
            let idx0 = self.src_pos.floor() as usize;
            let idx1 = (idx0 + 1).min(src_frames - 1);
            let frac = (self.src_pos - idx0 as f64) as f32;
            let (l0, r0) = sample_stereo(samples, self.src_channels, idx0);
            let (l1, r1) = sample_stereo(samples, self.src_channels, idx1);
            self.frame_buf.push(l0 + (l1 - l0) * frac);
            self.frame_buf.push(r0 + (r1 - r0) * frac);
            if self.frame_buf.len() == target_len {
                out.push(std::mem::replace(
                    &mut self.frame_buf,
                    Vec::with_capacity(target_len),
                ));
            }
            self.src_pos += step;
        }
        self.src_pos -= src_frames as f64;
    }
}

fn sample_stereo(samples: &[f32], channels: usize, frame_idx: usize) -> (f32, f32) {
    let base = frame_idx * channels;
    let left = samples.get(base).copied().unwrap_or(0.0);
    let right = if channels >= 2 {
        samples.get(base + 1).copied().unwrap_or(left)
    } else {
        left
    };
    (left, right)
}

/// Low-latency pure-Rust Opus encoder with silence suppression and zero per-frame scratch churn.
pub struct AudioOpusEncoder {
    encoder: OpusEncoder,
    config: OpusEncoderConfig,
    scratch: [u8; MAX_DATAGRAM_PAYLOAD],
}

impl AudioOpusEncoder {
    /// Creates a new Opus encoder for `config`.
    ///
    /// # Errors
    /// Returns [`AudioError::UnsupportedFormat`] if sample rate or channel count is rejected.
    pub fn new(config: OpusEncoderConfig) -> Result<Self, AudioError> {
        let mut encoder = OpusEncoder::new(
            config.sample_rate_hz as i32,
            usize::from(config.channels),
            Application::Audio,
        )
        .map_err(|_| AudioError::UnsupportedFormat)?;
        encoder.bitrate_bps = config.bitrate_bps as i32;
        Ok(Self {
            encoder,
            config,
            scratch: [0u8; MAX_DATAGRAM_PAYLOAD],
        })
    }

    /// Returns the configured audio stream format.
    #[must_use]
    pub const fn format(&self) -> AudioFormat {
        AudioFormat {
            sample_rate_hz: self.config.sample_rate_hz,
            channels: self.config.channels,
        }
    }

    /// Encodes one interleaved `f32` PCM frame, returning `Ok(None)` when the frame is silent.
    ///
    /// # Errors
    /// Returns [`AudioError::EncodeFailed`] if the input length or encoder rejects the frame.
    pub fn encode_frame(
        &mut self,
        pcm: &[f32],
        capture_ts_us: u64,
    ) -> Result<Option<AudioPacket>, AudioError> {
        let expected = self.config.frame_samples * usize::from(self.config.channels);
        if pcm.len() != expected {
            return Err(AudioError::EncodeFailed);
        }
        if is_pcm_silence(pcm, self.config.silence_threshold) {
            return Ok(None);
        }
        let len = self
            .encoder
            .encode(pcm, self.config.frame_samples, &mut self.scratch)
            .map_err(|_| AudioError::EncodeFailed)?;
        Ok(Some(AudioPacket {
            capture_ts_us,
            payload: Bytes::copy_from_slice(&self.scratch[..len]),
        }))
    }
}

/// Low-latency pure-Rust Opus decoder with built-in packet-loss concealment (PLC).
pub struct AudioOpusDecoder {
    decoder: OpusDecoder,
    frame_samples: usize,
    channels: usize,
}

impl AudioOpusDecoder {
    /// Creates a decoder for `sample_rate_hz`, `channels`, and `frame_samples`.
    ///
    /// # Errors
    /// Returns [`AudioError::UnsupportedFormat`] if parameters are unsupported by Opus.
    pub fn new(
        sample_rate_hz: u32,
        channels: u16,
        frame_samples: usize,
    ) -> Result<Self, AudioError> {
        let decoder = OpusDecoder::new(sample_rate_hz as i32, usize::from(channels))
            .map_err(|_| AudioError::UnsupportedFormat)?;
        Ok(Self {
            decoder,
            frame_samples: frame_samples.max(1),
            channels: usize::from(channels).max(1),
        })
    }

    /// Decodes `packet` into `out_pcm` and returns decoded samples per channel.
    ///
    /// # Errors
    /// Returns [`AudioError::DecodeFailed`] if `out_pcm` is too small or the packet is malformed.
    pub fn decode_packet(
        &mut self,
        packet: &AudioPacket,
        out_pcm: &mut [f32],
    ) -> Result<usize, AudioError> {
        if out_pcm.len() < self.frame_samples * self.channels {
            return Err(AudioError::DecodeFailed);
        }
        self.decoder
            .decode(&packet.payload, self.frame_samples, out_pcm)
            .map_err(|_| AudioError::DecodeFailed)
    }

    /// Synthesizes concealment PCM for a missing audio packet.
    ///
    /// # Errors
    /// Returns [`AudioError::DecodeFailed`] if `out_pcm` is too small or PLC fails.
    pub fn decode_plc(&mut self, out_pcm: &mut [f32]) -> Result<usize, AudioError> {
        if out_pcm.len() < self.frame_samples * self.channels {
            return Err(AudioError::DecodeFailed);
        }
        self.decoder
            .decode(&[], self.frame_samples, out_pcm)
            .map_err(|_| AudioError::DecodeFailed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine_stereo(freq_hz: f32, samples: usize) -> Vec<f32> {
        let mut pcm = Vec::with_capacity(samples * 2);
        for i in 0..samples {
            let t = (i as f32) / (OPUS_SAMPLE_RATE_HZ as f32);
            let s = (2.0 * std::f32::consts::PI * freq_hz * t).sin() * 0.4;
            pcm.push(s);
            pcm.push(s);
        }
        pcm
    }

    #[test]
    fn opus_round_trip_encodes_tone_suppresses_silence_and_supports_plc() {
        let mut enc = AudioOpusEncoder::new(OpusEncoderConfig::default()).unwrap();
        let mut dec =
            AudioOpusDecoder::new(OPUS_SAMPLE_RATE_HZ, OPUS_CHANNELS, OPUS_FRAME_SAMPLES).unwrap();

        let silence = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        assert!(enc.encode_frame(&silence, 100).unwrap().is_none());

        let tone = sine_stereo(440.0, OPUS_FRAME_SAMPLES);
        let packet = enc.encode_frame(&tone, 200).unwrap().unwrap();
        assert!(!packet.payload.is_empty());
        assert!(packet.payload.len() <= MAX_DATAGRAM_PAYLOAD);

        let mut out = vec![0.0f32; OPUS_FRAME_SAMPLES * 2];
        let decoded = dec.decode_packet(&packet, &mut out).unwrap();
        assert_eq!(decoded, OPUS_FRAME_SAMPLES);
        let energy: f32 = out.iter().map(|s| s * s).sum();
        assert!(energy > 0.01);

        let plc_samples = dec.decode_plc(&mut out).unwrap();
        assert_eq!(plc_samples, OPUS_FRAME_SAMPLES);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn pcm_accumulator_resamples_44100_mono_to_48000_stereo_frames() {
        let mut acc = PcmFrameAccumulator::new(44_100, 1, 48_000, OPUS_FRAME_SAMPLES);
        let input: Vec<f32> = (0..2_000).map(|i| (i as f32 * 0.01).sin()).collect();
        let mut frames = Vec::new();
        acc.push_interleaved(&input, &mut frames);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0].len(), OPUS_FRAME_SAMPLES * 2);
    }
}
