//! Independent cursor position and hash-deduplicated shape bitmap definitions.

use bytes::{BufMut, Bytes, BytesMut};

use crate::ProtocolError;
use crate::wire::ByteReader;

/// Maximum allowed cursor bitmap size in bytes (256 KiB).
pub const MAX_CURSOR_BITMAP_BYTES: usize = 256 * 1024;

/// Fixed wire length of an encoded [`CursorPosition`].
pub const CURSOR_POSITION_WIRE_LEN: usize = 13;

/// FNV-1a 64-bit offset basis.
const FNV1A_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
/// FNV-1a 64-bit prime.
const FNV1A_PRIME: u64 = 0x0100_0000_01b3;

/// Pixel layout of a cursor shape bitmap sent over the control channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum CursorPixelFormat {
    /// 32-bit premultiplied BGRA color cursor.
    Color32Bgra = 1,
    /// 1-bit monochrome AND/XOR mask cursor.
    Monochrome = 2,
    /// 32-bit masked color cursor.
    MaskedColor = 3,
}

impl CursorPixelFormat {
    /// Returns the wire-format tag byte.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Parses a wire-format tag byte.
    ///
    /// # Errors
    /// Returns [`ProtocolError::UnknownEnumTag`] if `tag` is unrecognized.
    pub const fn try_from_u8(tag: u8) -> Result<Self, ProtocolError> {
        match tag {
            1 => Ok(Self::Color32Bgra),
            2 => Ok(Self::Monochrome),
            3 => Ok(Self::MaskedColor),
            _ => Err(ProtocolError::UnknownEnumTag {
                field: "cursor_format",
                tag,
            }),
        }
    }
}

/// Geometry and pixel format metadata describing a cursor shape bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CursorShapeDescriptor {
    /// Pixel format of the bitmap buffer.
    pub format: CursorPixelFormat,
    /// Bitmap width in pixels.
    pub width: u16,
    /// Bitmap height in pixels.
    pub height: u16,
    /// Horizontal hotspot offset in pixels from the top-left corner.
    pub hotspot_x: u16,
    /// Vertical hotspot offset in pixels from the top-left corner.
    pub hotspot_y: u16,
}

/// Computes a deterministic 64-bit FNV-1a hash for cursor shape caching and deduplication.
#[must_use]
pub fn compute_cursor_shape_hash(desc: CursorShapeDescriptor, bitmap: &[u8]) -> u64 {
    let mut hash = FNV1A_OFFSET_BASIS;
    hash = fnv1a_update(hash, &[desc.format.as_u8()]);
    hash = fnv1a_update(hash, &desc.width.to_be_bytes());
    hash = fnv1a_update(hash, &desc.height.to_be_bytes());
    hash = fnv1a_update(hash, &desc.hotspot_x.to_be_bytes());
    hash = fnv1a_update(hash, &desc.hotspot_y.to_be_bytes());
    fnv1a_update(hash, bitmap)
}

const fn fnv1a_update(mut hash: u64, bytes: &[u8]) -> u64 {
    let mut i = 0;
    while i < bytes.len() {
        hash ^= bytes[i] as u64;
        hash = hash.wrapping_mul(FNV1A_PRIME);
        i += 1;
    }
    hash
}

/// Normalized cursor position update decoupled from desktop video frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorPosition {
    /// Normalized horizontal position in `0..=65535`.
    pub x_norm: u16,
    /// Normalized vertical position in `0..=65535`.
    pub y_norm: u16,
    /// Whether the remote cursor is currently visible.
    pub visible: bool,
    /// Hash of the active cursor shape cached on the client.
    pub shape_hash: u64,
}

impl CursorPosition {
    /// Encodes the position into 13 big-endian bytes.
    pub fn encode_into(&self, dst: &mut BytesMut) {
        dst.reserve(CURSOR_POSITION_WIRE_LEN);
        dst.put_u16(self.x_norm);
        dst.put_u16(self.y_norm);
        dst.put_u8(u8::from(self.visible));
        dst.put_u64(self.shape_hash);
    }

