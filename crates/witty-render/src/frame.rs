//! Turns terminal state into a flat list of textured quads.
//!
//! The output is renderer-agnostic: the Vulkan backend expands quads into
//! triangles, while the software backend blends them directly into a pixel
//! buffer.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use witty_core::color::{Color, Palette};
use witty_core::grid::{Cell, UnderlineStyle};
use witty_core::image::Screen;
use witty_core::term::{CursorStyle, TerminalState};
use witty_font::{CellMetrics, FontSet, RunCell, TextStyle};

/// Search-match background.
pub const HIGHLIGHT_BG: [u8; 3] = [0x5a, 0x4a, 0x00];

/// How long a typed glyph takes to settle into its cell.
pub const SETTLE_DURATION: Duration = Duration::from_millis(110);
/// How far below its final position a settling glyph starts, in pixels.
const SETTLE_RISE: f32 = 1.0;
/// How transparent a settling glyph is when it first appears.
const SETTLE_FADE: f32 = 0.55;

/// How long an erased cell's dust particles drift before vanishing.
pub const DUST_DURATION: Duration = Duration::from_millis(600);
const DUST_PARTICLES_PER_CELL: u32 = 24;

/// How long the soft bloom lasts after copying a selection.
pub const COPY_FLASH_DURATION: Duration = Duration::from_millis(320);

/// The cursor trail: a quad that starts as the cursor's old rectangle and
/// eases into the cursor's new one.
///
/// Corners are in cell units, in the same order kitty uses:
/// top-right, bottom-right, bottom-left, top-left.
#[derive(Clone, Copy, Debug)]
pub struct CursorTrail {
    pub corners: [[f32; 2]; 4],
}

/// A cursor trail in pixels, drawn on top of the cells.
#[derive(Clone, Copy, Debug)]
pub struct TrailQuad {
    pub corners: [[f32; 2]; 4],
    /// Atlas coordinates of the solid white texel.
    pub uv: [f32; 2],
    pub color: [f32; 4],
}

/// A glyph the user just typed that is settling into place.
#[derive(Clone, Copy, Debug)]
pub struct Settling {
    /// Row in the visible grid.
    pub row: usize,
    /// Column in the visible grid.
    pub col: usize,
    /// The character that was typed. The cell must still hold it, otherwise
    /// the animation would land on unrelated output.
    pub ch: char,
    pub start: Instant,
}

/// An erased cell dissolving into drifting dust particles.
#[derive(Clone, Copy, Debug)]
pub struct DustCell {
    /// Row in the visible grid.
    pub row: usize,
    /// Column in the visible grid.
    pub col: usize,
    /// Resolved foreground RGB of the erased glyph.
    pub color: [u8; 3],
    pub start: Instant,
    /// Stagger before this cell starts dissolving (used for bulk erases).
    pub delay: Duration,
    /// Deterministic seed for particle positions and velocities.
    pub seed: u32,
}

impl DustCell {
    pub fn total_duration(&self) -> Duration {
        self.delay + DUST_DURATION
    }
}

/// Downward offset in pixels and opacity for a glyph that is settling.
fn settle_style(progress: f32) -> (f32, f32) {
    let remaining = (1.0 - progress.clamp(0.0, 1.0)).powi(2);
    (SETTLE_RISE * remaining, 1.0 - SETTLE_FADE * remaining)
}

#[derive(Clone, Copy, Debug)]
pub struct Quad {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// Atlas coordinates `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    /// Straight (non-premultiplied) RGBA in sRGB.
    pub color: [f32; 4],
}

#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub clear: [f32; 4],
    pub quads: Vec<Quad>,
    /// Drawn after every quad, so the trail sweeps over the text.
    pub trail: Option<TrailQuad>,
}

/// Selection in absolute history coordinates. Both ends are inclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub start: (usize, usize),
    pub end: (usize, usize),
}

impl Selection {
    pub fn normalized(mut self) -> Self {
        if self.end < self.start {
            std::mem::swap(&mut self.start, &mut self.end);
        }
        self
    }

    pub fn contains(&self, row: usize, col: usize) -> bool {
        let sel = self.normalized();
        if row < sel.start.0 || row > sel.end.0 {
            return false;
        }
        if sel.start.0 == sel.end.0 {
            return col >= sel.start.1 && col <= sel.end.1;
        }
        if row == sel.start.0 {
            col >= sel.start.1
        } else if row == sel.end.0 {
            col <= sel.end.1
        } else {
            true
        }
    }
}

/// A soft bloom over a selection that was just copied.
#[derive(Clone, Copy, Debug)]
pub struct CopyFlash {
    pub selection: Selection,
    pub start: Instant,
}

/// A search result to highlight. `end` is exclusive.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Highlight {
    pub row: usize,
    pub start: usize,
    pub end: usize,
}

pub struct SearchBar<'a> {
    /// Already formatted text, e.g. `/needle    3/17`.
    pub text: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitlebarButton {
    Minimize,
    Maximize,
    Close,
}

pub struct Titlebar<'a> {
    pub title: &'a str,
    /// Height in physical pixels.
    pub height: f32,
    /// Width of each control button in physical pixels.
    pub button_width: f32,
    pub focused: bool,
    pub hovered: Option<TitlebarButton>,
}

