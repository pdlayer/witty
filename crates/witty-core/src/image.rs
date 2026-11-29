//! Images for Sixel and the Kitty graphics protocol.
//!
//! Pixel data lives here; placements say where on the grid an image goes.
//! The renderer turns each visible placement into a textured quad.

use std::collections::{HashMap, VecDeque};

/// Largest image accepted in either direction, in pixels.
///
/// Images are drawn from the glyph atlas, which keeps a solid white block in
/// its top-left corner and a one pixel border around each entry. On a
/// 4096x4096 atlas that leaves a 4090x4090 area for an image, which must fit
/// even when it is the first thing inserted after a reset.
pub const MAX_IMAGE_SIDE: u32 = 4090;
/// Pixels the store may keep before the oldest images are dropped.
const MAX_STORED_PIXELS: usize = 32 * 1024 * 1024;
/// Images kept even if they are tiny. The pixel cap does not account for the
/// per-image bookkeeping, which is larger than a 1x1 image's pixels.
const MAX_IMAGES: usize = 4096;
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
    /// screen. Signed because an image taller than one row can start above
    /// the oldest scrollback row while its bottom is still in history.
    pub row: i64,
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
        let top = first_row as i64;
        let bottom = (first_row + rows) as i64;
        self.screen == screen
            && self.col < cols
            && self.row < bottom
            && self.row + self.rows.max(1) as i64 > top
    }
}

