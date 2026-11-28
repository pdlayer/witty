//! Renderers for witty: Vulkan first, software fallback.

pub mod cpu;
pub mod frame;
pub mod gpu;

pub use cpu::CpuRenderer;
pub use frame::{
    CursorTrail, Frame, FrameBuilder, FrameOptions, Highlight, Quad, SETTLE_DURATION, SearchBar,
    Selection, Settling, TRAIL_DURATION, TRAIL_THRESHOLD,
};
pub use gpu::GpuRenderer;