pub struct FrameOptions<'a> {
    pub padding: [f32; 2],
    /// Cursor should be drawn (window focused and blink phase is on).
    pub cursor_visible: bool,
    pub selection: Option<Selection>,
    pub highlights: &'a [Highlight],
    pub preedit: Option<&'a str>,
    pub search: Option<SearchBar<'a>>,
    pub titlebar: Option<Titlebar<'a>>,
    pub settling: &'a [Settling],
    /// Erased cells dissolving into drifting dust particles.
    pub dust: &'a [DustCell],
    /// Soft bloom over a just-copied selection.
    pub copy_flash: Option<CopyFlash>,
    /// The cursor trail, drawn over the cells while it catches up.
    pub cursor_trail: Option<CursorTrail>,
    /// OSC 8 link under the pointer while it is highlighted, or 0.
    pub hover_link: u32,
    /// Whether cells with the blink attribute are visible this phase.
    pub blink_on: bool,
    /// Visual subpixel vertical offset for smooth scrolling.
    pub scroll_offset_px: f32,
}

impl Default for FrameOptions<'_> {
    fn default() -> Self {
        Self {
            padding: [0.0; 2],
            cursor_visible: true,
            selection: None,
            highlights: &[],
            preedit: None,
            search: None,
            titlebar: None,
            settling: &[],
            dust: &[],
            copy_flash: None,
            cursor_trail: None,
            hover_link: 0,
            blink_on: true,
            scroll_offset_px: 0.0,
        }
    }
}

#[derive(Default)]
pub struct FrameBuilder {
    // Reused between rows and frames to avoid per-row allocations.
    scratch_run: Vec<RunCell>,
    scratch_columns: Vec<usize>,
    row_scratch: Vec<Cell>,
    /// Atlas coordinates of each image, keyed by image id, with the atlas
    /// id, reset count and image version they belong to.
    image_uvs: HashMap<u64, ImageTexture>,
    /// Cached atlas UVs for the Minimize, Maximize, Close icons, paired with
    /// the atlas id and reset count they belong to.
    titlebar_icons: Option<(u64, u64, [[f32; 4]; 3])>,
}

#[derive(Clone, Copy)]
struct ImageTexture {
    atlas_id: u64,
    resets: u64,
    version: u64,
    uv: [f32; 4],
    width: u32,
    height: u32,
}

