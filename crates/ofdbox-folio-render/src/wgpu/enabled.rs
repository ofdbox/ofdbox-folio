//! wgpu compute backend for path compositing, text and images.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex, Weak};

#[cfg(all(feature = "wgpu30", not(feature = "wgpu27")))]
use wgpu as wgpu_lib;
#[cfg(feature = "wgpu27")]
use wgpu27 as wgpu_lib;

use owned_ttf_parser::{AsFaceRef, OwnedFace};

use ofdbox_folio_ir::{
    Diagnostic, DiagnosticCode, GradientExtend, GradientStop, ImageAsset, LinearGradient, Matrix,
    Paint, Path, Point, RadialGradient, RadialShading, Rgba, Scene, Size, StrokeStyle,
    apply_image_effects,
};

use crate::RenderError;
use crate::cache_budget::{CacheBudget, SharedByteCache};
use crate::image::{decode_image, decode_image_tier};
use crate::prepared::{PreparedScene, RenderCommand, ShadowPaint, scene_fingerprint};
use crate::renderer::RenderCacheStats;

use super::atlas::{GlyphInstance, GlyphVariant, GpuAtlas, glyph_pixel_size};
use super::compositor::Compositor;
use super::image::ImagePipeline;
use super::text::TextPipeline;

mod scene;

#[derive(Clone, Copy)]
struct DrawPath {
    start: u32,
    count: u32,
    rule: u32,
    /// 0 = fill, 1 = stroke.
    geometry: u32,
    /// 0 = solid, 1 = linear, 2 = radial.
    paint: u32,
    color: [f32; 4],
    width: f32,
    clip_range_start: u32,
    clip_range_count: u32,
    _clip_pad: u32,
    end_color: [f32; 4],
    gradient: [f32; 4],
    /// Radial start center and radius in page pixels / source units.
    radial_start: [f32; 4],
    /// Radial end center and radius in page pixels / source units.
    radial_end: [f32; 4],
    /// Inverse ellipse/path matrix mapping page pixels to gradient space.
    ellipse: [f32; 4],
    /// `[parameter_start, parameter_end, frequency, extend]`.
    shading: [f32; 4],
    /// First stop in the shared gradient-stop buffer.
    stop_start: u32,
    /// Number of color stops in the shared gradient-stop buffer.
    stop_count: u32,
    /// Pixel-space bounds `(min_x, min_y, max_x, max_y)`.
    bbox: [f32; 4],
}

/// Paint fields for GPU fill and stroke paths.
#[derive(Clone, Copy)]
struct PathPaint {
    paint: u32,
    color: [f32; 4],
    end_color: [f32; 4],
    gradient: [f32; 4],
    radial_start: [f32; 4],
    radial_end: [f32; 4],
    ellipse: [f32; 4],
    shading: [f32; 4],
    stop_start: u32,
    stop_count: u32,
}

impl Default for PathPaint {
    fn default() -> Self {
        Self {
            paint: 0,
            color: [0.0; 4],
            end_color: [0.0; 4],
            gradient: [0.0; 4],
            radial_start: [0.0; 4],
            radial_end: [0.0; 4],
            ellipse: [1.0, 0.0, 0.0, 1.0],
            shading: [0.0; 4],
            stop_start: 0,
            stop_count: 0,
        }
    }
}

/// A wgpu device context.
pub struct WgpuContext {
    id: u64,
    device: wgpu_lib::Device,
    queue: wgpu_lib::Queue,
    device_lost: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

static NEXT_CONTEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Options for creating an embedded wgpu context.
pub use wgpu_lib::MemoryHints;

#[derive(Clone, Debug)]
/// Options applied when the embedded wgpu context is created.
pub struct WgpuContextOptions {
    /// Enabled backends.
    pub backends: wgpu_lib::Backends,
    /// Instance flags; empty by default so embedded rendering does not enable
    /// backend debug/validation layers.
    pub flags: wgpu_lib::InstanceFlags,
    /// Device memory allocation strategy hint.
    pub memory_hints: wgpu_lib::MemoryHints,
}

impl Default for WgpuContextOptions {
    fn default() -> Self {
        Self {
            backends: wgpu_lib::Backends::all(),
            flags: wgpu_lib::InstanceFlags::empty(),
            memory_hints: wgpu_lib::MemoryHints::Performance,
        }
    }
}

impl WgpuContext {
    /// Creates the default adapter and device without backend debug layers.
    pub async fn new() -> Result<Self, RenderError> {
        Self::new_with(WgpuContextOptions::default()).await
    }

    /// Creates an adapter and device with explicit instance options.
    pub async fn new_with(options: WgpuContextOptions) -> Result<Self, RenderError> {
        #[cfg(feature = "wgpu30")]
        let descriptor = {
            let mut descriptor = wgpu_lib::InstanceDescriptor::new_without_display_handle();
            descriptor.backends = options.backends;
            descriptor.flags = options.flags;
            descriptor
        };
        #[cfg(feature = "wgpu27")]
        let descriptor = wgpu_lib::InstanceDescriptor {
            backends: options.backends,
            flags: options.flags,
            ..Default::default()
        };
        #[cfg(feature = "wgpu30")]
        let instance = wgpu_lib::Instance::new(descriptor);
        #[cfg(feature = "wgpu27")]
        let instance = wgpu_lib::Instance::new(&descriptor);
        let adapter = instance
            .request_adapter(&wgpu_lib::RequestAdapterOptions::default())
            .await
            .map_err(|error| RenderError::Backend(format!("wgpu adapter: {error}")))?;
        let (device, queue) = adapter
            .request_device(&wgpu_lib::DeviceDescriptor {
                label: Some("ofdbox-wgpu"),
                memory_hints: options.memory_hints,
                ..Default::default()
            })
            .await
            .map_err(|error| RenderError::Backend(format!("wgpu device: {error}")))?;
        let device_lost = std::sync::Arc::new(std::sync::Mutex::new(None));
        install_device_lost_handler(&device, &device_lost);
        Ok(Self {
            id: NEXT_CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            device,
            queue,
            device_lost,
        })
    }

    /// Creates a context using wgpu environment variables for instance flags.
    ///
    /// Standalone tools may use this to opt into validation or backend
    /// selection; embedded renderers should prefer [`Self::new`].
    pub async fn new_from_env() -> Result<Self, RenderError> {
        #[cfg(feature = "wgpu30")]
        let descriptor = wgpu_lib::InstanceDescriptor::new_without_display_handle_from_env();
        #[cfg(feature = "wgpu27")]
        let descriptor = wgpu_lib::InstanceDescriptor::from_env_or_default();
        #[cfg(feature = "wgpu30")]
        let instance = wgpu_lib::Instance::new(descriptor);
        #[cfg(feature = "wgpu27")]
        let instance = wgpu_lib::Instance::new(&descriptor);
        let adapter = instance
            .request_adapter(&wgpu_lib::RequestAdapterOptions::default())
            .await
            .map_err(|error| RenderError::Backend(format!("wgpu adapter: {error}")))?;
        let (device, queue) = adapter
            .request_device(&wgpu_lib::DeviceDescriptor {
                label: Some("ofdbox-wgpu-env"),
                memory_hints: wgpu_lib::MemoryHints::Performance,
                ..Default::default()
            })
            .await
            .map_err(|error| RenderError::Backend(format!("wgpu device: {error}")))?;
        let device_lost = std::sync::Arc::new(std::sync::Mutex::new(None));
        install_device_lost_handler(&device, &device_lost);
        Ok(Self {
            id: NEXT_CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            device,
            queue,
            device_lost,
        })
    }

    /// Creates the context in a blocking manner.
    pub fn new_blocking() -> Result<Self, RenderError> {
        pollster::block_on(Self::new())
    }

    /// Creates a context from explicit options in a blocking manner.
    pub fn new_blocking_with_options(options: WgpuContextOptions) -> Result<Self, RenderError> {
        pollster::block_on(Self::new_with(options))
    }

    /// Creates the context from environment variables in a blocking manner.
    pub fn new_blocking_from_env() -> Result<Self, RenderError> {
        pollster::block_on(Self::new_from_env())
    }

    /// Reuses a device and queue already created externally.
    ///
    /// When the display core is attached to a UI framework (such as
    /// dioxus-native/anyrender), the framework's wgpu device must be reused to
    /// avoid creating a second GPU context in the same process or being unable to
    /// share textures.
    pub fn from_device_queue(device: wgpu_lib::Device, queue: wgpu_lib::Queue) -> Self {
        Self {
            id: NEXT_CONTEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            device,
            queue,
            device_lost: std::sync::Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Installs a device-lost handler on an externally owned device.
    ///
    /// This replaces any callback the host already installed, so shared
    /// contexts should call it only when the host does not provide one.
    pub fn enable_device_lost_tracking(&self) {
        install_device_lost_handler(&self.device, &self.device_lost);
    }

    /// Takes the last device-lost message, if any.
    pub fn take_device_lost(&self) -> Option<String> {
        self.device_lost
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    /// The device reference.
    pub fn device(&self) -> &wgpu_lib::Device {
        &self.device
    }

    /// The queue reference.
    pub fn queue(&self) -> &wgpu_lib::Queue {
        &self.queue
    }
}

fn install_device_lost_handler(
    device: &wgpu_lib::Device,
    slot: &std::sync::Arc<std::sync::Mutex<Option<String>>>,
) {
    let slot = std::sync::Arc::clone(slot);
    device.set_device_lost_callback(move |_reason, message| {
        *slot.lock().unwrap_or_else(|error| error.into_inner()) = Some(message);
    });
}

/// Resource limits for a wgpu backend.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WgpuOptions {
    /// Byte budget for decoded image textures.
    pub max_image_cache_bytes: usize,
    /// Maximum number of cached GPU tile plans before the cache is cleared.
    pub max_tile_cache_entries: usize,
    /// Maximum number of prepared scenes retained across tiles.
    pub max_prepared_scenes: usize,
    /// Maximum number of cached glyph outlines.
    pub max_glyph_cache_entries: usize,
    /// Glyph atlas edge length in pixels.
    pub atlas_size: u32,
    /// Number of glyph atlas array layers.
    pub atlas_layers: u32,
    /// Evict least-recently-used glyphs at frame start while the packed fraction
    /// of the atlas is above this value.
    pub atlas_reset_threshold: f32,
}

/// Detailed cache occupancy for a wgpu backend.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct WgpuCacheStats {
    /// Cached glyph outlines.
    pub glyphs: usize,
    /// Cached GPU tile plans.
    pub tiles: usize,
    /// Cached prepared scenes.
    pub prepared_scenes: usize,
    /// Cached image textures.
    pub images: usize,
    /// Image texture bytes.
    pub image_bytes: usize,
    /// Fraction of the glyph atlas area currently packed.
    pub atlas_occupancy: f32,
    /// Parsed font faces retained by the renderer.
    pub font_faces: usize,
    /// Font content hashes retained by the renderer.
    pub font_hashes: usize,
    /// Live offscreen targets.
    pub live_targets: usize,
    /// Draw runs seen by the path renderer.
    pub render_runs: u64,
    /// Path runs seen by the path renderer.
    pub path_runs: u64,
    /// Decoration runs seen by the path renderer.
    pub decor_runs: u64,
    /// Compute passes recorded.
    pub compute_passes: u64,
    /// Render passes recorded, including the clear pass.
    pub render_passes: u64,
    /// Clear-only render passes.
    pub clear_passes: u64,
    /// Compute dispatches recorded.
    pub dispatches: u64,
    /// Draw calls recorded inside decoration passes.
    pub draws: u64,
}

impl Default for WgpuOptions {
    fn default() -> Self {
        Self {
            max_image_cache_bytes: 64 * 1024 * 1024,
            max_tile_cache_entries: 64,
            max_prepared_scenes: 8,
            max_glyph_cache_entries: 16_384,
            atlas_size: 4096,
            atlas_layers: 4,
            atlas_reset_threshold: 0.9,
        }
    }
}

/// Current wgpu capabilities.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WgpuCapabilities {
    /// Solid-color paths.
    pub solid_paths: bool,
    /// Solid and gradient strokes for paths and text.
    pub strokes: bool,
    /// Linear gradients.
    pub linear_gradients: bool,
    /// Radial gradients.
    pub radial_gradients: bool,
    /// Clip paths.
    pub clips: bool,
    /// Text glyph fills and strokes drawn from a glyph atlas.
    pub text_outlines: bool,
    /// Images.
    pub images: bool,
    /// Blend modes.
    pub blend_modes: bool,
}

impl WgpuCapabilities {
    fn base_supported(&self) -> bool {
        self.solid_paths
            && self.strokes
            && self.linear_gradients
            && self.radial_gradients
            && self.clips
            && self.text_outlines
            && self.images
            && self.blend_modes
    }

    /// Whether soft masks (alpha/luminosity coverage and transfer tables) are
    /// supported. This requires the same device limits as the base pipelines.
    pub fn supports_soft_masks(&self) -> bool {
        self.base_supported()
    }

    /// Whether knockout groups are supported.
    pub fn supports_knockout_groups(&self) -> bool {
        self.base_supported()
    }

    /// Whether tiling patterns are supported.
    pub fn supports_tiling_patterns(&self) -> bool {
        self.base_supported()
    }

    /// Whether drop shadows are supported.
    pub fn supports_drop_shadows(&self) -> bool {
        self.base_supported()
    }

    /// Whether non-isolated transparency groups inherit their backdrop.
    pub fn supports_isolated_groups(&self) -> bool {
        self.base_supported()
    }
}

/// A wgpu render target.
static LIVE_TARGETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Number of live WgpuTarget values (diagnostic).
pub fn live_targets() -> usize {
    LIVE_TARGETS.load(std::sync::atomic::Ordering::Relaxed)
}

/// A render target backed by a wgpu texture, view and buffers.
pub struct WgpuTarget {
    context_id: u64,
    texture: wgpu_lib::Texture,
    view: wgpu_lib::TextureView,
    width: u32,
    height: u32,
    dpi: f64,
    background: wgpu_lib::Color,
}

/// Validates target dimensions against the backend and device limits.
fn validate_target_size(context: &WgpuContext, width: u32, height: u32) -> Result<(), RenderError> {
    if width == 0 || height == 0 {
        return Err(RenderError::InvalidPage);
    }
    let device_limit = context
        .device
        .limits()
        .max_texture_dimension_2d
        .min(WgpuTarget::MAX_DIMENSION);
    let pixels = u64::from(width) * u64::from(height);
    if width > device_limit || height > device_limit || pixels > WgpuTarget::MAX_PIXELS {
        return Err(RenderError::Backend(format!(
            "wgpu target {width}x{height} exceeds supported limit ({device_limit} px per side, {} pixels)",
            WgpuTarget::MAX_PIXELS
        )));
    }
    Ok(())
}

impl Drop for WgpuTarget {
    fn drop(&mut self) {
        LIVE_TARGETS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl WgpuTarget {
    /// Maximum target width or height in pixels (also clamped by the device limit).
    pub const MAX_DIMENSION: u32 = 4096;
    /// Maximum target area in pixels.
    pub const MAX_PIXELS: u64 = 4096 * 4096;

    /// Creates a target from a device pixel size.
    ///
    /// Used when the display core rasterizes tiles: the tile size is fixed in
    /// device pixels and is no longer derived from the page's millimeter size.
    pub fn from_pixels(
        context: &WgpuContext,
        width: u32,
        height: u32,
        dpi: f64,
    ) -> Result<Self, RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidPage);
        }
        validate_target_size(context, width, height)?;
        let texture = context.device.create_texture(&wgpu_lib::TextureDescriptor {
            label: Some("ofdbox-wgpu-tile"),
            size: wgpu_lib::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu_lib::TextureDimension::D2,
            format: wgpu_lib::TextureFormat::Rgba8Unorm,
            usage: wgpu_lib::TextureUsages::STORAGE_BINDING
                | wgpu_lib::TextureUsages::RENDER_ATTACHMENT
                | wgpu_lib::TextureUsages::COPY_SRC
                | wgpu_lib::TextureUsages::COPY_DST
                | wgpu_lib::TextureUsages::TEXTURE_BINDING,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
        LIVE_TARGETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
            context_id: context.id,
            texture,
            view,
            width,
            height,
            dpi,
            background: wgpu_lib::Color::WHITE,
        })
    }

    /// Sets the clear color used before rendering.
    pub fn set_background(&mut self, color: [f64; 4]) {
        self.background = wgpu_lib::Color {
            r: color[0],
            g: color[1],
            b: color[2],
            a: color[3],
        };
    }

    /// Returns a target that clears to transparent.
    pub fn with_transparent_background(mut self) -> Self {
        self.background = wgpu_lib::Color::TRANSPARENT;
        self
    }

    /// Returns a target with an explicit clear color.
    pub fn with_background(mut self, color: [f64; 4]) -> Self {
        self.set_background(color);
        self
    }

