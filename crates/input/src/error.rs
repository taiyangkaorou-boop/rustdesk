//! Error types for coordinate mapping and input injection.

use thiserror::Error;

/// Errors produced by an [`crate::InputInjector`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum InputError {
    /// Target viewport rectangle has zero width or height.
    #[error("invalid viewport dimensions: {width}x{height}")]
    InvalidViewport {
        /// Viewport width in pixels.
        width: u32,
        /// Viewport height in pixels.
        height: u32,
    },

    /// Platform input injection failed.
    #[error("input injection failed ({code:#x}): {context}")]
    InjectionFailed {
        /// Raw platform error code.
        code: i32,
        /// Static operation context.
        context: &'static str,
    },
}