impl FrameBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn build(
        &mut self,
        fonts: &mut FontSet,
        term: &TerminalState,
        width: u32,
        height: u32,
        opts: &FrameOptions<'_>,
    ) -> Frame {
        // Rasterizing a glyph can overflow the atlas, which invalidates the
        // UVs of every quad emitted earlier in this frame. Retry once against
        // the freshly cleared atlas. If the frame still does not fit, render
        // what fits instead of clearing the atlas mid-frame again.
        let resets = fonts.atlas().reset_count();
        let frame = self.build_once(fonts, term, width, height, opts);
        if fonts.atlas().reset_count() == resets {
            return frame;
        }

        let resets = fonts.atlas().reset_count();
        let frame = self.build_once(fonts, term, width, height, opts);
        if fonts.atlas().reset_count() == resets {
            return frame;
        }

        fonts.set_skip_missing_glyphs(true);
        let frame = self.build_once(fonts, term, width, height, opts);
        fonts.set_skip_missing_glyphs(false);
        frame
    }

    fn build_once(
        &mut self,
        fonts: &mut FontSet,
        term: &TerminalState,
        width: u32,
        height: u32,
        opts: &FrameOptions<'_>,
    ) -> Frame {
        let metrics = fonts.metrics();
        let grid = term.active_grid();
        let palette = &term.palette;
        let white_uv = fonts.atlas().white_uv();

        let mut frame = Frame {
            width,
            height,
            clear: rgba(palette.background),
            quads: Vec::with_capacity(grid.cols * grid.rows),
            trail: None,
        };
        // Images with a negative z-index sit under the text.
        self.push_images(&mut frame, fonts, term, opts, true);

        let visible_start = term.visible_start();
        let cursor = term.cursor_position();
        let cursor_style = term.modes.cursor_style;
        let cursor_on = opts.cursor_visible
            && term.modes.cursor_visible
            && term.scroll_offset == 0
            && cursor.is_some();

        let now = Instant::now();
        let active_bloom = opts.copy_flash.and_then(|flash| {
            let t = now
                .saturating_duration_since(flash.start)
                .as_secs_f32()
                / COPY_FLASH_DURATION.as_secs_f32();
            (t < 1.0).then(|| {
                let ease = (1.0 - t).powi(3);
                let spread = 1.0 + 0.45 * (1.0 - ease);
                (flash.selection.normalized(), ease, spread)
            })
        });
        let top_edge = opts.titlebar.as_ref().map_or(0.0, |tb| tb.height);
        let row_range = visible_row_range(
            grid.rows,
            opts.padding[1],
            top_edge,
            height as f32,
            metrics.height,
            opts.scroll_offset_px,
        );
        for y_rel in row_range {
            let Some(history_row) = visible_start.checked_add_signed(y_rel) else {
                continue;
            };
            let Some(row_ref) = term.history_row(history_row) else {
                continue;
            };
            let row_y = opts.padding[1] + y_rel as f32 * metrics.height + opts.scroll_offset_px;
            if row_y + metrics.height <= top_edge || row_y >= height as f32 {
                continue;
            }
            let screen_y = usize::try_from(y_rel).ok().filter(|&y| y < grid.rows);
            let row = row_ref.to_cells(&mut self.row_scratch);
            let row_has_settling = screen_y.is_some_and(|y| opts.settling.iter().any(|s| s.row == y));
            let hl_start = opts.highlights.partition_point(|h| h.row < history_row);
            let hl_len = opts.highlights[hl_start..]
                .iter()
                .take_while(|h| h.row == history_row)
                .count();
            let row_hl = &opts.highlights[hl_start..hl_start + hl_len];
            let cursor_block_row = cursor_on
                && cursor_style == CursorStyle::Block
                && screen_y.is_some_and(|y| cursor.is_some_and(|(_, cy)| cy == y));
            let selection_here = opts.selection.is_some_and(|sel| {
                let sel = sel.normalized();
                history_row >= sel.start.0 && history_row <= sel.end.0
            });
            let needs_backgrounds =
                !row.is_empty() || selection_here || !row_hl.is_empty() || cursor_block_row;

            // Backgrounds, merged into horizontal runs.
            let mut x = 0;
            while needs_backgrounds && x < grid.cols {
                let cell = row.get(x).copied().unwrap_or_default();
                if cell.continuation {
                    x += 1;
                    continue;
                }
                let block = cursor_on
                    && cursor_style == CursorStyle::Block
                    && screen_y.is_some_and(|y| cursor == Some((x, y)));
                let bg = cell_bg(&cell, palette, history_row, x, opts, block, row_hl);
                let start = x;
                x += if cell.wide { 2 } else { 1 };
                while x < grid.cols {
                    let next = row.get(x).copied().unwrap_or_default();
                    if next.continuation {
                        x += 1;
                        continue;
                    }
                    let next_block = cursor_on
                        && cursor_style == CursorStyle::Block
                        && screen_y.is_some_and(|y| cursor == Some((x, y)));
                    let next_bg = cell_bg(&next, palette, history_row, x, opts, next_block, row_hl);
                    if next_bg != bg {
                        break;
                    }
                    x += if next.wide { 2 } else { 1 };
                }
                if bg != palette.background {
                    push_solid(
                        &mut frame,
                        opts.padding[0] + start as f32 * metrics.width,
                        row_y,
                        (x - start) as f32 * metrics.width,
                        metrics.height,
                        white_uv,
                        rgba(bg),
                    );
                }
            }

            if row.is_empty() {
                continue;
            }

            // Glyphs, grouped into runs of the same style for shaping.
            let mut x = 0;
            while x < grid.cols {
                let cell = row.get(x).copied().unwrap_or_default();
                if cell.continuation {
                    x += 1;
                    continue;
                }
                let style = TextStyle {
                    bold: cell.attrs.bold,
                    italic: cell.attrs.italic,
                };
                let start_col = x;
                self.scratch_run.clear();
                self.scratch_columns.clear();
                while x < grid.cols {
                    let current = row.get(x).copied().unwrap_or_default();
                    if current.continuation {
                        x += 1;
                        continue;
                    }
                    let current_style = TextStyle {
                        bold: current.attrs.bold,
                        italic: current.attrs.italic,
                    };
                    if current_style != style {
                        break;
                    }
                    self.scratch_run.push(RunCell {
                        ch: current.ch,
                        combining: current.combining,
                        width: if current.wide { 2 } else { 1 },
                    });
                    self.scratch_columns.push(x);
                    x += if current.wide { 2 } else { 1 };
                }

                let shaped = fonts.shape(&self.scratch_run, style);
                for glyph in shaped.iter() {
                    let col = self
                        .scratch_columns
                        .get(glyph.column)
                        .copied()
                        .unwrap_or(start_col);
                    let cell = row.get(col).copied().unwrap_or_default();
                    if cell.attrs.hidden || cell.ch == ' ' || (cell.attrs.blink && !opts.blink_on) {
                        continue;
                    }
                    let block = cursor_on
                        && cursor_style == CursorStyle::Block
                        && screen_y.is_some_and(|y| cursor == Some((col, y)));
                    let color = cell_fg(&cell, palette, col, block, row_hl);
                    let mut glyph_color = if glyph.glyph.is_color {
                        [1.0, 1.0, 1.0, 1.0]
                    } else {
                        rgba(color)
                    };
                    let gx = opts.padding[0]
                        + col as f32 * metrics.width
                        + glyph.glyph.left
                        + glyph.x_offset;
                    let mut gy = row_y + metrics.baseline - glyph.glyph.top;
                    // Only a glyph the user typed, still in the cell where it
                    // was echoed, settles into place.
                    if row_has_settling
                        && let Some(y) = screen_y
                        && let Some(settling) = opts.settling.iter().find(|settling| {
                            settling.row == y && settling.col == col && settling.ch == cell.ch
                        })
                    {
                        let progress = now
                            .saturating_duration_since(settling.start)
                            .as_secs_f32()
                            / SETTLE_DURATION.as_secs_f32();
                        let (rise, alpha) = settle_style(progress);
                        gy += rise;
                        glyph_color[3] *= alpha;
                    }
                    // Soft per-glyph bloom when this cell was just copied.
                    if let Some((sel, ease, spread)) = active_bloom
                        && sel.contains(history_row, col)
                    {
                        let glow = [
                            glyph_color[0] * 0.5 + 0.5,
                            glyph_color[1] * 0.5 + 0.5,
                            glyph_color[2] * 0.5 + 0.5,
                        ];
                        let d = 1.6 * spread;
                        let a = 0.14 * ease * glyph_color[3];
                        for (ox, oy) in [(-d, -d), (d, -d), (-d, d), (d, d)] {
                            push_quad(
                                &mut frame,
                                gx + ox,
                                gy + oy,
                                glyph.glyph.width,
                                glyph.glyph.height,
                                glyph.glyph.uv,
                                [glow[0], glow[1], glow[2], a],
                            );
                        }
                        for c in &mut glyph_color[..3] {
                            *c += (1.0 - *c) * 0.38 * ease;
                        }
                    }
                    push_quad(
                        &mut frame,
                        gx,
                        gy,
                        glyph.glyph.width,
                        glyph.glyph.height,
                        glyph.glyph.uv,
                        glyph_color,
                    );
                }

                // Decorations are drawn per cell so wide characters work.
                for &col in &self.scratch_columns {
                    let cell = row.get(col).copied().unwrap_or_default();
                    let block = cursor_on
                        && cursor_style == CursorStyle::Block
                        && screen_y.is_some_and(|y| cursor == Some((col, y)));
                    let color = cell_fg(&cell, palette, col, block, row_hl);
                    let cell_x = opts.padding[0] + col as f32 * metrics.width;
                    let cell_y = row_y;
                    let cell_width = metrics.width * if cell.wide { 2.0 } else { 1.0 };
                    let hovered = cell.link != 0 && cell.link == opts.hover_link;
                    let style = if hovered {
                        UnderlineStyle::Single
                    } else {
                        cell.attrs.underline
                    };
                    let underline_color = if cell.attrs.underline_color == Color::Default {
                        color
                    } else {
                        palette.resolve_fg(cell.attrs.underline_color)
                    };
                    push_underline(
                        &mut frame,
                        cell_x,
                        cell_y + metrics.baseline + metrics.underline_offset,
                        cell_width,
                        metrics.underline_thickness,
                        white_uv,
                        rgba(underline_color),
                        style,
                    );
                    if cell.attrs.strikethrough {
                        push_solid(
                            &mut frame,
                            cell_x,
                            cell_y + metrics.baseline + metrics.strikeout_offset,
                            cell_width,
                            metrics.underline_thickness,
                            white_uv,
                            rgba(color),
                        );
                    }
                }
            }
        }

        // Everything else is drawn over the text, under the cursor.
        self.push_images(&mut frame, fonts, term, opts, false);

        let cursor_color = rgba(palette.cursor);
        let cursor_shape = CursorShape {
            metrics: &metrics,
            padding: opts.padding,
            white_uv,
        };

        // A cursor that jumps far leaves a stretched quad behind it that eases
        // back into the cursor, so the move reads as movement instead of a
        // teleport. It is drawn in the cursor color, over the text.
        if let Some(trail) = opts.cursor_trail {
            frame.trail = Some(TrailQuad {
                corners: trail.corners.map(|[x, y]| {
                    [
                        opts.padding[0] + x * metrics.width,
                        opts.padding[1] + y * metrics.height,
                    ]
                }),
                uv: white_uv,
                color: cursor_color,
            });
        }

        // A block cursor is painted with the cell background; the other shapes
        // are drawn on top of the text.
        if cursor_on
            && cursor_style != CursorStyle::Block
            && let Some((cx, cy)) = cursor
        {
            cursor_shape.push(&mut frame, cx as f32, cy as f32, cursor_style, cursor_color);
        }

        // Inline IME preedit at the cursor position.
        if let (Some(preedit), Some((cx, cy))) = (opts.preedit, cursor)
            && !preedit.is_empty()
            && term.scroll_offset == 0
        {
            let cell_x = opts.padding[0] + cx as f32 * metrics.width;
            let cell_y = opts.padding[1] + cy as f32 * metrics.height;
            let count = preedit.chars().count().max(1) as f32;
            push_solid(
                &mut frame,
                cell_x,
                cell_y,
                count * metrics.width,
                metrics.height,
                white_uv,
                rgba(palette.selection),
            );
            let style = TextStyle::default();
            for (i, ch) in preedit.chars().enumerate() {
                if let Some(glyph) = fonts.glyph(ch, style) {
                    push_quad(
                        &mut frame,
                        cell_x + i as f32 * metrics.width + glyph.left,
                        cell_y + metrics.baseline - glyph.top,
                        glyph.width,
                        glyph.height,
                        glyph.uv,
                        rgba(palette.foreground),
                    );
                }
            }
            push_solid(
                &mut frame,
                cell_x,
                cell_y + metrics.baseline + metrics.underline_offset,
                count * metrics.width,
                metrics.underline_thickness,
                white_uv,
                rgba(palette.foreground),
            );
        }

        // Custom client-side titlebar, drawn before dust so particles can drift
        // right over the window chrome.
        if let Some(ref tb) = opts.titlebar
            && tb.height > 0.0
        {
            let w = width as f32;
            let h = tb.height;
            let bg = palette.background;
            let lift: i16 = if tb.focused { 12 } else { 6 };
            let bar_bg = [
                (bg[0] as i16 + lift).clamp(0, 255) as u8,
                (bg[1] as i16 + lift).clamp(0, 255) as u8,
                (bg[2] as i16 + lift).clamp(0, 255) as u8,
            ];
            let border = [
                (bg[0] as i16 + 26).clamp(0, 255) as u8,
                (bg[1] as i16 + 26).clamp(0, 255) as u8,
                (bg[2] as i16 + 26).clamp(0, 255) as u8,
            ];
            push_solid(&mut frame, 0.0, 0.0, w, h, white_uv, rgba(bar_bg));
            push_solid(&mut frame, 0.0, (h - 1.0).max(0.0), w, 1.0, white_uv, rgba(border));

            let fg = rgba(palette.foreground);
            let fg_alpha = if tb.focused { 0.9 } else { 0.5 };
            let text_color = [fg[0], fg[1], fg[2], fg_alpha];

            // Three control buttons on the right: Minimize, Maximize, Close.
            let bw = tb.button_width;
            let buttons = [
                (TitlebarButton::Minimize, w - bw * 3.0),
                (TitlebarButton::Maximize, w - bw * 2.0),
                (TitlebarButton::Close, w - bw),
            ];
            let icon_draw = (h * 0.56).round().clamp(12.0, 24.0);
            let icon_uvs = self.ensure_titlebar_icons(fonts);
            for (idx, (kind, bx)) in buttons.into_iter().enumerate() {
                if tb.hovered == Some(kind) {
                    let hover_bg = if kind == TitlebarButton::Close {
                        [0.77, 0.17, 0.11, 0.9]
                    } else {
                        [1.0, 1.0, 1.0, 0.12]
                    };
                    push_solid(&mut frame, bx, 0.0, bw, h - 1.0, white_uv, hover_bg);
                }
                let icon_color = if tb.hovered == Some(TitlebarButton::Close)
                    && kind == TitlebarButton::Close
                {
                    [1.0, 1.0, 1.0, 1.0]
                } else {
                    text_color
                };
                if let Some(uvs) = icon_uvs {
                    let ix = bx + (bw - icon_draw) * 0.5;
                    let iy = (h - icon_draw) * 0.5;
                    push_quad(&mut frame, ix, iy, icon_draw, icon_draw, uvs[idx], icon_color);
                }
            }

            // Title text on the left, clipped before the buttons.
            let max_title_x = (w - bw * 3.0 - 8.0).max(0.0);
            let mut tx = opts.padding[0].max(10.0);
            let ty = (h - metrics.height) * 0.5 + metrics.baseline;
            let style = TextStyle::default();
            for ch in tb.title.chars() {
                if tx + metrics.width > max_title_x {
                    break;
                }
                if let Some(glyph) = fonts.glyph(ch, style) {
                    push_quad(
                        &mut frame,
                        tx + glyph.left,
                        ty - glyph.top,
                        glyph.width,
                        glyph.height,
                        glyph.uv,
                        text_color,
                    );
                }
                tx += metrics.width;
            }
        }

        // Dust particles from erased text, drifting away in the breeze.
        for cell in opts.dust {
            let elapsed = now.saturating_duration_since(cell.start);
            if elapsed < cell.delay {
                continue;
            }
            let age = (elapsed - cell.delay).as_secs_f32();
            let t = age / DUST_DURATION.as_secs_f32();
            if t >= 1.0 {
                continue;
            }
            let cell_x = opts.padding[0] + cell.col as f32 * metrics.width;
            let cell_y = opts.padding[1] + cell.row as f32 * metrics.height;
            let base_color = rgba(cell.color);
            for i in 0..DUST_PARTICLES_PER_CELL {
                let h = dust_hash(cell.seed ^ i.wrapping_mul(0x9e37_79b9));
                let rx = (h & 0xff) as f32 / 255.0;
                let ry = ((h >> 8) & 0xff) as f32 / 255.0;
                let rvx = ((h >> 16) & 0xff) as f32 / 255.0;
                let rvy = ((h >> 24) & 0xff) as f32 / 255.0;
                let h2 = dust_hash(h ^ 0x85eb_ca6b);
                let rl = (h2 & 0xff) as f32 / 255.0;
                let rw = ((h2 >> 8) & 0xff) as f32 / 255.0;
                let rs = ((h2 >> 16) & 0xff) as f32 / 255.0;

                let life = 0.6 + rl * 0.4;
                let pt = t / life;
                if pt >= 1.0 {
                    continue;
                }
                let x0 = cell_x + (0.08 + rx * 0.84) * metrics.width;
                let y0 = cell_y + (0.14 + ry * 0.72) * metrics.height;
                let drift = pt * (0.35 + 0.65 * pt);
                let vx = 14.0 + rvx * 34.0;
                let vy = -(10.0 + rvy * 26.0);
                let wobble = (age * (6.0 + rw * 6.0) + rx * 6.28).sin() * 2.2 * pt;
                let size = (1.2 + rs * 1.4) * (1.0 - 0.5 * pt);
                let max_x = (width as f32 - size).max(0.0);
                let max_y = (height as f32 - size).max(0.0);
                let px = (x0 + vx * drift + wobble).clamp(0.0, max_x);
                let py = (y0 + vy * drift).clamp(0.0, max_y);
                let alpha = (1.0 - pt).powi(2) * 0.9;
                push_solid(
                    &mut frame,
                    px,
                    py,
                    size,
                    size,
                    white_uv,
                    [base_color[0], base_color[1], base_color[2], alpha],
                );
            }
        }

        // Search bar at the bottom of the window.
        if let Some(ref bar) = opts.search {
            let bar_height = metrics.height;
            let bar_y = (height as f32 - bar_height - opts.padding[1]).max(0.0);
            push_solid(
                &mut frame,
                opts.padding[0],
                bar_y,
                (width as f32 - opts.padding[0] * 2.0).max(0.0),
                bar_height,
                white_uv,
                rgba(palette.selection),
            );
            let mut x = opts.padding[0] + 4.0;
            let style = TextStyle::default();
            for ch in bar.text.chars() {
                if x + metrics.width > width as f32 - opts.padding[0] {
                    break;
                }
                if let Some(glyph) = fonts.glyph(ch, style) {
                    push_quad(
                        &mut frame,
                        x + glyph.left,
                        bar_y + metrics.baseline - glyph.top,
                        glyph.width,
                        glyph.height,
                        glyph.uv,
                        rgba(palette.foreground),
                    );
                }
                x += metrics.width;
            }
        }

        frame
    }

    fn ensure_titlebar_icons(&mut self, fonts: &mut FontSet) -> Option<[[f32; 4]; 3]> {
        let atlas_id = fonts.atlas().id();
        let resets = fonts.atlas().reset_count();
        if let Some((cached_id, cached_resets, uvs)) = self.titlebar_icons
            && cached_id == atlas_id
            && cached_resets == resets
        {
            return Some(uvs);
        }
        let [min, max, close] = crate::icons::load_titlebar_icons()?;
        let inserted = {
            let atlas = fonts.atlas_mut();
            atlas
                .insert_mask(min.width, min.height, &min.alpha)
                .and_then(|min_uv| {
                    atlas
                        .insert_mask(max.width, max.height, &max.alpha)
                        .and_then(|max_uv| {
                            atlas
                                .insert_mask(close.width, close.height, &close.alpha)
                                .map(|close_uv| [min_uv, max_uv, close_uv])
                        })
                })
        };
        if let Some(uvs) = inserted {
            self.titlebar_icons = Some((atlas_id, resets, uvs));
            Some(uvs)
        } else {
            fonts.clear_atlas();
            None
        }
    }
}