    /// Creates a target from a caller-owned texture.
    ///
    /// The texture must be `Rgba8Unorm` and support storage texture writes plus
    /// render attachment use. A GPU copy to the display texture can then replace
    /// the CPU readback.
    pub fn from_texture(
        context: &WgpuContext,
        texture: wgpu_lib::Texture,
        dpi: f64,
    ) -> Result<Self, RenderError> {
        if texture.format() != wgpu_lib::TextureFormat::Rgba8Unorm
            || !texture
                .usage()
                .contains(wgpu_lib::TextureUsages::STORAGE_BINDING)
            || !texture
                .usage()
                .contains(wgpu_lib::TextureUsages::RENDER_ATTACHMENT)
        {
            return Err(RenderError::Backend(
                "target texture must be Rgba8Unorm with storage and render attachment usage"
                    .to_owned(),
            ));
        }
        let width = texture.width();
        let height = texture.height();
        validate_target_size(context, width, height)?;
        let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
        LIVE_TARGETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
            context_id: context.id,
            texture,
            view,
            width,
            height,
            dpi,
            background: wgpu_lib::Color::WHITE,
        })
    }

    /// Copies this target into another Rgba8Unorm texture on the same device.
    ///
    /// This is the GPU-side alternative to `read_rgba()` when the display
    /// framework owns the final texture.
    pub fn copy_to_texture(
        &self,
        context: &WgpuContext,
        destination: &wgpu_lib::Texture,
    ) -> Result<(), RenderError> {
        if context.id != self.context_id {
            return Err(RenderError::Backend(
                "target belongs to a different wgpu context".to_owned(),
            ));
        }
        if destination.format() != wgpu_lib::TextureFormat::Rgba8Unorm
            || destination.width() != self.width
            || destination.height() != self.height
        {
            return Err(RenderError::Backend(
                "destination texture must be matching Rgba8Unorm dimensions".to_owned(),
            ));
        }
        if !destination
            .usage()
            .contains(wgpu_lib::TextureUsages::COPY_DST)
        {
            return Err(RenderError::Backend(
                "destination texture needs COPY_DST usage".to_owned(),
            ));
        }
        let mut encoder =
            context
                .device
                .create_command_encoder(&wgpu_lib::CommandEncoderDescriptor {
                    label: Some("ofdbox-target-copy"),
                });
        encoder.copy_texture_to_texture(
            wgpu_lib::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            wgpu_lib::TexelCopyTextureInfo {
                texture: destination,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            wgpu_lib::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        context.queue.submit(Some(encoder.finish()));
        Ok(())
    }

    /// Creates an offscreen target from the Scene size.
    pub fn from_size(context: &WgpuContext, size: Size, dpi: f64) -> Result<Self, RenderError> {
        Self::new(context, size, dpi)
    }

    /// Creates an offscreen target from the Scene size.
    pub fn new(context: &WgpuContext, size: Size, dpi: f64) -> Result<Self, RenderError> {
        let width = (size.width / 25.4 * dpi).ceil().max(1.0) as u32;
        let height = (size.height / 25.4 * dpi).ceil().max(1.0) as u32;
        validate_target_size(context, width, height)?;
        let texture = context.device.create_texture(&wgpu_lib::TextureDescriptor {
            label: Some("ofdbox-wgpu-target"),
            size: wgpu_lib::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu_lib::TextureDimension::D2,
            format: wgpu_lib::TextureFormat::Rgba8Unorm,
            usage: wgpu_lib::TextureUsages::STORAGE_BINDING
                | wgpu_lib::TextureUsages::RENDER_ATTACHMENT
                | wgpu_lib::TextureUsages::COPY_SRC
                | wgpu_lib::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
        LIVE_TARGETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
            context_id: context.id,
            texture,
            view,
            width,
            height,
            dpi,
            background: wgpu_lib::Color::WHITE,
        })
    }

    /// Width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }
    /// Height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// The target texture (can be handed directly to a UI framework for compositing).
    pub fn texture(&self) -> &wgpu_lib::Texture {
        &self.texture
    }

    /// Texture view used as the render attachment.
    pub fn view(&self) -> &wgpu_lib::TextureView {
        &self.view
    }

    /// Device pixels per point used when this target was created.
    pub fn dpi(&self) -> f64 {
        self.dpi
    }

    /// Reads back the RGBA8 pixels into a fresh staging buffer.
    pub fn read_rgba(&self, context: &WgpuContext) -> Result<Vec<u8>, RenderError> {
        let mut readback = WgpuReadback::new(context, self.width, self.height)?;
        readback.read_target(context, self)
    }
}

/// A reusable staging buffer for GPU-to-CPU RGBA8 readback.
///
/// The buffer is sized for a fixed target width and height and can be reused
/// by repeated [`read_target`](Self::read_target) calls. Rows are copied with
/// the wgpu 256-byte row alignment and compacted on the CPU; callers cannot
/// start a second copy before the previous mapped buffer is unmapped.
pub struct WgpuReadback {
    context_id: u64,
    buffer: wgpu_lib::Buffer,
    width: u32,
    height: u32,
    padded_row_bytes: u32,
}

impl WgpuReadback {
    /// Creates a reusable readback buffer for a fixed target size.
    pub fn new(context: &WgpuContext, width: u32, height: u32) -> Result<Self, RenderError> {
        validate_target_size(context, width, height)?;
        let row = width * 4;
        let padded = row.div_ceil(wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT;
        let size = u64::from(padded) * u64::from(height);
        let limit = context.device.limits().max_buffer_size;
        if size > limit {
            return Err(RenderError::Backend(format!(
                "readback buffer needs {size} bytes (device max_buffer_size {limit})"
            )));
        }
        let buffer = context.device.create_buffer(&wgpu_lib::BufferDescriptor {
            label: Some("ofdbox-wgpu-readback"),
            size,
            usage: wgpu_lib::BufferUsages::COPY_DST | wgpu_lib::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        Ok(Self {
            context_id: context.id,
            buffer,
            width,
            height,
            padded_row_bytes: padded,
        })
    }

    /// Target width in pixels.
    pub fn width(&self) -> u32 {
        self.width
    }

    /// Target height in pixels.
    pub fn height(&self) -> u32 {
        self.height
    }

    /// Aligned bytes per row used for the texture-to-buffer copy.
    pub fn padded_row_bytes(&self) -> u32 {
        self.padded_row_bytes
    }

    fn encode_copy(
        &self,
        encoder: &mut wgpu_lib::CommandEncoder,
        target: &WgpuTarget,
    ) -> Result<(), RenderError> {
        if target.width != self.width || target.height != self.height {
            return Err(RenderError::Backend(format!(
                "readback buffer {}x{} does not match target {}x{}",
                self.width, self.height, target.width, target.height
            )));
        }
        if !target
            .texture
            .usage()
            .contains(wgpu_lib::TextureUsages::COPY_SRC)
        {
            return Err(RenderError::Backend(
                "target texture needs COPY_SRC usage for readback".to_owned(),
            ));
        }
        encoder.copy_texture_to_buffer(
            wgpu_lib::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            wgpu_lib::TexelCopyBufferInfo {
                buffer: &self.buffer,
                layout: wgpu_lib::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(self.padded_row_bytes),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu_lib::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    fn start_map(&self) -> std::sync::mpsc::Receiver<Result<(), wgpu_lib::BufferAsyncError>> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.buffer
            .slice(..)
            .map_async(wgpu_lib::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        receiver
    }

    fn reset_mapping(&self) {
        self.buffer.unmap();
    }

    fn read_mapped(&self) -> Result<Vec<u8>, RenderError> {
        #[cfg(feature = "wgpu30")]
        let mapped = match self.buffer.slice(..).get_mapped_range() {
            Ok(mapped) => mapped,
            Err(error) => {
                self.reset_mapping();
                return Err(RenderError::Backend(format!("wgpu map range: {error}")));
            }
        };
        #[cfg(feature = "wgpu27")]
        let mapped = self.buffer.slice(..).get_mapped_range();
        let mut output = Vec::with_capacity((self.width * self.height * 4) as usize);
        for row in mapped.chunks(self.padded_row_bytes as usize) {
            output.extend_from_slice(&row[..(self.width * 4) as usize]);
        }
        drop(mapped);
        self.buffer.unmap();
        Ok(output)
    }

    /// Copies a target into this buffer and blocks until compacted RGBA8 is available.
    ///
    /// The mutable borrow enforces that a readback buffer has at most one copy in
    /// flight; the buffer is unmapped and reusable when this returns.
    pub fn read_target(
        &mut self,
        context: &WgpuContext,
        target: &WgpuTarget,
    ) -> Result<Vec<u8>, RenderError> {
        if context.id != self.context_id || target.context_id != self.context_id {
            return Err(RenderError::Backend(
                "readback, target, and context must share the same wgpu device".to_owned(),
            ));
        }
        let mut encoder =
            context
                .device
                .create_command_encoder(&wgpu_lib::CommandEncoderDescriptor {
                    label: Some("ofdbox-readback-copy"),
                });
        self.encode_copy(&mut encoder, target)?;
        context.queue.submit([encoder.finish()]);
        let receiver = self.start_map();
        if let Err(error) = context.device.poll(wgpu_lib::PollType::wait_indefinitely()) {
            self.reset_mapping();
            return Err(RenderError::Backend(format!("wgpu poll: {error}")));
        }
        let mapped = match receiver.recv() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(RenderError::Backend(format!("wgpu readback: {error}"))),
            Err(_) => Err(RenderError::Backend("wgpu readback channel".to_owned())),
        };
        if let Err(error) = mapped {
            self.reset_mapping();
            return Err(error);
        }
        self.read_mapped()
    }
}

type PathLayerPool = Arc<Mutex<Vec<(u32, u32, wgpu_lib::Texture)>>>;

/// A reusable GPU target plus staging buffer for asynchronous tile capture.
///
/// One capture encodes the scene and its texture-to-buffer copy in a single
/// submission. Call [`WgpuBackend::start_capture_region`] (or a page/plan
/// variant), then either [`wait`](Self::wait) or poll [`try_wait`](Self::try_wait).
/// The target and readback buffer are reused by later captures; a second start
/// while one is in flight is rejected.
///
/// A capture can reserve a pixel margin on every side of its logical output.
/// The margin gives shadows and other sampling operations context from
/// neighboring tiles; [`try_wait`](Self::try_wait) and [`wait`](Self::wait)
/// return only the logical output rectangle. [`target`](Self::target) and
/// [`readback`](Self::readback) expose the larger padded backing resources.
pub struct WgpuCapture {
    context: Arc<WgpuContext>,
    pool: Option<PathLayerPool>,
    margin: u32,
    target: WgpuTarget,
    readback: WgpuReadback,
    receiver: Option<std::sync::mpsc::Receiver<Result<(), wgpu_lib::BufferAsyncError>>>,
    pending_resources: Option<scene::FrameResources>,
}

impl std::fmt::Debug for WgpuCapture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WgpuCapture")
            .field("width", &self.width())
            .field("height", &self.height())
            .field("margin", &self.margin)
            .field("dpi", &self.target.dpi)
            .field("in_flight", &self.is_in_flight())
            .finish_non_exhaustive()
    }
}

impl WgpuCapture {
    /// Creates a reusable capture for a fixed target size and DPI.
    ///
    /// Prefer [`WgpuBackend::create_capture`] when a backend exists so completed
    /// frames return layer textures to that backend's shared pool.
    pub fn new(
        context: Arc<WgpuContext>,
        width: u32,
        height: u32,
        dpi: f64,
    ) -> Result<Self, RenderError> {
        Self::new_with_margin(context, width, height, 0, dpi)
    }

    /// Creates a reusable capture for a logical output size plus a per-side
    /// render margin.
    ///
    /// The backing target and readback buffer are
    /// `(width + 2 * margin) x (height + 2 * margin)` pixels; capture origins
    /// are interpreted in logical tile coordinates and results are cropped to
    /// `width x height`. Use this to keep Gaussian shadows continuous across
    /// tiled captures. The padded target is still subject to the normal
    /// [`WgpuTarget`] dimension and pixel limits.
    pub fn new_with_margin(
        context: Arc<WgpuContext>,
        width: u32,
        height: u32,
        margin: u32,
        dpi: f64,
    ) -> Result<Self, RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidPage);
        }
        let side_margin = margin
            .checked_mul(2)
            .ok_or_else(|| RenderError::Backend("capture margin is too large".to_owned()))?;
        let target_width = width
            .checked_add(side_margin)
            .ok_or_else(|| RenderError::Backend("capture dimensions overflow".to_owned()))?;
        let target_height = height
            .checked_add(side_margin)
            .ok_or_else(|| RenderError::Backend("capture dimensions overflow".to_owned()))?;
        let target = WgpuTarget::from_pixels(&context, target_width, target_height, dpi)?;
        let readback = WgpuReadback::new(&context, target_width, target_height)?;
        Ok(Self {
            context,
            pool: None,
            margin,
            target,
            readback,
            receiver: None,
            pending_resources: None,
        })
    }

    /// The reusable render target.
    pub fn target(&self) -> &WgpuTarget {
        &self.target
    }

    /// Mutable target, for changing the clear color between captures.
    pub fn target_mut(&mut self) -> &mut WgpuTarget {
        &mut self.target
    }

    /// The reusable readback buffer.
    pub fn readback(&self) -> &WgpuReadback {
        &self.readback
    }

    /// Logical output width in pixels, excluding the capture margin.
    pub fn width(&self) -> u32 {
        self.target.width - 2 * self.margin
    }

    /// Logical output height in pixels, excluding the capture margin.
    pub fn height(&self) -> u32 {
        self.target.height - 2 * self.margin
    }

    /// Per-side render margin in pixels.
    pub fn margin(&self) -> u32 {
        self.margin
    }

    /// Target DPI.
    pub fn dpi(&self) -> f64 {
        self.target.dpi
    }

    /// Sets the clear color used by the next capture.
    pub fn set_background(&mut self, color: [f64; 4]) {
        self.target.set_background(color);
    }

    /// Whether a capture has been submitted and not yet completed.
    pub fn is_in_flight(&self) -> bool {
        self.receiver.is_some()
    }

    fn finish(
        &mut self,
        result: Result<(), wgpu_lib::BufferAsyncError>,
    ) -> Result<Vec<u8>, RenderError> {
        self.receiver = None;
        let outcome = match result {
            Ok(()) => match self.readback.read_mapped() {
                Ok(pixels) => Ok(self.crop_output(pixels)),
                Err(error) => Err(error),
            },
            Err(error) => {
                self.readback.reset_mapping();
                Err(RenderError::Backend(format!("wgpu readback: {error}")))
            }
        };
        if let Some(resources) = self.pending_resources.take()
            && let Some(pool) = self.pool.as_deref()
        {
            resources.recycle(pool);
        }
        outcome
    }

    fn crop_output(&self, pixels: Vec<u8>) -> Vec<u8> {
        if self.margin == 0 {
            return pixels;
        }
        let margin = self.margin as usize;
        let target_width = self.target.width as usize;
        let output_width = self.width() as usize;
        let output_height = self.height() as usize;
        let mut output = Vec::with_capacity(output_width * output_height * 4);
        for row in margin..margin + output_height {
            let start = (row * target_width + margin) * 4;
            output.extend_from_slice(&pixels[start..start + output_width * 4]);
        }
        output
    }

    fn fail_pending<T>(&mut self, error: RenderError) -> Result<T, RenderError> {
        self.receiver = None;
        self.pending_resources.take();
        self.readback.reset_mapping();
        Err(error)
    }

    fn abort_pending<T>(&mut self) -> Result<T, RenderError> {
        self.fail_pending(RenderError::Backend(
            "wgpu readback channel was disconnected".to_owned(),
        ))
    }

    /// Polls without waiting and returns compacted RGBA8 once the capture completes.
    ///
    /// Returns `Ok(None)` when no capture is in flight or the submitted work has
    /// not completed yet. The returned pixel buffer is independent of the reused
    /// staging buffer.
    pub fn try_wait(&mut self) -> Result<Option<Vec<u8>>, RenderError> {
        if self.receiver.is_none() {
            return Ok(None);
        }
        if let Err(error) = self.context.device.poll(wgpu_lib::PollType::Poll) {
            return self.fail_pending(RenderError::Backend(format!("wgpu poll: {error}")));
        }
        let received = self
            .receiver
            .as_ref()
            .expect("receiver checked above")
            .try_recv();
        match received {
            Ok(result) => self.finish(result).map(Some),
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => self.abort_pending(),
        }
    }

    /// Waits for the in-flight capture and returns compacted RGBA8 pixels.
    ///
    /// Returns an error when no capture is in flight.
    pub fn wait(&mut self) -> Result<Vec<u8>, RenderError> {
        if self.receiver.is_none() {
            return Err(RenderError::Backend("no capture is in flight".to_owned()));
        }
        if let Err(error) = self
            .context
            .device
            .poll(wgpu_lib::PollType::wait_indefinitely())
        {
            return self.fail_pending(RenderError::Backend(format!("wgpu poll: {error}")));
        }
        let received = self
            .receiver
            .as_ref()
            .expect("receiver checked above")
            .recv();
        match received {
            Ok(result) => self.finish(result),
            Err(_) => self.abort_pending(),
        }
    }
}

/// Key for the flattened-geometry cache.
type TileCacheKey = (usize, u64, (u64, u64), u32, u32);

/// Flattened edges plus draw paths for one tile.
type CachedGeometry = (Arc<scene::FramePlan>, Arc<PreparedScene>);

/// A parsed font face, keeping its font alive while the pointer key is used.
struct CachedFace {
    _font: Arc<ofdbox_folio_ir::FontAsset>,
    face: OwnedFace,
}

/// A cached glyph outline, keeping its font alive while the pointer key is used.
struct CachedGlyph {
    _font: Arc<ofdbox_folio_ir::FontAsset>,
    path: Arc<Path>,
}

/// Bounded LRU cache of parsed glyph outlines.
struct GlyphCache {
    entries: HashMap<(usize, u16), CachedGlyph>,
    order: VecDeque<(usize, u16)>,
    max_entries: usize,
}

impl GlyphCache {
    fn new(max_entries: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            max_entries,
        }
    }

    fn get(&mut self, key: (usize, u16)) -> Option<Arc<Path>> {
        let path = Arc::clone(&self.entries.get(&key)?.path);
        self.order.retain(|value| *value != key);
        self.order.push_back(key);
        Some(path)
    }

    fn insert(&mut self, key: (usize, u16), glyph: CachedGlyph) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = glyph;
            self.order.retain(|value| *value != key);
            self.order.push_back(key);
            return;
        }
        if self.max_entries == 0 {
            return;
        }
        while self.entries.len() >= self.max_entries {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, glyph);
        self.order.push_back(key);
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// A decoded image uploaded to a GPU texture.
struct CachedImage {
    _image: Arc<ImageAsset>,
    _texture: wgpu_lib::Texture,
    view: wgpu_lib::TextureView,
}

/// Image textures, optionally charged to a shared [`CacheBudget`].
type ImageCache = SharedByteCache<(usize, u32), CachedImage>;

/// One image quad in target-pixel space.
struct ImageDraw {
    origin: [f32; 2],
    x_axis: [f32; 2],
    y_axis: [f32; 2],
    alpha: f32,
    image: Arc<ImageAsset>,
    clip_range_start: u32,
    clip_range_count: u32,
    /// 0 = image, 1 = silhouette tinted by `tint`.
    mode: u32,
    tint: [f32; 4],
}

/// The wgpu compute backend.
#[derive(Default)]
struct RenderStats {
    runs: std::sync::atomic::AtomicU64,
    path_runs: std::sync::atomic::AtomicU64,
    decor_runs: std::sync::atomic::AtomicU64,
    compute_passes: std::sync::atomic::AtomicU64,
    render_passes: std::sync::atomic::AtomicU64,
    clear_passes: std::sync::atomic::AtomicU64,
    dispatches: std::sync::atomic::AtomicU64,
    draws: std::sync::atomic::AtomicU64,
}

/// Byte budget for the shared full-target path/layer texture pool.
pub const PATH_LAYER_POOL_BYTES: u64 = 64 * 1024 * 1024;

/// Returns a layer texture to the bounded shared pool.
pub(super) fn recycle_path_layer_to(
    pool: &Mutex<Vec<(u32, u32, wgpu_lib::Texture)>>,
    texture: wgpu_lib::Texture,
    width: u32,
    height: u32,
) {
    let mut pool = pool.lock().unwrap_or_else(|error| error.into_inner());
    let bytes = u64::from(width) * u64::from(height) * 4;
    let used: u64 = pool
        .iter()
        .map(|(pool_width, pool_height, _)| u64::from(*pool_width) * u64::from(*pool_height) * 4)
        .sum();
    if pool.len() < 8 && used.saturating_add(bytes) <= PATH_LAYER_POOL_BYTES {
        pool.push((width, height, texture));
    }
}

/// The wgpu compute backend that rasterizes a scene into a target.
pub struct WgpuBackend {
    context: Arc<WgpuContext>,
    pipeline: wgpu_lib::ComputePipeline,
    layout: wgpu_lib::BindGroupLayout,
    /// Font outlines keyed by `(font asset pointer, glyph id)`.
    glyph_cache: Mutex<GlyphCache>,
    /// Parsed font faces keyed by `(font asset pointer, face index)`.
    font_faces: Mutex<HashMap<(u64, u32), Arc<CachedFace>>>,
    /// Content hashes keyed by `(font pointer, face index)`.
    font_hashes: Mutex<HashMap<(usize, u32), u64>>,
    /// Already-flattened scene geometry per scene / dpi / region.
    path_cache: Mutex<HashMap<TileCacheKey, CachedGeometry>>,
    /// Backend-neutral prepared scenes, shared by all tiles of one page.
    prepared_cache: Mutex<HashMap<(usize, u64), Arc<PreparedScene>>>,
    atlas: Mutex<GpuAtlas>,
    text_pipeline: TextPipeline,
    image_pipeline: ImagePipeline,
    compositor: Compositor,
    /// Decoded image textures keyed by `ImageAsset` pointer.
    image_cache: Arc<Mutex<ImageCache>>,
    image_sampler: wgpu_lib::Sampler,
    /// Reusable full-target path-layer textures, keyed by dimensions.
    path_layer_pool: Arc<Mutex<Vec<(u32, u32, wgpu_lib::Texture)>>>,
    render_stats: RenderStats,
    /// Diagnostics emitted since the last `take_diagnostics` call.
    diagnostics: Mutex<Vec<Diagnostic>>,
    /// Prepared scenes already inspected for diagnostics, keyed by address.
    diagnosed_prepared: Mutex<HashMap<usize, Weak<PreparedScene>>>,
    options: WgpuOptions,
}

impl std::fmt::Debug for WgpuTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WgpuTarget")
            .field("width", &self.width)
            .field("height", &self.height)
            .field("dpi", &self.dpi)
            .finish_non_exhaustive()
    }
}

impl WgpuBackend {
    /// Creates a backend; an initialized context must be supplied explicitly.
    pub fn new(context: WgpuContext) -> Result<Self, RenderError> {
        Self::new_with_options(context, WgpuOptions::default())
    }

    /// Creates a backend with explicit resource limits.
    pub fn new_with_options(
        context: WgpuContext,
        options: WgpuOptions,
    ) -> Result<Self, RenderError> {
        Self::from_shared_with_options(Arc::new(context), options)
    }

    /// Creates a backend from a shared context.
    pub fn from_shared(context: Arc<WgpuContext>) -> Result<Self, RenderError> {
        Self::from_shared_with_options(context, WgpuOptions::default())
    }

    /// Creates a backend from a shared context with explicit resource limits.
    pub fn from_shared_with_options(
        context: Arc<WgpuContext>,
        options: WgpuOptions,
    ) -> Result<Self, RenderError> {
        Self::from_shared_with_options_and_budget(context, options, None)
    }

    /// Creates a backend from a shared context whose image textures share
    /// `budget` with other backends.
    ///
    /// The local [`WgpuOptions::max_image_cache_bytes`] limit still applies; the
    /// shared budget bounds the combined footprint of every participating
    /// cache.
    pub fn from_shared_with_budget(
        context: Arc<WgpuContext>,
        budget: CacheBudget,
    ) -> Result<Self, RenderError> {
        Self::from_shared_with_options_and_budget(context, WgpuOptions::default(), Some(budget))
    }

