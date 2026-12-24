//! wgpu compute backend.
//!
//! Paths and strokes are rasterized by a compute pass; text glyphs, images and
//! offscreen layer composition are drawn by small render pipelines on top. A
//! scene planner keeps all prepared commands (including layers, masks, tiling,
//! knockout groups, shadows and nested clips) on the GPU.

#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
mod atlas;
#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
mod compositor;
#[cfg(not(any(feature = "wgpu27", feature = "wgpu30")))]
mod disabled;
#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
mod enabled;
#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
mod image;
#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
mod text;

#[cfg(not(any(feature = "wgpu27", feature = "wgpu30")))]
pub use disabled::WgpuBackend;
#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
pub use enabled::{
    MemoryHints, WgpuBackend, WgpuCacheStats, WgpuCapabilities, WgpuCapture, WgpuContext,
    WgpuContextOptions, WgpuOptions, WgpuReadback, WgpuTarget, live_targets,
};