fn dust_hash(mut x: u32) -> u32 {
    x ^= x >> 16;
    x = x.wrapping_mul(0x7feb_352d);
    x ^= x >> 15;
    x = x.wrapping_mul(0x846c_a68b);
    x ^= x >> 16;
    x
}

/// `row_hl` contains only the highlights for the current row.
fn highlighted_in(row_hl: &[Highlight], col: usize) -> bool {
    row_hl.iter().any(|h| col >= h.start && col < h.end)
}

impl FrameBuilder {
    /// Emit the quads of every visible image. `under_text` selects the images
    /// with a negative z-index, which are drawn below the glyphs.
    fn push_images(
        &mut self,
        frame: &mut Frame,
        fonts: &mut FontSet,
        term: &TerminalState,
        opts: &FrameOptions<'_>,
        under_text: bool,
    ) {
        if term.graphics.placements.is_empty() {
            return;
        }
        let metrics = fonts.metrics();
        let grid = term.active_grid();
        let screen = if term.alt_active {
            Screen::Alt
        } else {
            Screen::Main
        };
        let first_row = term.visible_start();
        let atlas_id = fonts.atlas().id();
        let resets = fonts.atlas().reset_count();
        for placement in &term.graphics.placements {
            if (placement.z < 0) != under_text
                || !placement.is_visible(screen, first_row, grid.rows, grid.cols)
            {
                continue;
            }
            let Some(image) = term.graphics.image(placement.image) else {
                continue;
            };
            let uv = match self.image_uvs.get(&placement.image) {
                Some(entry)
                    if entry.atlas_id == atlas_id
                        && entry.resets == resets
                        && entry.version == image.version =>
                {
                    entry.uv
                }
                Some(entry)
                    if entry.atlas_id == atlas_id
                        && entry.resets == resets
                        && entry.width == image.width
                        && entry.height == image.height
                        && fonts.atlas_mut().update_rgba(
                            entry.uv,
                            image.width,
                            image.height,
                            &image.pixels,
                        ) =>
                {
                    let entry = self.image_uvs.get_mut(&placement.image).unwrap();
                    entry.version = image.version;
                    entry.uv
                }
                _ => {
                    let Some(uv) =
                        fonts
                            .atlas_mut()
                            .insert_rgba(image.width, image.height, &image.pixels)
                    else {
                        // The atlas is fragmented or nearly full. Reset it and
                        // let `build` retry with the image placed first, but
                        // only when a fresh atlas could actually hold it.
                        if image.width + 2 <= fonts.atlas().size
                            && image.height + 2 <= fonts.atlas().size
                        {
                            fonts.clear_atlas();
                            self.image_uvs.clear();
                        }
                        continue;
                    };
                    if self.image_uvs.len() > 64 {
                        self.image_uvs.retain(|_, entry| entry.resets == resets);
                    }
                    self.image_uvs.insert(
                        placement.image,
                        ImageTexture {
                            atlas_id,
                            resets,
                            version: image.version,
                            uv,
                            width: image.width,
                            height: image.height,
                        },
                    );
                    uv
                }
            };

            let [src_x, src_y, src_w, src_h] = placement.source;
            let (src_w, src_h) = if src_w == 0 || src_h == 0 {
                (image.width, image.height)
            } else {
                (src_w.min(image.width), src_h.min(image.height))
            };
            let src_x = src_x.min(image.width.saturating_sub(1));
            let src_y = src_y.min(image.height.saturating_sub(1));
            let width = src_w.min(image.width - src_x).max(1) as f32;
            let height = src_h.min(image.height - src_y).max(1) as f32;
            let image_width = image.width as f32;
            let image_height = image.height as f32;
            let u0 = uv[0] + src_x as f32 / image_width * (uv[2] - uv[0]);
            let v0 = uv[1] + src_y as f32 / image_height * (uv[3] - uv[1]);
            let u1 = uv[0] + (src_x as f32 + width) / image_width * (uv[2] - uv[0]);
            let v1 = uv[1] + (src_y as f32 + height) / image_height * (uv[3] - uv[1]);

            let box_width = placement.cols.max(1) as f32 * metrics.width;
            let box_height = placement.rows.max(1) as f32 * metrics.height;
            // Sixel keeps its pixel size; kitty fits the cell box and keeps
            // the aspect ratio.
            let (draw_width, draw_height, offset_x, offset_y) = if placement.exact {
                (width, height, 0.0, 0.0)
            } else {
                let scale = (box_width / width).min(box_height / height);
                let draw_width = width * scale;
                let draw_height = height * scale;
                (
                    draw_width,
                    draw_height,
                    (box_width - draw_width) / 2.0,
                    (box_height - draw_height) / 2.0,
                )
            };
            let x = opts.padding[0]
                + placement.col as f32 * metrics.width
                + placement.x_offset as f32
                + offset_x;
            // Signed: an image that starts above the viewport is clipped, not
            // pushed down to the top row.
            let y = opts.padding[1]
                + (placement.row as f32 - first_row as f32) * metrics.height
                + placement.y_offset as f32
                + offset_y;
            push_quad(
                frame,
                x,
                y,
                draw_width,
                draw_height,
                [u0, v0, u1, v1],
                [1.0, 1.0, 1.0, 1.0],
            );
        }
    }
}