    /// Creates a backend from a shared context with explicit resource limits
    /// and an optional shared decoded-image budget.
    pub fn from_shared_with_options_and_budget(
        context: Arc<WgpuContext>,
        options: WgpuOptions,
        budget: Option<CacheBudget>,
    ) -> Result<Self, RenderError> {
        let module = context
            .device
            .create_shader_module(wgpu_lib::ShaderModuleDescriptor {
                label: Some("ofdbox-wgpu-shader"),
                source: wgpu_lib::ShaderSource::Wgsl(Cow::Borrowed(SHADER)),
            });
        let layout =
            context
                .device
                .create_bind_group_layout(&wgpu_lib::BindGroupLayoutDescriptor {
                    label: Some("ofdbox-wgpu-bind-layout"),
                    entries: &[
                        storage_entry(0, true),
                        storage_entry(1, true),
                        storage_entry(2, true),
                        wgpu_lib::BindGroupLayoutEntry {
                            binding: 3,
                            visibility: wgpu_lib::ShaderStages::COMPUTE,
                            ty: wgpu_lib::BindingType::StorageTexture {
                                access: wgpu_lib::StorageTextureAccess::WriteOnly,
                                format: wgpu_lib::TextureFormat::Rgba8Unorm,
                                view_dimension: wgpu_lib::TextureViewDimension::D2,
                            },
                            count: None,
                        },
                        storage_entry(4, true),
                        storage_entry(5, true),
                    ],
                });
        #[cfg(feature = "wgpu30")]
        let pipeline_layout =
            context
                .device
                .create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                    label: Some("ofdbox-wgpu-pipeline-layout"),
                    bind_group_layouts: &[Some(&layout)],
                    immediate_size: 0,
                });
        #[cfg(feature = "wgpu27")]
        let pipeline_layout =
            context
                .device
                .create_pipeline_layout(&wgpu_lib::PipelineLayoutDescriptor {
                    label: Some("ofdbox-wgpu-pipeline-layout"),
                    bind_group_layouts: &[&layout],
                    push_constant_ranges: &[],
                });
        let pipeline =
            context
                .device
                .create_compute_pipeline(&wgpu_lib::ComputePipelineDescriptor {
                    label: Some("ofdbox-wgpu-pipeline"),
                    layout: Some(&pipeline_layout),
                    module: &module,
                    entry_point: Some("main"),
                    compilation_options: Default::default(),
                    cache: None,
                });
        let atlas = Mutex::new(GpuAtlas::new(
            &context.device,
            options.atlas_size.max(1024),
            options.atlas_layers,
            options.atlas_reset_threshold,
        ));
        let text_pipeline = TextPipeline::new(&context.device);
        let image_pipeline = ImagePipeline::new(&context.device);
        let compositor = Compositor::new(&context.device);
        let image_sampler = context.device.create_sampler(&wgpu_lib::SamplerDescriptor {
            label: Some("ofdbox-image-sampler"),
            address_mode_u: wgpu_lib::AddressMode::ClampToEdge,
            address_mode_v: wgpu_lib::AddressMode::ClampToEdge,
            mag_filter: wgpu_lib::FilterMode::Linear,
            min_filter: wgpu_lib::FilterMode::Linear,
            ..Default::default()
        });
        Ok(Self {
            context,
            pipeline,
            layout,
            glyph_cache: Mutex::new(GlyphCache::new(options.max_glyph_cache_entries)),
            font_faces: Mutex::new(HashMap::new()),
            font_hashes: Mutex::new(HashMap::new()),
            path_cache: Mutex::new(HashMap::new()),
            prepared_cache: Mutex::new(HashMap::new()),
            atlas,
            text_pipeline,
            image_pipeline,
            compositor,
            image_cache: SharedByteCache::new(options.max_image_cache_bytes as u64, budget),
            image_sampler,
            path_layer_pool: Arc::new(Mutex::new(Vec::new())),
            render_stats: RenderStats::default(),
            diagnostics: Mutex::new(Vec::new()),
            diagnosed_prepared: Mutex::new(HashMap::new()),
            options,
        })
    }

    /// Drops cached glyph outlines and flattened tile geometry.
    ///
    /// Call this after mutating a scene that was previously rendered: the tile
    /// cache is keyed by the scene allocation address, so reusing it for different
    /// content requires an explicit invalidation.
    pub fn clear_caches(&self) {
        self.glyph_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.font_faces
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.font_hashes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.path_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.prepared_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.diagnosed_prepared
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        SharedByteCache::clear(&self.image_cache);
        self.path_layer_pool
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
    }

    fn take_path_layer(&self, width: u32, height: u32) -> wgpu_lib::Texture {
        {
            let mut pool = self
                .path_layer_pool
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(index) = pool.iter().position(|(pool_width, pool_height, _)| {
                *pool_width == width && *pool_height == height
            }) {
                return pool.swap_remove(index).2;
            }
        }
        self.context
            .device
            .create_texture(&wgpu_lib::TextureDescriptor {
                label: Some("ofdbox-path-layer"),
                size: wgpu_lib::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu_lib::TextureDimension::D2,
                format: wgpu_lib::TextureFormat::Rgba8Unorm,
                usage: wgpu_lib::TextureUsages::STORAGE_BINDING
                    | wgpu_lib::TextureUsages::TEXTURE_BINDING
                    | wgpu_lib::TextureUsages::RENDER_ATTACHMENT
                    | wgpu_lib::TextureUsages::COPY_SRC
                    | wgpu_lib::TextureUsages::COPY_DST,
                view_formats: &[],
            })
    }

    /// Detailed cache occupancy.
    pub fn cache_stats_detailed(&self) -> WgpuCacheStats {
        let glyphs = self
            .glyph_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let tiles = self
            .path_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let prepared_scenes = self
            .prepared_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let (images, image_bytes) = SharedByteCache::stats(&self.image_cache);
        let atlas_occupancy = self
            .atlas
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .occupancy();
        let font_faces = self
            .font_faces
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let font_hashes = self
            .font_hashes
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        WgpuCacheStats {
            glyphs,
            tiles,
            prepared_scenes,
            images,
            image_bytes: image_bytes as usize,
            atlas_occupancy,
            font_faces,
            font_hashes,
            live_targets: live_targets(),
            render_runs: self
                .render_stats
                .runs
                .load(std::sync::atomic::Ordering::Relaxed),
            path_runs: self
                .render_stats
                .path_runs
                .load(std::sync::atomic::Ordering::Relaxed),
            decor_runs: self
                .render_stats
                .decor_runs
                .load(std::sync::atomic::Ordering::Relaxed),
            compute_passes: self
                .render_stats
                .compute_passes
                .load(std::sync::atomic::Ordering::Relaxed),
            render_passes: self
                .render_stats
                .render_passes
                .load(std::sync::atomic::Ordering::Relaxed),
            clear_passes: self
                .render_stats
                .clear_passes
                .load(std::sync::atomic::Ordering::Relaxed),
            dispatches: self
                .render_stats
                .dispatches
                .load(std::sync::atomic::Ordering::Relaxed),
            draws: self
                .render_stats
                .draws
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Backend-neutral cache statistics.
    pub fn render_cache_stats(&self) -> RenderCacheStats {
        let stats = self.cache_stats_detailed();
        RenderCacheStats {
            fonts: 0,
            glyphs: stats.glyphs,
            images: stats.images,
            image_bytes: stats.image_bytes as u64,
            prepared_scene: stats.prepared_scenes > 0,
        }
    }

    /// Number of cached glyph outlines and flattened tile geometries.
    pub fn cache_stats(&self) -> (usize, usize) {
        let glyphs = self
            .glyph_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        let tiles = self
            .path_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .len();
        (glyphs, tiles)
    }

    /// Renders into an offscreen texture.
    pub fn render_to_target(&self, scene: &Scene, target: &WgpuTarget) -> Result<(), RenderError> {
        self.render_to_target_with_offset(scene, target, (0.0, 0.0))
    }

    /// Renders one Fixed IR page into an offscreen texture.
    pub fn render_page(
        &self,
        page: &ofdbox_folio_ir::Page,
        target: &WgpuTarget,
    ) -> Result<(), RenderError> {
        if page.templates.is_empty() {
            self.render_to_target(&page.content, target)
        } else {
            self.render_to_target(&page.composed_scene(), target)
        }
    }

    /// Renders one region of a Fixed IR page into an offscreen tile.
    pub fn render_page_region(
        &self,
        page: &ofdbox_folio_ir::Page,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        if page.templates.is_empty() {
            self.render_region(&page.content, target, origin_px)
        } else {
            self.render_region(&page.composed_scene(), target, origin_px)
        }
    }

    /// Renders the given region of a scene into an offscreen texture.
    ///
    /// `origin_px` is the position of the region's top-left corner in whole-page
    /// device pixel coordinates, used for per-tile partial refreshes.
    pub fn render_region(
        &self,
        scene: &Scene,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        if !(origin_px.0.is_finite() && origin_px.1.is_finite()) {
            return Err(RenderError::InvalidPage);
        }
        self.render_to_target_with_offset(scene, target, origin_px)
    }

    fn prepared_scene(&self, scene: &Scene) -> Arc<PreparedScene> {
        let key = (scene as *const Scene as usize, scene_fingerprint(scene));
        let mut cache = self
            .prepared_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(prepared) = cache.get(&key) {
            return Arc::clone(prepared);
        }
        let prepared = Arc::new(PreparedScene::from_scene(scene));
        if cache.len() > self.options.max_prepared_scenes {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&prepared));
        prepared
    }

    /// Returns the conservative per-side capture margin needed for the scene's
    /// shadows at the given DPI.
    ///
    /// Pass the result to [`Self::create_capture_with_margin`] to keep shadows
    /// continuous across tiled captures.
    pub fn shadow_margin_px(&self, scene: &Scene, dpi: f64) -> u32 {
        self.prepared_scene(scene).shadow_margin_px(dpi)
    }

    /// Renders a prepared RenderPlan region into an offscreen texture.
    pub fn render_plan_region(
        &self,
        plan: Arc<PreparedScene>,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        if !(origin_px.0.is_finite() && origin_px.1.is_finite()) {
            return Err(RenderError::InvalidPage);
        }
        self.render_prepared_to_target(plan, target, origin_px)
    }

    /// Creates a reusable capture target and readback buffer for fixed-size tiles.
    pub fn create_capture(
        &self,
        width: u32,
        height: u32,
        dpi: f64,
    ) -> Result<WgpuCapture, RenderError> {
        self.create_capture_with_margin(width, height, 0, dpi)
    }

    /// Creates a reusable capture with a per-side render margin around the
    /// logical output tile.
    ///
    /// Capture origins remain logical tile coordinates; the backing target is
    /// padded by `margin` pixels on each side and returned pixels are cropped
    /// back to `width x height`. A shadow with blur sigma `s` needs a margin of
    /// at least `ceil(3 * s) + ceil(abs(offset))` device pixels to be continuous
    /// across neighboring tiles.
    pub fn create_capture_with_margin(
        &self,
        width: u32,
        height: u32,
        margin: u32,
        dpi: f64,
    ) -> Result<WgpuCapture, RenderError> {
        let mut capture =
            WgpuCapture::new_with_margin(Arc::clone(&self.context), width, height, margin, dpi)?;
        capture.pool = Some(Arc::clone(&self.path_layer_pool));
        Ok(capture)
    }

    fn validate_capture_start(
        &self,
        capture: &WgpuCapture,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        if !(origin_px.0.is_finite() && origin_px.1.is_finite()) {
            return Err(RenderError::InvalidPage);
        }
        if capture.receiver.is_some() {
            return Err(RenderError::Backend(
                "a capture is still in flight for this target".to_owned(),
            ));
        }
        if !Arc::ptr_eq(&self.context, &capture.context)
            || capture.target.context_id != self.context.id
            || capture.readback.context_id != self.context.id
        {
            return Err(RenderError::Backend(
                "capture belongs to a different wgpu context".to_owned(),
            ));
        }
        Ok(())
    }

    fn start_capture_prepared(
        &self,
        capture: &mut WgpuCapture,
        prepared: Arc<PreparedScene>,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        self.validate_capture_start(capture, origin_px)?;
        capture.pool = Some(Arc::clone(&self.path_layer_pool));
        let margin = f64::from(capture.margin);
        let padded_origin = (origin_px.0 - margin, origin_px.1 - margin);
        let encoded = scene::encode_prepared(self, &prepared, capture.target(), padded_origin)?;
        let scene::EncodedFrame {
            mut encoder,
            resources,
        } = encoded;
        if let Err(error) = capture.readback.encode_copy(&mut encoder, capture.target()) {
            resources.recycle(self.path_layer_pool.as_ref());
            return Err(error);
        }
        self.context.queue.submit([encoder.finish()]);
        capture.receiver = Some(capture.readback.start_map());
        capture.pending_resources = Some(resources);
        Ok(())
    }

    /// Starts an asynchronous capture of a scene region into a reusable capture.
    ///
    /// The scene render and texture-to-buffer copy are submitted once. Use
    /// [`WgpuCapture::try_wait`] or [`WgpuCapture::wait`] to collect the pixels.
    pub fn start_capture_region(
        &self,
        capture: &mut WgpuCapture,
        scene: &Scene,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        self.validate_capture_start(capture, origin_px)?;
        let prepared = self.prepared_scene(scene);
        self.start_capture_prepared(capture, prepared, origin_px)
    }

    /// Starts an asynchronous capture of a prepared RenderPlan region.
    pub fn start_capture_plan_region(
        &self,
        capture: &mut WgpuCapture,
        plan: Arc<PreparedScene>,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        self.start_capture_prepared(capture, plan, origin_px)
    }

    /// Starts an asynchronous capture of a page region, composing templates when present.
    pub fn start_capture_page_region(
        &self,
        capture: &mut WgpuCapture,
        page: &ofdbox_folio_ir::Page,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        self.validate_capture_start(capture, origin_px)?;
        let prepared = if page.templates.is_empty() {
            self.prepared_scene(&page.content)
        } else {
            self.prepared_scene(&page.composed_scene())
        };
        self.start_capture_prepared(capture, prepared, origin_px)
    }

    /// Captures a scene region synchronously using the reusable capture.
    pub fn capture_region(
        &self,
        capture: &mut WgpuCapture,
        scene: &Scene,
        origin_px: (f64, f64),
    ) -> Result<Vec<u8>, RenderError> {
        self.start_capture_region(capture, scene, origin_px)?;
        capture.wait()
    }

    /// Captures a prepared RenderPlan region synchronously using the reusable capture.
    pub fn capture_plan_region(
        &self,
        capture: &mut WgpuCapture,
        plan: Arc<PreparedScene>,
        origin_px: (f64, f64),
    ) -> Result<Vec<u8>, RenderError> {
        self.start_capture_plan_region(capture, plan, origin_px)?;
        capture.wait()
    }

    /// Captures a page region synchronously using the reusable capture.
    pub fn capture_page_region(
        &self,
        capture: &mut WgpuCapture,
        page: &ofdbox_folio_ir::Page,
        origin_px: (f64, f64),
    ) -> Result<Vec<u8>, RenderError> {
        self.start_capture_page_region(capture, page, origin_px)?;
        capture.wait()
    }

    fn render_to_target_with_offset(
        &self,
        scene: &Scene,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        let prepared = self.prepared_scene(scene);
        scene::render_prepared(self, &prepared, target, origin_px)
    }

    fn render_prepared_to_target(
        &self,
        prepared: Arc<PreparedScene>,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        scene::render_prepared(self, &prepared, target, origin_px)
    }
}

impl WgpuBackend {
    /// Decodes and uploads an image once, then reuses the GPU texture.
    fn cached_image(&self, image: &Arc<ImageAsset>, max_dim: u32) -> Option<Arc<CachedImage>> {
        let key = (Arc::as_ptr(image) as usize, max_dim);
        if let Some(cached) = SharedByteCache::get(&self.image_cache, &key) {
            return Some(cached);
        }
        let mut decoded = match decode_image_tier(image.format, &image.encoded, 64_000_000, max_dim)
        {
            Ok(decoded) => decoded,
            Err(error) => {
                self.record_diagnostic(
                    DiagnosticCode::Image,
                    format!("image could not be decoded, skipping it: {error}"),
                );
                return None;
            }
        };
        if !image.effects.is_empty() {
            apply_image_effects(&mut decoded.rgba, &image.effects);
        }
        if let Some(mask) = &image.mask {
            match decode_image(mask.format, &mask.encoded, 64_000_000) {
                Ok(mask) => {
                    let _ = decoded.apply_mask(&mask);
                }
                Err(error) => self.record_diagnostic(
                    DiagnosticCode::Image,
                    format!("image mask could not be decoded, skipping it: {error}"),
                ),
            }
        }
        if decoded.width == 0 || decoded.height == 0 {
            self.record_diagnostic(
                DiagnosticCode::Image,
                "image decoded to an empty bitmap, skipping it".to_owned(),
            );
            return None;
        }
        let width = decoded.width;
        let height = decoded.height;
        let texture = self
            .context
            .device
            .create_texture(&wgpu_lib::TextureDescriptor {
                label: Some("ofdbox-image-texture"),
                size: wgpu_lib::Extent3d {
                    width,
                    height,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu_lib::TextureDimension::D2,
                format: wgpu_lib::TextureFormat::Rgba8Unorm,
                usage: wgpu_lib::TextureUsages::TEXTURE_BINDING | wgpu_lib::TextureUsages::COPY_DST,
                view_formats: &[],
            });
        let padded = (width * 4).div_ceil(wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT;
        let mut data = vec![0_u8; (padded * height) as usize];
        for row in 0..height as usize {
            let source = &decoded.rgba[row * width as usize * 4..(row + 1) * width as usize * 4];
            let start = row * padded as usize;
            data[start..start + source.len()].copy_from_slice(source);
        }
        self.context.queue.write_texture(
            wgpu_lib::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            &data,
            wgpu_lib::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(padded),
                rows_per_image: Some(height),
            },
            wgpu_lib::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
        let cached = Arc::new(CachedImage {
            _image: Arc::clone(image),
            _texture: texture,
            view,
        });
        let bytes = u64::from(width) * u64::from(height) * 4;
        SharedByteCache::insert(&self.image_cache, key, Arc::clone(&cached), bytes);
        Some(cached)
    }

    /// Returns the supported capabilities.
    pub fn capabilities(&self) -> WgpuCapabilities {
        let limits = self.context.device.limits();
        let supported = limits.max_storage_buffers_per_shader_stage >= 4
            && limits.max_storage_textures_per_shader_stage >= 1
            && limits.max_uniform_buffers_per_shader_stage >= 1
            && limits.max_sampled_textures_per_shader_stage >= 3
            && limits.max_bindings_per_bind_group >= 7
            && limits.max_bind_groups >= 1
            && limits.max_color_attachments >= 1
            && limits.max_compute_workgroup_size_x >= 8
            && limits.max_compute_workgroup_size_y >= 8
            && limits.max_compute_invocations_per_workgroup >= 64
            && limits.max_texture_dimension_2d >= 1
            && limits.max_texture_array_layers >= 1;
        WgpuCapabilities {
            solid_paths: supported,
            strokes: supported,
            linear_gradients: supported,
            radial_gradients: supported,
            clips: supported,
            text_outlines: supported,
            images: supported,
            blend_modes: supported,
        }
    }

    /// Takes a pending device-lost message from the backend context.
    pub fn take_device_lost(&self) -> Option<String> {
        self.context.take_device_lost()
    }

    /// Returns diagnostics emitted by GPU scene preparation and rendering.
    ///
    /// Diagnostics are deduplicated by code and message until
    /// [`Self::take_diagnostics`] is called. Image decode failures and unknown
    /// future paint/blend variants are reported here instead of failing the
    /// whole target.
    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    /// Takes the diagnostics emitted since the previous call.
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        std::mem::take(
            &mut *self
                .diagnostics
                .lock()
                .unwrap_or_else(|error| error.into_inner()),
        )
    }

    fn record_diagnostic(&self, code: DiagnosticCode, message: String) {
        let mut diagnostics = self
            .diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if !diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == code && diagnostic.message == message)
        {
            diagnostics.push(Diagnostic::warning(code, message));
        }
    }

    fn record_prepared_diagnostics(&self, prepared: &PreparedScene) {
        visit_prepared_diagnostics(self, &prepared.commands);
    }

    fn record_prepared_diagnostics_once(&self, prepared: &Arc<PreparedScene>) {
        let pointer = Arc::as_ptr(prepared) as usize;
        let mut diagnosed = self
            .diagnosed_prepared
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(existing) = diagnosed
            .get(&pointer)
            .and_then(Weak::upgrade)
            .filter(|existing| Arc::ptr_eq(existing, prepared))
        {
            let _ = existing;
            return;
        }
        diagnosed.retain(|_, weak| weak.strong_count() > 0);
        diagnosed.insert(pointer, Arc::downgrade(prepared));
        drop(diagnosed);
        self.record_prepared_diagnostics(prepared);
    }

    /// Returns the shared wgpu context.
    pub fn context(&self) -> &WgpuContext {
        &self.context
    }
}

fn visit_prepared_diagnostics(backend: &WgpuBackend, commands: &[RenderCommand]) {
    for command in commands {
        match command {
            RenderCommand::PushLayer { blend, .. } => record_blend_diagnostic(backend, *blend),
            RenderCommand::DrawKnockoutGroup {
                blend, children, ..
            } => {
                record_blend_diagnostic(backend, *blend);
                for child in children {
                    visit_prepared_diagnostics(backend, child);
                }
            }
            RenderCommand::DrawTiling { tiling } => {
                visit_prepared_diagnostics(backend, &tiling.commands);
            }
            RenderCommand::ShadowGroup { children, .. } => {
                visit_prepared_diagnostics(backend, children);
            }
            RenderCommand::FillPath { paint, .. } => record_paint_diagnostic(backend, paint),
            RenderCommand::StrokePath { stroke, .. } => {
                record_paint_diagnostic(backend, &stroke.paint);
            }
            RenderCommand::DrawText { fill, stroke, .. } => {
                if let Some(fill) = fill {
                    record_paint_diagnostic(backend, fill);
                }
                if let Some(stroke) = stroke {
                    record_paint_diagnostic(backend, &stroke.paint);
                }
            }
            RenderCommand::DrawImage { image, rect, .. } => {
                let width = rect
                    .width
                    .is_finite()
                    .then_some(rect.width)
                    .filter(|width| *width > 0.0)
                    .unwrap_or(f64::from(image.pixel_width));
                let height = rect
                    .height
                    .is_finite()
                    .then_some(rect.height)
                    .filter(|height| *height > 0.0)
                    .unwrap_or(f64::from(image.pixel_height));
                if width <= 0.0 || height <= 0.0 {
                    backend.record_diagnostic(
                        DiagnosticCode::Image,
                        "image command has no drawable size, skipping it".to_owned(),
                    );
                }
            }
            RenderCommand::PopLayer => {}
        }
    }
}

fn record_blend_diagnostic(backend: &WgpuBackend, blend: ofdbox_folio_ir::BlendMode) {
    let known = matches!(
        blend,
        ofdbox_folio_ir::BlendMode::Normal
            | ofdbox_folio_ir::BlendMode::Multiply
            | ofdbox_folio_ir::BlendMode::Screen
            | ofdbox_folio_ir::BlendMode::Overlay
            | ofdbox_folio_ir::BlendMode::Darken
            | ofdbox_folio_ir::BlendMode::Lighten
            | ofdbox_folio_ir::BlendMode::ColorDodge
            | ofdbox_folio_ir::BlendMode::ColorBurn
            | ofdbox_folio_ir::BlendMode::HardLight
            | ofdbox_folio_ir::BlendMode::SoftLight
            | ofdbox_folio_ir::BlendMode::Difference
            | ofdbox_folio_ir::BlendMode::Exclusion
            | ofdbox_folio_ir::BlendMode::Hue
            | ofdbox_folio_ir::BlendMode::Saturation
            | ofdbox_folio_ir::BlendMode::Color
            | ofdbox_folio_ir::BlendMode::Luminosity
    );
    if !known {
        backend.record_diagnostic(
            DiagnosticCode::Unsupported,
            format!("unsupported GPU blend mode {blend:?}; using Normal"),
        );
    }
}

fn record_paint_diagnostic(backend: &WgpuBackend, paint: &Paint) {
    let known = matches!(
        paint,
        Paint::Color(_) | Paint::LinearGradient(_) | Paint::RadialGradient(_)
    );
    if !known {
        backend.record_diagnostic(
            DiagnosticCode::Paint,
            "unsupported GPU paint variant; rendering may be incomplete".to_owned(),
        );
    }
}

impl std::fmt::Debug for WgpuBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WgpuBackend").finish_non_exhaustive()
    }
}

fn storage_entry(binding: u32, read_only: bool) -> wgpu_lib::BindGroupLayoutEntry {
    wgpu_lib::BindGroupLayoutEntry {
        binding,
        visibility: wgpu_lib::ShaderStages::COMPUTE,
        ty: wgpu_lib::BindingType::Buffer {
            ty: wgpu_lib::BufferBindingType::Storage { read_only },
            has_dynamic_offset: false,
            min_binding_size: None,
        },
        count: None,
    }
}

fn path_paint(
    paint: &Paint,
    transform: Matrix,
    scale: f64,
    origin_px: (f64, f64),
    opacity: f32,
    gradient_stops: &mut Vec<[f32; 4]>,
) -> PathPaint {
    match paint {
        Paint::Color(color) => {
            let color = scaled_color(color.clone(), opacity);
            PathPaint {
                paint: 0,
                color,
                end_color: color,
                ..Default::default()
            }
        }
        Paint::LinearGradient(linear) => {
            let start_color = linear
                .stops
                .first()
                .map_or(Rgba::BLACK, |stop| stop.color.clone());
            let end_color = linear
                .stops
                .last()
                .map_or(start_color.clone(), |stop| stop.color.clone());
            let (stop_start, stop_count) =
                pack_gradient_stops(&linear.stops, opacity, gradient_stops);
            PathPaint {
                paint: 1,
                color: scaled_color(start_color, opacity),
                end_color: scaled_color(end_color, opacity),
                gradient: linear_axis(linear, transform, scale, origin_px),
                shading: gradient_shading(linear.extend, None),
                stop_start,
                stop_count,
                ..Default::default()
            }
        }
        Paint::RadialGradient(radial) => {
            radial_path_paint(radial, transform, scale, origin_px, opacity, gradient_stops)
        }
        _ => PathPaint::default(),
    }
}

