//! Pure-Rust mapping from `winit` pointer, wheel, and keyboard values to protocol input events.

use protocol::InputEvent;

use crate::ViewportF32;

/// Clamps window physical pixel coordinates into `viewport` and normalizes them to `0..=65535`.
#[must_use]
pub fn normalize_window_point(px_x: f64, px_y: f64, viewport: ViewportF32) -> (u16, u16) {
    if !viewport.width.is_finite()
        || !viewport.height.is_finite()
        || viewport.width <= 0.0
        || viewport.height <= 0.0
    {
        return (0, 0);
    }
    let rel_x = ((px_x - f64::from(viewport.x)) / f64::from(viewport.width)).clamp(0.0, 1.0);
    let rel_y = ((px_y - f64::from(viewport.y)) / f64::from(viewport.height)).clamp(0.0, 1.0);
    (
        (rel_x * 65_535.0).round() as u16,
        (rel_y * 65_535.0).round() as u16,
    )
}

/// Splits a raw Windows scan code (possibly carrying an `0xE000` extended prefix) into
/// `(scancode, extended)`.
#[must_use]
pub const fn split_scancode(raw: u32) -> Option<(u16, bool)> {
    if raw == 0 {
        return None;
    }
    if (raw & 0xFF00) == 0xE000 {
        let base = (raw & 0x00FF) as u16;
        if base == 0 {
            return None;
        }
        return Some((base, true));
    }
    if raw <= 0x00FF {
        return Some((raw as u16, false));
    }
    Some(((raw & 0x00FF) as u16, (raw & 0xE000) == 0xE000))
}

/// Scales a line-based mouse wheel delta to Win32 `WHEEL_DELTA` (120 units per notch).
#[must_use]
pub fn scale_line_wheel_delta(delta: f32) -> i16 {
    if !delta.is_finite() {
        return 0;
    }
    let scaled = (delta * 120.0).round();
    scaled.clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// Scales a pixel-based mouse wheel delta safely into `i16`.
#[must_use]
pub fn scale_pixel_wheel_delta(delta: f64) -> i16 {
    if !delta.is_finite() {
        return 0;
    }
    delta
        .round()
        .clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16
}

/// Helper building a [`InputEvent::Keyboard`] from a raw platform scan code.
#[must_use]
pub const fn keyboard_event_from_scancode(raw: u32, pressed: bool) -> Option<InputEvent> {
    let Some((scancode, extended)) = split_scancode(raw) else {
        return None;
    };
    Some(InputEvent::Keyboard {
        scancode,
        extended,
        pressed,
    })
}

/// Coalesces high-frequency pointer moves while preserving the latest position before clicks.
#[derive(Debug, Clone, Copy)]
pub struct MouseMoveCoalescer {
    min_interval_us: u64,
    last_sent: Option<(u16, u16)>,
    last_sent_ts_us: u64,
    pending: Option<(u16, u16)>,
}

impl Default for MouseMoveCoalescer {
    fn default() -> Self {
        Self::new(8_000)
    }
}

impl MouseMoveCoalescer {
    /// Creates a coalescer enforcing at least `min_interval_us` between move events.
    #[must_use]
    pub const fn new(min_interval_us: u64) -> Self {
        Self {
            min_interval_us,
            last_sent: None,
            last_sent_ts_us: 0,
            pending: None,
        }
    }

    /// Records a pointer move and returns an event immediately when due.
    pub fn on_move(&mut self, x_norm: u16, y_norm: u16, now_us: u64) -> Option<InputEvent> {
        if self.last_sent == Some((x_norm, y_norm)) && self.pending.is_none() {
            return None;
        }
        if self.last_sent.is_none()
            || now_us.saturating_sub(self.last_sent_ts_us) >= self.min_interval_us
        {
            self.last_sent = Some((x_norm, y_norm));
            self.last_sent_ts_us = now_us;
            self.pending = None;
            Some(InputEvent::MouseMove { x_norm, y_norm })
        } else {
            self.pending = Some((x_norm, y_norm));
            None
        }
    }

    /// Flushes any throttled latest position (e.g. immediately before a click or wheel event).
    pub fn flush_pending(&mut self, now_us: u64) -> Option<InputEvent> {
        let (x_norm, y_norm) = self.pending.take()?;
        if self.last_sent == Some((x_norm, y_norm)) {
            return None;
        }
        self.last_sent = Some((x_norm, y_norm));
        self.last_sent_ts_us = now_us;
        Some(InputEvent::MouseMove { x_norm, y_norm })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_window_point_clamps_to_letterbox_rect() {
        let vp = ViewportF32 {
            x: 100.0,
            y: 50.0,
            width: 800.0,
            height: 400.0,
        };
        assert_eq!(normalize_window_point(0.0, 0.0, vp), (0, 0));
        assert_eq!(normalize_window_point(500.0, 250.0, vp), (32_768, 32_768));
        assert_eq!(normalize_window_point(1200.0, 900.0, vp), (65_535, 65_535));
    }

    #[test]
    fn split_scancode_and_wheel_scaling_handle_edge_cases() {
        assert_eq!(split_scancode(0), None);
        assert_eq!(split_scancode(0x1E), Some((0x1E, false)));
        assert_eq!(split_scancode(0xE048), Some((0x48, true)));
        assert_eq!(scale_line_wheel_delta(1.0), 120);
        assert_eq!(scale_line_wheel_delta(-2.0), -240);
        assert_eq!(scale_line_wheel_delta(f32::NAN), 0);
        assert_eq!(scale_pixel_wheel_delta(100_000.0), i16::MAX);
    }

    #[test]
    fn mouse_move_coalescer_deduplicates_throttles_and_flushes_before_click() {
        let mut c = MouseMoveCoalescer::new(8_000);
        assert_eq!(
            c.on_move(10, 20, 1_000),
            Some(InputEvent::MouseMove {
                x_norm: 10,
                y_norm: 20
            })
        );
        assert_eq!(c.on_move(10, 20, 2_000), None);
        assert_eq!(c.on_move(30, 40, 3_000), None);
        assert_eq!(c.on_move(50, 60, 4_000), None);
        assert_eq!(
            c.flush_pending(5_000),
            Some(InputEvent::MouseMove {
                x_norm: 50,
                y_norm: 60
            })
        );
        assert_eq!(c.flush_pending(6_000), None);
        assert_eq!(
            c.on_move(70, 80, 14_000),
            Some(InputEvent::MouseMove {
                x_norm: 70,
                y_norm: 80
            })
        );
    }
}