fn cell_bg(
    cell: &Cell,
    palette: &Palette,
    history_row: usize,
    col: usize,
    opts: &FrameOptions<'_>,
    cursor_block: bool,
    row_hl: &[Highlight],
) -> [u8; 3] {
    if cursor_block {
        return palette.cursor;
    }
    if let Some(sel) = opts.selection
        && sel.contains(history_row, col)
    {
        return palette.selection;
    }
    if highlighted_in(row_hl, col) {
        return HIGHLIGHT_BG;
    }
    if cell.attrs.reverse {
        palette.resolve_fg(cell.fg)
    } else {
        palette.resolve_bg(cell.bg)
    }
}

fn cell_fg(
    cell: &Cell,
    palette: &Palette,
    col: usize,
    cursor_block: bool,
    row_hl: &[Highlight],
) -> [u8; 3] {
    if cursor_block {
        return palette.background;
    }
    let mut fg = if cell.attrs.reverse {
        palette.resolve_bg(cell.bg)
    } else {
        palette.resolve_fg(cell.fg)
    };
    if cell.attrs.dim {
        fg = [
            (fg[0] as f32 * 0.66) as u8,
            (fg[1] as f32 * 0.66) as u8,
            (fg[2] as f32 * 0.66) as u8,
        ];
    }
    if highlighted_in(row_hl, col) {
        return palette.background;
    }
    fg
}