fn radial_path_paint(
    radial: &RadialGradient,
    transform: Matrix,
    scale: f64,
    origin_px: (f64, f64),
    opacity: f32,
    gradient_stops: &mut Vec<[f32; 4]>,
) -> PathPaint {
    let (start, end, matrix) = radial_transform_data(radial, transform, scale, origin_px);
    let (stop_start, stop_count) = pack_gradient_stops(&radial.stops, opacity, gradient_stops);
    let first = radial
        .stops
        .first()
        .map_or(Rgba::BLACK, |stop| stop.color.clone());
    let last = radial
        .stops
        .last()
        .map_or(first.clone(), |stop| stop.color.clone());
    PathPaint {
        paint: 2,
        color: scaled_color(first, opacity),
        end_color: scaled_color(last, opacity),
        radial_start: start,
        radial_end: end,
        ellipse: matrix,
        shading: gradient_shading(radial.extend, radial.shading.as_ref()),
        stop_start,
        stop_count,
        ..Default::default()
    }
}

fn pack_gradient_stops(
    stops: &[GradientStop],
    opacity: f32,
    gradient_stops: &mut Vec<[f32; 4]>,
) -> (u32, u32) {
    let stop_start = u32::try_from(gradient_stops.len()).unwrap_or(u32::MAX);
    for stop in stops {
        let color = scaled_color(stop.color.clone(), opacity);
        gradient_stops.push([stop.offset as f32, color[0], color[1], color[2]]);
        gradient_stops.push([color[3], 0.0, 0.0, 0.0]);
    }
    (stop_start, u32::try_from(stops.len()).unwrap_or(u32::MAX))
}

fn gradient_shading(extend: GradientExtend, shading: Option<&RadialShading>) -> [f32; 4] {
    let (parameter_start, parameter_end, frequency) = match shading {
        Some(shading) => (
            if shading.parameter_start.is_finite() {
                shading.parameter_start
            } else {
                -1.0e20
            },
            if shading.parameter_end.is_finite() {
                shading.parameter_end
            } else {
                1.0e20
            },
            if shading.color_frequency.is_finite() && shading.color_frequency > 0.0 {
                shading.color_frequency
            } else {
                1.0
            },
        ),
        None => (-1.0e20, 1.0e20, 1.0),
    };
    [
        parameter_start as f32,
        parameter_end as f32,
        frequency as f32,
        gradient_extend_code(extend),
    ]
}

fn linear_axis(
    linear: &LinearGradient,
    transform: Matrix,
    scale: f64,
    origin_px: (f64, f64),
) -> [f32; 4] {
    let start = transform.apply(linear.start);
    let end = transform.apply(linear.end);
    [
        (start.x * scale - origin_px.0) as f32,
        (start.y * scale - origin_px.1) as f32,
        (end.x * scale - origin_px.0) as f32,
        (end.y * scale - origin_px.1) as f32,
    ]
}

fn radial_transform_data(
    radial: &RadialGradient,
    transform: Matrix,
    scale: f64,
    origin_px: (f64, f64),
) -> ([f32; 4], [f32; 4], [f32; 4]) {
    let start = transform.apply(radial.start_center);
    let end = transform.apply(radial.end_center);
    (
        [
            (start.x * scale - origin_px.0) as f32,
            (start.y * scale - origin_px.1) as f32,
            radial.start_radius as f32,
            0.0,
        ],
        [
            (end.x * scale - origin_px.0) as f32,
            (end.y * scale - origin_px.1) as f32,
            radial.end_radius as f32,
            0.0,
        ],
        gradient_path_matrix(radial, transform, scale),
    )
}

fn gradient_path_matrix(radial: &RadialGradient, transform: Matrix, scale: f64) -> [f32; 4] {
    let linear = Matrix::new(transform.a, transform.b, transform.c, transform.d, 0.0, 0.0);
    let mut matrix = Matrix::scale(1.0 / scale, 1.0 / scale);
    if let Some(inverse) = linear.invert() {
        matrix = matrix.then(inverse);
    }
    if let Some(ellipse) = radial_ellipse_transform(radial)
        && let Some(inverse) = ellipse.invert()
    {
        matrix = matrix.then(inverse);
    }
    [
        matrix.a as f32,
        matrix.b as f32,
        matrix.c as f32,
        matrix.d as f32,
    ]
}

fn radial_ellipse_transform(radial: &RadialGradient) -> Option<Matrix> {
    let eccentricity = radial.eccentricity;
    if !(eccentricity.is_finite() && eccentricity > 1.0e-6) {
        return None;
    }
    let ratio = (1.0 - eccentricity.clamp(0.0, 0.999).powi(2))
        .max(1.0e-4)
        .sqrt();
    Some(Matrix::scale(1.0, ratio).then(Matrix::rotate(radial.angle.to_radians())))
}

fn gradient_extend_code(extend: GradientExtend) -> f32 {
    match extend {
        GradientExtend::Pad => 0.0,
        GradientExtend::Repeat => 1.0,
        GradientExtend::Reflect => 2.0,
    }
}

/// Paint data shared by every glyph of one text element.
#[derive(Clone, Copy)]
struct TextPaint {
    color: [f32; 4],
    end_color: [f32; 4],
    gradient: [f32; 4],
    radial_end: [f32; 4],
    ellipse: [f32; 4],
    shading: [f32; 4],
    mode: f32,
    stop_start: u32,
    stop_count: u32,
}

impl Default for TextPaint {
    fn default() -> Self {
        Self {
            color: [0.0; 4],
            end_color: [0.0; 4],
            gradient: [0.0; 4],
            radial_end: [0.0; 4],
            ellipse: [1.0, 0.0, 0.0, 1.0],
            shading: [0.0; 4],
            mode: 0.0,
            stop_start: 0,
            stop_count: 0,
        }
    }
}

fn text_paint(
    paint: &Paint,
    transform: Matrix,
    scale: f64,
    origin_px: (f64, f64),
    opacity: f32,
    gradient_stops: &mut Vec<[f32; 4]>,
) -> Option<TextPaint> {
    match paint {
        Paint::Color(color) => {
            let color = scaled_color(color.clone(), opacity);
            Some(TextPaint {
                color,
                end_color: color,
                ..Default::default()
            })
        }
        Paint::LinearGradient(linear) => {
            let start_color = linear
                .stops
                .first()
                .map_or(Rgba::BLACK, |stop| stop.color.clone());
            let end_color = linear
                .stops
                .last()
                .map_or(start_color.clone(), |stop| stop.color.clone());
            let (stop_start, stop_count) =
                pack_gradient_stops(&linear.stops, opacity, gradient_stops);
            Some(TextPaint {
                color: scaled_color(start_color, opacity),
                end_color: scaled_color(end_color, opacity),
                gradient: linear_axis(linear, transform, scale, origin_px),
                shading: gradient_shading(linear.extend, None),
                mode: 1.0,
                stop_start,
                stop_count,
                ..Default::default()
            })
        }
        Paint::RadialGradient(radial) => {
            let (start, end, matrix) = radial_transform_data(radial, transform, scale, origin_px);
            let (stop_start, stop_count) =
                pack_gradient_stops(&radial.stops, opacity, gradient_stops);
            let first = radial
                .stops
                .first()
                .map_or(Rgba::BLACK, |stop| stop.color.clone());
            let last = radial
                .stops
                .last()
                .map_or(first.clone(), |stop| stop.color.clone());
            Some(TextPaint {
                color: scaled_color(first, opacity),
                end_color: scaled_color(last, opacity),
                gradient: start,
                radial_end: end,
                ellipse: matrix,
                shading: gradient_shading(radial.extend, radial.shading.as_ref()),
                mode: 2.0,
                stop_start,
                stop_count,
            })
        }
        _ => None,
    }
}

/// Convert a text stroke style from millimeters to font units.
fn text_stroke_style(
    style: &StrokeStyle,
    units_per_em: u16,
    font_size: f64,
) -> Option<StrokeStyle> {
    if units_per_em == 0
        || !(font_size.is_finite() && font_size > 0.0)
        || !(style.width.is_finite() && style.width > 1.0e-9)
    {
        return None;
    }
    let scale = f64::from(units_per_em) / font_size;
    Some(StrokeStyle {
        width: style.width * scale,
        cap: style.cap,
        join: style.join,
        dash: style.dash.iter().map(|value| *value * scale).collect(),
        dash_offset: style.dash_offset * scale,
        miter_limit: style.miter_limit,
    })
}

fn stroke_style_hash(style: &StrokeStyle) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    hasher.write_u64(style.width.to_bits());
    style.cap.hash(&mut hasher);
    style.join.hash(&mut hasher);
    hasher.write_u64(style.miter_limit.to_bits());
    hasher.write_u32(u32::try_from(style.dash.len()).unwrap_or(u32::MAX));
    for value in &style.dash {
        hasher.write_u64(value.to_bits());
    }
    hasher.write_u64(style.dash_offset.to_bits());
    hasher.finish()
}

fn text_stroke_style_key(
    style: &StrokeStyle,
    units_per_em: u16,
    font_size: f64,
) -> Option<(StrokeStyle, u64)> {
    let style = text_stroke_style(style, units_per_em, font_size)?;
    let hash = stroke_style_hash(&style);
    Some((style, hash))
}

/// Emit atlas-backed glyph quads for one text element.
#[allow(clippy::too_many_arguments)]
fn emit_text_instances(
    text: &ofdbox_folio_ir::TextElement,
    world: Matrix,
    clip_range_start: u32,
    clip_range_count: u32,
    viewport: Viewport,
    glyph_cache: &Mutex<GlyphCache>,
    font_faces: &Mutex<HashMap<(u64, u32), Arc<CachedFace>>>,
    font_hashes: &Mutex<HashMap<(usize, u32), u64>>,
    atlas: &mut GpuAtlas,
    instances: &mut Vec<GlyphInstance>,
    gradient_stops: &mut Vec<[f32; 4]>,
) {
    if text.fill.is_none()
        && text
            .stroke
            .as_ref()
            .is_none_or(|stroke| !(stroke.style.width.is_finite() && stroke.style.width > 1.0e-9))
    {
        return;
    }
    let font_ptr = Arc::as_ptr(&text.font) as usize;
    let face_index = text.font.face_index();
    let font_key = {
        let mut hashes = font_hashes
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(hash) = hashes.get(&(font_ptr, face_index)) {
            *hash
        } else {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            text.font.data().hash(&mut hasher);
            face_index.hash(&mut hasher);
            let hash = hasher.finish();
            hashes.insert((font_ptr, face_index), hash);
            if hashes.len() >= 64 {
                hashes.clear();
            }
            hash
        }
    };
    let face_key = (font_key, face_index);
    let face = {
        let faces = font_faces.lock().unwrap_or_else(|error| error.into_inner());
        match faces.get(&face_key) {
            Some(face) => Arc::clone(face),
            None => {
                drop(faces);
                let Ok(parsed) =
                    OwnedFace::from_vec(text.font.data().to_vec(), text.font.face_index())
                else {
                    return;
                };
                let cached = Arc::new(CachedFace {
                    _font: Arc::clone(&text.font),
                    face: parsed,
                });
                let mut faces = font_faces.lock().unwrap_or_else(|error| error.into_inner());
                if faces.len() >= 64 {
                    faces.clear();
                }
                faces.insert(face_key, Arc::clone(&cached));
                cached
            }
        }
    };
    let face = face.face.as_face_ref();
    let units = face.units_per_em();
    if units == 0 {
        return;
    }
    let determinant = (world.a * world.d - world.b * world.c).abs();
    if !(determinant.is_finite() && determinant > 1.0e-12) {
        return;
    }
    // Rasterize at the size the glyph occupies on the target, including any
    // scale in the text transform. Rotations/shears are applied by the quad
    // axes below.
    let em_px = text.font_size * determinant.sqrt();
    let Some(pixel_size) = glyph_pixel_size(em_px) else {
        return;
    };
    let font_key = font_key as usize;
    let fill_paint = text
        .fill
        .as_ref()
        .and_then(|fill| text_paint(fill, world, 1.0, (0.0, 0.0), 1.0, gradient_stops));
    let stroke_pass = text.stroke.as_ref().and_then(|stroke| {
        let (style, hash) = text_stroke_style_key(&stroke.style, units, text.font_size)?;
        let paint = text_paint(&stroke.paint, world, 1.0, (0.0, 0.0), 1.0, gradient_stops)?;
        Some((paint, style, hash))
    });
    if fill_paint.is_none() && stroke_pass.is_none() {
        return;
    }
    let mut emit = |paint: &TextPaint,
                    variant: GlyphVariant,
                    stroke_style: Option<&StrokeStyle>| {
        for glyph in &text.run.glyphs {
            let Ok(glyph_id) = u16::try_from(glyph.id) else {
                continue;
            };
            let key = (font_key, glyph_id);
            let glyph_path = {
                let mut cache = glyph_cache
                    .lock()
                    .unwrap_or_else(|error| error.into_inner());
                if let Some(path) = cache.get(key) {
                    path
                } else {
                    let mut builder = GlyphPathBuilder::default();
                    if face
                        .outline_glyph(ttf_parser::GlyphId(glyph_id), &mut builder)
                        .is_none()
                        || builder.path.is_empty()
                    {
                        continue;
                    }
                    let path = Arc::new(builder.path);
                    cache.insert(
                        key,
                        CachedGlyph {
                            _font: Arc::clone(&text.font),
                            path: Arc::clone(&path),
                        },
                    );
                    path
                }
            };
            let Some((packed, raster_size)) = atlas.glyph(
                font_key,
                glyph_id,
                pixel_size,
                variant,
                stroke_style,
                &glyph_path,
                units,
            ) else {
                continue;
            };
            if packed.width <= 0.0 || packed.height <= 0.0 {
                continue;
            }
            let factor = text.font_size / f64::from(raster_size);
            let x_axis = (world.a * factor, world.b * factor);
            let y_axis = (world.c * factor, world.d * factor);
            let baseline = world.apply(Point::new(glyph.x, glyph.y));
            let origin_x =
                baseline.x + x_axis.0 * f64::from(packed.left) + y_axis.0 * f64::from(packed.top);
            let origin_y =
                baseline.y + x_axis.1 * f64::from(packed.left) + y_axis.1 * f64::from(packed.top);
            let x_advance = (
                x_axis.0 * f64::from(packed.width),
                x_axis.1 * f64::from(packed.width),
            );
            let y_advance = (
                y_axis.0 * f64::from(packed.height),
                y_axis.1 * f64::from(packed.height),
            );
            let corners = [
                (origin_x, origin_y),
                (origin_x + x_advance.0, origin_y + x_advance.1),
                (
                    origin_x + x_advance.0 + y_advance.0,
                    origin_y + x_advance.1 + y_advance.1,
                ),
                (origin_x + y_advance.0, origin_y + y_advance.1),
            ];
            let mut min_x = f32::INFINITY;
            let mut min_y = f32::INFINITY;
            let mut max_x = f32::NEG_INFINITY;
            let mut max_y = f32::NEG_INFINITY;
            for (x, y) in corners {
                min_x = min_x.min(x as f32);
                min_y = min_y.min(y as f32);
                max_x = max_x.max(x as f32);
                max_y = max_y.max(y as f32);
            }
            let bounds = [min_x, min_y, max_x, max_y];
            if !bounds.iter().all(|value| value.is_finite()) || !viewport.intersects(bounds) {
                continue;
            }
            let instance = GlyphInstance {
                origin: [origin_x as f32, origin_y as f32],
                x_axis: [x_advance.0 as f32, x_advance.1 as f32],
                y_axis: [y_advance.0 as f32, y_advance.1 as f32],
                uv0: [packed.u0, packed.v0],
                uv1: [packed.u1, packed.v1],
                _pad: [0.0; 2],
                color: paint.color,
                gradient: paint.gradient,
                end_color: paint.end_color,
                mode: paint.mode,
                _pad_a: 0.0,
                _pad_b: 0.0,
                _pad_c: 0.0,
                clip_range_start,
                clip_range_count,
                _clip_pad: 0,
                _clip_pad2: 0,
                ellipse: paint.ellipse,
                radial_end: paint.radial_end,
                atlas_layer: packed.layer,
                _atlas_pad: [0; 3],
                shading: paint.shading,
                stop_start: paint.stop_start,
                stop_count: paint.stop_count,
                _gradient_pad: [0; 2],
            };
            instances.push(instance);
        }
    };
    if let Some(paint) = &fill_paint {
        emit(paint, GlyphVariant::Fill, None);
    }
    if let Some((paint, style, hash)) = &stroke_pass {
        emit(paint, GlyphVariant::Stroke(*hash), Some(style));
    }
}

fn image_draw_tier(draw: &ImageDraw) -> u32 {
    let width = (draw.x_axis[0] * draw.x_axis[0] + draw.x_axis[1] * draw.x_axis[1]).sqrt();
    let height = (draw.y_axis[0] * draw.y_axis[0] + draw.y_axis[1] * draw.y_axis[1]).sqrt();
    let pixels = width.max(height);
    if !(pixels.is_finite() && pixels >= 1.0) {
        return 0;
    }
    let mut tier = 64_u32;
    while (tier as f32) < pixels && tier < 4096 {
        tier *= 2;
    }
    tier
}

/// Visible pixel rectangle with a one-pixel bleed for antialiasing.
#[derive(Clone, Copy)]
struct Viewport {
    min_x: f32,
    min_y: f32,
    max_x: f32,
    max_y: f32,
}

impl Viewport {
    fn intersects(&self, bbox: [f32; 4]) -> bool {
        bbox[0] < self.max_x && bbox[2] > self.min_x && bbox[1] < self.max_y && bbox[3] > self.min_y
    }
}

fn edge_bounds(edges: &[[f32; 4]]) -> Option<[f32; 4]> {
    let mut bounds = [
        f32::INFINITY,
        f32::INFINITY,
        f32::NEG_INFINITY,
        f32::NEG_INFINITY,
    ];
    for edge in edges {
        for x in [edge[0], edge[2]] {
            bounds[0] = bounds[0].min(x);
            bounds[2] = bounds[2].max(x);
        }
        for y in [edge[1], edge[3]] {
            bounds[1] = bounds[1].min(y);
            bounds[3] = bounds[3].max(y);
        }
    }
    bounds[0].is_finite().then_some(bounds)
}

fn color_float(color: Rgba) -> [f32; 4] {
    [
        f32::from(color.r) / 255.0,
        f32::from(color.g) / 255.0,
        f32::from(color.b) / 255.0,
        f32::from(color.a) / 255.0,
    ]
}

fn scaled_color(color: Rgba, opacity: f32) -> [f32; 4] {
    let mut value = color_float(color);
    value[3] *= opacity.clamp(0.0, 1.0);
    value
}

pub(crate) fn flatten_path(
    path: &Path,
    transform: Matrix,
    scale: f64,
    origin_px: (f64, f64),
    close: bool,
    edges: &mut Vec<[f32; 4]>,
) {
    if !(scale.is_finite() && scale.abs() > 1.0e-12) {
        return;
    }
    let mut bez = crate::renderer::to_bez_path(path);
    let affine = vello_cpu::kurbo::Affine::new([
        transform.a,
        transform.b,
        transform.c,
        transform.d,
        transform.e,
        transform.f,
    ]);
    bez.apply_affine(affine);
    let tolerance = (0.25 / scale.abs()).max(1.0e-6);
    let mut current = (0.0_f64, 0.0_f64);
    let mut start = (0.0_f64, 0.0_f64);
    let mut open = false;
    let push = |edges: &mut Vec<[f32; 4]>, from: (f64, f64), to: (f64, f64)| {
        if from == to {
            return;
        }
        edges.push([
            (from.0 * scale - origin_px.0) as f32,
            (from.1 * scale - origin_px.1) as f32,
            (to.0 * scale - origin_px.0) as f32,
            (to.1 * scale - origin_px.1) as f32,
        ]);
    };
    vello_cpu::kurbo::flatten(
        bez.elements().iter().copied(),
        tolerance,
        |element| match element {
            vello_cpu::kurbo::PathEl::MoveTo(point) => {
                if open && close {
                    push(edges, current, start);
                }
                current = (point.x, point.y);
                start = current;
                open = true;
            }
            vello_cpu::kurbo::PathEl::LineTo(point) => {
                let next = (point.x, point.y);
                if open {
                    push(edges, current, next);
                    current = next;
                } else {
                    current = next;
                    start = next;
                    open = true;
                }
            }
            vello_cpu::kurbo::PathEl::QuadTo(_, point)
            | vello_cpu::kurbo::PathEl::CurveTo(_, _, point) => {
                let next = (point.x, point.y);
                if open {
                    push(edges, current, next);
                    current = next;
                }
            }
            vello_cpu::kurbo::PathEl::ClosePath => {
                if open {
                    push(edges, current, start);
                }
                current = start;
                open = false;
            }
        },
    );
    if open && close {
        push(edges, current, start);
    }
}

#[derive(Default)]
struct GlyphPathBuilder {
    path: Path,
}

impl ttf_parser::OutlineBuilder for GlyphPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(Point::new(f64::from(x), f64::from(y)));
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(Point::new(f64::from(x), f64::from(y)));
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path.quadratic_to(
            Point::new(f64::from(x1), f64::from(y1)),
            Point::new(f64::from(x), f64::from(y)),
        );
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path.cubic_to(
            Point::new(f64::from(x1), f64::from(y1)),
            Point::new(f64::from(x2), f64::from(y2)),
            Point::new(f64::from(x), f64::from(y)),
        );
    }
    fn close(&mut self) {
        self.path.close();
    }
}

