//! Images for Sixel and the Kitty graphics protocol.
//!
//! Pixel data lives here; placements say where on the grid an image goes.
//! The renderer turns each visible placement into a textured quad.

use std::collections::HashMap;

/// Largest image accepted in either direction, in pixels.
///
/// Images are drawn from the glyph atlas, so this leaves room for its one
/// pixel border on a 4096x4096 atlas.
pub const MAX_IMAGE_SIDE: u32 = 4094;
/// Pixels the store may keep before the oldest images are dropped.
const MAX_STORED_PIXELS: usize = 32 * 1024 * 1024;
/// Placements kept even if a client never deletes them.
const MAX_PLACEMENTS: usize = 4096;

#[derive(Clone, Debug)]
pub struct RgbaImage {
    pub width: u32,
    pub height: u32,
    /// Straight (non-premultiplied) RGBA pixels, row-major.
    pub pixels: Vec<u8>,
    /// Bumped whenever a client replaces the pixels of an image id. Renderers
    /// cache the atlas region by id, so they need to see the change.
    pub version: u64,
}

impl RgbaImage {
    pub fn new(width: u32, height: u32, pixels: Vec<u8>) -> Option<Self> {
        if width == 0 || height == 0 || width > MAX_IMAGE_SIDE || height > MAX_IMAGE_SIDE {
            return None;
        }
        if pixels.len() < width as usize * height as usize * 4 {
            return None;
        }
        Some(Self {
            width,
            height,
            pixels,
            version: 0,
        })
    }
}

/// The screen an image is anchored to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Main,
    Alt,
}

/// An image placed on the grid.
#[derive(Clone, Debug)]
pub struct Placement {
    pub image: u64,
    /// The client's placement id, or one the terminal assigned.
    pub placement: u64,
    pub screen: Screen,
    /// Absolute history row on the main screen, screen row on the alternate
    /// screen.
    pub row: usize,
    pub col: usize,
    /// Size in cells; zero means the image's own pixel size.
    pub cols: usize,
    pub rows: usize,
    /// Offset in pixels inside the first cell.
    pub x_offset: u32,
    pub y_offset: u32,
    pub z: i32,
    /// Crop rectangle in source pixels: `[x, y, width, height]`.
    pub source: [u32; 4],
    /// Draw at the image's own pixel size instead of fitting the cell box.
    pub exact: bool,
    /// Whether the image lives in the cells it covers, so writing or erasing
    /// those cells removes it (Sixel), or the client owns its lifetime
    /// (the Kitty protocol).
    pub attached: bool,
}

impl Placement {
    /// Whether the placement can appear on the screen at all.
    pub fn is_visible(&self, screen: Screen, first_row: usize, rows: usize, cols: usize) -> bool {
        self.screen == screen
            && self.col < cols
            && self.row < first_row + rows
            && self.row + self.rows.max(1) > first_row
    }
}

#[derive(Default)]
pub struct Graphics {
    images: HashMap<u64, RgbaImage>,
    /// Insertion order, oldest first, for eviction.
    order: Vec<u64>,
    pixels: usize,
    next_id: u64,
    next_placement: u64,
    next_version: u64,
    /// Kitty image numbers, which are not unique, mapped to the newest image.
    numbers: HashMap<u64, u64>,
    pub placements: Vec<Placement>,
    /// Placements that live in the cells they cover, so the terminal only has
    /// to track written cells while this is non-zero.
    attached: usize,
    pub(crate) upload: Option<Upload>,
}

impl Graphics {
    pub fn set_number(&mut self, number: u64, id: u64) {
        self.numbers.insert(number, id);
    }

    pub fn number_id(&self, number: u64) -> Option<u64> {
        self.numbers.get(&number).copied()
    }

    pub fn image(&self, id: u64) -> Option<&RgbaImage> {
        self.images.get(&id)
    }

    pub fn insert_image(&mut self, id: u64, mut image: RgbaImage) {
        self.remove_image(id);
        self.next_version = self.next_version.wrapping_add(1).max(1);
        image.version = self.next_version;
        self.pixels += image.width as usize * image.height as usize;
        self.order.push(id);
        self.images.insert(id, image);
        while self.pixels > MAX_STORED_PIXELS && self.order.len() > 1 {
            let oldest = self.order.remove(0);
            self.remove_image(oldest);
        }
    }

    pub fn remove_image(&mut self, id: u64) {
        if let Some(image) = self.images.remove(&id) {
            self.pixels = self
                .pixels
                .saturating_sub(image.width as usize * image.height as usize);
            self.order.retain(|&other| other != id);
        }
        self.retain_placements(|placement| placement.image != id);
    }