/// Draw one underline in the requested style. `y` is the top of a single
/// underline; the other styles build around it.
#[allow(clippy::too_many_arguments)]
fn push_underline(
    frame: &mut Frame,
    x: f32,
    y: f32,
    width: f32,
    thickness: f32,
    uv: [f32; 2],
    color: [f32; 4],
    style: UnderlineStyle,
) {
    let thickness = thickness.max(1.0);
    match style {
        UnderlineStyle::None => {}
        UnderlineStyle::Single => push_solid(frame, x, y, width, thickness, uv, color),
        UnderlineStyle::Double => {
            push_solid(frame, x, y, width, thickness, uv, color);
            push_solid(frame, x, y + thickness * 2.0, width, thickness, uv, color);
        }
        UnderlineStyle::Curly => {
            let step = (thickness * 2.0).max(2.0);
            let mut at = 0.0;
            let mut raised = false;
            while at < width {
                let offset = if raised { -thickness } else { 0.0 };
                push_solid(
                    frame,
                    x + at,
                    y + offset,
                    step.min(width - at),
                    thickness,
                    uv,
                    color,
                );
                at += step;
                raised = !raised;
            }
        }
        UnderlineStyle::Dotted => {
            let step = (thickness * 3.0).max(3.0);
            let mut at = 0.0;
            while at < width {
                push_solid(
                    frame,
                    x + at,
                    y,
                    thickness.min(width - at),
                    thickness,
                    uv,
                    color,
                );
                at += step;
            }
        }
        UnderlineStyle::Dashed => {
            let step = (thickness * 4.0).max(4.0);
            let dash = (thickness * 2.0).max(2.0);
            let mut at = 0.0;
            while at < width {
                push_solid(frame, x + at, y, dash.min(width - at), thickness, uv, color);
                at += step;
            }
        }
    }
}

