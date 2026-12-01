//! A simple shelf-packed RGBA glyph atlas.
//!
//! Glyph masks are stored as white pixels with the coverage in the alpha
//! channel. Color glyphs (emoji) keep their own colors and an opaque alpha.
//! Solid rectangles use a small white block at the top-left corner.

/// Side length of the atlas texture in pixels.
///
/// 4096² holds tens of thousands of typical 14px glyphs. The vtebench unicode
/// set alone has ~46.6k distinct symbols; the previous 2048² atlas filled up
/// after a fraction of that and cleared itself, which made such text
/// re-rasterize glyphs and stall.
pub const ATLAS_SIZE: u32 = 4096;
/// Padding between glyphs to avoid bleeding with linear sampling.
const PADDING: u32 = 1;
/// Size of the solid white block.
const WHITE_BLOCK: u32 = 4;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DirtyRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl DirtyRect {
    /// Smallest rectangle containing both regions. Empty rectangles are
    /// ignored, which lets callers merge an optional pending region.
    pub fn union(self, other: Self) -> Self {
        if self.width == 0 || self.height == 0 {
            return other;
        }
        if other.width == 0 || other.height == 0 {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        let x1 = (self.x + self.width).max(other.x + other.width);
        let y1 = (self.y + self.height).max(other.y + other.height);
        Self {
            x,
            y,
            width: x1 - x,
            height: y1 - y,
        }
    }

    fn add(&mut self, x: u32, y: u32, w: u32, h: u32) {
        *self = self.union(Self {
            x,
            y,
            width: w,
            height: h,
        });
    }
}

use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ATLAS_ID: AtomicU64 = AtomicU64::new(1);

pub struct Atlas {
    id: u64,
    pub size: u32,
    pub data: Vec<u8>,
    pub version: u64,
    resets: u64,
    cursor_x: u32,
    cursor_y: u32,
    row_height: u32,
    dirty: Option<DirtyRect>,
    white_uv: [f32; 2],
}

impl Default for Atlas {
    fn default() -> Self {
        Self::new()
    }
}

impl Atlas {
    pub fn new() -> Self {
        let mut atlas = Self {
            id: NEXT_ATLAS_ID.fetch_add(1, Ordering::Relaxed),
            size: ATLAS_SIZE,
            data: vec![0; (ATLAS_SIZE * ATLAS_SIZE * 4) as usize],
            version: 1,
            resets: 0,
            cursor_x: 0,
            cursor_y: 0,
            row_height: 0,
            dirty: None,
            white_uv: [0.0; 2],
        };
        let rect = atlas
            .insert_rgba(
                WHITE_BLOCK,
                WHITE_BLOCK,
                &vec![255u8; (WHITE_BLOCK * WHITE_BLOCK * 4) as usize],
            )
            .expect("white block must fit");
        atlas.white_uv = [
            rect[0] + (rect[2] - rect[0]) * 0.5,
            rect[1] + (rect[3] - rect[1]) * 0.5,
        ];
        // The first GPU upload copies the whole texture anyway; marking it
        // dirty here would make the first frame upload all 64 MB again.
        atlas
    }

    pub fn white_uv(&self) -> [f32; 2] {
        self.white_uv
    }

    pub fn id(&self) -> u64 {
        self.id
    }

    /// Number of times the atlas has been reset. Shaping uses this to detect
    /// that glyphs rasterized earlier in a run have stale UVs.
    pub fn reset_count(&self) -> u64 {
        self.resets
    }

    /// Reset the atlas. The caller is expected to clear its glyph cache.
    pub fn clear(&mut self) {
        self.data.fill(0);
        self.cursor_x = 0;
        self.cursor_y = 0;
        self.row_height = 0;
        self.resets += 1;
        self.version += 1;
        self.dirty = Some(DirtyRect {
            x: 0,
            y: 0,
            width: self.size,
            height: self.size,
        });
        if let Some(rect) = self.insert_rgba(
            WHITE_BLOCK,
            WHITE_BLOCK,
            &vec![255u8; (WHITE_BLOCK * WHITE_BLOCK * 4) as usize],
        ) {
            self.white_uv = [
                rect[0] + (rect[2] - rect[0]) * 0.5,
                rect[1] + (rect[3] - rect[1]) * 0.5,
            ];
        }
    }

    /// Insert an 8-bit alpha mask. Returns normalized `[u0, v0, u1, v1]`.
    pub fn insert_mask(&mut self, width: u32, height: u32, mask: &[u8]) -> Option<[f32; 4]> {
        if width == 0 || height == 0 || mask.len() < (width * height) as usize {
            return None;
        }
        let (x, y) = self.allocate(width, height)?;
        for row in 0..height {
            for col in 0..width {
                let a = mask[(row * width + col) as usize];
                let idx = (((y + row) * self.size + x + col) * 4) as usize;
                self.data[idx] = 255;
                self.data[idx + 1] = 255;
                self.data[idx + 2] = 255;
                self.data[idx + 3] = a;
            }
        }
        Some(self.finish_insert(x, y, width, height))
    }

    /// Insert straight RGBA pixels. Returns normalized `[u0, v0, u1, v1]`.
    pub fn insert_rgba(&mut self, width: u32, height: u32, rgba: &[u8]) -> Option<[f32; 4]> {
        if width == 0 || height == 0 || rgba.len() < (width * height * 4) as usize {
            return None;
        }
        let (x, y) = self.allocate(width, height)?;
        for row in 0..height {
            let src = (row * width * 4) as usize;
            let dst = (((y + row) * self.size + x) * 4) as usize;
            self.data[dst..dst + (width * 4) as usize]
                .copy_from_slice(&rgba[src..src + (width * 4) as usize]);
        }
        Some(self.finish_insert(x, y, width, height))
    }

    /// Overwrite an existing RGBA region with new pixels.
    ///
    /// Clients may reuse an image id for new data, and reusing the atlas
    /// region keeps a busy previewer from filling the atlas with dead copies.
    /// Returns false when the region does not match the new image.
    pub fn update_rgba(&mut self, uv: [f32; 4], width: u32, height: u32, rgba: &[u8]) -> bool {
        if width == 0 || height == 0 || rgba.len() < (width * height * 4) as usize {
            return false;
        }
        let size = self.size as f32;
        let x = (uv[0] * size).round() as u32;
        let y = (uv[1] * size).round() as u32;
        let region_w = ((uv[2] - uv[0]) * size).round() as u32;
        let region_h = ((uv[3] - uv[1]) * size).round() as u32;
        if region_w != width || region_h != height {
            return false;
        }
        if x + width > self.size || y + height > self.size {
            return false;
        }
        for row in 0..height {
            let src = (row * width * 4) as usize;
            let dst = (((y + row) * self.size + x) * 4) as usize;
            self.data[dst..dst + (width * 4) as usize]
                .copy_from_slice(&rgba[src..src + (width * 4) as usize]);
        }
        self.version += 1;
        match &mut self.dirty {
            Some(rect) => rect.add(x, y, width, height),
            None => {
                self.dirty = Some(DirtyRect {
                    x,
                    y,
                    width,
                    height,
                })
            }
        }
        true
    }

    fn finish_insert(&mut self, x: u32, y: u32, width: u32, height: u32) -> [f32; 4] {
        self.version += 1;
        match &mut self.dirty {
            Some(rect) => rect.add(x, y, width, height),
            None => {
                self.dirty = Some(DirtyRect {
                    x,
                    y,
                    width,
                    height,
                })
            }
        }
        let s = self.size as f32;
        [
            x as f32 / s,
            y as f32 / s,
            (x + width) as f32 / s,
            (y + height) as f32 / s,
        ]
    }

    fn allocate(&mut self, width: u32, height: u32) -> Option<(u32, u32)> {
        if width + PADDING * 2 > self.size || height + PADDING * 2 > self.size {
            return None;
        }
        if self.cursor_x + width + PADDING > self.size {
            self.cursor_x = 0;
            self.cursor_y += self.row_height + PADDING;
            self.row_height = 0;
        }
        if self.cursor_y + height + PADDING > self.size {
            return None;
        }
        let x = self.cursor_x;
        let y = self.cursor_y;
        self.cursor_x += width + PADDING;
        self.row_height = self.row_height.max(height);
        Some((x, y))
    }

    /// Take the accumulated dirty rectangle since the last call.
    pub fn take_dirty(&mut self) -> Option<DirtyRect> {
        self.dirty.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(atlas: &Atlas, x: u32, y: u32) -> [u8; 4] {
        let index = ((y * atlas.size + x) * 4) as usize;
        [
            atlas.data[index],
            atlas.data[index + 1],
            atlas.data[index + 2],
            atlas.data[index + 3],
        ]
    }

    #[test]
    fn sets_up_a_white_block_and_a_dirty_region() {
        let mut atlas = Atlas::new();
        let [u, v] = atlas.white_uv();
        let x = (u * atlas.size as f32) as u32;
        let y = (v * atlas.size as f32) as u32;
        assert_eq!(pixel(&atlas, x, y), [255, 255, 255, 255]);

        // Only the white block is new; the renderer uploads the whole
        // texture on its first pass anyway, so the atlas must not claim the
        // entire 64 MB as dirty.
        let dirty = atlas.take_dirty().expect("initial dirty region");
        assert_eq!(
            (dirty.x, dirty.y, dirty.width, dirty.height),
            (0, 0, WHITE_BLOCK, WHITE_BLOCK)
        );
        assert!(atlas.take_dirty().is_none());
    }

    #[test]
    fn merges_dirty_rectangles() {
        let empty = DirtyRect::default();
        let a = DirtyRect {
            x: 4,
            y: 8,
            width: 2,
            height: 3,
        };
        let b = DirtyRect {
            x: 1,
            y: 9,
            width: 2,
            height: 2,
        };
        assert_eq!(empty.union(a), a);
        assert_eq!(a.union(empty), a);
        assert_eq!(
            a.union(b),
            DirtyRect {
                x: 1,
                y: 8,
                width: 5,
                height: 3,
            }
        );
    }

    #[test]
    fn writes_masks_with_white_rgb_and_mask_alpha() {
        let mut atlas = Atlas::new();
        atlas.take_dirty();
        let version = atlas.version;
        let mask = [10u8, 20, 30, 40];
        let uv = atlas.insert_mask(2, 2, &mask).expect("mask fits");
        assert_eq!(atlas.version, version + 1);

        let x = (uv[0] * atlas.size as f32) as u32;
        let y = (uv[1] * atlas.size as f32) as u32;
        assert_eq!(pixel(&atlas, x, y), [255, 255, 255, 10]);
        assert_eq!(pixel(&atlas, x + 1, y), [255, 255, 255, 20]);
        assert_eq!(pixel(&atlas, x, y + 1), [255, 255, 255, 30]);
        assert_eq!(pixel(&atlas, x + 1, y + 1), [255, 255, 255, 40]);

        let dirty = atlas.take_dirty().expect("dirty after insert");
        assert_eq!((dirty.x, dirty.y, dirty.width, dirty.height), (x, y, 2, 2));
    }

    #[test]
    fn rejects_invalid_or_oversized_masks() {
        let mut atlas = Atlas::new();
        assert!(atlas.insert_mask(0, 1, &[]).is_none());
        assert!(atlas.insert_mask(2, 2, &[0; 3]).is_none());
        assert!(
            atlas
                .insert_mask(ATLAS_SIZE, 1, &vec![0; ATLAS_SIZE as usize])
                .is_none()
        );
        assert!(atlas.insert_rgba(1, 1, &[0; 2]).is_none());
    }

    #[test]
    fn clear_resets_the_atlas_and_bumps_the_version() {
        let mut atlas = Atlas::new();
        let uv = atlas.insert_mask(1, 1, &[255]).unwrap();
        let x = (uv[0] * atlas.size as f32) as u32;
        let y = (uv[1] * atlas.size as f32) as u32;
        assert_eq!(pixel(&atlas, x, y)[3], 255);
        let version = atlas.version;

        atlas.clear();
        assert!(atlas.version > version);
        assert_eq!(atlas.reset_count(), 1);
        assert_eq!(pixel(&atlas, x, y), [0, 0, 0, 0]);
        assert!(atlas.take_dirty().is_some());
        let [u, v] = atlas.white_uv();
        let wx = (u * atlas.size as f32) as u32;
        let wy = (v * atlas.size as f32) as u32;
        assert_eq!(pixel(&atlas, wx, wy), [255, 255, 255, 255]);
    }

    #[test]
    fn holds_a_unicode_benchmark_sized_glyph_set_without_resetting() {
        // Regression test for the unicode benchmark: ~46.6k distinct symbols
        // used to overflow the 2048² atlas and clear it in the middle of a
        // frame. Typical 14px glyphs are about 8x16 pixels.
        let mask = [200u8; 8 * 16];
        let mut atlas = Atlas::new();
        let mut uvs = std::collections::HashSet::new();
        for _ in 0..46_607 {
            let uv = atlas.insert_mask(8, 16, &mask).expect("glyph fits");
            assert!(uv.iter().all(|value| (0.0..=1.0).contains(value)));
            assert!(uvs.insert(uv.map(f32::to_bits)));
        }
        assert_eq!(atlas.reset_count(), 0);
        assert_eq!(uvs.len(), 46_607);
    }

    #[test]
    fn a_full_atlas_reports_failure_instead_of_clearing_itself() {
        let mask = vec![255u8; 1024 * 1024];
        let mut atlas = Atlas::new();
        let mut inserted = 0;
        while atlas.insert_mask(1024, 1024, &mask).is_some() {
            inserted += 1;
            assert!(inserted < 16, "shelf allocator should reject once full");
        }
        assert!(inserted > 0);
        assert_eq!(atlas.reset_count(), 0, "insert must not reset the atlas");

        atlas.clear();
        assert_eq!(atlas.reset_count(), 1);
        assert!(atlas.insert_mask(1024, 1024, &mask).is_some());
    }
}