const SHADER: &str = r#"
struct Edge { a: vec2f, b: vec2f };
struct PathInfo { start: u32, count: u32, rule: u32, geometry: u32, color: vec4f, width: f32, clip_range_start: u32, clip_range_count: u32, _clip_pad: u32, end_color: vec4f, gradient: vec4f, bbox: vec4f, radial_start: vec4f, radial_end: vec4f, ellipse: vec4f, shading: vec4f, stop_start: u32, stop_count: u32, paint: u32, _pad: u32 };
struct Params { width: u32, height: u32, count: u32, scale: f32 };

@group(0) @binding(0) var<storage, read> edges: array<Edge>;
@group(0) @binding(1) var<storage, read> paths: array<PathInfo>;
@group(0) @binding(2) var<storage, read> params: Params;
@group(0) @binding(3) var output: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(4) var<storage, read> gradient_stops: array<vec4f>;
@group(0) @binding(5) var<storage, read> clip_ranges: array<vec4u>;

fn inside_range(p: vec2f, start: u32, count: u32, rule: u32) -> bool {
    var winding: i32 = 0;
    for (var ei = 0u; ei < count; ei = ei + 1u) {
        let e = edges[start + ei];
        let ay = e.a.y;
        let by = e.b.y;
        if ((ay <= p.y && by > p.y) || (by <= p.y && ay > p.y)) {
            let t = (p.y - ay) / (by - ay);
            let x = e.a.x + t * (e.b.x - e.a.x);
            if (x > p.x) {
                if (by > ay) { winding = winding + 1; } else { winding = winding - 1; }
            }
        }
    }
    if (rule != 0u) { return (winding & 1) != 0; }
    return winding != 0;
}

fn inside_clips(p: vec2f, start: u32, count: u32) -> bool {
    for (var i = 0u; i < count; i = i + 1u) {
        let range = clip_ranges[start + i];
        if (!inside_range(p, range.x, range.y, range.z)) {
            return false;
        }
    }
    return true;
}

fn gradient_stop_offset(start: u32, index: u32) -> f32 {
    return gradient_stops[start + index * 2u].x;
}

fn gradient_stop_color(start: u32, index: u32) -> vec4f {
    let color = gradient_stops[start + index * 2u];
    let alpha = gradient_stops[start + index * 2u + 1u];
    return vec4f(color.y, color.z, color.w, alpha.x);
}

fn gradient_color(info: PathInfo, phase: f32) -> vec4f {
    if (info.stop_count == 0u) {
        return vec4f(0.0);
    }
    var previous_offset = gradient_stop_offset(info.stop_start, 0u);
    var previous_color = gradient_stop_color(info.stop_start, 0u);
    if (phase <= previous_offset) {
        return previous_color;
    }
    for (var i = 1u; i < info.stop_count; i = i + 1u) {
        let offset = gradient_stop_offset(info.stop_start, i);
        let color = gradient_stop_color(info.stop_start, i);
        if (phase <= offset) {
            let span = offset - previous_offset;
            if (span > 0.0000001) {
                let t = clamp((phase - previous_offset) / span, 0.0, 1.0);
                return mix(previous_color, color, t);
            }
            return previous_color;
        }
        previous_offset = offset;
        previous_color = color;
    }
    return previous_color;
}

fn radial_parameter(info: PathInfo, p: vec2f) -> vec2f {
    let matrix = info.ellipse;
    let point = p - info.radial_start.xy;
    let delta = vec2f(
        matrix.x * point.x + matrix.z * point.y,
        matrix.y * point.x + matrix.w * point.y,
    );
    let center = info.radial_end.xy - info.radial_start.xy;
    let center_delta = vec2f(
        matrix.x * center.x + matrix.z * center.y,
        matrix.y * center.x + matrix.w * center.y,
    );
    let r0 = info.radial_start.z;
    let r1 = info.radial_end.z;
    let dr = r1 - r0;
    let a = dot(center_delta, center_delta) - dr * dr;
    let b = -2.0 * (dot(delta, center_delta) + r0 * dr);
    let c = dot(delta, delta) - r0 * r0;
    var roots = array<f32, 2>(0.0, 0.0);
    var root_count = 0u;
    if (abs(a) <= 0.0000001) {
        if (abs(b) > 0.0000001) {
            roots[0] = -c / b;
            root_count = 1u;
        }
    } else {
        let discriminant = b * b - 4.0 * a * c;
        if (discriminant >= 0.0) {
            let square_root = sqrt(discriminant);
            let q = -0.5 * (b + sign(b) * square_root);
            if (abs(q) > 0.0000001) {
                roots[0] = q / a;
                roots[1] = c / q;
                root_count = 2u;
            } else {
                roots[0] = -b / (2.0 * a);
                root_count = 1u;
            }
        }
    }
    let low = info.shading.x;
    let high = info.shading.y;
    var best = 0.0;
    var found = false;
    for (var i = 0u; i < root_count; i = i + 1u) {
        let root = roots[i];
        if (root >= low - 0.000001 && root <= high + 0.000001 && r0 + dr * root >= -0.000001) {
            if (!found || root > best) {
                best = root;
                found = true;
            }
        }
    }
    if (!found) {
        return vec2f(0.0, 0.0);
    }
    return vec2f(best, 1.0);
}

fn gradient_phase(info: PathInfo, parameter: f32) -> f32 {
    let extend = info.shading.w;
    let frequency = info.shading.z;
    if (extend < 0.5) {
        return clamp(parameter, 0.0, 1.0);
    }
    let value = parameter * frequency;
    if (extend < 1.5) {
        return value - floor(value);
    }
    let wrapped = value - 2.0 * floor(value * 0.5);
    if (wrapped > 1.0) {
        return 2.0 - wrapped;
    }
    return wrapped;
}

fn paint_color(info: PathInfo, p: vec2f) -> vec4f {
    if (info.paint == 1u) {
        let axis = info.gradient.zw - info.gradient.xy;
        let parameter = dot(p - info.gradient.xy, axis) / max(dot(axis, axis), 0.0001);
        return gradient_color(info, gradient_phase(info, parameter));
    }
    if (info.paint >= 2u) {
        let solved = radial_parameter(info, p);
        if (solved.y < 0.5) {
            return vec4f(0.0);
        }
        return gradient_color(info, gradient_phase(info, solved.x));
    }
    return info.color;
}

fn inside_fill(p: vec2f, info: PathInfo) -> bool {
    return inside_range(p, info.start, info.count, info.rule);
}

fn inside_clip(p: vec2f, info: PathInfo) -> bool {
    if (info.clip_range_count == 0u) { return true; }
    return inside_clips(p, info.clip_range_start, info.clip_range_count);
}

fn stroke_coverage(p: vec2f, info: PathInfo) -> f32 {
    var coverage = 0.0;
    let half_width = max(info.width * 0.5, 0.5);
    for (var ei = 0u; ei < info.count; ei = ei + 1u) {
        let e = edges[info.start + ei];
        let ab = e.b - e.a;
        let length_sq = max(dot(ab, ab), 0.0001);
        let t = clamp(dot(p - e.a, ab) / length_sq, 0.0, 1.0);
        let nearest = e.a + ab * t;
        let distance = length(p - nearest);
        coverage = max(coverage, clamp(half_width + 0.75 - distance, 0.0, 1.0));
    }
    return coverage;
}

@compute @workgroup_size(8, 8)
fn main(@builtin(global_invocation_id) id: vec3u) {
    if (id.x >= params.width || id.y >= params.height) { return; }
    let layer = params.scale > 0.5;
    var result = select(vec4f(1.0, 1.0, 1.0, 1.0), vec4f(0.0), layer);
    for (var pi = 0u; pi < params.count; pi = pi + 1u) {
        let info = paths[pi];
        let pixel = vec2f(f32(id.x) + 0.5, f32(id.y) + 0.5);
        if (pixel.x < info.bbox.x - 1.0 || pixel.x > info.bbox.z + 1.0 || pixel.y < info.bbox.y - 1.0 || pixel.y > info.bbox.w + 1.0) {
            continue;
        }
        var coverage = 0.0;
        if (info.geometry != 1u) {
            let offsets = array<vec2f, 4>(vec2f(0.25, 0.25), vec2f(0.75, 0.25), vec2f(0.25, 0.75), vec2f(0.75, 0.75));
            for (var si = 0u; si < 4u; si = si + 1u) {
                let p = vec2f(f32(id.x), f32(id.y)) + offsets[si];
                if (inside_fill(p, info) && inside_clip(p, info)) { coverage = coverage + 0.25; }
            }
        } else {
            let center = vec2f(f32(id.x) + 0.5, f32(id.y) + 0.5);
            if (inside_clip(center, info)) {
                coverage = stroke_coverage(center, info);
            }
        }
        if (coverage > 0.0) {
            let color = paint_color(info, vec2f(f32(id.x) + 0.5, f32(id.y) + 0.5));
            let a = color.a * coverage;
            if (layer) {
                result = vec4f(color.rgb * a, a) + result * (1.0 - a);
            } else {
                result = vec4f(color.rgb * a + result.rgb * (1.0 - a), 1.0);
            }
        }
    }
    textureStore(output, vec2i(i32(id.x), i32(id.y)), result);
}
"#;

#[cfg(test)]
mod tests {
    #[test]
    fn wgpu_context_defaults_to_empty_flags() {
        let options = super::WgpuContextOptions::default();
        assert!(options.flags.is_empty());
    }

    #[test]
    fn external_texture_can_be_wrapped_as_a_target() {
        // CI runners have no GPU adapter; skip instead of failing the suite.
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let texture = context
            .device()
            .create_texture(&super::wgpu_lib::TextureDescriptor {
                label: Some("external-target-test"),
                size: super::wgpu_lib::Extent3d {
                    width: 8,
                    height: 8,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: super::wgpu_lib::TextureDimension::D2,
                format: super::wgpu_lib::TextureFormat::Rgba8Unorm,
                usage: super::wgpu_lib::TextureUsages::STORAGE_BINDING
                    | super::wgpu_lib::TextureUsages::RENDER_ATTACHMENT
                    | super::wgpu_lib::TextureUsages::COPY_SRC,
                view_formats: &[],
            });
        let target = WgpuTarget::from_texture(&context, texture, 96.0).expect("target");
        assert_eq!((target.width(), target.height()), (8, 8));
    }

    #[test]
    fn readback_rejects_targets_from_another_context() {
        let Ok(first) = WgpuContext::new_blocking() else {
            return;
        };
        let Ok(second) = WgpuContext::new_blocking() else {
            return;
        };
        let target = WgpuTarget::from_pixels(&first, 8, 8, 96.0).expect("target");
        let mut readback = WgpuReadback::new(&second, 8, 8).expect("readback");
        let error = readback
            .read_target(&second, &target)
            .expect_err("cross-context readback must fail");
        assert!(
            error.to_string().contains("same wgpu device"),
            "unexpected readback error: {error}"
        );
        assert!(target.read_rgba(&second).is_err());
    }

    #[test]
    fn target_can_copy_to_a_display_texture() {
        // CI runners have no GPU adapter; skip instead of failing the suite.
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let destination = context
            .device()
            .create_texture(&super::wgpu_lib::TextureDescriptor {
                label: Some("display-target-test"),
                size: super::wgpu_lib::Extent3d {
                    width: 8,
                    height: 8,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: super::wgpu_lib::TextureDimension::D2,
                format: super::wgpu_lib::TextureFormat::Rgba8Unorm,
                usage: super::wgpu_lib::TextureUsages::COPY_DST
                    | super::wgpu_lib::TextureUsages::TEXTURE_BINDING,
                view_formats: &[],
            });
        let target = WgpuTarget::from_pixels(&context, 8, 8, 96.0).expect("target");
        target
            .copy_to_texture(&context, &destination)
            .expect("copy");
    }

    use super::{CachedGlyph, GlyphCache, WgpuBackend, WgpuContext, WgpuReadback, WgpuTarget};
    use crate::prepared::PreparedScene;
    use crate::renderer::{CpuRenderer, RasterTarget};
    use ofdbox_folio_ir::{
        BlendMode, Clip, Element, FillRule, GradientExtend, GradientStop, Group, LineCap, LineJoin,
        LinearGradient, Matrix, Paint, Path, PathElement, Point, RadialGradient, RadialShading,
        Rect, Rgba, Scene, Size, SoftMask, SoftMaskMode, StrokePaint, StrokeStyle, TilingElement,
    };

    fn rect_path(x: f64, y: f64, width: f64, height: f64) -> std::sync::Arc<Path> {
        let mut path = Path::new();
        path.move_to(Point::new(x, y));
        path.line_to(Point::new(x + width, y));
        path.line_to(Point::new(x + width, y + height));
        path.line_to(Point::new(x, y + height));
        path.close();
        std::sync::Arc::new(path)
    }

    fn square(x: f64, y: f64, width: f64, height: f64, color: Rgba) -> PathElement {
        PathElement {
            path: rect_path(x, y, width, height),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(color)),
            stroke: None,
            rule: FillRule::NonZero,
        }
    }

    fn pixel_at(pixels: &[u8], width: u32, height: u32, x_mm: f64, y_mm: f64) -> [u8; 4] {
        let scale = 96.0 / 25.4;
        let x = ((x_mm * scale) as u32).min(width - 1);
        let y = ((y_mm * scale) as u32).min(height - 1);
        let index = ((y * width + x) * 4) as usize;
        [
            pixels[index],
            pixels[index + 1],
            pixels[index + 2],
            pixels[index + 3],
        ]
    }

    fn assert_gpu_path_used(backend: &WgpuBackend) {
        let stats = backend.cache_stats_detailed();
        assert!(
            stats.path_runs > 0 && stats.compute_passes > 0,
            "expected the GPU path pipeline, got {stats:?}"
        );
    }

    fn rectangle(x: f64, y: f64) -> PathElement {
        let mut path = Path::new();
        path.move_to(Point::new(x, y));
        path.line_to(Point::new(x + 10.0, y));
        path.line_to(Point::new(x + 10.0, y + 10.0));
        path.line_to(Point::new(x, y + 10.0));
        path.close();
        PathElement {
            path: std::sync::Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
            stroke: None,
            rule: FillRule::NonZero,
        }
    }

    #[test]
    fn renders_blend_mode_groups_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut backdrop = rectangle(0.0, 0.0);
        backdrop.fill = Some(Paint::Color(Rgba::from_rgb(0, 0, 255)));
        let mut foreground = rectangle(0.0, 0.0);
        foreground.fill = Some(Paint::Color(Rgba::from_rgb(255, 0, 0)));
        let root = Group {
            children: vec![
                Element::Path(backdrop),
                Element::Group(Group {
                    blend: BlendMode::Multiply,
                    children: vec![Element::Path(foreground)],
                    ..Group::default()
                }),
            ],
            ..Group::default()
        };
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let index = ((target.height() / 2 * target.width() + target.width() / 2) * 4) as usize;
        assert!(pixels[index] < 40, "multiply result red: {}", pixels[index]);
        assert!(
            pixels[index + 2] < 40,
            "multiply result blue: {}",
            pixels[index + 2]
        );
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn renders_non_isolated_group_backdrop_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut backdrop = rectangle(0.0, 0.0);
        backdrop.fill = Some(Paint::Color(Rgba::from_rgb(0, 0, 255)));
        let mut foreground = rectangle(0.0, 0.0);
        foreground.fill = Some(Paint::Color(Rgba::from_rgb(255, 0, 0)));
        let root = Group {
            children: vec![
                Element::Path(backdrop),
                Element::Group(Group {
                    isolated: false,
                    children: vec![Element::Group(Group {
                        blend: BlendMode::Multiply,
                        children: vec![Element::Path(foreground)],
                        ..Group::default()
                    })],
                    ..Group::default()
                }),
            ],
            ..Group::default()
        };
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let index = ((target.height() / 2 * target.width() + target.width() / 2) * 4) as usize;
        assert!(
            pixels[index] < 40 && pixels[index + 2] < 40,
            "non-isolated group should inherit blue backdrop: {:?}",
            &pixels[index..index + 4]
        );
    }

    #[test]
    fn capability_helpers_require_the_base_pipelines() {
        let supported = super::WgpuCapabilities {
            solid_paths: true,
            strokes: true,
            linear_gradients: true,
            radial_gradients: true,
            clips: true,
            text_outlines: true,
            images: true,
            blend_modes: true,
        };
        assert!(supported.supports_soft_masks());
        assert!(supported.supports_knockout_groups());
        assert!(supported.supports_tiling_patterns());
        assert!(supported.supports_drop_shadows());
        assert!(supported.supports_isolated_groups());
        let unsupported = super::WgpuCapabilities {
            solid_paths: false,
            ..supported
        };
        assert!(!unsupported.supports_soft_masks());
        assert!(!unsupported.supports_drop_shadows());
    }

