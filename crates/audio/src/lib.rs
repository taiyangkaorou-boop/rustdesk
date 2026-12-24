//! Audio loopback capture and playback abstractions (reserved for milestone M5).

mod error;

use bytes::Bytes;
pub use error::AudioError;

/// PCM audio stream format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioFormat {
    /// Sample rate in Hertz (typically 48_000 for Opus).
    pub sample_rate_hz: u32,
    /// Number of interleaved audio channels.
    pub channels: u16,
}

impl Default for AudioFormat {
    fn default() -> Self {
        Self {
            sample_rate_hz: 48_000,
            channels: 2,
        }
    }
}

/// Encoded audio packet carried over the media plane in milestone M5.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioPacket {
    /// Monotonic capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// Opus-encoded frame bytes.
    pub payload: Bytes,
}

/// Boundary trait for system loopback audio capture.
pub trait AudioCapturer {
    /// Returns the active audio format.
    fn format(&self) -> AudioFormat;

    /// Attempts to read the next encoded audio packet without blocking.
    ///
    /// # Errors
    /// Returns [`AudioError`] on device loss or encoding failure.
    fn try_capture(&mut self) -> Result<Option<AudioPacket>, AudioError>;
}

/// Boundary trait for remote audio playback.
pub trait AudioPlayer {
    /// Submits an encoded audio packet for decoding and low-latency playback.
    ///
    /// # Errors
    /// Returns [`AudioError`] on device loss or decoding failure.
    fn play(&mut self, packet: &AudioPacket) -> Result<(), AudioError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_format_defaults_to_48khz_stereo() {
        let fmt = AudioFormat::default();
        assert_eq!(fmt.sample_rate_hz, 48_000);
        assert_eq!(fmt.channels, 2);
    }
}
