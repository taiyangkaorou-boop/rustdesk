//! DPI-independent normalized coordinate mapping and Windows scan-code helpers.

use crate::{InputError, ViewportRect};

/// Physical-pixel bounding rectangle of the host virtual desktop (spanning all monitors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktopRect {
    /// Leftmost coordinate across all monitors (may be negative).
    pub left: i32,
    /// Topmost coordinate across all monitors (may be negative).
    pub top: i32,
    /// Total virtual desktop width in physical pixels.
    pub width: u32,
    /// Total virtual desktop height in physical pixels.
    pub height: u32,
}

impl VirtualDesktopRect {
    /// Returns `true` when both width and height are non-zero.
    #[must_use]
    pub const fn is_valid(&self) -> bool {
        self.width > 0 && self.height > 0
    }
}

/// Floating-point video viewport inside the client window (e.g. letterbox/pillarbox rect).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClientViewport {
    /// Top-left X offset in physical client pixels.
    pub x: f32,
    /// Top-left Y offset in physical client pixels.
    pub y: f32,
    /// Viewport width in physical client pixels.
    pub width: f32,
    /// Viewport height in physical client pixels.
    pub height: f32,
}

impl ClientViewport {
    /// Returns `true` when width and height are finite and strictly positive.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        self.width.is_finite() && self.height.is_finite() && self.width > 0.0 && self.height > 0.0
    }
}

/// Clamps client window pixel coordinates into `viewport` and normalizes them to `0..=65535`.
///
/// # Errors
/// Returns [`InputError::InvalidViewport`] when `viewport` has zero or non-finite dimensions.
pub fn normalize_client_coords(
    px_x: f64,
    px_y: f64,
    viewport: ClientViewport,
) -> Result<(u16, u16), InputError> {
    if !viewport.is_valid() {
        return Err(InputError::InvalidViewport {
            width: viewport.width.max(0.0) as u32,
            height: viewport.height.max(0.0) as u32,
        });
    }
    let rel_x = ((px_x - f64::from(viewport.x)) / f64::from(viewport.width)).clamp(0.0, 1.0);
    let rel_y = ((px_y - f64::from(viewport.y)) / f64::from(viewport.height)).clamp(0.0, 1.0);
    let x_norm = (rel_x * 65_535.0).round() as u16;
    let y_norm = (rel_y * 65_535.0).round() as u16;
    Ok((x_norm, y_norm))
}

/// Maps normalized coordinates (`0..=65535`) to physical pixel coordinates on `monitor`.
///
/// # Errors
/// Returns [`InputError::InvalidViewport`] when `monitor` has zero width or height.
pub fn map_norm_to_monitor_pixel(
    x_norm: u16,
    y_norm: u16,
    monitor: ViewportRect,
) -> Result<(i32, i32), InputError> {
    if !monitor.is_valid() {
        return Err(InputError::InvalidViewport {
            width: monitor.width,
            height: monitor.height,
        });
    }
    let max_x = i64::from(monitor.width - 1);
    let max_y = i64::from(monitor.height - 1);
    let offset_x = (i64::from(x_norm) * max_x + 32_767) / 65_535;
    let offset_y = (i64::from(y_norm) * max_y + 32_767) / 65_535;
    Ok((
        monitor.left.saturating_add(offset_x as i32),
        monitor.top.saturating_add(offset_y as i32),
    ))
}

/// Maps monitor-local normalized coordinates to Win32 `MOUSEEVENTF_VIRTUALDESK` `0..=65535` space.
///
/// # Errors
/// Returns [`InputError::InvalidViewport`] when `monitor` or `desktop` has zero dimensions.
pub fn map_norm_to_virtual_desktop_abs(
    x_norm: u16,
    y_norm: u16,
    monitor: ViewportRect,
    desktop: VirtualDesktopRect,
) -> Result<(i32, i32), InputError> {
    if !desktop.is_valid() {
        return Err(InputError::InvalidViewport {
            width: desktop.width,
            height: desktop.height,
        });
    }
    let (px_x, px_y) = map_norm_to_monitor_pixel(x_norm, y_norm, monitor)?;
    let abs_x = scale_to_abs(px_x, desktop.left, desktop.width);
    let abs_y = scale_to_abs(px_y, desktop.top, desktop.height);
    Ok((abs_x, abs_y))
}

fn scale_to_abs(pixel: i32, origin: i32, extent: u32) -> i32 {
    if extent <= 1 {
        return 0;
    }
    let max_coord = i64::from(extent - 1);
    let clamped = (i64::from(pixel) - i64::from(origin)).clamp(0, max_coord);
    ((clamped * 65_535 + max_coord / 2) / max_coord) as i32
}

/// Splits a raw Windows scan code (possibly carrying an `0xE000` extended prefix) into
/// `(scancode, extended)`.
#[must_use]
pub const fn split_windows_scancode(raw_scancode: u32) -> Option<(u16, bool)> {
    if raw_scancode == 0 {
        return None;
    }
    if (raw_scancode & 0xFF00) == 0xE000 {
        let base = (raw_scancode & 0x00FF) as u16;
        if base == 0 {
            return None;
        }
        return Some((base, true));
    }
    if raw_scancode <= 0x00FF {
        return Some((raw_scancode as u16, false));
    }
    Some((
        (raw_scancode & 0x00FF) as u16,
        (raw_scancode & 0xE000) == 0xE000,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_client_coords_clamps_letterbox_edges() {
        let vp = ClientViewport {
            x: 100.0,
            y: 50.0,
            width: 1000.0,
            height: 500.0,
        };
        assert_eq!(normalize_client_coords(0.0, 0.0, vp).unwrap(), (0, 0));
        assert_eq!(
            normalize_client_coords(1500.0, 900.0, vp).unwrap(),
            (65_535, 65_535)
        );
        assert_eq!(
            normalize_client_coords(600.0, 300.0, vp).unwrap(),
            (32_768, 32_768)
        );
        let invalid = ClientViewport {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 100.0,
        };
        assert!(matches!(
            normalize_client_coords(1.0, 1.0, invalid),
            Err(InputError::InvalidViewport { .. })
        ));
    }

    #[test]
    fn map_norm_to_virtual_desktop_supports_negative_secondary_monitor() {
        // Secondary monitor sits to the left of primary (-1920..0).
        let secondary = ViewportRect {
            left: -1920,
            top: 0,
            width: 1920,
            height: 1080,
        };
        let desktop = VirtualDesktopRect {
            left: -1920,
            top: 0,
            width: 3840,
            height: 1080,
        };
        assert_eq!(
            map_norm_to_monitor_pixel(0, 0, secondary).unwrap(),
            (-1920, 0)
        );
        assert_eq!(
            map_norm_to_monitor_pixel(65_535, 65_535, secondary).unwrap(),
            (-1, 1079)
        );
        assert_eq!(
            map_norm_to_virtual_desktop_abs(0, 0, secondary, desktop).unwrap(),
            (0, 0)
        );
        let mid_right =
            map_norm_to_virtual_desktop_abs(65_535, 65_535, secondary, desktop).unwrap();
        assert!((mid_right.0 - 32_760).abs() < 30);
        assert_eq!(mid_right.1, 65_535);
    }

    #[test]
    fn split_windows_scancode_handles_regular_and_extended_keys() {
        assert_eq!(split_windows_scancode(0), None);
        assert_eq!(split_windows_scancode(0x1E), Some((0x1E, false)));
        assert_eq!(split_windows_scancode(0xE048), Some((0x48, true)));
        assert_eq!(split_windows_scancode(0xE000), None);
    }
}