    /// Decodes a cursor position from a byte slice (rejects trailing bytes).
    ///
    /// # Errors
    /// Returns [`ProtocolError`] if `buf` is truncated, malformed, or has trailing bytes.
    pub fn decode(buf: &[u8]) -> Result<Self, ProtocolError> {
        let mut reader = ByteReader::new(buf);
        let x_norm = reader.read_u16()?;
        let y_norm = reader.read_u16()?;
        let visible = reader.read_bool("cursor_visible")?;
        let shape_hash = reader.read_u64()?;
        reader.ensure_empty()?;
        Ok(Self {
            x_norm,
            y_norm,
            visible,
            shape_hash,
        })
    }
}

/// Cursor shape bitmap transferred over the reliable control channel when its hash changes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    /// Deterministic 64-bit hash identifying this shape in the client LRU cache.
    pub shape_hash: u64,
    /// Format, dimensions, and hotspot metadata.
    pub descriptor: CursorShapeDescriptor,
    /// Raw pixel/mask bytes (bounded by [`MAX_CURSOR_BITMAP_BYTES`]).
    pub bitmap: Bytes,
}

impl CursorShape {
    pub(crate) fn encode_into(&self, dst: &mut BytesMut) -> Result<(), ProtocolError> {
        if self.bitmap.len() > MAX_CURSOR_BITMAP_BYTES {
            return Err(ProtocolError::PayloadTooLarge {
                size: self.bitmap.len(),
                max: MAX_CURSOR_BITMAP_BYTES,
            });
        }
        let bitmap_len =
            u32::try_from(self.bitmap.len()).map_err(|_| ProtocolError::PayloadTooLarge {
                size: self.bitmap.len(),
                max: MAX_CURSOR_BITMAP_BYTES,
            })?;
        dst.put_u64(self.shape_hash);
        dst.put_u8(self.descriptor.format.as_u8());
        dst.put_u16(self.descriptor.width);
        dst.put_u16(self.descriptor.height);
        dst.put_u16(self.descriptor.hotspot_x);
        dst.put_u16(self.descriptor.hotspot_y);
        dst.put_u32(bitmap_len);
        dst.put_slice(&self.bitmap);
        Ok(())
    }

    pub(crate) fn decode(reader: &mut ByteReader<'_>) -> Result<Self, ProtocolError> {
        let shape_hash = reader.read_u64()?;
        let format = CursorPixelFormat::try_from_u8(reader.read_u8()?)?;
        let width = reader.read_u16()?;
        let height = reader.read_u16()?;
        let hotspot_x = reader.read_u16()?;
        let hotspot_y = reader.read_u16()?;
        let bitmap = reader.read_bytes_prefixed_u32(MAX_CURSOR_BITMAP_BYTES)?;
        Ok(Self {
            shape_hash,
            descriptor: CursorShapeDescriptor {
                format,
                width,
                height,
                hotspot_x,
                hotspot_y,
            },
            bitmap,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_position_round_trip_matches_fixed_wire_length() {
        let pos = CursorPosition {
            x_norm: 32_768,
            y_norm: 16_384,
            visible: true,
            shape_hash: 0x1122_3344_5566_7788,
        };
        let mut buf = BytesMut::new();
        pos.encode_into(&mut buf);
        assert_eq!(buf.len(), CURSOR_POSITION_WIRE_LEN);
        assert_eq!(CursorPosition::decode(&buf).unwrap(), pos);
    }

    #[test]
    fn cursor_shape_hash_changes_when_bitmap_or_hotspot_differs() {
        let desc = CursorShapeDescriptor {
            format: CursorPixelFormat::Color32Bgra,
            width: 2,
            height: 2,
            hotspot_x: 0,
            hotspot_y: 0,
        };
        let h1 = compute_cursor_shape_hash(desc, &[1; 16]);
        let h2 = compute_cursor_shape_hash(desc, &[2; 16]);
        let mut moved = desc;
        moved.hotspot_x = 1;
        let h3 = compute_cursor_shape_hash(moved, &[1; 16]);
        assert_ne!(h1, h2);
        assert_ne!(h1, h3);
    }
}
