//! Font discovery, shaping and rasterization.
//!
//! A single [`FontSet`] owns the font database, the glyph atlas and all
//! caches. It is deliberately self-contained so both the Vulkan and the
//! software renderer can share exactly the same glyph bitmaps.

/// Font lookups hash small keys (chars, glyph ids) on every frame; FxHash
/// is much cheaper than the default SipHash for them.
type HashMap<K, V> = std::collections::HashMap<K, V, rustc_hash::FxBuildHasher>;
use std::sync::Arc;

use fontdb::{Database, Family, ID, Query, Stretch, Style as DbStyle, Weight};
use swash::proxy::CharmapProxy;
use swash::scale::{Render, ScaleContext, Source, StrikeWith};
use swash::shape::ShapeContext;
use swash::zeno::Format;
use swash::{FontRef, GlyphId};
use thiserror::Error;

use crate::atlas::{Atlas, DirtyRect};
use crate::embolden::Emboldener;

#[derive(Debug, Error)]
pub enum FontError {
    #[error("no usable monospace font was found on this system")]
    NoFonts,
    #[error("font family {0:?} could not be loaded")]
    MissingFamily(String),
}

#[derive(Clone, Debug)]
pub struct FontConfig {
    /// Family name. `None` selects the system monospace font.
    pub family: Option<String>,
    /// Font size in physical pixels.
    pub size: f32,
    /// Multiplier applied to the natural line height.
    pub line_height: f32,
    /// Enable OpenType ligatures (liga/calt).
    pub ligatures: bool,
}

