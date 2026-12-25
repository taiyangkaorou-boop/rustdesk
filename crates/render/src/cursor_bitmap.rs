//! Pure-Rust cursor bitmap conversion (`Color32Bgra`, `Monochrome`, `MaskedColor`) and quad math.

use protocol::{CursorPixelFormat, CursorPosition, CursorShape};

use crate::{RenderError, ViewportF32};

/// Straight-alpha 32-bit BGRA cursor image ready for GPU texture upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConvertedCursorRgba {
    /// Cursor width in pixels.
    pub width: u32,
    /// Logical cursor height in pixels (`shape.height / 2` for monochrome masks).
    pub height: u32,
    /// Hotspot X offset in pixels.
    pub hotspot_x: u32,
    /// Hotspot Y offset in pixels.
    pub hotspot_y: u32,
    /// Tightly packed BGRA pixels (`width * height * 4` bytes).
    pub bgra_pixels: Vec<u8>,
}

/// Normalized device coordinate rectangle (`x: [-1, 1]`, `y: [1, -1]`) for D3D11 cursor quad.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorNdcRect {
    /// Left edge in NDC.
    pub left: f32,
    /// Top edge in NDC.
    pub top: f32,
    /// Right edge in NDC.
    pub right: f32,
    /// Bottom edge in NDC.
    pub bottom: f32,
}

/// Converts a protocol [`CursorShape`] into tightly packed straight-alpha BGRA pixels.
///
/// # Errors
/// Returns [`RenderError::InvalidSize`] when dimensions or bitmap byte lengths are invalid.
pub fn convert_cursor_to_bgra(shape: &CursorShape) -> Result<ConvertedCursorRgba, RenderError> {
    let w = u32::from(shape.descriptor.width);
    let h = u32::from(shape.descriptor.height);
    if w == 0 || h == 0 {
        return Err(RenderError::InvalidSize {
            width: w,
            height: h,
        });
    }
    match shape.descriptor.format {
        CursorPixelFormat::Color32Bgra => convert_color_bgra(shape, w, h),
        CursorPixelFormat::Monochrome => convert_monochrome(shape, w, h),
        CursorPixelFormat::MaskedColor => convert_masked_color(shape, w, h),
    }
}

fn convert_color_bgra(
    shape: &CursorShape,
    w: u32,
    h: u32,
) -> Result<ConvertedCursorRgba, RenderError> {
    let needed = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or(RenderError::InvalidSize {
            width: w,
            height: h,
        })?;
    if shape.bitmap.len() < needed {
        return Err(RenderError::InvalidSize {
            width: w,
            height: h,
        });
    }
    Ok(ConvertedCursorRgba {
        width: w,
        height: h,
        hotspot_x: u32::from(shape.descriptor.hotspot_x),
        hotspot_y: u32::from(shape.descriptor.hotspot_y),
        bgra_pixels: shape.bitmap[..needed].to_vec(),
    })
}

fn convert_monochrome(
    shape: &CursorShape,
    w: u32,
    raw_h: u32,
) -> Result<ConvertedCursorRgba, RenderError> {
    if raw_h < 2 || raw_h % 2 != 0 {
        return Err(RenderError::InvalidSize {
            width: w,
            height: raw_h,
        });
    }
    let h = raw_h / 2;
    let pitch = (w as usize).div_ceil(8);
    let mask_bytes = pitch
        .checked_mul(h as usize)
        .ok_or(RenderError::InvalidSize {
            width: w,
            height: raw_h,
        })?;
    let needed = mask_bytes.checked_mul(2).ok_or(RenderError::InvalidSize {
        width: w,
        height: raw_h,
    })?;
    if shape.bitmap.len() < needed {
        return Err(RenderError::InvalidSize {
            width: w,
            height: raw_h,
        });
    }

    let and_mask = &shape.bitmap[..mask_bytes];
    let xor_mask = &shape.bitmap[mask_bytes..needed];
    let mut bgra = vec![0u8; (w as usize) * (h as usize) * 4];
    for y in 0..h as usize {
        for x in 0..w as usize {
            let byte_idx = y * pitch + (x / 8);
            let bit = 7 - (x % 8);
            let and_bit = (and_mask[byte_idx] >> bit) & 1;
            let xor_bit = (xor_mask[byte_idx] >> bit) & 1;
            let px = match (and_bit, xor_bit) {
                (1, 0) => [0, 0, 0, 0],
                (0, 0) => [0, 0, 0, 255],
                // Both (0, 1) white and (1, 1) inverted render opaque high-contrast white.
                (0, 1) | (1, 1) => [255, 255, 255, 255],
                _ => [0, 0, 0, 0],
            };
            let out_idx = (y * (w as usize) + x) * 4;
            bgra[out_idx..out_idx + 4].copy_from_slice(&px);
        }
    }
    Ok(ConvertedCursorRgba {
        width: w,
        height: h,
        hotspot_x: u32::from(shape.descriptor.hotspot_x),
        hotspot_y: u32::from(shape.descriptor.hotspot_y).min(h.saturating_sub(1)),
        bgra_pixels: bgra,
    })
}

