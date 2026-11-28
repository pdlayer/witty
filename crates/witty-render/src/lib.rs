//! Renderers for witty: Vulkan first, software fallback.

pub mod cpu;
pub mod frame;
pub mod gpu;

pub use cpu::CpuRenderer;
pub use frame::{Frame, FrameBuilder, FrameOptions, Highlight, Quad, SearchBar, Selection};
pub use gpu::GpuRenderer;