fn push_solid(
    frame: &mut Frame,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    uv: [f32; 2],
    color: [f32; 4],
) {
    push_quad(
        frame,
        x,
        y,
        width,
        height,
        [uv[0], uv[1], uv[0], uv[1]],
        color,
    );
}

/// Cursor geometry.
struct CursorShape<'a> {
    metrics: &'a CellMetrics,
    padding: [f32; 2],
    white_uv: [f32; 2],
}

impl CursorShape<'_> {
    /// `col` and `row` are in cell units and may be fractional, which is how
    /// the trail is positioned between cells.
    fn push(&self, frame: &mut Frame, col: f32, row: f32, style: CursorStyle, color: [f32; 4]) {
        let metrics = self.metrics;
        let x = self.padding[0] + col * metrics.width;
        let y = self.padding[1] + row * metrics.height;
        match style {
            CursorStyle::Block => push_solid(
                frame,
                x,
                y,
                metrics.width,
                metrics.height,
                self.white_uv,
                color,
            ),
            CursorStyle::Beam => push_solid(frame, x, y, 2.0, metrics.height, self.white_uv, color),
            CursorStyle::Underline => push_solid(
                frame,
                x,
                y + metrics.height - 2.0,
                metrics.width,
                2.0,
                self.white_uv,
                color,
            ),
        }
    }
}