fn convert_masked_color(
    shape: &CursorShape,
    w: u32,
    h: u32,
) -> Result<ConvertedCursorRgba, RenderError> {
    let mut converted = convert_color_bgra(shape, w, h)?;
    for px in converted.bgra_pixels.as_chunks_mut::<4>().0 {
        if px[3] == 0 {
            px[3] = 255;
        } else if px[0] == 0 && px[1] == 0 && px[2] == 0 {
            px.copy_from_slice(&[0, 0, 0, 0]);
        } else {
            px.copy_from_slice(&[255, 255, 255, 255]);
        }
    }
    Ok(converted)
}

/// Computes the D3D11 NDC quad for drawing `cursor` aligned inside the letterboxed video viewport.
#[must_use]
pub fn compute_cursor_ndc_rect(
    surface: (u32, u32),
    video_vp: ViewportF32,
    remote_frame: (u32, u32),
    pos: CursorPosition,
    cursor: &ConvertedCursorRgba,
) -> Option<CursorNdcRect> {
    if !pos.visible
        || surface.0 == 0
        || surface.1 == 0
        || remote_frame.0 == 0
        || remote_frame.1 == 0
        || video_vp.width <= 0.0
        || video_vp.height <= 0.0
        || cursor.width == 0
        || cursor.height == 0
    {
        return None;
    }
    let scale_x = video_vp.width / (remote_frame.0 as f32);
    let scale_y = video_vp.height / (remote_frame.1 as f32);
    let tip_x = video_vp.x + (f32::from(pos.x_norm) / 65_535.0) * video_vp.width;
    let tip_y = video_vp.y + (f32::from(pos.y_norm) / 65_535.0) * video_vp.height;
    let px_left = tip_x - (cursor.hotspot_x as f32) * scale_x;
    let px_top = tip_y - (cursor.hotspot_y as f32) * scale_y;
    let px_right = px_left + (cursor.width as f32) * scale_x;
    let px_bottom = px_top + (cursor.height as f32) * scale_y;

    let sw = surface.0 as f32;
    let sh = surface.1 as f32;
    Some(CursorNdcRect {
        left: (px_left / sw) * 2.0 - 1.0,
        right: (px_right / sw) * 2.0 - 1.0,
        top: 1.0 - (px_top / sh) * 2.0,
        bottom: 1.0 - (px_bottom / sh) * 2.0,
    })
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use protocol::CursorShapeDescriptor;

    use super::*;

    #[test]
    fn convert_cursor_handles_color_monochrome_and_masked_color() {
        let color = CursorShape {
            shape_hash: 1,
            descriptor: CursorShapeDescriptor {
                format: CursorPixelFormat::Color32Bgra,
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
            },
            bitmap: Bytes::from_static(&[10, 20, 30, 255]),
        };
        let converted = convert_cursor_to_bgra(&color).unwrap();
        assert_eq!(converted.bgra_pixels, vec![10, 20, 30, 255]);

        // 2x1 monochrome cursor stored as 2x2 mask (AND=0b1000_0000, XOR=0b0100_0000).
        let mono = CursorShape {
            shape_hash: 2,
            descriptor: CursorShapeDescriptor {
                format: CursorPixelFormat::Monochrome,
                width: 2,
                height: 2,
                hotspot_x: 1,
                hotspot_y: 0,
            },
            bitmap: Bytes::from_static(&[0b1000_0000, 0b0100_0000]),
        };
        let mono_bgra = convert_cursor_to_bgra(&mono).unwrap();
        assert_eq!(mono_bgra.height, 1);
        assert_eq!(mono_bgra.bgra_pixels, vec![0, 0, 0, 0, 255, 255, 255, 255]);

        let masked = CursorShape {
            shape_hash: 3,
            descriptor: CursorShapeDescriptor {
                format: CursorPixelFormat::MaskedColor,
                width: 2,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
            },
            bitmap: Bytes::from_static(&[5, 6, 7, 0, 0, 0, 0, 255]),
        };
        let masked_bgra = convert_cursor_to_bgra(&masked).unwrap();
        assert_eq!(masked_bgra.bgra_pixels, vec![5, 6, 7, 255, 0, 0, 0, 0]);
    }

    #[test]
    fn convert_cursor_rejects_truncated_and_ndc_rect_hides_invisible() {
        let bad = CursorShape {
            shape_hash: 9,
            descriptor: CursorShapeDescriptor {
                format: CursorPixelFormat::Color32Bgra,
                width: 4,
                height: 4,
                hotspot_x: 0,
                hotspot_y: 0,
            },
            bitmap: Bytes::from_static(&[0, 0]),
        };
        assert!(convert_cursor_to_bgra(&bad).is_err());

        let ok = ConvertedCursorRgba {
            width: 32,
            height: 32,
            hotspot_x: 0,
            hotspot_y: 0,
            bgra_pixels: Vec::new(),
        };
        let vp = ViewportF32 {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        assert!(
            compute_cursor_ndc_rect(
                (1920, 1080),
                vp,
                (1920, 1080),
                CursorPosition {
                    x_norm: 0,
                    y_norm: 0,
                    visible: false,
                    shape_hash: 1,
                },
                &ok,
            )
            .is_none()
        );
        let rect = compute_cursor_ndc_rect(
            (1920, 1080),
            vp,
            (1920, 1080),
            CursorPosition {
                x_norm: 0,
                y_norm: 0,
                visible: true,
                shape_hash: 1,
            },
            &ok,
        )
        .unwrap();
        assert!((rect.left - (-1.0)).abs() < 0.001);
        assert!((rect.top - 1.0).abs() < 0.001);
    }
}