    #[test]
    fn gpu_direct_plan_records_empty_image_diagnostic() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(&b""[..]),
            0,
            0,
        ));
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Image(ofdbox_folio_ir::ImageElement {
                    image,
                    rect: Rect::new(0.0, 0.0, 0.0, 0.0),
                    transform: Matrix::IDENTITY,
                    alpha: 1.0,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let plan = std::sync::Arc::new(PreparedScene::from_scene(&scene));
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend
            .render_plan_region(plan, &target, (0.0, 0.0))
            .expect("direct plan render");
        let diagnostics = backend.take_diagnostics();
        assert!(diagnostics.iter().any(|diagnostic| {
            diagnostic.code == ofdbox_folio_ir::DiagnosticCode::Image
                && diagnostic.message.contains("no drawable size")
        }));
        assert!(backend.take_diagnostics().is_empty());
    }

    #[test]
    fn gpu_shadow_margin_helper_matches_plan() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 128),
                        offset: (2.0, 3.0),
                        blur: 1.0,
                    }),
                    children: vec![Element::Path(square(
                        1.0,
                        1.0,
                        5.0,
                        5.0,
                        Rgba::from_rgb(255, 0, 0),
                    ))],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        assert_eq!(backend.shadow_margin_px(&scene, 96.0), 24);
        assert_eq!(backend.shadow_margin_px(&scene, 144.0), 36);
    }

    #[test]
    fn gpu_records_image_decode_diagnostics_once() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(&b"broken"[..]),
            4,
            4,
        ));
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Image(ofdbox_folio_ir::ImageElement {
                    image,
                    rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                    transform: Matrix::IDENTITY,
                    alpha: 1.0,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        render_scene_pixels(&backend, &scene);
        render_scene_pixels(&backend, &scene);
        let diagnostics = backend.take_diagnostics();
        assert_eq!(diagnostics.len(), 1, "diagnostics should be deduplicated");
        assert_eq!(diagnostics[0].code, ofdbox_folio_ir::DiagnosticCode::Image);
        assert!(backend.take_diagnostics().is_empty());
    }

    #[test]
    fn group_shadow_uses_one_silhouette_for_overlapping_children() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let scene = Scene {
            size: Size::new(40.0, 40.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 128),
                        offset: (8.0, 8.0),
                        blur: 0.0,
                    }),
                    children: vec![
                        Element::Path(square(5.0, 5.0, 10.0, 10.0, Rgba::from_rgb(255, 0, 0))),
                        Element::Path(square(10.0, 10.0, 10.0, 10.0, Rgba::from_rgb(0, 0, 255))),
                    ],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let (pixels, width, height) = render_scene_pixels(&backend, &scene);
        let single = pixel_at(&pixels, width, height, 15.0, 21.0);
        let overlap = pixel_at(&pixels, width, height, 21.0, 21.0);
        assert!(
            single[0] > 90 && single[0] < 170 && single[0] == single[1] && single[1] == single[2],
            "single shadow should be translucent gray: {single:?}"
        );
        assert!(
            overlap[0].abs_diff(single[0]) <= 4,
            "overlapping children must cast one silhouette, single={single:?} overlap={overlap:?}"
        );
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn renders_group_shadow_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let scene = Scene {
            size: Size::new(40.0, 40.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 255),
                        offset: (4.0, 4.0),
                        blur: 0.0,
                    }),
                    children: vec![Element::Path(rectangle(5.0, 5.0))],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = usize::try_from(target.width()).expect("width");
        let height = usize::try_from(target.height()).expect("height");
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = (x_mm / 25.4 * 96.0) as usize;
            let y = (y_mm / 25.4 * 96.0) as usize;
            let index = (y.min(height - 1) * width + x.min(width - 1)) * 4;
            [
                pixels[index],
                pixels[index + 1],
                pixels[index + 2],
                pixels[index + 3],
            ]
        };
        assert_eq!(pixel(10.0, 10.0), [255, 0, 0, 255]);
        assert_eq!(pixel(17.0, 17.0), [0, 0, 0, 255]);
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn nested_clips_intersect_paths() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let outer_clip = std::sync::Arc::new(Clip {
            path: rect_path(0.0, 0.0, 20.0, 20.0),
            rule: FillRule::NonZero,
        });
        let inner_clip = std::sync::Arc::new(Clip {
            path: rect_path(10.0, 10.0, 20.0, 20.0),
            rule: FillRule::NonZero,
        });
        let inner = Group {
            clip: Some(inner_clip),
            children: vec![Element::Path(square(
                0.0,
                0.0,
                30.0,
                30.0,
                Rgba::from_rgb(255, 0, 0),
            ))],
            ..Group::default()
        };
        let outer = Group {
            clip: Some(outer_clip),
            children: vec![Element::Group(inner)],
            ..Group::default()
        };
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root: Group {
                children: vec![Element::Group(outer)],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        let inside = pixel_at(&pixels, width, height, 15.0, 15.0);
        assert!(inside[0] > 200 && inside[1] < 40, "inside: {inside:?}");
        for (x, y) in [(5.0, 5.0), (15.0, 5.0), (5.0, 15.0), (25.0, 25.0)] {
            let outside = pixel_at(&pixels, width, height, x, y);
            assert!(
                outside[0] > 200 && outside[1] > 200,
                "outside at {x},{y}: {outside:?}"
            );
        }
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn group_opacity_composites_overlapping_children_together() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    opacity: 0.5,
                    children: vec![
                        Element::Path(square(0.0, 0.0, 10.0, 10.0, Rgba::from_rgb(255, 0, 0))),
                        Element::Path(square(5.0, 5.0, 10.0, 10.0, Rgba::from_rgb(255, 0, 0))),
                    ],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        let single = pixel_at(&pixels, width, height, 2.0, 2.0);
        let overlap = pixel_at(&pixels, width, height, 7.0, 7.0);
        for pixel in [single, overlap] {
            assert!(pixel[0] > 245, "red: {pixel:?}");
            assert!((115..=140).contains(&pixel[1]), "green: {pixel:?}");
            assert!((115..=140).contains(&pixel[2]), "blue: {pixel:?}");
            assert_eq!(pixel[3], 255);
        }
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn supports_soft_masks_and_transfer_tables_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let make_mask = |mode: SoftMaskMode, transfer: Option<Vec<u8>>| {
            let mask_paint = match mode {
                SoftMaskMode::Alpha => Rgba::new(255, 255, 255, 128),
                SoftMaskMode::Luminosity => Rgba::new(128, 128, 128, 255),
            };
            std::sync::Arc::new(SoftMask {
                group: std::sync::Arc::new(Group {
                    children: vec![Element::Path(square(0.0, 0.0, 10.0, 10.0, mask_paint))],
                    ..Group::default()
                }),
                mode,
                backdrop: None,
                transfer,
            })
        };
        let build = |x: f64, mode: SoftMaskMode, transfer: Option<Vec<u8>>| {
            Element::Group(Group {
                transform: Matrix::translate(x, 0.0),
                mask: Some(make_mask(mode, transfer)),
                children: vec![Element::Path(square(
                    0.0,
                    0.0,
                    10.0,
                    10.0,
                    Rgba::from_rgb(255, 0, 0),
                ))],
                ..Group::default()
            })
        };
        let build_with_backdrop = || {
            Element::Group(Group {
                transform: Matrix::translate(60.0, 0.0),
                mask: Some(std::sync::Arc::new(SoftMask {
                    group: std::sync::Arc::new(Group::default()),
                    mode: SoftMaskMode::Luminosity,
                    backdrop: Some(Rgba::new(255, 255, 255, 255)),
                    transfer: None,
                })),
                children: vec![Element::Path(square(
                    0.0,
                    0.0,
                    10.0,
                    10.0,
                    Rgba::from_rgb(255, 0, 0),
                ))],
                ..Group::default()
            })
        };
        let scene = Scene {
            size: Size::new(80.0, 20.0),
            root: Group {
                children: vec![
                    build(0.0, SoftMaskMode::Luminosity, None),
                    build(20.0, SoftMaskMode::Alpha, None),
                    build(40.0, SoftMaskMode::Luminosity, Some(vec![0; 256])),
                    build_with_backdrop(),
                ],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        for x in [5.0, 25.0] {
            let pixel = pixel_at(&pixels, width, height, x, 5.0);
            assert!(pixel[0] > 245, "masked red: {pixel:?}");
            assert!((115..=140).contains(&pixel[1]), "masked green: {pixel:?}");
            assert!((115..=140).contains(&pixel[2]), "masked blue: {pixel:?}");
        }
        let hidden = pixel_at(&pixels, width, height, 45.0, 5.0);
        assert!(
            hidden[0] > 245 && hidden[1] > 245 && hidden[2] > 245,
            "hidden: {hidden:?}"
        );
        let backdrop = pixel_at(&pixels, width, height, 65.0, 5.0);
        assert!(
            backdrop[0] > 245 && backdrop[1] < 20 && backdrop[2] < 20,
            "backdrop: {backdrop:?}"
        );
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn transparent_target_preserves_straight_alpha() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(square(
                    0.0,
                    0.0,
                    10.0,
                    10.0,
                    Rgba::new(255, 0, 0, 128),
                ))],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0)
            .expect("target")
            .with_transparent_background();
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let pixel = pixel_at(&pixels, target.width(), target.height(), 5.0, 5.0);
        assert!(pixel[0] >= 253, "red: {pixel:?}");
        assert!(pixel[1] <= 2 && pixel[2] <= 2, "green/blue: {pixel:?}");
        assert!((126..=130).contains(&pixel[3]), "alpha: {pixel:?}");
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn draws_tiling_patterns_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let tiling = TilingElement {
            children: vec![Element::Path(square(
                0.0,
                0.0,
                5.0,
                5.0,
                Rgba::from_rgb(255, 0, 0),
            ))],
            transform: Matrix::IDENTITY,
            bbox: Some(Rect::new(0.0, 0.0, 5.0, 5.0)),
            bbox_clip: Some(std::sync::Arc::new(Clip {
                path: rect_path(0.0, 0.0, 5.0, 5.0),
                rule: FillRule::NonZero,
            })),
            cell_width: 5.0,
            cell_height: 5.0,
            tiling_type: 1,
            isolated: false,
            paint_bounds: Some(Rect::new(0.0, 0.0, 15.0, 15.0)),
            scene_size: Size::new(15.0, 15.0),
        };
        let scene = Scene {
            size: Size::new(15.0, 15.0),
            root: Group {
                children: vec![Element::Group(Group {
                    tiling: Some(std::sync::Arc::new(tiling)),
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        for (x, y) in [(2.5, 2.5), (7.5, 2.5), (2.5, 7.5), (12.5, 12.5)] {
            let pixel = pixel_at(&pixels, width, height, x, y);
            assert!(pixel[0] > 200 && pixel[1] < 40, "tile {x},{y}: {pixel:?}");
        }
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn draws_knockout_groups_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    knockout: true,
                    children: vec![
                        Element::Path(square(0.0, 0.0, 10.0, 10.0, Rgba::from_rgb(255, 0, 0))),
                        Element::Path(square(5.0, 5.0, 10.0, 10.0, Rgba::new(0, 0, 255, 128))),
                    ],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        let knockout = pixel_at(&pixels, width, height, 7.0, 7.0);
        assert!(
            knockout[0] > 100 && knockout[0] < 160,
            "knockout red: {knockout:?}"
        );
        assert!(
            knockout[1] > 100 && knockout[1] < 160,
            "knockout green: {knockout:?}"
        );
        assert!(knockout[2] > 240, "knockout blue: {knockout:?}");
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn draws_image_shadow_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 255])
                .expect("png data");
        }
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(encoded.into_boxed_slice()),
            1,
            1,
        ));
        let scene = Scene {
            size: Size::new(25.0, 25.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::from_rgb(0, 0, 0),
                        offset: (5.0, 5.0),
                        blur: 0.0,
                    }),
                    children: vec![Element::Image(ofdbox_folio_ir::ImageElement {
                        image,
                        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
                        transform: Matrix::translate(5.0, 5.0),
                        alpha: 1.0,
                    })],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        let solid = pixel_at(&pixels, width, height, 10.0, 10.0);
        let shadow = pixel_at(&pixels, width, height, 17.0, 17.0);
        assert!(solid[0] > 200 && solid[1] < 40, "solid image: {solid:?}");
        assert!(
            shadow[0] < 40 && shadow[1] < 40 && shadow[2] < 40,
            "shadow: {shadow:?}"
        );
        let stats = backend.cache_stats_detailed();
        assert!(
            stats.decor_runs > 0,
            "expected GPU image draws, got {stats:?}"
        );
    }

    #[test]
    fn blend_modes_match_cpu() {
        let modes = [
            BlendMode::Normal,
            BlendMode::Multiply,
            BlendMode::Screen,
            BlendMode::Overlay,
            BlendMode::Darken,
            BlendMode::Lighten,
            BlendMode::ColorDodge,
            BlendMode::ColorBurn,
            BlendMode::HardLight,
            BlendMode::SoftLight,
            BlendMode::Difference,
            BlendMode::Exclusion,
            BlendMode::Hue,
            BlendMode::Saturation,
            BlendMode::Color,
            BlendMode::Luminosity,
        ];
        for mode in modes {
            let scene = Scene {
                size: Size::new(10.0, 10.0),
                root: Group {
                    children: vec![
                        Element::Path(square(0.0, 0.0, 10.0, 10.0, Rgba::from_rgb(30, 120, 220))),
                        Element::Group(Group {
                            blend: mode,
                            children: vec![Element::Path(square(
                                0.0,
                                0.0,
                                10.0,
                                10.0,
                                Rgba::from_rgb(210, 60, 40),
                            ))],
                            ..Group::default()
                        }),
                    ],
                    ..Group::default()
                },
                diagnostics: Vec::new(),
            };
            let Ok(context) = WgpuContext::new_blocking() else {
                return;
            };
            let backend = WgpuBackend::new(context).expect("backend");
            let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
            backend.render_to_target(&scene, &target).expect("render");
            let pixels = target.read_rgba(backend.context()).expect("read");
            let gpu = pixel_at(&pixels, target.width(), target.height(), 5.0, 5.0);
            let mut cpu_target = RasterTarget::from_size(scene.size, 96.0).expect("cpu target");
            CpuRenderer::new(crate::RenderOptions::default())
                .render_scene(&scene, &mut cpu_target)
                .expect("cpu render");
            let cpu = pixel_at(
                cpu_target.data(),
                u32::from(cpu_target.width()),
                u32::from(cpu_target.height()),
                5.0,
                5.0,
            );
            for channel in 0..3 {
                assert!(
                    i32::from(gpu[channel]).abs_diff(i32::from(cpu[channel])) <= 16,
                    "mode {mode:?} channel {channel}: gpu {gpu:?}, cpu {cpu:?}"
                );
            }
        }
    }

    #[test]
    fn nested_clips_restrict_text_and_images() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 255])
                .expect("png data");
        }
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(encoded.into_boxed_slice()),
            1,
            1,
        ));
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let image_group = Group {
            clip: Some(std::sync::Arc::new(Clip {
                path: rect_path(0.0, 0.0, 20.0, 20.0),
                rule: FillRule::NonZero,
            })),
            children: vec![Element::Group(Group {
                clip: Some(std::sync::Arc::new(Clip {
                    path: rect_path(5.0, 5.0, 10.0, 10.0),
                    rule: FillRule::NonZero,
                })),
                children: vec![Element::Image(ofdbox_folio_ir::ImageElement {
                    image,
                    rect: Rect::new(0.0, 0.0, 20.0, 20.0),
                    transform: Matrix::IDENTITY,
                    alpha: 1.0,
                })],
                ..Group::default()
            })],
            ..Group::default()
        };
        let text_group = Group {
            clip: Some(std::sync::Arc::new(Clip {
                path: rect_path(25.0, 0.0, 20.0, 30.0),
                rule: FillRule::NonZero,
            })),
            children: vec![Element::Group(Group {
                clip: Some(std::sync::Arc::new(Clip {
                    path: rect_path(35.0, 0.0, 10.0, 30.0),
                    rule: FillRule::NonZero,
                })),
                children: vec![text_element(&font, 'A', 30.0, 20.0)],
                ..Group::default()
            })],
            ..Group::default()
        };
        let scene = Scene {
            size: Size::new(50.0, 30.0),
            root: Group {
                children: vec![Element::Group(image_group), Element::Group(text_group)],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        let inside_image = pixel_at(&pixels, width, height, 10.0, 10.0);
        assert!(inside_image[0] > 200 && inside_image[1] < 40);
        for (x, y) in [(2.0, 10.0), (18.0, 10.0), (10.0, 2.0), (10.0, 18.0)] {
            let outside = pixel_at(&pixels, width, height, x, y);
            assert!(
                outside[0] > 200 && outside[1] > 200 && outside[2] > 200,
                "image clip at {x},{y}: {outside:?}"
            );
        }
        let px_per_mm: f64 = 96.0 / 25.4;
        let left = ((35.0 * px_per_mm).floor() as u32).saturating_sub(1);
        let right = ((45.0 * px_per_mm).ceil() as u32).min(width);
        let top = 0;
        let bottom = ((30.0 * px_per_mm).ceil() as u32).min(height);
        let mut dark_inside = 0;
        for y in top..bottom {
            for x in left..right {
                let index = ((y * width + x) * 4) as usize;
                if pixels[index] < 128 {
                    dark_inside += 1;
                }
            }
        }
        let mut dark_left = 0;
        for y in 0..bottom {
            for x in ((25.0 * px_per_mm) as u32)..left.saturating_sub(1) {
                let index = ((y * width + x) * 4) as usize;
                if pixels[index] < 200 {
                    dark_left += 1;
                }
            }
        }
        assert_eq!(dark_left, 0, "text escaped the left nested clip");
        assert!(
            dark_inside > 5,
            "expected clipped glyph ink, got {dark_inside}"
        );
        for y in top..bottom {
            for x in left..width {
                let index = ((y * width + x) * 4) as usize;
                if x > right {
                    assert!(
                        pixels[index] > 200 && pixels[index + 1] > 200 && pixels[index + 2] > 200,
                        "text escaped clip at ({x}, {y})"
                    );
                }
            }
        }
        let stats = backend.cache_stats_detailed();
        assert!(
            stats.decor_runs > 0,
            "expected GPU image/text draws, got {stats:?}"
        );
    }

    #[test]
    fn blurs_group_shadows_on_gpu() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 255),
                        offset: (0.0, 0.0),
                        blur: 1.5,
                    }),
                    children: vec![Element::Path(square(
                        10.0,
                        10.0,
                        10.0,
                        10.0,
                        Rgba::from_rgb(255, 0, 0),
                    ))],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let width = target.width();
        let height = target.height();
        let solid = pixel_at(&pixels, width, height, 15.0, 15.0);
        assert!(solid[0] > 200 && solid[1] < 40, "solid: {solid:?}");
        let blurred = pixel_at(&pixels, width, height, 9.5, 15.0);
        assert!(
            blurred[0] < 245 && blurred[0] == blurred[1] && blurred[1] == blurred[2],
            "blurred shadow: {blurred:?}"
        );
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn draws_text_shadow_on_gpu() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let scene = Scene {
            size: Size::new(40.0, 40.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::from_rgb(0, 0, 255),
                        offset: (5.0, 5.0),
                        blur: 0.0,
                    }),
                    children: vec![text_element(&font, 'A', 5.0, 20.0)],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let blue = pixels
            .chunks(4)
            .filter(|pixel| pixel[2] > 150 && pixel[0] < 80 && pixel[1] < 80)
            .count();
        assert!(blue > 5, "expected blue text shadow pixels, got {blue}");
        let stats = backend.cache_stats_detailed();
        assert!(
            stats.decor_runs > 0,
            "expected GPU text shadow draws, got {stats:?}"
        );
    }

    #[test]
    fn culls_paths_outside_the_tile() {
        let scene = Scene {
            size: Size::new(120.0, 40.0),
            root: Group {
                children: vec![
                    Element::Path(rectangle(0.0, 0.0)),
                    Element::Path(rectangle(100.0, 0.0)),
                ],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let prepared = PreparedScene::from_scene(&scene);
        let plan = super::scene::FramePlan::build(&prepared.commands, 100, 100, 96.0, (0.0, 0.0))
            .expect("tile plan");
        assert_eq!(
            plan.paths.len(),
            1,
            "the right-hand path is outside the tile"
        );
    }

    #[test]
    fn renders_text_from_atlas() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let Ok(face) = ttf_parser::Face::parse(font.data(), 0) else {
            return;
        };
        let Some(glyph_id) = face.glyph_index('A').map(|glyph| glyph.0) else {
            return;
        };
        let run = std::sync::Arc::new(ofdbox_folio_ir::GlyphRun::new(
            "A",
            vec![ofdbox_folio_ir::Glyph {
                id: u32::from(glyph_id),
                x: 5.0,
                y: 20.0,
                advance: 7.0,
            }],
            Vec::new(),
        ));
        let mut root = Group::default();
        root.children.push(Element::Path(rectangle(0.0, 0.0)));
        root.children
            .push(Element::Text(ofdbox_folio_ir::TextElement {
                font,
                font_size: 10.0,
                transform: Matrix::IDENTITY,
                run,
                fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 0))),
                stroke: None,
            }));
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let mut dark = 0_u32;
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_y = 0_u32;
        for y in 0..target.height() {
            for x in 0..target.width() {
                let index = ((y * target.width() + x) * 4) as usize;
                if pixels[index] < 128 {
                    dark += 1;
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_y = max_y.max(y);
                }
            }
        }
        assert!(dark > 5, "expected atlas glyph pixels, got {dark}");
        // A 10 mm 'A' with its baseline at y = 20 mm occupies roughly
        // x = 5..12 mm and y = 12..20 mm at 96 dpi.
        let px_per_mm = 96.0 / 25.4;
        let x_min = (5.0 * px_per_mm) as u32;
        let y_min = (12.0 * px_per_mm) as u32;
        let y_max = (20.5 * px_per_mm) as u32;
        assert!(min_x >= x_min, "glyph starts too far left: {min_x}");
        assert!(min_y >= y_min, "glyph starts too high: {min_y}");
        assert!(max_y <= y_max, "glyph baseline too low: {max_y}");
    }

    #[test]
    fn renders_image_quad() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 2, 2);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[
                    255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255, 255, 0, 0, 255,
                ])
                .expect("png data");
        }
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(encoded.into_boxed_slice()),
            2,
            2,
        ));
        let mut root = Group::default();
        root.children
            .push(Element::Image(ofdbox_folio_ir::ImageElement {
                image,
                rect: ofdbox_folio_ir::Rect::new(0.0, 0.0, 10.0, 10.0),
                transform: Matrix::translate(5.0, 5.0),
                alpha: 1.0,
            }));
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let x = (10.0_f64 / 25.4 * 96.0) as u32;
        let y = (10.0_f64 / 25.4 * 96.0) as u32;
        let index = ((y * target.width() + x) * 4) as usize;
        assert!(pixels[index] > 200, "red channel: {}", pixels[index]);
        assert!(pixels[index + 1] < 40);
    }

    fn text_element(
        font: &std::sync::Arc<ofdbox_folio_ir::FontAsset>,
        character: char,
        x: f64,
        y: f64,
    ) -> Element {
        let face = ttf_parser::Face::parse(font.data(), font.face_index()).expect("face");
        let glyph_id = face.glyph_index(character).expect("glyph").0;
        let run = std::sync::Arc::new(ofdbox_folio_ir::GlyphRun::new(
            character.to_string(),
            vec![ofdbox_folio_ir::Glyph {
                id: u32::from(glyph_id),
                x,
                y,
                advance: 7.0,
            }],
            Vec::new(),
        ));
        Element::Text(ofdbox_folio_ir::TextElement {
            font: std::sync::Arc::clone(font),
            font_size: 10.0,
            transform: Matrix::IDENTITY,
            run,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 0))),
            stroke: None,
        })
    }

    #[test]
    fn preserves_text_and_image_order() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 255])
                .expect("png data");
        }
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(encoded.into_boxed_slice()),
            1,
            1,
        ));
        let mut root = Group::default();
        root.children.push(text_element(&font, 'A', 5.0, 12.0));
        root.children
            .push(Element::Image(ofdbox_folio_ir::ImageElement {
                image,
                rect: ofdbox_folio_ir::Rect::new(0.0, 0.0, 30.0, 30.0),
                transform: Matrix::IDENTITY,
                alpha: 1.0,
            }));
        root.children.push(text_element(&font, 'B', 5.0, 25.0));
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let mut dark_top = 0;
        let mut dark_bottom = 0;
        for y in 0..target.height() {
            for x in 0..target.width() {
                let index = ((y * target.width() + x) * 4) as usize;
                if pixels[index] < 64 {
                    if y < target.height() / 3 {
                        dark_top += 1;
                    } else if y > target.height() * 2 / 3 {
                        dark_bottom += 1;
                    }
                }
            }
        }
        assert_eq!(dark_top, 0, "the image must cover the first text run");
        assert!(dark_bottom > 5, "the second text run must be on top");
    }

    #[test]
    fn clips_text_to_group_bounds() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(0.0, 0.0));
        clip_path.line_to(Point::new(7.0, 0.0));
        clip_path.line_to(Point::new(7.0, 30.0));
        clip_path.line_to(Point::new(0.0, 30.0));
        clip_path.close();
        let mut group = Group {
            clip: Some(std::sync::Arc::new(ofdbox_folio_ir::Clip {
                path: std::sync::Arc::new(clip_path),
                rule: FillRule::NonZero,
            })),
            ..Group::default()
        };
        group.children.push(text_element(&font, 'A', 5.0, 20.0));
        let mut root = Group::default();
        root.children.push(Element::Group(group));
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let clip_x = (7.0_f64 / 25.4 * 96.0).ceil() as u32 + 1;
        for y in 0..target.height() {
            for x in clip_x..target.width() {
                let index = ((y * target.width() + x) * 4) as usize;
                assert!(
                    pixels[index] > 200,
                    "pixel at ({x}, {y}) escaped the text clip"
                );
            }
        }
    }

    #[test]
    fn renders_text_in_region_at_offset() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut root = Group::default();
        root.children.push(text_element(&font, 'A', 5.0, 20.0));
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::from_pixels(backend.context(), 64, 64, 96.0).expect("target");
        backend
            .render_region(&scene, &target, (10.0, 30.0))
            .expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let dark = pixels.chunks(4).filter(|pixel| pixel[0] < 128).count();
        assert!(dark > 5, "expected glyph pixels in the tile, got {dark}");
    }

    #[test]
    fn paths_follow_scene_order() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut rectangle = Path::new();
        rectangle.move_to(Point::new(0.0, 0.0));
        rectangle.line_to(Point::new(30.0, 0.0));
        rectangle.line_to(Point::new(30.0, 30.0));
        rectangle.line_to(Point::new(0.0, 30.0));
        rectangle.close();
        let red = Element::Path(PathElement {
            path: std::sync::Arc::new(rectangle),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let mut covered = Group::default();
        covered.children.push(text_element(&font, 'A', 5.0, 20.0));
        covered.children.push(red.clone());
        let mut covered_root = Group::default();
        covered_root.children.push(Element::Group(covered));
        let covered_scene = Scene {
            size: Size::new(30.0, 30.0),
            root: covered_root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), covered_scene.size, 96.0).expect("target");
        backend
            .render_to_target(&covered_scene, &target)
            .expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let dark = pixels.chunks(4).filter(|pixel| pixel[0] < 64).count();
        assert_eq!(dark, 0, "the later path must cover the text");

        let mut on_top = Group::default();
        on_top.children.push(red);
        on_top.children.push(text_element(&font, 'A', 5.0, 20.0));
        let mut on_top_root = Group::default();
        on_top_root.children.push(Element::Group(on_top));
        let on_top_scene = Scene {
            size: Size::new(30.0, 30.0),
            root: on_top_root,
            diagnostics: Vec::new(),
        };
        backend
            .render_to_target(&on_top_scene, &target)
            .expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let dark = pixels.chunks(4).filter(|pixel| pixel[0] < 64).count();
        assert!(dark > 5, "the later text must be visible over the path");
    }

    #[test]
    fn glyph_cache_evicts_least_recently_used() {
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(&b""[..]),
            0,
        ));
        let glyph = |font: &std::sync::Arc<ofdbox_folio_ir::FontAsset>| CachedGlyph {
            _font: std::sync::Arc::clone(font),
            path: std::sync::Arc::new(Path::new()),
        };
        let mut cache = GlyphCache::new(2);
        cache.insert((1, 1), glyph(&font));
        cache.insert((2, 2), glyph(&font));
        assert!(cache.get((1, 1)).is_some());
        cache.insert((3, 3), glyph(&font));
        assert!(
            cache.get((2, 2)).is_none(),
            "least recently used entry should be evicted"
        );
        assert!(cache.get((1, 1)).is_some());
        assert!(cache.get((3, 3)).is_some());
    }

    #[test]
    fn renders_gradient_text() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut element = text_element(&font, 'A', 5.0, 20.0);
        if let Element::Text(text) = &mut element {
            text.fill = Some(Paint::LinearGradient(ofdbox_folio_ir::LinearGradient {
                start: Point::new(5.0, 20.0),
                end: Point::new(12.0, 20.0),
                stops: vec![
                    ofdbox_folio_ir::GradientStop {
                        offset: 0.0,
                        color: Rgba::from_rgb(255, 0, 0),
                    },
                    ofdbox_folio_ir::GradientStop {
                        offset: 0.5,
                        color: Rgba::from_rgb(0, 255, 0),
                    },
                    ofdbox_folio_ir::GradientStop {
                        offset: 1.0,
                        color: Rgba::from_rgb(0, 0, 255),
                    },
                ],
                extend: Default::default(),
                extend_start: true,
                extend_end: true,
            }));
        }
        let mut root = Group::default();
        root.children.push(element);
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let mut red = 0;
        let mut green = 0;
        let mut blue = 0;
        for pixel in pixels.chunks(4) {
            if pixel[0] > 160 && pixel[2] < 100 {
                red += 1;
            }
            if pixel[1] > 160 && pixel[0] < 100 && pixel[2] < 100 {
                green += 1;
            }
            if pixel[2] > 160 && pixel[0] < 100 {
                blue += 1;
            }
        }
        assert!(red > 5, "expected red gradient pixels, got {red}");
        assert!(green > 5, "expected green gradient pixels, got {green}");
        assert!(blue > 5, "expected blue gradient pixels, got {blue}");
    }

    #[test]
    fn renders_gradient_text_stroke() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut element = text_element(&font, 'A', 5.0, 20.0);
        if let Element::Text(text) = &mut element {
            text.fill = None;
            text.stroke = Some(ofdbox_folio_ir::StrokePaint {
                paint: Paint::LinearGradient(LinearGradient {
                    start: Point::new(5.0, 20.0),
                    end: Point::new(12.0, 20.0),
                    stops: vec![
                        GradientStop {
                            offset: 0.0,
                            color: Rgba::from_rgb(255, 0, 0),
                        },
                        GradientStop {
                            offset: 0.5,
                            color: Rgba::from_rgb(0, 255, 0),
                        },
                        GradientStop {
                            offset: 1.0,
                            color: Rgba::from_rgb(0, 0, 255),
                        },
                    ],
                    extend: GradientExtend::Pad,
                    extend_start: true,
                    extend_end: true,
                }),
                style: ofdbox_folio_ir::StrokeStyle {
                    width: 1.0,
                    ..Default::default()
                },
            });
        }
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root: Group {
                children: vec![element],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let Some((pixels, _, _)) = render_gpu_scene(&scene) else {
            return;
        };
        let mut red = 0;
        let mut green = 0;
        let mut blue = 0;
        for pixel in pixels.chunks(4) {
            if pixel[0] > 160 && pixel[2] < 100 {
                red += 1;
            }
            if pixel[1] > 160 && pixel[0] < 100 && pixel[2] < 100 {
                green += 1;
            }
            if pixel[2] > 160 && pixel[0] < 100 {
                blue += 1;
            }
        }
        assert!(red > 5, "expected red text-stroke pixels, got {red}");
        assert!(green > 5, "expected green text-stroke pixels, got {green}");
        assert!(blue > 5, "expected blue text-stroke pixels, got {blue}");
    }

    #[test]
    fn renders_radial_gradient_text() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let mut element = text_element(&font, 'A', 5.0, 20.0);
        if let Element::Text(text) = &mut element {
            text.fill = Some(Paint::RadialGradient(ofdbox_folio_ir::RadialGradient {
                start_center: Point::new(8.5, 17.5),
                start_radius: 2.5,
                end_center: Point::new(9.5, 17.0),
                end_radius: 3.5,
                stops: vec![
                    ofdbox_folio_ir::GradientStop {
                        offset: 0.0,
                        color: Rgba::from_rgb(255, 0, 0),
                    },
                    ofdbox_folio_ir::GradientStop {
                        offset: 1.0,
                        color: Rgba::from_rgb(0, 0, 255),
                    },
                ],
                extend: Default::default(),
                extend_start: true,
                extend_end: true,
                eccentricity: 0.8,
                angle: 30.0,
                shading: None,
            }));
        }
        let mut root = Group::default();
        root.children.push(element);
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let mut red = 0;
        let mut blue = 0;
        for pixel in pixels.chunks(4) {
            if pixel[0] > 160 && pixel[2] < 100 {
                red += 1;
            }
            if pixel[2] > 160 && pixel[0] < 100 {
                blue += 1;
            }
        }
        assert!(red > 5, "expected radial center pixels, got {red}");
        assert!(blue > 5, "expected radial edge pixels, got {blue}");
    }

    #[test]
    fn clips_image_to_group_bounds() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut encoded = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut encoded, 1, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 255])
                .expect("png data");
        }
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(encoded.into_boxed_slice()),
            1,
            1,
        ));
        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(0.0, 0.0));
        clip_path.line_to(Point::new(7.0, 0.0));
        clip_path.line_to(Point::new(0.0, 30.0));
        clip_path.close();
        let mut group = Group {
            clip: Some(std::sync::Arc::new(ofdbox_folio_ir::Clip {
                path: std::sync::Arc::new(clip_path),
                rule: FillRule::NonZero,
            })),
            ..Group::default()
        };
        group
            .children
            .push(Element::Image(ofdbox_folio_ir::ImageElement {
                image,
                rect: ofdbox_folio_ir::Rect::new(0.0, 0.0, 30.0, 30.0),
                transform: Matrix::IDENTITY,
                alpha: 1.0,
            }));
        let mut root = Group::default();
        root.children.push(Element::Group(group));
        let scene = Scene {
            size: Size::new(30.0, 30.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let inside_box = (
            (25.0_f64 / 25.4 * 96.0) as u32,
            (5.0_f64 / 25.4 * 96.0) as u32,
        );
        let index = ((inside_box.1 * target.width() + inside_box.0) * 4) as usize;
        assert!(
            pixels[index] > 200,
            "a point inside the clip bounds but outside the triangle must be clipped"
        );
        let clip_x = (7.0_f64 / 25.4 * 96.0).ceil() as u32 + 1;
        for y in 0..target.height() {
            for x in clip_x..target.width() {
                let index = ((y * target.width() + x) * 4) as usize;
                assert!(
                    pixels[index] > 200,
                    "pixel at ({x}, {y}) escaped the image clip"
                );
            }
        }
    }

    #[test]
    fn text_stroke_covers_more_pixels() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let font = std::sync::Arc::new(ofdbox_folio_ir::FontAsset::new(
            std::sync::Arc::from(font_data.into_boxed_slice()),
            0,
        ));
        let backend = WgpuBackend::new(context).expect("backend");
        let count = |element: Element| {
            let mut root = Group::default();
            root.children.push(element);
            let scene = Scene {
                size: Size::new(30.0, 30.0),
                root,
                diagnostics: Vec::new(),
            };
            let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
            backend.render_to_target(&scene, &target).expect("render");
            target
                .read_rgba(backend.context())
                .expect("read")
                .chunks(4)
                .filter(|pixel| pixel[0] < 128)
                .count()
        };
        let regular = count(text_element(&font, 'A', 5.0, 20.0));
        let mut stroked = text_element(&font, 'A', 5.0, 20.0);
        if let Element::Text(text) = &mut stroked {
            text.stroke = Some(ofdbox_folio_ir::StrokePaint {
                paint: Paint::Color(Rgba::from_rgb(0, 0, 0)),
                style: ofdbox_folio_ir::StrokeStyle {
                    width: 0.4,
                    ..Default::default()
                },
            });
        }
        let thicker = count(stroked);
        assert!(
            thicker > regular,
            "text stroke must cover more pixels: {thicker} vs {regular}"
        );
    }

    #[test]
    fn renders_linear_gradient_path() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(20.0, 0.0));
        path.line_to(Point::new(20.0, 20.0));
        path.line_to(Point::new(0.0, 20.0));
        path.close();
        let mut root = Group::default();
        root.children.push(Element::Path(PathElement {
            path: std::sync::Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::LinearGradient(ofdbox_folio_ir::LinearGradient {
                start: Point::new(0.0, 0.0),
                end: Point::new(20.0, 0.0),
                stops: vec![
                    ofdbox_folio_ir::GradientStop {
                        offset: 0.0,
                        color: Rgba::from_rgb(255, 0, 0),
                    },
                    ofdbox_folio_ir::GradientStop {
                        offset: 1.0,
                        color: Rgba::from_rgb(0, 0, 255),
                    },
                ],
                extend: Default::default(),
                extend_start: true,
                extend_end: true,
            })),
            stroke: None,
            rule: FillRule::NonZero,
        }));
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let red = (
            (5.0_f64 / 25.4 * 96.0) as u32,
            (10.0_f64 / 25.4 * 96.0) as u32,
        );
        let blue = (
            (15.0_f64 / 25.4 * 96.0) as u32,
            (10.0_f64 / 25.4 * 96.0) as u32,
        );
        let red_index = ((red.1 * target.width() + red.0) * 4) as usize;
        let blue_index = ((blue.1 * target.width() + blue.0) * 4) as usize;
        assert!(pixels[red_index] > 180, "red gradient side missing");
        assert!(pixels[blue_index + 2] > 180, "blue gradient side missing");
    }

    fn radial_path_scene(shading: Option<RadialShading>) -> Scene {
        let mut element = rectangle(0.0, 0.0);
        element.fill = Some(Paint::RadialGradient(RadialGradient {
            start_center: Point::new(5.0, 5.0),
            start_radius: 1.0,
            end_center: Point::new(5.0, 5.0),
            end_radius: 5.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 0.5,
                    color: Rgba::from_rgb(0, 255, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 255),
                },
            ],
            extend: GradientExtend::Pad,
            extend_start: true,
            extend_end: true,
            eccentricity: 0.0,
            angle: 0.0,
            shading,
        }));
        Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(element)],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    fn render_gpu_scene(scene: &Scene) -> Option<(Vec<u8>, u32, u32)> {
        let Ok(context) = WgpuContext::new_blocking() else {
            return None;
        };
        let backend = WgpuBackend::new(context).ok()?;
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).ok()?;
        backend.render_to_target(scene, &target).ok()?;
        let pixels = target.read_rgba(backend.context()).ok()?;
        Some((pixels, target.width(), target.height()))
    }

    fn sample_pixel(pixels: &[u8], width: u32, height: u32, x_mm: f64, y_mm: f64) -> [u8; 4] {
        let x = (x_mm / 25.4 * 96.0) as u32;
        let y = (y_mm / 25.4 * 96.0) as u32;
        let index = ((y.min(height - 1) * width + x.min(width - 1)) * 4) as usize;
        [
            pixels[index],
            pixels[index + 1],
            pixels[index + 2],
            pixels[index + 3],
        ]
    }

    #[test]
    fn renders_radial_gradient_path() {
        let scene = radial_path_scene(None);
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let center = sample_pixel(&pixels, width, height, 5.0, 5.0);
        let middle = sample_pixel(&pixels, width, height, 8.0, 5.0);
        let edge = sample_pixel(&pixels, width, height, 9.5, 5.0);
        assert!(center[0] > 180, "radial center was not red: {center:?}");
        assert!(
            middle[1] > 120 && middle[0] < 150,
            "radial middle was not green: {middle:?}"
        );
        assert!(edge[2] > 150, "radial edge was not blue: {edge:?}");
    }

    #[test]
    fn renders_radial_gradient_path_with_parameter_range() {
        let scene = radial_path_scene(Some(RadialShading {
            parameter_start: 0.25,
            parameter_end: 0.75,
            color_frequency: 1.0,
        }));
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let center = sample_pixel(&pixels, width, height, 5.0, 5.0);
        let middle = sample_pixel(&pixels, width, height, 7.5, 5.0);
        let outer = sample_pixel(&pixels, width, height, 9.5, 5.0);
        assert!(
            center == [255, 255, 255, 255],
            "the parameter range start was ignored: {center:?}"
        );
        assert!(
            middle[1] > 150 && middle[0] < 100,
            "the allowed radial band was not green: {middle:?}"
        );
        assert!(
            outer == [255, 255, 255, 255],
            "the parameter range end was ignored: {outer:?}"
        );
    }

    fn radial_fill_mut(scene: &mut Scene) -> &mut RadialGradient {
        let Element::Path(path) = &mut scene.root.children[0] else {
            panic!("expected a path element");
        };
        let Some(Paint::RadialGradient(radial)) = path.fill.as_mut() else {
            panic!("expected a radial fill");
        };
        radial
    }

    #[test]
    fn renders_radial_gradient_path_with_eccentricity() {
        let mut scene = radial_path_scene(None);
        radial_fill_mut(&mut scene).eccentricity = 0.8;
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let horizontal = sample_pixel(&pixels, width, height, 8.0, 5.0);
        let vertical = sample_pixel(&pixels, width, height, 5.0, 8.0);
        assert!(
            horizontal[1] > 120 && horizontal[0] < 150,
            "the major axis was distorted: {horizontal:?}"
        );
        assert!(
            vertical[2] > 150,
            "the minor axis was not compressed: {vertical:?}"
        );
    }

    #[test]
    fn renders_radial_gradient_path_with_repeat_frequency() {
        let mut scene = radial_path_scene(Some(RadialShading {
            parameter_start: 0.0,
            parameter_end: 1.0,
            color_frequency: 2.0,
        }));
        radial_fill_mut(&mut scene).extend = GradientExtend::Repeat;
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let middle = sample_pixel(&pixels, width, height, 7.0, 5.0);
        assert!(
            middle[1] > 150 && middle[0] < 100,
            "the repeat frequency was ignored: {middle:?}"
        );
    }

    #[test]
    fn renders_linear_gradient_path_with_stops_and_repeat() {
        let mut element = rectangle(0.0, 0.0);
        element.fill = Some(Paint::LinearGradient(LinearGradient {
            start: Point::new(0.0, 0.0),
            end: Point::new(5.0, 0.0),
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 0.5,
                    color: Rgba::from_rgb(0, 255, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 255),
                },
            ],
            extend: GradientExtend::Repeat,
            extend_start: true,
            extend_end: true,
        }));
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(element)],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let middle = sample_pixel(&pixels, width, height, 2.5, 5.0);
        let repeated = sample_pixel(&pixels, width, height, 7.5, 5.0);
        assert!(
            middle[1] > 150 && middle[0] < 100,
            "the middle stop was ignored: {middle:?}"
        );
        assert!(
            repeated[1] > 150 && repeated[0] < 100,
            "the repeated gradient was ignored: {repeated:?}"
        );
    }

    #[test]
    fn renders_linear_gradient_stroke() {
        let mut path = Path::new();
        path.move_to(Point::new(1.0, 5.0));
        path.line_to(Point::new(9.0, 5.0));
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: std::sync::Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: None,
                    stroke: Some(ofdbox_folio_ir::StrokePaint {
                        paint: Paint::LinearGradient(LinearGradient {
                            start: Point::new(1.0, 0.0),
                            end: Point::new(9.0, 0.0),
                            stops: vec![
                                GradientStop {
                                    offset: 0.0,
                                    color: Rgba::from_rgb(255, 0, 0),
                                },
                                GradientStop {
                                    offset: 0.5,
                                    color: Rgba::from_rgb(0, 255, 0),
                                },
                                GradientStop {
                                    offset: 1.0,
                                    color: Rgba::from_rgb(0, 0, 255),
                                },
                            ],
                            extend: GradientExtend::Pad,
                            extend_start: true,
                            extend_end: true,
                        }),
                        style: ofdbox_folio_ir::StrokeStyle {
                            width: 2.0,
                            ..Default::default()
                        },
                    }),
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let left = sample_pixel(&pixels, width, height, 2.0, 5.0);
        let middle = sample_pixel(&pixels, width, height, 5.0, 5.0);
        let right = sample_pixel(&pixels, width, height, 8.0, 5.0);
        assert!(
            left[0] > 150 && left[1] < 150,
            "the stroke's start color was missing: {left:?}"
        );
        assert!(
            middle[1] > 150 && middle[0] < 100,
            "the stroke's middle stop was missing: {middle:?}"
        );
        assert!(
            right[2] > 150 && right[1] < 150,
            "the stroke's end color was missing: {right:?}"
        );
    }

    #[test]
    fn renders_radial_gradient_stroke() {
        let mut path = Path::new();
        path.move_to(Point::new(1.0, 5.0));
        path.line_to(Point::new(9.0, 5.0));
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: std::sync::Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: None,
                    stroke: Some(ofdbox_folio_ir::StrokePaint {
                        paint: Paint::RadialGradient(RadialGradient {
                            start_center: Point::new(5.0, 5.0),
                            start_radius: 0.5,
                            end_center: Point::new(5.0, 5.0),
                            end_radius: 4.0,
                            stops: vec![
                                GradientStop {
                                    offset: 0.0,
                                    color: Rgba::from_rgb(255, 0, 0),
                                },
                                GradientStop {
                                    offset: 0.5,
                                    color: Rgba::from_rgb(0, 255, 0),
                                },
                                GradientStop {
                                    offset: 1.0,
                                    color: Rgba::from_rgb(0, 0, 255),
                                },
                            ],
                            extend: GradientExtend::Pad,
                            extend_start: true,
                            extend_end: true,
                            eccentricity: 0.0,
                            angle: 0.0,
                            shading: None,
                        }),
                        style: ofdbox_folio_ir::StrokeStyle {
                            width: 2.0,
                            ..Default::default()
                        },
                    }),
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let Some((pixels, width, height)) = render_gpu_scene(&scene) else {
            return;
        };
        let center = sample_pixel(&pixels, width, height, 5.0, 5.0);
        let right = sample_pixel(&pixels, width, height, 8.5, 5.0);
        assert!(
            center[0] > 180 && center[2] < 100,
            "the radial stroke center was missing: {center:?}"
        );
        assert!(
            right[2] > 150 && right[0] < 100,
            "the radial stroke edge was missing: {right:?}"
        );
    }

    #[test]
    fn renders_solid_rectangle() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let mut path = Path::new();
        path.move_to(Point::new(10.0, 10.0));
        path.line_to(Point::new(50.0, 10.0));
        path.line_to(Point::new(50.0, 50.0));
        path.line_to(Point::new(10.0, 50.0));
        path.close();
        let mut root = Group::default();
        root.children.push(Element::Path(PathElement {
            path: std::sync::Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
            stroke: None,
            rule: FillRule::NonZero,
        }));
        let scene = Scene {
            size: Size::new(60.0, 60.0),
            root,
            diagnostics: Vec::new(),
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend.render_to_target(&scene, &target).expect("render");
        let pixels = target.read_rgba(backend.context()).expect("read");
        let x = (30.0 / 25.4 * 96.0) as u32;
        let y = (30.0 / 25.4 * 96.0) as u32;
        let index = ((y * target.width() + x) * 4) as usize;
        assert!(pixels[index] > 200);
        assert!(pixels[index + 1] < 30);
    }

    #[test]
    fn shared_budget_charges_image_textures() {
        use crate::CacheBudget;

        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let context = std::sync::Arc::new(context);
        let budget = CacheBudget::new(4 * 4 * 4 * 2);
        let options = super::WgpuOptions::default();
        let first = WgpuBackend::from_shared_with_options_and_budget(
            std::sync::Arc::clone(&context),
            options,
            Some(budget.clone()),
        )
        .expect("first backend");
        let second = WgpuBackend::from_shared_with_options_and_budget(
            std::sync::Arc::clone(&context),
            options,
            Some(budget.clone()),
        )
        .expect("second backend");

        let mut png = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png, 4, 4);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&[255, 0, 0, 255].repeat(16))
                .expect("png data");
        }
        let image = std::sync::Arc::new(ofdbox_folio_ir::ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            std::sync::Arc::from(png),
            4,
            4,
        ));
        let mut root = Group::default();
        root.children
            .push(Element::Image(ofdbox_folio_ir::ImageElement {
                image,
                rect: ofdbox_folio_ir::Rect::new(0.0, 0.0, 4.0, 4.0),
                transform: Matrix::scale(1.0 / 4.0, 1.0 / 4.0),
                alpha: 1.0,
            }));
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root,
            diagnostics: Vec::new(),
        };
        let target = WgpuTarget::new(first.context(), scene.size, 96.0).expect("target");
        first
            .render_to_target(&scene, &target)
            .expect("first render");
        let after_first = budget.used();
        assert!(after_first > 0);
        second
            .render_to_target(&scene, &target)
            .expect("second render");
        assert_eq!(budget.used(), after_first * 2);
        first.clear_caches();
        assert_eq!(budget.used(), after_first);
    }

    fn empty_scene(size: Size) -> Scene {
        Scene {
            size,
            root: Group::default(),
            diagnostics: Vec::new(),
        }
    }

    fn solid_scene(size: Size, color: Rgba) -> Scene {
        Scene {
            size,
            root: Group {
                children: vec![Element::Path(square(
                    0.0,
                    0.0,
                    size.width,
                    size.height,
                    color,
                ))],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn reusable_readback_compacts_rows_and_reuses_buffer() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let width = 13;
        let height = 7;
        let mut readback = WgpuReadback::new(backend.context(), width, height).expect("readback");
        assert_eq!(readback.width(), width);
        assert_eq!(readback.height(), height);
        assert_eq!(readback.padded_row_bytes(), 256);
        let mut target = WgpuTarget::from_pixels(backend.context(), width, height, 96.0)
            .expect("target")
            .with_background([0.2, 0.4, 0.8, 1.0]);
        let scene = empty_scene(Size::new(13.0, 7.0));
        backend
            .render_region(&scene, &target, (0.0, 0.0))
            .expect("render");
        let first = readback
            .read_target(backend.context(), &target)
            .expect("read");
        assert_eq!(first.len(), (width * height * 4) as usize);
        for pixel in first.as_chunks::<4>().0 {
            assert!((50..=52).contains(&pixel[0]), "red: {pixel:?}");
            assert!((101..=103).contains(&pixel[1]), "green: {pixel:?}");
            assert!((203..=205).contains(&pixel[2]), "blue: {pixel:?}");
            assert_eq!(pixel[3], 255);
        }
        assert!(
            readback
                .read_target(
                    backend.context(),
                    &WgpuTarget::from_pixels(backend.context(), 14, 7, 96.0,)
                        .expect("other target")
                )
                .is_err(),
            "mismatched target dimensions must fail"
        );
        target.set_background([0.0, 0.0, 1.0, 1.0]);
        backend
            .render_region(&scene, &target, (0.0, 0.0))
            .expect("render again");
        let second = readback
            .read_target(backend.context(), &target)
            .expect("read again");
        assert_ne!(first, second);
        assert_eq!(second.len(), first.len());
        for pixel in second.as_chunks::<4>().0 {
            assert_eq!(&pixel[..3], &[0, 0, 255]);
            assert_eq!(pixel[3], 255);
        }
    }

    #[test]
    fn reusable_capture_matches_target_render_and_reuses_resources() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let red_scene = solid_scene(Size::new(20.0, 20.0), Rgba::from_rgb(255, 0, 0));
        let blue_scene = solid_scene(Size::new(20.0, 20.0), Rgba::from_rgb(0, 0, 255));
        let mut capture = backend.create_capture(32, 24, 96.0).expect("capture");
        assert_eq!((capture.width(), capture.height()), (32, 24));
        assert!(capture.target().width() == 32 && capture.target().height() == 24);
        assert!(
            capture.try_wait().expect("idle try_wait").is_none(),
            "an idle capture has no pixels"
        );
        assert!(
            backend
                .start_capture_region(&mut capture, &red_scene, (f64::NAN, 0.0))
                .is_err(),
            "non-finite origin must fail"
        );
        backend
            .start_capture_region(&mut capture, &red_scene, (0.0, 0.0))
            .expect("start");
        assert!(capture.is_in_flight());
        assert!(
            backend
                .start_capture_region(&mut capture, &red_scene, (0.0, 0.0))
                .is_err(),
            "a capture already in flight must reject another start"
        );
        let mut red = None;
        for _ in 0..10_000 {
            if let Some(pixels) = capture.try_wait().expect("try wait") {
                red = Some(pixels);
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(!capture.is_in_flight());
        let red = red.expect("capture completed");
        assert_eq!(red.len(), 32 * 24 * 4);
        let center = ((24 / 2 * 32 + 32 / 2) * 4) as usize;
        assert_eq!(&red[center..center + 4], &[255, 0, 0, 255]);
        assert!(
            capture.wait().is_err(),
            "wait without a capture should fail"
        );

        let target = WgpuTarget::from_pixels(backend.context(), 32, 24, 96.0).expect("target");
        backend
            .render_region(&red_scene, &target, (0.0, 0.0))
            .expect("render");
        let synchronous = target.read_rgba(backend.context()).expect("read");
        assert_eq!(red, synchronous);

        backend
            .start_capture_region(&mut capture, &blue_scene, (0.0, 0.0))
            .expect("start blue");
        let blue = capture.wait().expect("wait blue");
        assert_eq!(blue.len(), red.len());
        assert_eq!(&blue[center..center + 4], &[0, 0, 255, 255]);

        let plan = std::sync::Arc::new(PreparedScene::from_scene(&red_scene));
        let red_again = backend
            .capture_plan_region(&mut capture, plan, (0.0, 0.0))
            .expect("capture plan");
        assert_eq!(&red_again[center..center + 4], &[255, 0, 0, 255]);
        assert_eq!(red, red_again);

        capture.set_background([0.0, 1.0, 0.0, 1.0]);
        let green = backend
            .capture_region(
                &mut capture,
                &empty_scene(Size::new(20.0, 20.0)),
                (0.0, 0.0),
            )
            .expect("capture empty scene");
        assert_eq!(&green[center..center + 4], &[0, 255, 0, 255]);
    }

    #[test]
    fn capture_margin_crops_output_and_pads_resources() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let mut capture = backend
            .create_capture_with_margin(32, 24, 8, 96.0)
            .expect("margin capture");
        assert_eq!((capture.width(), capture.height()), (32, 24));
        assert_eq!(capture.margin(), 8);
        assert_eq!(
            (capture.target().width(), capture.target().height()),
            (48, 40)
        );
        assert_eq!(
            (capture.readback().width(), capture.readback().height()),
            (48, 40)
        );
        let scene = solid_scene(Size::new(40.0, 20.0), Rgba::from_rgb(255, 0, 0));
        let pixels = backend
            .capture_region(&mut capture, &scene, (0.0, 0.0))
            .expect("capture");
        assert_eq!(pixels.len(), 32 * 24 * 4);
        for pixel in pixels.as_chunks::<4>().0 {
            assert_eq!(pixel, &[255, 0, 0, 255]);
        }
        let error = backend
            .create_capture_with_margin(u32::MAX, 8, 1, 96.0)
            .expect_err("overflowing capture size must fail");
        assert!(!error.to_string().is_empty());
        let error = backend
            .create_capture_with_margin(0, 8, 1, 96.0)
            .expect_err("zero logical capture size must fail");
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn capture_margin_keeps_shadow_continuous_across_tiles() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let scene = Scene {
            size: Size::new(40.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 255),
                        offset: (0.5, 0.5),
                        blur: 1.0,
                    }),
                    children: vec![Element::Path(square(
                        15.5,
                        7.0,
                        2.0,
                        2.0,
                        Rgba::from_rgb(255, 0, 0),
                    ))],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let full_target =
            WgpuTarget::from_pixels(backend.context(), 128, 64, 96.0).expect("full target");
        backend
            .render_to_target(&scene, &full_target)
            .expect("full render");
        let full = full_target.read_rgba(backend.context()).expect("full read");

        let render_tiles = |backend: &WgpuBackend, capture: &mut super::WgpuCapture| {
            let mut assembled = vec![0_u8; 128 * 64 * 4];
            for (origin_x, origin_y) in [(0usize, 0usize), (64, 0)] {
                let pixels = backend
                    .capture_region(capture, &scene, (origin_x as f64, origin_y as f64))
                    .expect("tile capture");
                assert_eq!(pixels.len(), 64 * 64 * 4);
                for row in 0..64_usize {
                    let source = row * 64 * 4;
                    let destination = ((origin_y + row) * 128 + origin_x) * 4;
                    assembled[destination..destination + 64 * 4]
                        .copy_from_slice(&pixels[source..source + 64 * 4]);
                }
            }
            assembled
        };

        let mut padded = backend
            .create_capture_with_margin(64, 64, 16, 96.0)
            .expect("padded capture");
        let assembled = render_tiles(&backend, &mut padded);
        assert_eq!(
            assembled, full,
            "padded tile captures should match the full shadow render"
        );

        let mut unpadded = backend.create_capture(64, 64, 96.0).expect("plain capture");
        let unpadded = render_tiles(&backend, &mut unpadded);
        assert_ne!(
            unpadded, full,
            "tile captures without a margin should show the shadow seam this test guards"
        );
    }

    #[test]
    fn target_limits_reject_oversized_allocations() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let side =
            WgpuTarget::MAX_DIMENSION.min(context.device().limits().max_texture_dimension_2d);
        if let Some(too_wide) = side.checked_add(1) {
            let error = WgpuTarget::from_pixels(&context, too_wide, 16, 96.0)
                .expect_err("oversized target must fail");
            assert!(
                error.to_string().contains("exceeds supported limit"),
                "unexpected error: {error}"
            );
            assert!(WgpuReadback::new(&context, too_wide, 1).is_err());
        }
        assert!(WgpuTarget::from_pixels(&context, 0, 1, 96.0).is_err());
        assert!(
            WgpuTarget::new(&context, Size::new(10_000.0, 10_000.0), 96.0).is_err(),
            "huge page target must be rejected"
        );
        let backend = WgpuBackend::new(context).expect("backend");
        if let Some(too_wide) = side.checked_add(1) {
            let error = backend
                .create_capture(too_wide, 16, 96.0)
                .expect_err("oversized capture must fail");
            assert!(error.to_string().contains("exceeds supported limit"));
        }
        let capture = backend.create_capture(1024, 16, 96.0).expect("1024 target");
        assert_eq!(capture.width(), 1024);
    }

    #[test]
    fn captures_large_1024_tile() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let mut capture = backend.create_capture(1024, 1024, 96.0).expect("capture");
        let scene = solid_scene(Size::new(400.0, 400.0), Rgba::from_rgb(255, 0, 0));
        let pixels = backend
            .capture_region(&mut capture, &scene, (0.0, 0.0))
            .expect("capture");
        assert_eq!(pixels.len(), 1024 * 1024 * 4);
        let pixel = |x: usize, y: usize| {
            let index = (y * 1024 + x) * 4;
            &pixels[index..index + 4]
        };
        assert_eq!(pixel(512, 512), &[255, 0, 0, 255]);
        assert_eq!(pixel(1023, 1023), &[255, 0, 0, 255]);
        assert_eq!(capture.readback().width(), 1024);
        assert_eq!(capture.readback().height(), 1024);
    }

    #[test]
    fn capture_1024_matches_four_512_crops() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let scene = Scene {
            size: Size::new(300.0, 300.0),
            root: Group {
                children: vec![
                    Element::Path(square(
                        10.0,
                        10.0,
                        150.0,
                        120.0,
                        Rgba::from_rgb(200, 30, 40),
                    )),
                    Element::Path(square(
                        100.0,
                        100.0,
                        150.0,
                        120.0,
                        Rgba::from_rgb(20, 80, 220),
                    )),
                ],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut big = backend.create_capture(1024, 1024, 96.0).expect("big");
        let big_pixels = backend
            .capture_region(&mut big, &scene, (0.0, 0.0))
            .expect("big capture");
        assert_eq!(big_pixels.len(), 1024 * 1024 * 4);
        let mut small = backend.create_capture(512, 512, 96.0).expect("small");
        let mut assembled = vec![0_u8; 1024 * 1024 * 4];
        for (origin_x, origin_y) in [(0, 0), (512, 0), (0, 512), (512, 512)] {
            let pixels = backend
                .capture_region(
                    &mut small,
                    &scene,
                    (f64::from(origin_x), f64::from(origin_y)),
                )
                .expect("small capture");
            for row in 0..512_usize {
                let source_start = row * 512 * 4;
                let destination_start = ((origin_y as usize + row) * 1024 + origin_x as usize) * 4;
                assembled[destination_start..destination_start + 512 * 4]
                    .copy_from_slice(&pixels[source_start..source_start + 512 * 4]);
            }
        }
        let mut max_delta = 0_u8;
        for (large, crop) in big_pixels
            .as_chunks::<4>()
            .0
            .iter()
            .zip(assembled.as_chunks::<4>().0.iter())
        {
            for channel in 0..4 {
                max_delta = max_delta.max(large[channel].abs_diff(crop[channel]));
            }
        }
        assert!(
            max_delta <= 1,
            "1024 capture differs from four 512 crops by {max_delta}"
        );
        let red = (50_usize * 1024 + 200) * 4;
        assert_eq!(big_pixels[red], 200);
        let blue = (500_usize * 1024 + 700) * 4;
        assert_eq!(big_pixels[blue + 2], 220);
    }

    #[test]
    fn multiple_captures_can_be_in_flight() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let red = solid_scene(Size::new(20.0, 20.0), Rgba::from_rgb(255, 0, 0));
        let blue = solid_scene(Size::new(20.0, 20.0), Rgba::from_rgb(0, 0, 255));
        let mut first = backend.create_capture(16, 16, 96.0).expect("first");
        let mut second = backend.create_capture(16, 16, 96.0).expect("second");
        backend
            .start_capture_region(&mut first, &red, (0.0, 0.0))
            .expect("start first");
        backend
            .start_capture_region(&mut second, &blue, (0.0, 0.0))
            .expect("start second");
        assert!(first.is_in_flight() && second.is_in_flight());
        let mut first_pixels = None;
        let mut second_pixels = None;
        for _ in 0..10_000 {
            if first_pixels.is_none() {
                first_pixels = first.try_wait().expect("first try");
            }
            if second_pixels.is_none() {
                second_pixels = second.try_wait().expect("second try");
            }
            if first_pixels.is_some() && second_pixels.is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let first_pixels = first_pixels.expect("first finished");
        let second_pixels = second_pixels.expect("second finished");
        let center = ((8 * 16 + 8) * 4) as usize;
        assert_eq!(&first_pixels[center..center + 4], &[255, 0, 0, 255]);
        assert_eq!(&second_pixels[center..center + 4], &[0, 0, 255, 255]);
    }

    fn render_scene_pixels(backend: &WgpuBackend, scene: &Scene) -> (Vec<u8>, u32, u32) {
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend
            .render_to_target(scene, &target)
            .expect("render scene");
        let pixels = target.read_rgba(backend.context()).expect("read pixels");
        (pixels, target.width(), target.height())
    }

    fn styled_stroke_scene(size: Size, path: std::sync::Arc<Path>, style: StrokeStyle) -> Scene {
        Scene {
            size,
            root: Group {
                children: vec![Element::Path(PathElement {
                    path,
                    transform: Matrix::IDENTITY,
                    fill: None,
                    stroke: Some(StrokePaint {
                        paint: Paint::Color(Rgba::from_rgb(0, 0, 0)),
                        style,
                    }),
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn fractional_origin_does_not_reuse_rounded_tile_plan() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let scene = Scene {
            size: Size::new(60.0, 40.0),
            root: Group {
                children: vec![Element::Path(square(
                    20.0,
                    10.0,
                    10.0,
                    10.0,
                    Rgba::from_rgb(255, 0, 0),
                ))],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let prepared = std::sync::Arc::new(PreparedScene::from_scene(&scene));
        let target = WgpuTarget::new(backend.context(), scene.size, 96.0).expect("target");
        backend
            .render_plan_region(std::sync::Arc::clone(&prepared), &target, (0.0, 0.0))
            .expect("origin 0");
        let first = target.read_rgba(backend.context()).expect("read first");
        backend
            .render_plan_region(std::sync::Arc::clone(&prepared), &target, (0.4, 0.0))
            .expect("origin 0.4");
        let second = target.read_rgba(backend.context()).expect("read second");
        assert_ne!(
            first, second,
            "fractional origins sharing a rounded cache key must use distinct plans"
        );
    }

    #[test]
    fn gpu_path_strokes_honor_dashes_caps_and_joins() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let mut line = Path::new();
        line.move_to(Point::new(10.0, 20.0));
        line.line_to(Point::new(50.0, 20.0));
        let line = std::sync::Arc::new(line);
        let solid = styled_stroke_scene(
            Size::new(60.0, 40.0),
            std::sync::Arc::clone(&line),
            StrokeStyle {
                width: 4.0,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash: Vec::new(),
                dash_offset: 0.0,
                miter_limit: 4.0,
            },
        );
        let (solid_pixels, width, height) = render_scene_pixels(&backend, &solid);
        let solid_center = pixel_at(&solid_pixels, width, height, 22.0, 20.0);
        assert!(
            solid_center[0] < 80 && solid_center[1] < 80,
            "solid stroke: {solid_center:?}"
        );
        let dashed = styled_stroke_scene(
            Size::new(60.0, 40.0),
            std::sync::Arc::clone(&line),
            StrokeStyle {
                width: 4.0,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash: vec![8.0, 8.0],
                dash_offset: 0.0,
                miter_limit: 4.0,
            },
        );
        let (dashed_pixels, width, height) = render_scene_pixels(&backend, &dashed);
        let gap = pixel_at(&dashed_pixels, width, height, 22.0, 20.0);
        assert!(
            gap[0] > 220 && gap[1] > 220,
            "dash gap should be clear: {gap:?}"
        );
        let dash = pixel_at(&dashed_pixels, width, height, 14.0, 20.0);
        assert!(dash[0] < 80, "first dash should be dark: {dash:?}");

        let offset = styled_stroke_scene(
            Size::new(60.0, 40.0),
            std::sync::Arc::clone(&line),
            StrokeStyle {
                width: 4.0,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash: vec![8.0, 8.0],
                dash_offset: 8.0,
                miter_limit: 4.0,
            },
        );
        let (offset_pixels, width, height) = render_scene_pixels(&backend, &offset);
        let offset_gap = pixel_at(&offset_pixels, width, height, 14.0, 20.0);
        assert!(
            offset_gap[0] > 220,
            "dash offset should skip the first dash: {offset_gap:?}"
        );
        let offset_dash = pixel_at(&offset_pixels, width, height, 22.0, 20.0);
        assert!(
            offset_dash[0] < 80,
            "dash offset should start the second dash: {offset_dash:?}"
        );

        let mut cap_line = Path::new();
        cap_line.move_to(Point::new(20.0, 20.0));
        cap_line.line_to(Point::new(40.0, 20.0));
        let cap_line = std::sync::Arc::new(cap_line);
        for (cap, expected_dark) in [
            (LineCap::Butt, false),
            (LineCap::Square, true),
            (LineCap::Round, true),
        ] {
            let scene = styled_stroke_scene(
                Size::new(60.0, 40.0),
                std::sync::Arc::clone(&cap_line),
                StrokeStyle {
                    width: 4.0,
                    cap,
                    join: LineJoin::Miter,
                    dash: Vec::new(),
                    dash_offset: 0.0,
                    miter_limit: 4.0,
                },
            );
            let (pixels, width, height) = render_scene_pixels(&backend, &scene);
            let pixel = pixel_at(&pixels, width, height, 19.0, 20.0);
            if expected_dark {
                assert!(
                    pixel[0] < 80,
                    "{cap:?} cap should cover the start: {pixel:?}"
                );
            } else {
                assert!(
                    pixel[0] > 220,
                    "{cap:?} cap should not cover the start: {pixel:?}"
                );
            }
        }

        let mut corner = Path::new();
        corner.move_to(Point::new(20.0, 30.0));
        corner.line_to(Point::new(30.0, 20.0));
        corner.line_to(Point::new(40.0, 30.0));
        let corner = std::sync::Arc::new(corner);
        let miter_scene = styled_stroke_scene(
            Size::new(60.0, 40.0),
            std::sync::Arc::clone(&corner),
            StrokeStyle {
                width: 4.0,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash: Vec::new(),
                dash_offset: 0.0,
                miter_limit: 4.0,
            },
        );
        let (miter_pixels, width, height) = render_scene_pixels(&backend, &miter_scene);
        let miter_tip = pixel_at(&miter_pixels, width, height, 30.0, 17.6);
        assert!(
            miter_tip[0] < 80,
            "miter join should fill the outer corner: {miter_tip:?}"
        );
        let bevel_scene = styled_stroke_scene(
            Size::new(60.0, 40.0),
            std::sync::Arc::clone(&corner),
            StrokeStyle {
                width: 4.0,
                cap: LineCap::Butt,
                join: LineJoin::Bevel,
                dash: Vec::new(),
                dash_offset: 0.0,
                miter_limit: 4.0,
            },
        );
        let (bevel_pixels, width, height) = render_scene_pixels(&backend, &bevel_scene);
        let bevel_tip = pixel_at(&bevel_pixels, width, height, 30.0, 17.6);
        assert!(
            bevel_tip[0] > 220,
            "bevel join should cut the outer corner: {bevel_tip:?}"
        );
    }

    #[test]
    fn gpu_arc_paths_render_curved_fills() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let mut path = Path::new();
        path.move_to(Point::new(10.0, 20.0));
        path.arc_to(10.0, 10.0, 0.0, false, true, Point::new(30.0, 20.0));
        path.close();
        let scene = Scene {
            size: Size::new(40.0, 40.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: std::sync::Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (pixels, _, _) = render_scene_pixels(&backend, &scene);
        let red_pixels = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80)
            .count();
        assert!(
            red_pixels > 500,
            "arc path should fill a curved region, got {red_pixels} pixels"
        );
        assert_gpu_path_used(&backend);
    }

    #[test]
    fn gpu_clip_edges_are_antialiased() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let scene = Scene {
            size: Size::new(60.0, 40.0),
            root: Group {
                children: vec![Element::Group(Group {
                    clip: Some(std::sync::Arc::new(Clip {
                        path: rect_path(10.15, 5.0, 30.0, 20.0),
                        rule: FillRule::NonZero,
                    })),
                    children: vec![Element::Path(square(
                        0.0,
                        0.0,
                        60.0,
                        40.0,
                        Rgba::from_rgb(255, 0, 0),
                    ))],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (pixels, width, _height) = render_scene_pixels(&backend, &scene);
        let index = ((20 * width + 38) * 4) as usize;
        let edge = [
            pixels[index],
            pixels[index + 1],
            pixels[index + 2],
            pixels[index + 3],
        ];
        assert!(
            edge[0] > 245 && edge[1] > 80 && edge[1] < 235,
            "fractional clip edge should blend, got {edge:?}"
        );
    }

    #[test]
    fn gpu_large_shadow_blur_is_not_clamped_to_64_pixels() {
        let Ok(context) = WgpuContext::new_blocking() else {
            return;
        };
        let backend = WgpuBackend::new(context).expect("backend");
        let scene = Scene {
            size: Size::new(100.0, 100.0),
            root: Group {
                children: vec![Element::Group(Group {
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 255),
                        offset: (0.0, 0.0),
                        blur: 30.0,
                    }),
                    children: vec![Element::Path(square(
                        40.0,
                        40.0,
                        10.0,
                        10.0,
                        Rgba::from_rgb(255, 0, 0),
                    ))],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (pixels, width, height) = render_scene_pixels(&backend, &scene);
        let far = pixel_at(&pixels, width, height, 68.5, 45.0);
        assert!(
            far[0] < 255 && far[0] == far[1] && far[1] == far[2],
            "large blur should reach 70 px from the caster, got {far:?}"
        );
    }
}
