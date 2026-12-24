//! Pure-Rust aspect-preserving letterbox viewport math and bounded cursor shape cache.

use std::collections::VecDeque;

use protocol::CursorShape;

/// Floating-point viewport rectangle matching D3D11 rasterizer coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ViewportF32 {
    /// Top-left X offset in pixels.
    pub x: f32,
    /// Top-left Y offset in pixels.
    pub y: f32,
    /// Viewport width in pixels.
    pub width: f32,
    /// Viewport height in pixels.
    pub height: f32,
}

/// Computes a centered, aspect-preserving letterbox/pillarbox viewport inside `(surface_w, surface_h)`.
#[must_use]
pub fn compute_letterbox_viewport(
    surface_w: u32,
    surface_h: u32,
    frame_w: u32,
    frame_h: u32,
) -> ViewportF32 {
    if surface_w == 0 || surface_h == 0 || frame_w == 0 || frame_h == 0 {
        return ViewportF32 {
            x: 0.0,
            y: 0.0,
            width: surface_w as f32,
            height: surface_h as f32,
        };
    }
    let sw = surface_w as f32;
    let sh = surface_h as f32;
    let fw = frame_w as f32;
    let fh = frame_h as f32;
    let scale = (sw / fw).min(sh / fh);
    let width = fw * scale;
    let height = fh * scale;
    ViewportF32 {
        x: (sw - width) * 0.5,
        y: (sh - height) * 0.5,
        width,
        height,
    }
}

/// Maximum number of cursor shapes retained in [`CursorShapeCache`].
pub const MAX_CURSOR_CACHE_ENTRIES: usize = 64;

/// Bounded LRU cache of remote cursor shapes keyed by `shape_hash`.
#[derive(Debug)]
pub struct CursorShapeCache {
    capacity: usize,
    entries: VecDeque<(u64, CursorShape)>,
}

impl Default for CursorShapeCache {
    fn default() -> Self {
        Self::new(MAX_CURSOR_CACHE_ENTRIES)
    }
}

impl CursorShapeCache {
    /// Creates a cache retaining at most `capacity` shapes (clamped to at least 1).
    #[must_use]
    pub fn new(capacity: usize) -> Self {
        let cap = capacity.max(1);
        Self {
            capacity: cap,
            entries: VecDeque::with_capacity(cap),
        }
    }

    /// Inserts or refreshes a cursor shape, evicting the least recently used entry when full.
    pub fn insert(&mut self, shape: CursorShape) {
        if let Some(pos) = self
            .entries
            .iter()
            .position(|(h, _)| *h == shape.shape_hash)
        {
            self.entries.remove(pos);
        } else if self.entries.len() == self.capacity {
            let _ = self.entries.pop_front();
        }
        self.entries.push_back((shape.shape_hash, shape));
    }

    /// Looks up a cached cursor shape and promotes it to most-recently-used.
    #[must_use]
    pub fn get(&mut self, shape_hash: u64) -> Option<&CursorShape> {
        let pos = self.entries.iter().position(|(h, _)| *h == shape_hash)?;
        let entry = self.entries.remove(pos)?;
        self.entries.push_back(entry);
        self.entries.back().map(|(_, s)| s)
    }

    /// Returns the number of cached shapes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when no cursor shapes are cached.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;
    use protocol::{CursorPixelFormat, CursorShapeDescriptor};

    use super::*;

    fn dummy_shape(hash: u64) -> CursorShape {
        CursorShape {
            shape_hash: hash,
            descriptor: CursorShapeDescriptor {
                format: CursorPixelFormat::Color32Bgra,
                width: 1,
                height: 1,
                hotspot_x: 0,
                hotspot_y: 0,
            },
            bitmap: Bytes::from_static(&[0, 0, 0, 255]),
        }
    }

    #[test]
    fn letterbox_viewport_preserves_aspect_ratio() {
        // 16:9 frame inside square 1000x1000 surface => letterbox top/bottom.
        let vp = compute_letterbox_viewport(1000, 1000, 1920, 1080);
        assert!((vp.width - 1000.0).abs() < 0.01);
        assert!((vp.height - 562.5).abs() < 0.01);
        assert!((vp.x - 0.0).abs() < 0.01);
        assert!((vp.y - 218.75).abs() < 0.01);

        // 4:3 frame inside 1920x1080 => pillarbox left/right.
        let pillar = compute_letterbox_viewport(1920, 1080, 1024, 768);
        assert!((pillar.height - 1080.0).abs() < 0.01);
        assert!((pillar.width - 1440.0).abs() < 0.01);
        assert!((pillar.x - 240.0).abs() < 0.01);
    }

    #[test]
    fn cursor_shape_cache_evicts_least_recently_used_entry() {
        let mut cache = CursorShapeCache::new(2);
        cache.insert(dummy_shape(1));
        cache.insert(dummy_shape(2));
        assert!(cache.get(1).is_some()); // 1 becomes MRU, 2 is LRU
        cache.insert(dummy_shape(3));
        assert_eq!(cache.len(), 2);
        assert!(cache.get(2).is_none());
        assert!(cache.get(1).is_some());
        assert!(cache.get(3).is_some());
    }
}
