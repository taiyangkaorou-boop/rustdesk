//! Error types for GPU color conversion, encoding, and decoding.

use protocol::VideoCodec;
use thiserror::Error;

/// Errors produced by [`crate::ColorConverter`], [`crate::VideoEncoder`], or [`crate::VideoDecoder`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CodecError {
    /// Requested codec is not supported by available hardware or driver.
    #[error("unsupported video codec: {0:?}")]
    UnsupportedCodec(VideoCodec),

    /// Codec configuration contains invalid parameters.
    #[error("invalid codec config: {reason}")]
    InvalidConfig {
        /// Explanation of the invalid setting.
        reason: String,
    },

    /// Underlying graphics device was removed or reset.
    #[error("graphics device lost during codec operation")]
    DeviceLost,

    /// Hardware encoder failed to process the frame.
    #[error("encode failed: {context}")]
    EncodeFailed {
        /// Static operation context.
        context: &'static str,
    },

    /// Hardware decoder failed to process the bitstream.
    #[error("decode failed: {context}")]
    DecodeFailed {
        /// Static operation context.
        context: &'static str,
    },

    /// Underlying platform media API failure.
    #[error("platform codec error ({code:#x}): {context}")]
    Platform {
        /// Raw platform status code (e.g. HRESULT).
        code: i32,
        /// Static operation context.
        context: &'static str,
    },
}