#[derive(Default)]
pub struct Graphics {
    images: HashMap<u64, RgbaImage>,
    /// Insertion order, oldest first, for eviction.
    order: VecDeque<u64>,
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
        self.images.insert(id, image);
        self.order.push_back(id);
        while self.images.len() > MAX_IMAGES {
            self.evict_oldest();
        }
        while self.pixels > MAX_STORED_PIXELS && self.images.len() > 1 {
            self.evict_oldest();
        }
    }

    pub fn remove_image(&mut self, id: u64) {
        if self.drop_image(id) {
            if let Some(index) = self.order.iter().position(|&other| other == id) {
                self.order.remove(index);
            }
        } else {
            // The data may already be gone while a placement still refers to
            // it; never leave such an orphan behind.
            self.retain_placements(|placement| placement.image != id);
        }
    }

    fn evict_oldest(&mut self) {
        while let Some(id) = self.order.pop_front() {
            if self.drop_image(id) {
                break;
            }
        }
    }

    /// Drop the data, number mappings and placements of one image, leaving
    /// `order` to the caller. Returns false when the id is unknown.
    fn drop_image(&mut self, id: u64) -> bool {
        let Some(image) = self.images.remove(&id) else {
            return false;
        };
        self.pixels = self
            .pixels
            .saturating_sub(image.width as usize * image.height as usize);
        self.numbers.retain(|_, &mut mapped| mapped != id);
        self.retain_placements(|placement| placement.image != id);
        true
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
            // Skip ids this image already uses, so an assigned id can never
            // replace a placement the client named itself.
            loop {
                self.next_placement = self.next_placement.wrapping_add(1).max(1);
                let taken = self.placements.iter().any(|other| {
                    other.image == placement.image && other.placement == self.next_placement
                });
                if !taken {
                    break;
                }
            }
            placement.placement = self.next_placement;
        } else if let Some(index) = self.placements.iter().position(|other| {
            other.image == placement.image && other.placement == placement.placement
        }) {
            // The protocol makes the second placement of the same
            // (image, placement) pair replace the first.
            let old = std::mem::replace(&mut self.placements[index], placement);
            match (old.attached, self.placements[index].attached) {
                (true, false) => self.attached -= 1,
                (false, true) => self.attached += 1,
                _ => {}
            }
            return self.placements[index].placement;
        }
        let id = placement.placement;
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
        id
    }

    /// Drop the placements that are no longer on the screen.
    pub fn retain_placements(&mut self, keep: impl FnMut(&Placement) -> bool) {
        self.placements.retain(keep);
        self.attached = self.placements.iter().filter(|p| p.attached).count();
    }

    /// How many placements are tied to their cells (Sixel).
    pub fn attached_placements(&self) -> usize {
        self.attached
    }

    /// Remove the Kitty placements on one screen that `remove` matches.
    /// Sixel placements belong to the cells they cover, so the graphics
    /// protocol cannot delete them. Returns the affected image ids.
    pub fn delete_placements(
        &mut self,
        screen: Screen,
        remove: impl Fn(&Placement) -> bool,
    ) -> Vec<u64> {
        let mut images = Vec::new();
        self.retain_placements(|placement| {
            if placement.screen == screen && !placement.attached && remove(placement) {
                images.push(placement.image);
                false
            } else {
                true
            }
        });
        images
    }

    /// Whether any placement still refers to the image.
    pub fn has_placement(&self, image: u64) -> bool {
        self.placements.iter().any(|p| p.image == image)
    }

    /// The oldest scrollback row was dropped: images anchored to it move up.
    /// Drop the placements on screen, leaving the ones in the scrollback.
    /// `first_row` is the top row of the screen in absolute rows.
    pub fn clear_visible(&mut self, screen: Screen, first_row: usize, rows: usize) {
        let top = first_row as i64;
        let bottom = (first_row + rows) as i64;
        self.retain_placements(|p| {
            p.screen != screen || p.row + p.rows.max(1) as i64 <= top || p.row >= bottom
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
            let top = p.row - base as i64;
            let bottom = p.row + p.rows.max(1) as i64 - base as i64;
            if bottom <= 0 {
                return true;
            }
            let left = p.col;
            let right = left + p.cols.max(1);
            !runs.iter().any(|&(y, start, end)| {
                let y = y as i64;
                y >= top && y < bottom && start < right && end > left
            })
        });
    }

    /// Drop every placement of one screen, including its scrollback rows.
    pub fn clear_screen(&mut self, screen: Screen) {
        self.retain_placements(|p| p.screen != screen);
    }

    pub fn trim_history(&mut self) {
        // The image leaves the scrollback only when its last row does. A tall
        // image can still be visible with its top row at or above zero.
        self.retain_placements(|p| p.screen != Screen::Main || p.row + p.rows.max(1) as i64 > 1);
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
        self.upload = None;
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

    fn placed(image: u64, placement: u64, row: i64, rows: usize) -> Placement {
        Placement {
            image,
            placement,
            screen: Screen::Main,
            row,
            col: 0,
            cols: 1,
            rows,
            x_offset: 0,
            y_offset: 0,
            z: 0,
            source: [0, 0, 2, 2],
            exact: false,
            attached: false,
        }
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

    #[test]
    fn add_placement_returns_the_id_it_stored() {
        let mut graphics = Graphics::default();
        graphics.insert_image(1, image(2, 2));
        assert_eq!(graphics.add_placement(placed(1, 5, 0, 1)), 5);
    }

    #[test]
    fn placing_the_same_id_twice_replaces_it() {
        let mut graphics = Graphics::default();
        graphics.insert_image(1, image(2, 2));
        graphics.add_placement(placed(1, 5, 0, 1));
        graphics.add_placement(placed(1, 5, 3, 2));
        assert_eq!(graphics.placement_count(), 1);
        assert_eq!(graphics.placements[0].row, 3);
    }

    #[test]
    fn dropping_history_keeps_a_tall_image_until_its_bottom_leaves() {
        let mut graphics = Graphics::default();
        graphics.insert_image(1, image(2, 2));
        graphics.add_placement(placed(1, 1, 0, 2));
        graphics.trim_history();
        assert_eq!(graphics.placements[0].row, -1);
        graphics.trim_history();
        assert_eq!(graphics.placement_count(), 0);
    }

    #[test]
    fn the_image_count_is_capped_even_for_tiny_images() {
        let mut graphics = Graphics::default();
        for id in 1..=MAX_IMAGES as u64 + 10 {
            graphics.insert_image(id, image(1, 1));
        }
        assert_eq!(graphics.image_count(), MAX_IMAGES);
        assert!(graphics.image(1).is_none());
        assert!(graphics.image(MAX_IMAGES as u64 + 10).is_some());
    }

    #[test]
    fn removing_an_image_prunes_its_number() {
        let mut graphics = Graphics::default();
        graphics.insert_image(1, image(2, 2));
        graphics.set_number(7, 1);
        graphics.remove_image(1);
        assert_eq!(graphics.number_id(7), None);
    }
}