fn push_quad(
    frame: &mut Frame,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    uv: [f32; 4],
    color: [f32; 4],
) {
    if width <= 0.0 || height <= 0.0 {
        return;
    }
    frame.quads.push(Quad {
        x,
        y,
        width,
        height,
        uv,
        color,
    });
}

pub fn rgba(rgb: [u8; 3]) -> [f32; 4] {
    [
        rgb[0] as f32 / 255.0,
        rgb[1] as f32 / 255.0,
        rgb[2] as f32 / 255.0,
        1.0,
    ]
}

/// Relative row range (`y_rel`) covering every row intersecting the visible
/// viewport, including partially visible rows in the bottom remainder and top
/// padding during smooth scroll.
fn visible_row_range(
    grid_rows: usize,
    padding_top: f32,
    top_edge: f32,
    viewport_height: f32,
    cell_height: f32,
    scroll_offset_px: f32,
) -> std::ops::Range<isize> {
    let cell_h = cell_height.max(1.0);
    let y_start = ((top_edge - padding_top - scroll_offset_px) / cell_h)
        .floor()
        .min(0.0) as isize;
    let y_end = ((viewport_height - padding_top - scroll_offset_px) / cell_h)
        .ceil()
        .max(grid_rows as f32) as isize;
    y_start..y_end
}

#[cfg(test)]
mod tests {
    use super::{SETTLE_FADE, SETTLE_RISE, settle_style, visible_row_range};

    #[test]
    fn visible_row_range_keeps_partially_visible_bottom_row() {
        // 17 grid rows fit in 400px with 38px top padding (4px below 34px
        // titlebar) and 20px cells, leaving 22px at the bottom.
        let at_rest = visible_row_range(17, 38.0, 34.0, 400.0, 20.0, 0.0);
        assert_eq!(at_rest, -1..19);

        // Mid-scroll upward: row 18 is still visible even when scroll_offset_px
        // has decayed below one cell height (-10px).
        let mid_scroll = visible_row_range(17, 38.0, 34.0, 400.0, 20.0, -10.0);
        assert!(mid_scroll.contains(&17));
        assert!(mid_scroll.contains(&18));
    }

    #[test]
    fn visible_row_range_keeps_partially_visible_top_rows() {
        // Large top padding (20px below a 34px titlebar): at +10px scroll
        // offset, row -2 spans y=24..44 and is half-visible below y=34.
        let scrolling_down = visible_row_range(17, 54.0, 34.0, 400.0, 20.0, 10.0);
        assert!(scrolling_down.contains(&-2));
        assert!(scrolling_down.contains(&-1));

        // Scrolling up or at rest: row -1 still intersects y=34..54 and must
        // not disappear.
        let scrolling_up = visible_row_range(17, 54.0, 34.0, 400.0, 20.0, -8.0);
        assert!(scrolling_up.contains(&-1));

        let at_rest = visible_row_range(17, 54.0, 34.0, 400.0, 20.0, 0.0);
        assert!(at_rest.contains(&-1));
    }

    #[test]
    fn a_settling_glyph_starts_low_and_faint() {
        let (rise, alpha) = settle_style(0.0);
        assert_eq!(rise, SETTLE_RISE);
        assert_eq!(alpha, 1.0 - SETTLE_FADE);
    }

    #[test]
    fn a_settled_glyph_is_fully_placed() {
        assert_eq!(settle_style(1.0), (0.0, 1.0));
        // Late frames must not overshoot back below the cell.
        assert_eq!(settle_style(1.5), (0.0, 1.0));
    }

    #[test]
    fn settling_eases_out() {
        let (rise, alpha) = settle_style(0.5);
        assert!(rise > 0.0 && rise < SETTLE_RISE / 2.0);
        assert!(alpha > 1.0 - SETTLE_FADE / 2.0);
    }
}
