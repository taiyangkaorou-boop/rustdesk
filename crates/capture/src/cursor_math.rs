//! Platform-independent cursor normalization and format mapping helpers.

use protocol::CursorPixelFormat;

/// Clamps a pixel coordinate to `[0, extent - 1]` and normalizes it to `0..=65535`.
#[must_use]
pub fn normalize_cursor_coord(pos: i32, extent: u32) -> u16 {
    if extent <= 1 {
        return 0;
    }
    let max_coord = i64::from(extent - 1);
    let clamped = i64::from(pos).clamp(0, max_coord);
    let scaled = (clamped * 65_535 + max_coord / 2) / max_coord;
    u16::try_from(scaled).unwrap_or(u16::MAX)
}

/// Maps a raw `DXGI_OUTDUPL_POINTER_SHAPE_TYPE` value into [`CursorPixelFormat`].
#[must_use]
pub const fn map_dxgi_pointer_type(raw_type: u32) -> Option<CursorPixelFormat> {
    match raw_type {
        1 => Some(CursorPixelFormat::Monochrome),
        2 => Some(CursorPixelFormat::Color32Bgra),
        4 => Some(CursorPixelFormat::MaskedColor),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_cursor_coord_clamps_and_scales_boundaries() {
        assert_eq!(normalize_cursor_coord(-50, 1920), 0);
        assert_eq!(normalize_cursor_coord(0, 1920), 0);
        assert_eq!(normalize_cursor_coord(1919, 1920), 65_535);
        assert_eq!(normalize_cursor_coord(5000, 1920), 65_535);
        assert_eq!(normalize_cursor_coord(10, 0), 0);
        assert_eq!(normalize_cursor_coord(10, 1), 0);
    }

    #[test]
    fn map_dxgi_pointer_type_maps_known_variants() {
        assert_eq!(
            map_dxgi_pointer_type(1),
            Some(CursorPixelFormat::Monochrome)
        );
        assert_eq!(
            map_dxgi_pointer_type(2),
            Some(CursorPixelFormat::Color32Bgra)
        );
        assert_eq!(
            map_dxgi_pointer_type(4),
            Some(CursorPixelFormat::MaskedColor)
        );
        assert_eq!(map_dxgi_pointer_type(99), None);
    }
}
