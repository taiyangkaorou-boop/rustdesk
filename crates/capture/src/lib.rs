//! Desktop texture and independent cursor capture abstractions.
//!
//! Hardware DXGI Desktop Duplication implementations will be added in milestone M2 while
//! keeping this trait testable without a GPU or interactive desktop.

mod cursor_math;
mod error;
#[cfg(target_os = "windows")]
mod win32;

pub use cursor_math::{map_dxgi_pointer_type, normalize_cursor_coord};
pub use error::CaptureError;
use protocol::{CursorPosition, CursorShape};
#[cfg(target_os = "windows")]
pub use win32::{ComMtaGuard, DxgiCapturer, DxgiCapturerConfig, MmcssGuard, enumerate_outputs};

/// Enumerated physical monitor metadata exposed for multi-monitor selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorOutput {
    /// Resolution, DPI, and output index metadata.
    pub info: OutputInfo,
    /// Virtual-desktop left pixel offset (may be negative).
    pub left: i32,
    /// Virtual-desktop top pixel offset (may be negative).
    pub top: i32,
    /// `true` when this output sits at the primary desktop origin `(0, 0)`.
    pub is_primary: bool,
    /// Device name reported by DXGI (e.g. `\\.\DISPLAY1`).
    pub name: String,
}

/// Dirty screen region reported by the desktop duplicator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyRect {
    /// Left pixel coordinate.
    pub left: i32,
    /// Top pixel coordinate.
    pub top: i32,
    /// Right pixel coordinate (exclusive).
    pub right: i32,
    /// Bottom pixel coordinate (exclusive).
    pub bottom: i32,
}

/// Geometry and DPI metadata for the active capture output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputInfo {
    /// Logical monitor identifier.
    pub monitor_id: u32,
    /// Output width in physical pixels.
    pub width: u32,
    /// Output height in physical pixels.
    pub height: u32,
    /// Horizontal DPI (96 = 100%).
    pub dpi_x: u16,
    /// Vertical DPI (96 = 100%).
    pub dpi_y: u16,
    /// Nominal refresh rate in Hertz.
    pub refresh_hz: u16,
}

/// Captured desktop frame carrying an opaque GPU texture handle (or mock payload in tests).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedFrame<T> {
    /// Monotonic host capture timestamp in microseconds.
    pub capture_ts_us: u64,
    /// Dirty regions reported for this frame.
    pub dirty_rects: Vec<DirtyRect>,
    /// Desktop texture without the mouse pointer composited.
    pub texture: T,
}

impl<T> CapturedFrame<T> {
    /// Returns `true` when at least one dirty region changed since the previous frame.
    #[must_use]
    pub fn has_dirty_rects(&self) -> bool {
        !self.dirty_rects.is_empty()
    }

    /// Returns the monotonic capture timestamp in microseconds.
    #[must_use]
    pub const fn capture_ts_us(&self) -> u64 {
        self.capture_ts_us
    }
}

/// Cursor state decoupled from desktop frame encoding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorUpdate {
    /// Normalized cursor position and active shape hash.
    pub position: CursorPosition,
    /// Optional shape bitmap populated only when the cursor shape hash changes.
    pub shape: Option<CursorShape>,
}

/// Event returned from [`ScreenCapturer::capture_next_frame`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureEvent<T> {
    /// Desktop image changed and a new GPU texture is ready for encoding.
    Frame {
        /// Newly captured desktop texture metadata.
        frame: CapturedFrame<T>,
        /// Optional cursor update sampled alongside the frame.
        cursor: Option<CursorUpdate>,
    },
    /// Only the mouse cursor moved or changed shape; video encoding must be skipped.
    CursorOnly(CursorUpdate),
    /// Neither desktop pixels nor cursor changed.
    NoChange,
    /// Wait elapsed before DWM produced a new frame.
    Timeout,
}

/// Boundary trait for desktop frame and cursor capture.
///
/// Implementations must never composite the cursor into the desktop texture and must emit
/// [`CaptureEvent::NoChange`] or [`CaptureEvent::CursorOnly`] when `DirtyRects` is empty.
pub trait ScreenCapturer {
    /// Opaque frame texture type (`ID3D11Texture2D` on Windows, mock type in headless tests).
    type Texture;

    /// Captures the next desktop or cursor update, waiting up to `timeout_ms` milliseconds.
    ///
    /// # Errors
    /// Returns [`CaptureError::AccessLost`] or [`CaptureError::DeviceLost`] on recoverable
    /// desktop/device resets.
    fn capture_next_frame(
        &mut self,
        timeout_ms: u32,
        force_refresh: bool,
    ) -> Result<CaptureEvent<Self::Texture>, CaptureError>;

    /// Returns geometry and DPI metadata for the active output.
    fn output_info(&self) -> OutputInfo;
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    struct MockCapturer {
        info: OutputInfo,
        events: VecDeque<Result<CaptureEvent<u32>, CaptureError>>,
    }

    impl ScreenCapturer for MockCapturer {
        type Texture = u32;

        fn capture_next_frame(
            &mut self,
            _timeout_ms: u32,
            _force_refresh: bool,
        ) -> Result<CaptureEvent<Self::Texture>, CaptureError> {
            self.events.pop_front().unwrap_or(Ok(CaptureEvent::Timeout))
        }

        fn output_info(&self) -> OutputInfo {
            self.info
        }
    }

    #[test]
    fn mock_capturer_skips_static_frame_and_surfaces_access_lost() {
        let mut capturer = MockCapturer {
            info: OutputInfo {
                monitor_id: 0,
                width: 1920,
                height: 1080,
                dpi_x: 96,
                dpi_y: 96,
                refresh_hz: 60,
            },
            events: VecDeque::from([Ok(CaptureEvent::NoChange), Err(CaptureError::AccessLost)]),
        };

        assert_eq!(capturer.output_info().width, 1920);
        assert_eq!(
            capturer.capture_next_frame(16, false).unwrap(),
            CaptureEvent::NoChange
        );
        assert_eq!(
            capturer.capture_next_frame(16, false),
            Err(CaptureError::AccessLost)
        );
    }
}