impl Default for FontConfig {
    fn default() -> Self {
        Self {
            family: None,
            size: 14.0,
            line_height: 1.0,
            ligatures: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct TextStyle {
    pub bold: bool,
    pub italic: bool,
}

/// One cell of a shaped run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RunCell {
    pub ch: char,
    /// Zero-width mark attached to `ch`, or `'\0'`.
    pub combining: char,
    /// Width in terminal columns (1 or 2).
    pub width: u8,
}

impl RunCell {
    pub fn new(ch: char, width: u8) -> Self {
        Self {
            ch,
            combining: '\0',
            width,
        }
    }

    fn len_utf8(self) -> usize {
        self.ch.len_utf8()
            + if self.combining == '\0' {
                0
            } else {
                self.combining.len_utf8()
            }
    }

    fn push_to(self, text: &mut String) {
        text.push(self.ch);
        if self.combining != '\0' {
            text.push(self.combining);
        }
    }
}

fn build_shape_text(cells: &[RunCell]) -> String {
    let mut text = String::with_capacity(cells.len());
    for &cell in cells {
        cell.push_to(&mut text);
    }
    text
}

#[derive(Clone, Copy, Debug)]
pub struct CellMetrics {
    pub width: f32,
    pub height: f32,
    /// Distance from the top of the cell to the text baseline.
    pub baseline: f32,
    pub underline_offset: f32,
    pub underline_thickness: f32,
    pub strikeout_offset: f32,
}

/// A rasterized glyph in the atlas.
#[derive(Clone, Copy, Debug)]
pub struct Glyph {
    /// Normalized atlas coordinates `[u0, v0, u1, v1]`.
    pub uv: [f32; 4],
    pub width: f32,
    pub height: f32,
    /// Horizontal offset from the pen position.
    pub left: f32,
    /// Vertical offset from the baseline, positive upwards.
    pub top: f32,
    /// True for color glyphs (emoji), which must not be tinted.
    pub is_color: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ShapedGlyph {
    /// Column within the run that this glyph belongs to.
    pub column: usize,
    pub glyph: Glyph,
    /// Extra horizontal offset in pixels (used for marks and complex clusters).
    pub x_offset: f32,
}

struct Face {
    /// Shared, read-only font file data. Faces belonging to the same
    /// collection (`.ttc`) share one mapping, and the OS can evict pages that
    /// are not in use instead of keeping a private copy of every font.
    data: Arc<dyn AsRef<[u8]> + Send + Sync>,
    /// Byte offset of this face inside `data`. Looking it up once avoids
    /// walking the collection's table directory on every character lookup.
    offset: u32,
    /// Parsed character-map header. Materializing it is a struct copy, so
    /// coverage checks skip the cmap subtable scan.
    charmap: CharmapProxy,
}

impl Face {
    fn font(&self) -> Option<FontRef<'_>> {
        FontRef::from_offset((*self.data).as_ref(), self.offset)
    }

    fn has_char(&self, ch: char) -> bool {
        self.font()
            .map(|font| self.charmap.materialize(&font).map(ch) != 0)
            .unwrap_or(false)
    }
}

/// Load a face, sharing the underlying file mapping between all faces of a
/// collection. Copying `data.to_vec()` here used to duplicate whole `.ttc`
/// files once per face, which could cost gigabytes with CJK fonts.
fn load_face(
    db: &mut Database,
    faces: &mut Vec<Face>,
    face_ids: &mut HashMap<ID, usize>,
    id: ID,
) -> usize {
    if let Some(&idx) = face_ids.get(&id) {
        return idx;
    }
    // SAFETY: font files are treated as immutable for the lifetime of the
    // process; the mapping is read-only.
    let (data, index) = unsafe { db.make_shared_face_data(id) }
        .map(|(data, index)| (data, index as usize))
        .unwrap_or_else(|| {
            (
                Arc::new(Vec::<u8>::new()) as Arc<dyn AsRef<[u8]> + Send + Sync>,
                0,
            )
        });
    let (offset, charmap) = FontRef::from_index((*data).as_ref(), index)
        .map(|font| (font.offset, CharmapProxy::from_font(&font)))
        .unwrap_or((0, CharmapProxy::default()));
    faces.push(Face {
        data,
        offset,
        charmap,
    });
    let idx = faces.len() - 1;
    face_ids.insert(id, idx);
    idx
}

/// A shaped cluster: source byte range and `(glyph id, x offset, advance)`.
type ShapedCluster = (usize, usize, Vec<(u16, f32, f32)>);

/// Good terminal fonts to try before the fontconfig `monospace` alias.
/// The alias often points at a Courier clone (Nimbus Mono PS on many
/// distributions), which looks nothing like a modern coding font.
const PREFERRED_MONOSPACE: &[&str] = &[
    "JetBrains Mono",
    "JetBrainsMono Nerd Font",
    "Fira Code",
    "FiraCode Nerd Font",
    "Cascadia Code",
    "Cascadia Mono",
    "Source Code Pro",
    "Hack",
    "DejaVu Sans Mono",
    "Liberation Mono",
    "Noto Sans Mono",
    "Adwaita Mono",
    "Ubuntu Mono",
    "Menlo",
    "Consolas",
];

/// Fallback families tried before the rest of the system fonts.
///
/// These cover the bulk of mixed-script text: Latin, Greek, Cyrillic and
/// common symbols (DejaVu Sans), most other scripts (Noto Sans), CJK, symbols
/// and emoji. The primary monospace face is always consulted first.
const PREFERRED_FALLBACK: &[&str] = &[
    "DejaVu Sans",
    "Noto Sans",
    "Noto Sans CJK JP",
    "Noto Sans Symbols 2",
    "Noto Sans Symbols",
    "Noto Color Emoji",
];

pub struct FontSet {
    db: Database,
    faces: Vec<Face>,
    face_ids: HashMap<ID, usize>,
    family: String,
    regular: usize,
    bold: usize,
    italic: usize,
    bold_italic: usize,
    fallback_ids: Vec<ID>,
    char_face: HashMap<(char, bool, bool), usize>,
    glyph_cache: HashMap<(usize, u16, bool), Option<Glyph>>,
    /// Shaped runs keyed by style and text. Cleared whenever atlas UVs are
    /// invalidated by an overflow reset.
    shape_cache: HashMap<TextStyle, HashMap<String, Arc<Vec<ShapedGlyph>>>>,
    scale_ctx: ScaleContext,
    emboldener: Emboldener,
    shape_ctx: ShapeContext,
    atlas: Atlas,
    px: f32,
    ligatures: bool,
    bold_synthetic: bool,
    /// Skip glyphs that do not fit in the atlas instead of clearing it. Used
    /// for the final attempt to build a frame that is larger than the atlas.
    skip_missing_glyphs: bool,
    metrics: CellMetrics,
}

impl FontSet {
    pub fn new(config: &FontConfig) -> Result<Self, FontError> {
        let px = config.size.clamp(6.0, 96.0);
        let line_height = config.line_height.clamp(0.7, 3.0);

        let mut db = Database::new();
        db.load_system_fonts();

        let preferred = |name: &str| {
            db.query(&Query {
                families: &[Family::Name(name)],
                weight: Weight::NORMAL,
                stretch: Stretch::Normal,
                style: DbStyle::Normal,
            })
            .is_some()
        };
        let configured = config
            .family
            .as_deref()
            .filter(|name| !name.is_empty() && *name != "monospace")
            .filter(|name| preferred(name));
        let chosen = configured.map(str::to_owned).or_else(|| {
            PREFERRED_MONOSPACE
                .iter()
                .find(|name| preferred(name))
                .map(|name| (*name).to_owned())
        });

        let regular_id = chosen
            .as_deref()
            .and_then(|name| {
                db.query(&Query {
                    families: &[Family::Name(name)],
                    weight: Weight::NORMAL,
                    stretch: Stretch::Normal,
                    style: DbStyle::Normal,
                })
            })
            .or_else(|| {
                db.query(&Query {
                    families: &[Family::Monospace],
                    weight: Weight::NORMAL,
                    stretch: Stretch::Normal,
                    style: DbStyle::Normal,
                })
            })
            .ok_or(FontError::NoFonts)?;

        // Stick to the resolved family for the other styles so a missing
        // bold face does not silently switch to a different typeface.
        let family = db
            .face(regular_id)
            .and_then(|face| face.families.first().map(|entry| entry.0.clone()))
            .unwrap_or_default();
        let variant = |weight: Weight, style: DbStyle| {
            db.query(&Query {
                families: &[Family::Name(&family)],
                weight,
                stretch: Stretch::Normal,
                style,
            })
        };
        let bold_id = variant(Weight::BOLD, DbStyle::Normal).unwrap_or(regular_id);
        let italic_id = variant(Weight::NORMAL, DbStyle::Italic)
            .or_else(|| variant(Weight::NORMAL, DbStyle::Oblique))
            .unwrap_or(regular_id);
        let bold_italic_id = variant(Weight::BOLD, DbStyle::Italic)
            .or_else(|| variant(Weight::BOLD, DbStyle::Oblique))
            .unwrap_or(bold_id);

        let mut faces = Vec::new();
        let mut face_ids = HashMap::default();

        let regular = load_face(&mut db, &mut faces, &mut face_ids, regular_id);
        let bold = load_face(&mut db, &mut faces, &mut face_ids, bold_id);
        let italic = load_face(&mut db, &mut faces, &mut face_ids, italic_id);
        let bold_italic = load_face(&mut db, &mut faces, &mut face_ids, bold_italic_id);

        let mut fallback_ids: Vec<ID> = db
            .faces()
            .map(|face| face.id)
            .filter(|id| !face_ids.contains_key(id))
            .collect();
        // Every character missing from the primary face used to probe the
        // system faces in fontdb order. With a few hundred installed faces
        // that made the first pass over mixed-script text (and the vtebench
        // unicode sweep in particular) spend most of its time in coverage
        // checks. Try broad-coverage families first and prefer their regular
        // upright face; the rest keeps the original order.
        fallback_ids.sort_by_key(|id| {
            let Some(face) = db.face(*id) else {
                return (usize::MAX, u16::MAX, u8::MAX);
            };
            let family = PREFERRED_FALLBACK
                .iter()
                .position(|name| face.families.iter().any(|(family, _)| family == name))
                .unwrap_or(PREFERRED_FALLBACK.len());
            let weight = face.weight.0.abs_diff(400);
            let style = match face.style {
                DbStyle::Normal => 0,
                DbStyle::Oblique => 1,
                DbStyle::Italic => 2,
            };
            (family, weight, style)
        });

        let bold_synthetic = bold_id == regular_id;

        let atlas = Atlas::new();
        let metrics = {
            let face = &faces[regular];
            let font = face.font().ok_or(FontError::NoFonts)?;
            let m = font.metrics(&[]).scale(px);
            let glyph_metrics = font.glyph_metrics(&[]).scale(px);
            let raw_height = m.ascent + m.descent;
            let cell_height = (raw_height * line_height).round().max(px);
            let baseline = ((cell_height - raw_height) * 0.5 + m.ascent).round();
            let mut advance = glyph_metrics.advance_width(font.charmap().map('M'));
            if !advance.is_finite() || advance <= 0.0 {
                advance = if m.average_width > 0.0 {
                    m.average_width
                } else {
                    px * 0.6
                };
            }
            CellMetrics {
                width: advance.round().max(1.0),
                height: cell_height.max(1.0),
                baseline,
                underline_offset: m.underline_offset.round().max(1.0),
                underline_thickness: m.stroke_size.round().max(1.0),
                strikeout_offset: m.strikeout_offset.round().max(1.0),
            }
        };

        Ok(Self {
            db,
            faces,
            face_ids,
            family,
            regular,
            bold,
            italic,
            bold_italic,
            fallback_ids,
            char_face: HashMap::default(),
            glyph_cache: HashMap::default(),
            shape_cache: HashMap::default(),
            scale_ctx: ScaleContext::new(),
            emboldener: Emboldener::default(),
            shape_ctx: ShapeContext::new(),
            atlas,
            px,
            ligatures: config.ligatures,
            bold_synthetic,
            skip_missing_glyphs: false,
            metrics,
        })
    }

    pub fn metrics(&self) -> CellMetrics {
        self.metrics
    }

    /// The family that was actually resolved for regular text.
    pub fn family(&self) -> &str {
        &self.family
    }

    pub fn atlas(&self) -> &Atlas {
        &self.atlas
    }

    /// The atlas for callers that add their own pixels, such as images.
    pub fn atlas_mut(&mut self) -> &mut Atlas {
        &mut self.atlas
    }

    /// Reset the atlas and drop the cached glyphs, whose UVs point into it.
    pub fn clear_atlas(&mut self) {
        self.atlas.clear();
        self.glyph_cache.clear();
        self.shape_cache.clear();
    }

    /// Skip glyphs that do not fit in the atlas instead of resetting it.
    ///
    /// This is a last-resort mode for frames that cannot fit even in a fresh
    /// atlas: dropping a few glyphs is better than clearing the atlas while
    /// earlier quads still reference its old contents.
    pub fn set_skip_missing_glyphs(&mut self, skip: bool) {
        self.skip_missing_glyphs = skip;
        if !skip {
            // Runs shaped while glyphs were being skipped may be missing
            // glyphs, so do not reuse them after the atlas has room again.
            self.shape_cache.clear();
        }
    }

    pub fn take_atlas_dirty(&mut self) -> Option<DirtyRect> {
        self.atlas.take_dirty()
    }

    pub fn font_px(&self) -> f32 {
        self.px
    }

    fn style_face(&self, style: TextStyle) -> usize {
        match (style.bold, style.italic) {
            (true, true) => self.bold_italic,
            (true, false) => self.bold,
            (false, true) => self.italic,
            (false, false) => self.regular,
        }
    }

    fn face_has_char(&self, face_idx: usize, ch: char) -> bool {
        self.faces[face_idx].has_char(ch)
    }

    fn find_fallback(&mut self, ch: char) -> Option<usize> {
        // Borrow one id at a time instead of cloning the whole fallback list:
        // with hundreds of system faces and tens of thousands of distinct
        // characters the clone used to allocate a lot for no reason.
        for i in 0..self.fallback_ids.len() {
            let id = self.fallback_ids[i];
            let idx = if let Some(&idx) = self.face_ids.get(&id) {
                idx
            } else {
                load_face(&mut self.db, &mut self.faces, &mut self.face_ids, id)
            };
            if self.face_has_char(idx, ch) {
                return Some(idx);
            }
        }
        None
    }

    fn face_for_char(&mut self, ch: char, style: TextStyle) -> usize {
        let key = (ch, style.bold, style.italic);
        if let Some(&idx) = self.char_face.get(&key) {
            return idx;
        }
        let style_idx = self.style_face(style);
        let mut chosen = style_idx;
        if !self.face_has_char(style_idx, ch)
            && let Some(fallback) = self.find_fallback(ch)
        {
            chosen = fallback;
        }
        self.char_face.insert(key, chosen);
        chosen
    }

    fn synthetic_bold(&self, style: TextStyle, face_idx: usize) -> bool {
        style.bold && self.bold_synthetic && face_idx == self.style_face(style)
    }

    fn rasterize(
        &mut self,
        face_idx: usize,
        glyph_id: GlyphId,
        synthetic_bold: bool,
    ) -> Option<Glyph> {
        let key = (face_idx, glyph_id, synthetic_bold);
        if let Some(cached) = self.glyph_cache.get(&key) {
            return *cached;
        }

        let image = {
            let face = &self.faces[face_idx];
            let font = face.font()?;
            // Grid-fitting keeps stems and box-drawing lines on the pixel
            // grid, which is what makes the primary monospace face look
            // sharp. It also costs 3-45x more per cold glyph (Hack: 114 µs
            // against 2.5 µs), so fallback faces skip it: scripts and symbol
            // fonts gain little from hinting and dominate mixed-script text.
            let hinted = face_idx == self.regular
                || face_idx == self.bold
                || face_idx == self.italic
                || face_idx == self.bold_italic;
            let mut scaler = self
                .scale_ctx
                .builder(font)
                .size(self.px)
                .hint(hinted)
                .build();
            if synthetic_bold {
                Render::new(&[
                    Source::ColorOutline(0),
                    Source::ColorBitmap(StrikeWith::BestFit),
                ])
                .render(&mut scaler, glyph_id)
                .or_else(|| {
                    self.emboldener
                        .render(&mut scaler, glyph_id, (self.px * 0.035).max(0.3))
                })
            } else {
                let mut render = Render::new(&[
                    Source::ColorOutline(0),
                    Source::ColorBitmap(StrikeWith::BestFit),
                    Source::Outline,
                ]);
                render.format(Format::Alpha);
                render.render(&mut scaler, glyph_id)
            }
        };

        let image = image?;
        let width = image.placement.width;
        let height = image.placement.height;
        if width == 0 || height == 0 {
            self.glyph_cache.insert(key, None);
            return None;
        }

        let mut uv = match image.content {
            swash::scale::image::Content::Color => {
                self.atlas.insert_rgba(width, height, &image.data)
            }
            _ => self.atlas.insert_mask(width, height, &image.data),
        };

        if uv.is_none() {
            if self.skip_missing_glyphs {
                // The frame itself is larger than the atlas. Keep the frame
                // consistent and leave this glyph out instead of resetting
                // the atlas in the middle of it. Do not cache the miss: once
                // the atlas has room again, the glyph should be drawn.
                return None;
            }
            // Atlas full: start over. Glyph ids stay valid, the cache does not.
            self.atlas.clear();
            self.glyph_cache.clear();
            self.shape_cache.clear();
            uv = match image.content {
                swash::scale::image::Content::Color => {
                    self.atlas.insert_rgba(width, height, &image.data)
                }
                _ => self.atlas.insert_mask(width, height, &image.data),
            };
        }

        let is_color = matches!(image.content, swash::scale::image::Content::Color);
        let glyph = uv.map(|uv| Glyph {
            uv,
            width: width as f32,
            height: height as f32,
            left: image.placement.left as f32,
            top: image.placement.top as f32,
            is_color,
        });
        self.glyph_cache.insert(key, glyph);
        glyph
    }

    /// Rasterize a single character, resolving fallback fonts as needed.
    pub fn glyph(&mut self, ch: char, style: TextStyle) -> Option<Glyph> {
        if ch == ' ' || ch == '\t' {
            return None;
        }
        let face_idx = self.face_for_char(ch, style);
        let glyph_id = {
            let face = &self.faces[face_idx];
            let font = face.font()?;
            let id = font.charmap().map(ch);
            if id == 0 {
                return None;
            }
            id
        };
        let synthetic = self.synthetic_bold(style, face_idx);
        self.rasterize(face_idx, glyph_id, synthetic)
    }

    /// Shape a run of cells. Glyph positions are reported relative to the
    /// run: `column` is the cell index and `x_offset` is an additional pixel
    /// offset within the cluster.
    pub fn shape(&mut self, cells: &[RunCell], style: TextStyle) -> Arc<Vec<ShapedGlyph>> {
        if cells.is_empty() {
            return Arc::new(Vec::new());
        }

        // Fast path: build the key in a stack buffer so cache hits do not
        // allocate. Terminal runs are at most a few hundred cells.
        let mut buf = [0u8; 512];
        let mut len = 0usize;
        let mut overflow = false;
        'cells: for &cell in cells {
            let mut tmp = [0u8; 4];
            for ch in [
                Some(cell.ch),
                (cell.combining != '\0').then_some(cell.combining),
            ] {
                let Some(ch) = ch else { continue };
                let bytes = ch.encode_utf8(&mut tmp).as_bytes();
                if len + bytes.len() > buf.len() {
                    overflow = true;
                    break 'cells;
                }
                buf[len..len + bytes.len()].copy_from_slice(bytes);
                len += bytes.len();
            }
        }

        let mut owned: Option<String> = None;
        if overflow {
            let text = build_shape_text(cells);
            if let Some(cached) = self
                .shape_cache
                .get(&style)
                .and_then(|m| m.get(text.as_str()))
            {
                return cached.clone();
            }
            owned = Some(text);
        } else {
            let text = std::str::from_utf8(&buf[..len]).expect("shape key is valid UTF-8");
            if let Some(cached) = self.shape_cache.get(&style).and_then(|m| m.get(text)) {
                return cached.clone();
            }
        }

        let text = match owned {
            Some(text) => text,
            None => build_shape_text(cells),
        };

        let resets = self.atlas.reset_count();
        let mut shaped = Arc::new(self.shape_uncached(cells, style, &text));
        if self.atlas.reset_count() != resets {
            // Rasterizing this run overflowed the atlas. Glyphs produced
            // before the reset have stale UVs, so shape the run again against
            // the fresh atlas instead of caching the broken result.
            self.shape_cache.clear();
            let retry_resets = self.atlas.reset_count();
            shaped = Arc::new(self.shape_uncached(cells, style, &text));
            if self.atlas.reset_count() != retry_resets {
                return shaped;
            }
        }
        if self.shape_cache.values().map(|m| m.len()).sum::<usize>() >= 2048 {
            self.shape_cache.clear();
        }
        self.shape_cache
            .entry(style)
            .or_default()
            .insert(text, shaped.clone());
        shaped
    }

    fn shape_uncached(
        &mut self,
        cells: &[RunCell],
        style: TextStyle,
        text: &str,
    ) -> Vec<ShapedGlyph> {
        if !self.ligatures || cells.len() < 2 {
            return self.shape_per_cell(cells, style);
        }

        let mut byte_to_column: Vec<(usize, usize)> = Vec::with_capacity(cells.len());
        {
            let mut offset = 0;
            for (column, &cell) in cells.iter().enumerate() {
                byte_to_column.push((offset, column));
                offset += cell.len_utf8();
            }
        }

        let style_face = self.style_face(style);
        let mut out = Vec::with_capacity(cells.len());
        let mut start = 0;
        while start < cells.len() {
            let covered = self.face_has_char(style_face, cells[start].ch);
            let mut end = start + 1;
            while end < cells.len() && self.face_has_char(style_face, cells[end].ch) == covered {
                end += 1;
            }

            if !covered {
                for (column, &cell) in cells.iter().enumerate().take(end).skip(start) {
                    if let Some(glyph) = self.glyph(cell.ch, style) {
                        out.push(ShapedGlyph {
                            column,
                            glyph,
                            x_offset: 0.0,
                        });
                    }
                }
                start = end;
                continue;
            }

            let byte_start = byte_to_column[start].0;
            let byte_end = byte_to_column
                .get(end)
                .map(|entry| entry.0)
                .unwrap_or(text.len());
            let slice = &text[byte_start..byte_end];
            let mut clusters: Vec<ShapedCluster> = Vec::with_capacity(end - start);

            {
                let face = &self.faces[style_face];
                if let Some(font) = face.font() {
                    let mut shaper = self.shape_ctx.builder(font).size(self.px).build();
                    shaper.add_str(slice);
                    shaper.shape_with(|cluster| {
                        let source_start = byte_start + cluster.source.start as usize;
                        let source_end = byte_start + cluster.source.end as usize;
                        let glyphs = cluster
                            .glyphs
                            .iter()
                            .map(|glyph| (glyph.id, glyph.x, glyph.advance))
                            .collect();
                        clusters.push((source_start, source_end, glyphs));
                    });
                }
            }

            // A ligature is only usable in a terminal when its advance fills
            // the cells it replaces. General-purpose fonts sometimes have a
            // single-cell `fl` ligature, which would leave a gap before the
            // next character. Fall back to cell-by-cell layout in that case.
            let fits = clusters.iter().all(|(first_byte, last_byte, glyphs)| {
                let first = byte_column(&byte_to_column, *first_byte, start);
                let last = byte_column(&byte_to_column, *last_byte, end);
                let span: f32 = cells[first..last]
                    .iter()
                    .map(|cell| cell.width as f32)
                    .sum();
                let advance: f32 = glyphs.iter().map(|glyph| glyph.2).sum();
                ligature_fits(span, advance, self.metrics.width)
            });
            if !fits {
                return self.shape_per_cell(cells, style);
            }

            for (cluster_start, _, glyphs) in clusters {
                let column = byte_column(&byte_to_column, cluster_start, start);
                let synthetic = self.synthetic_bold(style, style_face);
                for (glyph_id, x_offset, _) in glyphs {
                    if let Some(glyph) = self.rasterize(style_face, glyph_id, synthetic) {
                        out.push(ShapedGlyph {
                            column,
                            glyph,
                            x_offset,
                        });
                    }
                }
            }

            start = end;
        }
        out
    }

    fn shape_per_cell(&mut self, cells: &[RunCell], style: TextStyle) -> Vec<ShapedGlyph> {
        let mut out = Vec::with_capacity(cells.len());
        for (column, &cell) in cells.iter().enumerate() {
            if cell.combining == '\0' {
                if let Some(glyph) = self.glyph(cell.ch, style) {
                    out.push(ShapedGlyph {
                        column,
                        glyph,
                        x_offset: 0.0,
                    });
                }
                continue;
            }
            // Shape base and mark together so the mark lands on the glyph.
            let face_idx = self.face_for_char(cell.ch, style);
            let synthetic = self.synthetic_bold(style, face_idx);
            let mut text = String::new();
            cell.push_to(&mut text);
            let mut glyphs = Vec::new();
            {
                let face = &self.faces[face_idx];
                if let Some(font) = face.font() {
                    let mut shaper = self.shape_ctx.builder(font).size(self.px).build();
                    shaper.add_str(&text);
                    shaper.shape_with(|cluster| {
                        for glyph in cluster.glyphs {
                            glyphs.push((glyph.id, glyph.x));
                        }
                    });
                }
            }
            for (id, x_offset) in glyphs {
                if let Some(glyph) = self.rasterize(face_idx, id, synthetic) {
                    out.push(ShapedGlyph {
                        column,
                        glyph,
                        x_offset,
                    });
                }
            }
        }
        out
    }
}

/// Map a byte offset inside a shaped run to its cell index.
fn byte_column(byte_to_column: &[(usize, usize)], byte: usize, fallback: usize) -> usize {
    byte_to_column
        .binary_search_by_key(&byte, |entry| entry.0)
        .map(|idx| byte_to_column[idx].1)
        .unwrap_or(fallback)
}

/// A ligature may replace multiple cells only if its advance covers them.
fn ligature_fits(span: f32, advance: f32, cell_width: f32) -> bool {
    span <= 1.5 || (advance - span * cell_width).abs() <= cell_width * 0.3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_ligatures_that_do_not_fill_their_cells() {
        // Nimbus Mono PS substitutes a one-cell-wide `fl` ligature for two
        // cells; that must not be used in a cell grid.
        assert!(!ligature_fits(2.0, 8.4, 8.0));
        assert!(!ligature_fits(3.0, 16.0, 8.0));
        // Programming fonts have ligatures sized for the grid.
        assert!(ligature_fits(1.0, 8.4, 8.0));
        assert!(ligature_fits(2.0, 16.8, 8.0));
        assert!(ligature_fits(3.0, 24.8, 8.0));
    }

    #[test]
    fn caches_shaped_runs() {
        let Ok(mut fonts) = FontSet::new(&FontConfig::default()) else {
            return;
        };
        let cells: Vec<RunCell> = "office".chars().map(|ch| RunCell::new(ch, 1)).collect();
        let first = fonts.shape(&cells, TextStyle::default());
        let second = fonts.shape(&cells, TextStyle::default());
        assert!(std::sync::Arc::ptr_eq(&first, &second));

        let bold = fonts.shape(
            &cells,
            TextStyle {
                bold: true,
                italic: false,
            },
        );
        assert!(!std::sync::Arc::ptr_eq(&first, &bold));
    }
}
