//! Zero-copy D3D11 Flip-Model rendering and local cursor compositing abstractions.
//!
//! Milestone M2 will implement the lightweight dual-plane NV12 HLSL Pixel Shader renderer
//! with waitable swap chains (`MaxFrameLatency = 1`) and optional cursor/HUD overlay.

mod cursor_bitmap;
mod error;
mod input_bridge;
mod layout;
#[cfg(target_os = "windows")]
mod win32;

pub use cursor_bitmap::{
    ConvertedCursorRgba, CursorNdcRect, compute_cursor_ndc_rect, convert_cursor_to_bgra,
};
pub use error::RenderError;
pub use input_bridge::{
    keyboard_event_from_scancode, normalize_window_point, scale_line_wheel_delta,
    scale_pixel_wheel_delta, split_scancode,
};
pub use layout::{
    CursorShapeCache, MAX_CURSOR_CACHE_ENTRIES, ViewportF32, compute_letterbox_viewport,
};
use protocol::{CursorPosition, CursorShape, FrameTimings};
#[cfg(target_os = "windows")]
pub use win32::{
    D3d11Renderer, RenderWindowConfig, RenderWindowHandle, RenderWindowHooks, run_render_window,
    run_render_window_with_input, verify_cursor_shaders_compile, verify_nv12_shaders_compile,
};

/// Color matrix used by the dual-plane NV12 HLSL Pixel Shader.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ColorSpace {
    /// ITU-R BT.709 limited-range video (16-235 luma).
    #[default]
    Bt709Limited,
    /// ITU-R BT.709 full-range video (0-255 luma).
    Bt709Full,
    /// Standard RGB pass-through (reserved for tests and overlays).
    Srgb,
}

/// Swap-chain presentation strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PresentMode {
    /// Lowest latency via `DXGI_SWAP_CHAIN_FLAG_ALLOW_TEARING`.
    #[default]
    LowLatencyTearing,
    /// Tear-free presentation synchronized to display refresh.
    Vsync,
}

/// Initial renderer configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RenderConfig {
    /// Initial surface width in physical pixels.
    pub width: u32,
    /// Initial surface height in physical pixels.
    pub height: u32,
    /// Presentation sync mode.
    pub present_mode: PresentMode,
    /// Default color space matrix for NV12 shader conversion.
    pub color_space: ColorSpace,
}

impl RenderConfig {
    /// Validates renderer dimensions.
    ///
    /// # Errors
    /// Returns [`RenderError::InvalidSize`] when width or height is zero.
    pub fn validate(&self) -> Result<(), RenderError> {
        if self.width == 0 || self.height == 0 {
            return Err(RenderError::InvalidSize {
                width: self.width,
                height: self.height,
            });
        }
        Ok(())
    }
}

/// Decoded NV12 frame submitted to [`VideoRenderer::render_frame`] without CPU readback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderFrame<T> {
    /// Monotonic frame identifier.
    pub frame_id: u32,
    /// Texture array slice index for DXVA NV12 outputs.
    pub subresource_index: u32,
    /// Color matrix applied by the HLSL Pixel Shader.
    pub color_space: ColorSpace,
    /// Pipeline timestamps updated with `present_ts_us` upon presentation.
    pub timings: FrameTimings,
    /// GPU texture handle (or mock payload in tests).
    pub texture: T,
}

/// Per-present latency metrics returned after presenting a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentStats {
    /// Presented frame identifier.
    pub frame_id: u32,
    /// Monotonic timestamp when `Present` completed in microseconds.
    pub present_ts_us: u64,
}

/// Boundary trait for zero-copy video rendering and independent cursor compositing.
pub trait VideoRenderer {
    /// GPU texture handle type produced by the decoder.
    type InputTexture;

    /// Resizes the swap chain back buffers to match the window surface.
    ///
    /// # Errors
    /// Returns [`RenderError::InvalidSize`] or [`RenderError::DeviceLost`].
    fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError>;

    /// Renders a decoded frame via the dual-plane NV12 HLSL Pixel Shader and presents it.
    ///
    /// # Errors
    /// Returns [`RenderError`] on device loss or out-of-date swap chain.
    fn render_frame(
        &mut self,
        frame: &RenderFrame<Self::InputTexture>,
    ) -> Result<PresentStats, RenderError>;

    /// Updates the cached cursor shape bitmap (keyed by `shape.shape_hash`).
    ///
    /// # Errors
    /// Returns [`RenderError`] if the bitmap cannot be uploaded or converted.
    fn update_cursor_shape(&mut self, shape: &CursorShape) -> Result<(), RenderError>;

    /// Updates cursor position without re-encoding or redrawing desktop video frames.
    ///
    /// # Errors
    /// Returns [`RenderError`] if cursor state cannot be applied.
    fn update_cursor_position(&mut self, pos: CursorPosition) -> Result<(), RenderError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct MockRenderer {
        presented_frames: u64,
        last_cursor: Option<CursorPosition>,
        last_shape_hash: Option<u64>,
    }

    impl VideoRenderer for MockRenderer {
        type InputTexture = u32;

        fn resize(&mut self, width: u32, height: u32) -> Result<(), RenderError> {
            if width == 0 || height == 0 {
                return Err(RenderError::InvalidSize { width, height });
            }
            Ok(())
        }

        fn render_frame(
            &mut self,
            frame: &RenderFrame<Self::InputTexture>,
        ) -> Result<PresentStats, RenderError> {
            self.presented_frames += 1;
            Ok(PresentStats {
                frame_id: frame.frame_id,
                present_ts_us: frame.timings.decode_done_ts_us + 500,
            })
        }

        fn update_cursor_shape(&mut self, shape: &CursorShape) -> Result<(), RenderError> {
            self.last_shape_hash = Some(shape.shape_hash);
            Ok(())
        }

        fn update_cursor_position(&mut self, pos: CursorPosition) -> Result<(), RenderError> {
            self.last_cursor = Some(pos);
            Ok(())
        }
    }

    #[test]
    fn mock_renderer_presents_frame_and_tracks_cursor_state() {
        let mut renderer = MockRenderer::default();
        let frame = RenderFrame {
            frame_id: 5,
            subresource_index: 1,
            color_space: ColorSpace::Bt709Limited,
            timings: FrameTimings {
                decode_done_ts_us: 1_000,
                ..FrameTimings::default()
            },
            texture: 42,
        };

        let stats = renderer.render_frame(&frame).unwrap();
        assert_eq!(stats.frame_id, 5);
        assert_eq!(stats.present_ts_us, 1_500);

        let pos = CursorPosition {
            x_norm: 100,
            y_norm: 200,
            visible: true,
            shape_hash: 77,
        };
        renderer.update_cursor_position(pos).unwrap();
        assert_eq!(renderer.last_cursor, Some(pos));
    }
}
