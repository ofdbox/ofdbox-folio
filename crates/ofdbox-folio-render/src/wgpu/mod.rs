//! wgpu compute backend.
//!
//! Paths and strokes are rasterized by a compute pass; text glyphs and images are
//! drawn by small render pipelines on top. Blend modes and unsupported paint
//! combinations fall back to the CPU renderer.

#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
mod atlas;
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
    MemoryHints, WgpuBackend, WgpuCacheStats, WgpuCapabilities, WgpuContext, WgpuContextOptions,
    WgpuOptions, WgpuTarget, live_targets,
};
