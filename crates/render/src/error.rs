//! Error types for D3D11 zero-copy rendering and swap-chain presentation.

use thiserror::Error;

/// Errors produced by a [`crate::VideoRenderer`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RenderError {
    /// Underlying graphics device was removed or reset.
    #[error("graphics device lost during rendering")]
    DeviceLost,

    /// Swap chain dimensions no longer match the window surface.
    #[error("swap chain out of date; resize required")]
    SwapChainOutOfDate,

    /// Requested surface size is invalid (zero width or height).
    #[error("invalid render surface size: {width}x{height}")]
    InvalidSize {
        /// Surface width in pixels.
        width: u32,
        /// Surface height in pixels.
        height: u32,
    },

    /// Underlying platform graphics failure.
    #[error("platform render error ({code:#x}): {context}")]
    Platform {
        /// Raw platform status code (e.g. HRESULT).
        code: i32,
        /// Static operation context.
        context: &'static str,
    },
}
