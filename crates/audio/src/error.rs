//! Error types for audio capture, Opus coding, and playback.

use thiserror::Error;

/// Errors produced by [`crate::AudioCapturer`] or [`crate::AudioPlayer`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AudioError {
    /// Active audio endpoint was disconnected or reset.
    #[error("audio device lost")]
    DeviceLost,

    /// Requested sample rate or channel layout is unsupported.
    #[error("unsupported audio format")]
    UnsupportedFormat,

    /// Audio encoder failed to process PCM samples.
    #[error("audio encode failed")]
    EncodeFailed,

    /// Audio decoder failed to process an encoded packet.
    #[error("audio decode failed")]
    DecodeFailed,

    /// Underlying platform audio API failure.
    #[error("platform audio error ({code:#x}): {context}")]
    Platform {
        /// Raw platform error code.
        code: i32,
        /// Static operation context.
        context: &'static str,
    },
}