    /// An id for a client that did not pick one.
    pub fn new_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        while self.images.contains_key(&self.next_id) {
            self.next_id = self.next_id.wrapping_add(1).max(1);
        }
        self.next_id
    }

    pub fn add_placement(&mut self, mut placement: Placement) -> u64 {
        if placement.placement == 0 {
            self.next_placement = self.next_placement.wrapping_add(1).max(1);
            placement.placement = self.next_placement;
        }
        if placement.attached {
            self.attached += 1;
        }
        self.placements.push(placement);
        // A program that never deletes its images must not grow the list
        // without bound.
        if self.placements.len() > MAX_PLACEMENTS {
            let removed = self.placements.remove(0);
            if removed.attached {
                self.attached -= 1;
            }
        }
        self.next_placement
    }

    /// Drop the placements that are no longer on the screen.
    pub fn retain_placements(&mut self, keep: impl Fn(&Placement) -> bool) {
        self.placements.retain(keep);
        self.attached = self.placements.iter().filter(|p| p.attached).count();
    }

    /// How many placements are tied to their cells (Sixel).
    pub fn attached_placements(&self) -> usize {
        self.attached
    }

    /// The oldest scrollback row was dropped: images anchored to it move up.
    /// Drop the placements on screen, leaving the ones in the scrollback.
    /// `first_row` is the top row of the screen in absolute rows.
    pub fn clear_visible(&mut self, screen: Screen, first_row: usize, rows: usize) {
        let last = first_row + rows;
        self.retain_placements(|p| {
            p.screen != screen || p.row + p.rows.max(1) <= first_row || p.row >= last
        });
    }

    /// Drop the placements whose cells were overwritten by text.
    ///
    /// `runs` are `(row, start, end)` screen rows of the grid `screen`
    /// belongs to, so `base` is the absolute row of its first line. Only
    /// cell-attached images (Sixel) go away; Kitty images are deleted by the
    /// client and may sit on top of text.
    pub fn clear_written(&mut self, screen: Screen, base: usize, runs: &[(usize, usize, usize)]) {
        if self.placements.is_empty() || runs.is_empty() {
            return;
        }
        self.retain_placements(|p| {
            if p.screen != screen || !p.attached {
                return true;
            }
            // Rows above the first visible line are in the scrollback.
            let top = p.row.saturating_sub(base);
            let bottom = (p.row + p.rows.max(1)).saturating_sub(base);
            if bottom == 0 {
                return true;
            }
            let left = p.col;
            let right = left + p.cols.max(1);
            !runs
                .iter()
                .any(|&(y, start, end)| y >= top && y < bottom && start < right && end > left)
        });
    }

    /// Drop every placement of one screen, including its scrollback rows.
    pub fn clear_screen(&mut self, screen: Screen) {
        self.retain_placements(|p| p.screen != screen);
    }

    pub fn trim_history(&mut self) {
        self.retain_placements(|p| p.screen != Screen::Main || p.row > 0);
        for placement in &mut self.placements {
            if placement.screen == Screen::Main {
                placement.row -= 1;
            }
        }
    }

    pub fn clear(&mut self) {
        self.images.clear();
        self.order.clear();
        self.numbers.clear();
        self.pixels = 0;
        self.placements.clear();
        self.attached = 0;
    }

    pub fn image_count(&self) -> usize {
        self.images.len()
    }

    pub fn placement_count(&self) -> usize {
        self.placements.len()
    }
}

/// A kitty graphics upload that arrives in several APC chunks.
#[derive(Default)]
pub(crate) struct Upload {
    /// Control keys of the first chunk.
    pub control: String,
    /// Base64 payload seen so far.
    pub data: String,
    /// Whether the first chunk has been seen.
    pub started: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(width: u32, height: u32) -> RgbaImage {
        RgbaImage::new(width, height, vec![255; (width * height * 4) as usize]).unwrap()
    }

    #[test]
    fn rejects_oversized_and_short_images() {
        assert!(RgbaImage::new(0, 4, vec![]).is_none());
        assert!(RgbaImage::new(4, 4, vec![0; 63]).is_none());
        assert!(RgbaImage::new(MAX_IMAGE_SIDE + 1, 1, vec![0; 4 * 4097]).is_none());
    }

    #[test]
    fn replacing_an_image_does_not_double_count_it() {
        let mut graphics = Graphics::default();
        graphics.insert_image(1, image(10, 10));
        graphics.insert_image(1, image(10, 10));
        assert_eq!(graphics.image_count(), 1);
        assert_eq!(graphics.pixels, 100);
    }

    #[test]
    fn removing_an_image_drops_its_placements() {
        let mut graphics = Graphics::default();
        graphics.insert_image(7, image(2, 2));
        graphics.add_placement(Placement {
            image: 7,
            placement: 1,
            screen: Screen::Main,
            row: 0,
            col: 0,
            cols: 1,
            rows: 1,
            x_offset: 0,
            y_offset: 0,
            z: 0,
            source: [0, 0, 2, 2],
            exact: false,
            attached: false,
        });
        assert_eq!(graphics.placement_count(), 1);
        graphics.remove_image(7);
        assert_eq!(graphics.placement_count(), 0);
    }

    #[test]
    fn evicts_the_oldest_image_when_the_store_is_full() {
        let mut graphics = Graphics::default();
        let side = MAX_IMAGE_SIDE;
        // Three full-size images overflow the cap; two just fit.
        graphics.insert_image(1, image(side, side));
        graphics.insert_image(2, image(side, side));
        graphics.insert_image(3, image(side, side));
        assert_eq!(graphics.image_count(), 2);
        assert!(graphics.image(1).is_none());
        assert!(graphics.image(3).is_some());
    }

    #[test]
    fn dropping_history_moves_main_screen_images_up() {
        let mut graphics = Graphics::default();
        graphics.insert_image(1, image(2, 2));
        graphics.add_placement(Placement {
            image: 1,
            placement: 1,
            screen: Screen::Main,
            row: 3,
            col: 0,
            cols: 1,
            rows: 1,
            x_offset: 0,
            y_offset: 0,
            z: 0,
            source: [0, 0, 2, 2],
            exact: false,
            attached: false,
        });
        graphics.trim_history();
        assert_eq!(graphics.placements[0].row, 2);
    }
}
