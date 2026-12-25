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
}
