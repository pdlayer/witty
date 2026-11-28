//! Font discovery, shaping and rasterization for witty.

pub mod atlas;
pub mod font;

pub use atlas::{ATLAS_SIZE, Atlas, DirtyRect};
pub use font::{
    CellMetrics, FontConfig, FontError, FontSet, Glyph, RunCell, ShapedGlyph, TextStyle,
};
