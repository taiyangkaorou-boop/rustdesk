//! Error types for desktop and cursor capture.

use thiserror::Error;

/// Recoverable and fatal errors produced by a [`crate::ScreenCapturer`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CaptureError {
    /// Desktop duplication access was lost (e.g. UAC prompt, lock screen, mode switch).
    #[error("desktop duplication access lost; capturer must be recreated")]
    AccessLost,

    /// Underlying graphics device was removed or reset.
    #[error("graphics device lost; top-level D3D11 device must be recreated")]
    DeviceLost,

    /// No new desktop frame arrived before the timeout elapsed.
    #[error("capture wait timed out")]
    Timeout,

    /// Requested monitor output index does not exist or is unsupported.
    #[error("unsupported display output index: {index}")]
    UnsupportedOutput {
        /// Zero-based output index.
        index: u32,
    },

    /// Capture configuration contains invalid parameters.
    #[error("invalid capture config: {reason}")]
    InvalidConfig {
        /// Explanation of the invalid setting.
        reason: String,
    },

    /// Underlying platform API failure.
    #[error("platform capture error ({code:#x}): {context}")]
    Platform {
        /// Raw platform status code (e.g. HRESULT).
        code: i32,
        /// Static operation context.
        context: &'static str,
    },
}
