//! Renderers for witty: Vulkan first, software fallback.

pub mod cpu;
pub mod frame;
pub mod gpu;
mod icons;

pub use cpu::CpuRenderer;
pub use frame::{
    COPY_FLASH_DURATION, CopyFlash, CursorTrail, DUST_DURATION, DustCell, Frame, FrameBuilder,
    FrameOptions, Highlight, Quad, SETTLE_DURATION, SearchBar, Selection, Settling, Titlebar,
    TitlebarButton, TrailQuad,
};
pub use gpu::GpuRenderer;
