//! wgpu compute backend for path compositing, text and images.

use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

#[cfg(all(feature = "wgpu30", not(feature = "wgpu27")))]
use wgpu as wgpu_lib;
#[cfg(feature = "wgpu27")]
use wgpu27 as wgpu_lib;

use wgpu_lib::util::DeviceExt;

use owned_ttf_parser::{AsFaceRef, OwnedFace};

use ofdbox_folio_ir::{
    FillRule, GradientExtend, GradientStop, ImageAsset, ImageElement, LinearGradient, Matrix,
    Paint, Path, PathSegment, Point, RadialGradient, RadialShading, Rgba, Scene, Size, StrokeStyle,
    apply_image_effects,
};

use crate::RenderError;
use crate::cache_budget::{CacheBudget, SharedByteCache};
use crate::image::{decode_image, decode_image_tier};
use crate::options::RenderOptions;
use crate::prepared::{PreparedClip, PreparedCommand, PreparedScene, scene_fingerprint};
use crate::renderer::{CpuRenderer, RasterTarget, RenderCacheStats, RenderRegion};

use super::atlas::{GlyphInstance, GlyphVariant, GpuAtlas, glyph_pixel_size};
use super::image::ImagePipeline;
use super::text::TextPipeline;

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
    clip_start: u32,
    clip_count: u32,
    clip_rule: u32,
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
    /// Source element order within the scene.
    order: u32,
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
    device: wgpu_lib::Device,
    queue: wgpu_lib::Queue,
    device_lost: std::sync::Arc<std::sync::Mutex<Option<String>>>,
}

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
    /// Maximum number of cached tile geometries before the cache is cleared.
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
    /// Cached flattened tile geometries.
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

/// A wgpu render target.
static LIVE_TARGETS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Number of live WgpuTarget values (diagnostic).
pub fn live_targets() -> usize {
    LIVE_TARGETS.load(std::sync::atomic::Ordering::Relaxed)
}

/// A render target backed by a wgpu texture, view and buffers.
pub struct WgpuTarget {
    texture: wgpu_lib::Texture,
    view: wgpu_lib::TextureView,
    width: u32,
    height: u32,
    dpi: f64,
    background: wgpu_lib::Color,
}

impl Drop for WgpuTarget {
    fn drop(&mut self) {
        LIVE_TARGETS.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl WgpuTarget {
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
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidPage);
        }
        let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
        let _ = context;
        LIVE_TARGETS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Ok(Self {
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

    /// Reads back the RGBA8 pixels.
    pub fn read_rgba(&self, context: &WgpuContext) -> Result<Vec<u8>, RenderError> {
        let row = self.width * 4;
        let padded = row.div_ceil(wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT)
            * wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT;
        let buffer = context.device.create_buffer(&wgpu_lib::BufferDescriptor {
            label: Some("ofdbox-wgpu-readback"),
            size: u64::from(padded) * u64::from(self.height),
            usage: wgpu_lib::BufferUsages::COPY_DST | wgpu_lib::BufferUsages::MAP_READ,
            mapped_at_creation: false,
        });
        let mut encoder = context.device.create_command_encoder(&Default::default());
        encoder.copy_texture_to_buffer(
            wgpu_lib::TexelCopyTextureInfo {
                texture: &self.texture,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            wgpu_lib::TexelCopyBufferInfo {
                buffer: &buffer,
                layout: wgpu_lib::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(padded),
                    rows_per_image: Some(self.height),
                },
            },
            wgpu_lib::Extent3d {
                width: self.width,
                height: self.height,
                depth_or_array_layers: 1,
            },
        );
        context.queue.submit([encoder.finish()]);

        let (sender, receiver) = std::sync::mpsc::channel();
        buffer
            .slice(..)
            .map_async(wgpu_lib::MapMode::Read, move |result| {
                let _ = sender.send(result);
            });
        context
            .device
            .poll(wgpu_lib::PollType::wait_indefinitely())
            .map_err(|error| RenderError::Backend(format!("wgpu poll: {error}")))?;
        receiver
            .recv()
            .map_err(|_| RenderError::Backend("wgpu readback channel".to_owned()))?
            .map_err(|error| RenderError::Backend(format!("wgpu readback: {error}")))?;
        #[cfg(feature = "wgpu30")]
        let mapped = buffer
            .slice(..)
            .get_mapped_range()
            .map_err(|error| RenderError::Backend(format!("wgpu map range: {error}")))?;
        #[cfg(feature = "wgpu27")]
        let mapped = buffer.slice(..).get_mapped_range();
        let mut output = Vec::with_capacity((self.width * self.height * 4) as usize);
        for row in mapped.chunks(padded as usize) {
            output.extend_from_slice(&row[..(self.width * 4) as usize]);
        }
        drop(mapped);
        buffer.unmap();
        Ok(output)
    }
}

/// Key for the flattened-geometry cache.
type TileCacheKey = (usize, u64, i32, i32, u32, u32);

/// Flattened edges plus draw paths for one tile.
type CachedGeometry = Arc<(Vec<[f32; 4]>, Vec<DrawPath>, Vec<[f32; 4]>)>;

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

/// One image quad in page-pixel space.
struct ImageDraw {
    origin: [f32; 2],
    x_axis: [f32; 2],
    y_axis: [f32; 2],
    alpha: f32,
    image: Arc<ImageAsset>,
    clip_start: u32,
    clip_count: u32,
    clip_rule: u32,
}

/// A prepared text or image draw for one decoration element.
enum DecorDraw {
    Text {
        range: std::ops::Range<u32>,
        scissor: Scissor,
    },
    Image {
        index: usize,
        scissor: Scissor,
    },
}

/// One source-ordered run of path draws or decoration draws.
enum DrawRun {
    Paths(Vec<usize>),
    Decor(Vec<usize>),
}

/// Pixel-aligned scissor rectangle used to clip text and image quads.
#[derive(Clone, Copy)]
struct Scissor {
    x: u32,
    y: u32,
    width: u32,
    height: u32,
}

impl Scissor {
    fn full(width: u32, height: u32) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn from_clip(clip: [f32; 4], width: u32, height: u32) -> Self {
        let max_x = width as f32;
        let max_y = height as f32;
        let x0 = clip[0].floor().clamp(0.0, max_x) as u32;
        let y0 = clip[1].floor().clamp(0.0, max_y) as u32;
        let x1 = clip[2].ceil().clamp(0.0, max_x) as u32;
        let y1 = clip[3].ceil().clamp(0.0, max_y) as u32;
        Self {
            x: x0,
            y: y0,
            width: x1.saturating_sub(x0),
            height: y1.saturating_sub(y0),
        }
    }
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
    /// Current-tile DevicePlan cache.
    device_plans: Mutex<crate::prepared::DevicePlanCache>,
    atlas: Mutex<GpuAtlas>,
    text_pipeline: TextPipeline,
    image_pipeline: ImagePipeline,
    /// Decoded image textures keyed by `ImageAsset` pointer.
    image_cache: Arc<Mutex<ImageCache>>,
    image_sampler: wgpu_lib::Sampler,
    /// Reusable full-target path-layer textures, keyed by dimensions.
    path_layer_pool: Mutex<Vec<(u32, u32, wgpu_lib::Texture)>>,
    render_stats: RenderStats,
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
            device_plans: Mutex::new(crate::prepared::DevicePlanCache::default()),
            atlas,
            text_pipeline,
            image_pipeline,
            image_cache: SharedByteCache::new(options.max_image_cache_bytes as u64, budget),
            image_sampler,
            path_layer_pool: Mutex::new(Vec::new()),
            render_stats: RenderStats::default(),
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
        self.device_plans
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.atlas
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
                    | wgpu_lib::TextureUsages::RENDER_ATTACHMENT,
                view_formats: &[],
            })
    }

    fn recycle_path_layer(&self, texture: wgpu_lib::Texture, width: u32, height: u32) {
        let mut pool = self
            .path_layer_pool
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if pool.len() < 8 {
            pool.push((width, height, texture));
        }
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

    fn render_prepared_cpu_to_target(
        &self,
        prepared: &PreparedScene,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        let background = Rgba::new(
            (target.background.r * 255.0).round().clamp(0.0, 255.0) as u8,
            (target.background.g * 255.0).round().clamp(0.0, 255.0) as u8,
            (target.background.b * 255.0).round().clamp(0.0, 255.0) as u8,
            (target.background.a * 255.0).round().clamp(0.0, 255.0) as u8,
        );
        let mut renderer = CpuRenderer::new(RenderOptions {
            background,
            ..RenderOptions::default()
        });
        let mut raster = RasterTarget::from_pixels(target.width, target.height, target.dpi)?;
        renderer.render_plan_region(
            prepared,
            &mut raster,
            RenderRegion::new(origin_px, target.dpi),
        )?;
        let row = usize::try_from(target.width).unwrap_or(0) * 4;
        let alignment = wgpu_lib::COPY_BYTES_PER_ROW_ALIGNMENT as usize;
        let padded = row.div_ceil(alignment) * alignment;
        let height = usize::try_from(target.height).unwrap_or(0);
        let mut data = vec![0_u8; padded.saturating_mul(height)];
        for y in 0..height {
            data[y * padded..y * padded + row]
                .copy_from_slice(&raster.data()[y * row..(y + 1) * row]);
        }
        self.context.queue.write_texture(
            wgpu_lib::TexelCopyTextureInfo {
                texture: &target.texture,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            &data,
            wgpu_lib::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(u32::try_from(padded).unwrap_or(u32::MAX)),
                rows_per_image: Some(target.height),
            },
            wgpu_lib::Extent3d {
                width: target.width,
                height: target.height,
                depth_or_array_layers: 1,
            },
        );
        Ok(())
    }

    fn render_to_target_with_offset(
        &self,
        scene: &Scene,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        let prepared = self.prepared_scene(scene);
        self.render_prepared_to_target(prepared, target, origin_px)
    }

    fn render_prepared_to_target(
        &self,
        prepared: Arc<PreparedScene>,
        target: &WgpuTarget,
        origin_px: (f64, f64),
    ) -> Result<(), RenderError> {
        let needs_cpu = prepared.commands.iter().any(|command| {
            matches!(
                command,
                PreparedCommand::DrawKnockoutGroup { .. } | PreparedCommand::DrawTiling { .. }
            ) || matches!(
                command,
                PreparedCommand::PushLayer {
                    blend,
                    isolated,
                    mask,
                    ..
                } if *blend != ofdbox_folio_ir::BlendMode::Normal
                    || *isolated
                    || mask.is_some()
            ) || matches!(
                command,
                PreparedCommand::FillPath {
                    shadow: Some(_),
                    ..
                } | PreparedCommand::StrokePath {
                    shadow: Some(_),
                    ..
                } | PreparedCommand::DrawImage {
                    shadow: Some(_),
                    ..
                } | PreparedCommand::DrawText {
                    shadow: Some(_),
                    ..
                }
            )
        });
        if needs_cpu {
            return self.render_prepared_cpu_to_target(&prepared, target, origin_px);
        }
        let device_plan = self
            .device_plans
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get_or_build(
                &prepared,
                target.dpi,
                origin_px,
                target.width,
                target.height,
            );
        let key = (
            Arc::as_ptr(&prepared) as usize,
            target.dpi.to_bits(),
            origin_px.0.round() as i32,
            origin_px.1.round() as i32,
            target.width,
            target.height,
        );
        let cached = {
            let mut cache = self
                .path_cache
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            if let Some(cached) = cache.get(&key) {
                Arc::clone(cached)
            } else {
                let collected = collect_paths(
                    &prepared,
                    Some(&device_plan),
                    target.dpi,
                    origin_px,
                    target.width,
                    target.height,
                );
                let cached = Arc::new(collected);
                if cache.len() > self.options.max_tile_cache_entries {
                    cache.clear();
                }
                cache.insert(key, Arc::clone(&cached));
                cached
            }
        };
        let (edges, paths, stop_values) = cached.as_ref();
        let decorations = collect_decorations(
            &prepared,
            Some(&device_plan),
            target.dpi,
            origin_px,
            target.width,
            target.height,
        );
        let mut decor_draws = Vec::with_capacity(decorations.len());
        let mut decor_orders = Vec::with_capacity(decorations.len());
        let mut image_draws = Vec::new();
        let mut text_bind_group = None;
        let mut clip_edges: Vec<[f32; 4]> = Vec::new();
        let clip_buffer;
        let mut encoder = self
            .context
            .device
            .create_command_encoder(&Default::default());
        {
            let mut atlas = self.atlas.lock().unwrap_or_else(|error| error.into_inner());
            atlas.begin_frame();
            let mut instances = Vec::new();
            let mut text_gradient_stops = Vec::new();
            for decoration in decorations {
                match decoration {
                    Decoration::Text {
                        text,
                        world,
                        opacity,
                        clip,
                        clip_path,
                        _order,
                    } => {
                        decor_orders.push(_order);
                        let scissor = clip
                            .map_or(Scissor::full(target.width, target.height), |clip| {
                                Scissor::from_clip(clip, target.width, target.height)
                            });
                        if scissor.width == 0 || scissor.height == 0 {
                            decor_draws.push(DecorDraw::Text {
                                range: 0..0,
                                scissor,
                            });
                            continue;
                        }
                        let start = u32::try_from(instances.len())
                            .map_err(|_| RenderError::Backend("too many text glyphs".into()))?;
                        emit_text_instances(
                            &text,
                            world,
                            opacity,
                            clip,
                            target.dpi / 25.4,
                            origin_px,
                            Viewport {
                                min_x: -1.0,
                                min_y: -1.0,
                                max_x: target.width as f32 + 1.0,
                                max_y: target.height as f32 + 1.0,
                            },
                            &self.glyph_cache,
                            &self.font_faces,
                            &self.font_hashes,
                            &mut atlas,
                            &mut instances,
                            &mut text_gradient_stops,
                        );
                        let end = u32::try_from(instances.len())
                            .map_err(|_| RenderError::Backend("too many text glyphs".into()))?;
                        if let Some(clip) = &clip_path {
                            let clip_start = u32::try_from(clip_edges.len()).unwrap_or(u32::MAX);
                            flatten_path(
                                &clip.path,
                                clip.transform,
                                target.dpi / 25.4,
                                origin_px,
                                true,
                                &mut clip_edges,
                            );
                            let clip_count =
                                u32::try_from(clip_edges.len()).unwrap_or(u32::MAX) - clip_start;
                            let clip_rule = u32::from(clip.rule == FillRule::EvenOdd);
                            for instance in &mut instances[start as usize..end as usize] {
                                instance.clip_start = clip_start;
                                instance.clip_count = clip_count;
                                instance.clip_rule = clip_rule;
                            }
                        }
                        decor_draws.push(DecorDraw::Text {
                            range: start..end,
                            scissor,
                        });
                    }
                    Decoration::Image {
                        mut draw,
                        clip,
                        clip_path,
                        _order,
                    } => {
                        decor_orders.push(_order);
                        let scissor = clip
                            .map_or(Scissor::full(target.width, target.height), |clip| {
                                Scissor::from_clip(clip, target.width, target.height)
                            });
                        if scissor.width == 0 || scissor.height == 0 {
                            decor_draws.push(DecorDraw::Image {
                                index: usize::MAX,
                                scissor,
                            });
                            continue;
                        }
                        if let Some(clip) = clip_path {
                            let start = u32::try_from(clip_edges.len()).unwrap_or(u32::MAX);
                            flatten_path(
                                &clip.path,
                                clip.transform,
                                target.dpi / 25.4,
                                origin_px,
                                true,
                                &mut clip_edges,
                            );
                            draw.clip_start = start;
                            draw.clip_count =
                                u32::try_from(clip_edges.len()).unwrap_or(u32::MAX) - start;
                            draw.clip_rule = u32::from(clip.rule == FillRule::EvenOdd);
                        }
                        let index = image_draws.len();
                        image_draws.push(draw);
                        decor_draws.push(DecorDraw::Image { index, scissor });
                    }
                }
            }
            let mut clip_data = Vec::with_capacity(clip_edges.len().max(1) * 16);
            if clip_edges.is_empty() {
                clip_data.extend_from_slice(&[0_u8; 16]);
            } else {
                for edge in &clip_edges {
                    for value in edge {
                        clip_data.extend_from_slice(&value.to_ne_bytes());
                    }
                }
            }
            clip_buffer =
                self.context
                    .device
                    .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                        label: Some("ofdbox-clip-edges"),
                        contents: &clip_data,
                        usage: wgpu_lib::BufferUsages::STORAGE,
                    });
            atlas.end_frame();
            atlas.flush(&self.context.device, &self.context.queue, &mut encoder);
            if !instances.is_empty() {
                let mut instance_data = Vec::with_capacity(instances.len() * 208);
                for instance in &instances {
                    instance.write_bytes(&mut instance_data);
                }
                let instance_buffer =
                    self.context
                        .device
                        .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                            label: Some("ofdbox-text-instances"),
                            contents: &instance_data,
                            usage: wgpu_lib::BufferUsages::STORAGE,
                        });
                let mut params = Vec::with_capacity(16);
                for value in [target.width as f32, target.height as f32, 0.0, 0.0] {
                    params.extend_from_slice(&value.to_ne_bytes());
                }
                let params_buffer =
                    self.context
                        .device
                        .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                            label: Some("ofdbox-text-params"),
                            contents: &params,
                            usage: wgpu_lib::BufferUsages::UNIFORM,
                        });
                let text_stop_buffer = {
                    let mut stop_data = Vec::with_capacity(text_gradient_stops.len().max(1) * 16);
                    for value in &text_gradient_stops {
                        for component in *value {
                            stop_data.extend_from_slice(&component.to_ne_bytes());
                        }
                    }
                    if stop_data.is_empty() {
                        for component in [0.0_f32; 4] {
                            stop_data.extend_from_slice(&component.to_ne_bytes());
                        }
                    }
                    self.context
                        .device
                        .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                            label: Some("ofdbox-text-gradient-stop-buffer"),
                            contents: &stop_data,
                            usage: wgpu_lib::BufferUsages::STORAGE,
                        })
                };
                let bind_group =
                    self.context
                        .device
                        .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                            label: Some("ofdbox-text-bind-group"),
                            layout: self.text_pipeline.layout(),
                            entries: &[
                                wgpu_lib::BindGroupEntry {
                                    binding: 0,
                                    resource: instance_buffer.as_entire_binding(),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu_lib::BindingResource::TextureView(atlas.view()),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 2,
                                    resource: wgpu_lib::BindingResource::Sampler(atlas.sampler()),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 3,
                                    resource: params_buffer.as_entire_binding(),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 4,
                                    resource: clip_buffer.as_entire_binding(),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 5,
                                    resource: text_stop_buffer.as_entire_binding(),
                                },
                            ],
                        });
                text_bind_group = Some(bind_group);
            }
        }
        let mut image_batches = Vec::with_capacity(image_draws.len());
        for draw in &image_draws {
            let tier = image_draw_tier(draw);
            let Some(cached) = self.cached_image(&draw.image, tier) else {
                image_batches.push(None);
                continue;
            };
            let mut params = Vec::with_capacity(48);
            for value in [
                target.width as f32,
                target.height as f32,
                draw.origin[0],
                draw.origin[1],
                draw.x_axis[0],
                draw.x_axis[1],
                draw.y_axis[0],
                draw.y_axis[1],
                draw.alpha,
            ] {
                params.extend_from_slice(&value.to_ne_bytes());
            }
            for value in [draw.clip_start, draw.clip_count, draw.clip_rule] {
                params.extend_from_slice(&value.to_ne_bytes());
            }
            let params_buffer =
                self.context
                    .device
                    .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                        label: Some("ofdbox-image-params"),
                        contents: &params,
                        usage: wgpu_lib::BufferUsages::UNIFORM,
                    });
            let bind_group =
                self.context
                    .device
                    .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                        label: Some("ofdbox-image-bind-group"),
                        layout: self.image_pipeline.layout(),
                        entries: &[
                            wgpu_lib::BindGroupEntry {
                                binding: 0,
                                resource: params_buffer.as_entire_binding(),
                            },
                            wgpu_lib::BindGroupEntry {
                                binding: 1,
                                resource: wgpu_lib::BindingResource::TextureView(&cached.view),
                            },
                            wgpu_lib::BindGroupEntry {
                                binding: 2,
                                resource: wgpu_lib::BindingResource::Sampler(&self.image_sampler),
                            },
                            wgpu_lib::BindGroupEntry {
                                binding: 3,
                                resource: clip_buffer.as_entire_binding(),
                            },
                        ],
                    });
            image_batches.push(Some(bind_group));
        }
        let mut path_groups: Vec<(u32, Vec<usize>)> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            if let Some(last) = path_groups.last_mut()
                && last.0 == path.order
            {
                last.1.push(index);
            } else {
                path_groups.push((path.order, vec![index]));
            }
        }
        let mut runs = Vec::new();
        let (mut path_index, mut decor_index) = (0, 0);
        while path_index < path_groups.len() || decor_index < decor_orders.len() {
            let path_order = path_groups.get(path_index).map(|group| group.0);
            let decoration_order = decor_orders.get(decor_index).copied();
            let take_path = match (path_order, decoration_order) {
                (Some(path), Some(decoration)) => path < decoration,
                (Some(_), None) => true,
                _ => false,
            };
            if take_path {
                let group = &path_groups[path_index].1;
                if let Some(DrawRun::Paths(indices)) = runs.last_mut() {
                    indices.extend_from_slice(group);
                } else {
                    runs.push(DrawRun::Paths(group.clone()));
                }
                path_index += 1;
            } else {
                if let Some(DrawRun::Decor(indices)) = runs.last_mut() {
                    indices.push(decor_index);
                } else {
                    runs.push(DrawRun::Decor(vec![decor_index]));
                }
                decor_index += 1;
            }
        }
        let clear_attachment = Some(wgpu_lib::RenderPassColorAttachment {
            view: &target.view,
            depth_slice: None,
            resolve_target: None,
            ops: wgpu_lib::Operations {
                load: wgpu_lib::LoadOp::Clear(target.background),
                store: wgpu_lib::StoreOp::Store,
            },
        });
        let clear_descriptor = wgpu_lib::RenderPassDescriptor {
            label: Some("ofdbox-clear-pass"),
            color_attachments: &[clear_attachment],
            ..Default::default()
        };
        {
            self.render_stats
                .render_passes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            self.render_stats
                .clear_passes
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let _pass = encoder.begin_render_pass(&clear_descriptor);
        }
        let has_paths = runs.iter().any(|run| matches!(run, DrawRun::Paths(_)));
        let layer = has_paths.then(|| {
            let texture = self.take_path_layer(target.width, target.height);
            let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
            (texture, view)
        });
        let edge_buffer = (!edges.is_empty()).then(|| {
            let mut edge_data = Vec::with_capacity(edges.len() * 16);
            for edge in edges {
                for value in edge {
                    edge_data.extend_from_slice(&value.to_ne_bytes());
                }
            }
            self.context
                .device
                .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                    label: Some("ofdbox-edge-buffer"),
                    contents: &edge_data,
                    usage: wgpu_lib::BufferUsages::STORAGE,
                })
        });
        let stop_buffer = {
            let mut stop_data = Vec::with_capacity(stop_values.len().max(1) * 16);
            for value in stop_values {
                for component in *value {
                    stop_data.extend_from_slice(&component.to_ne_bytes());
                }
            }
            if stop_data.is_empty() {
                for component in [0.0_f32; 4] {
                    stop_data.extend_from_slice(&component.to_ne_bytes());
                }
            }
            self.context
                .device
                .create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
                    label: Some("ofdbox-gradient-stop-buffer"),
                    contents: &stop_data,
                    usage: wgpu_lib::BufferUsages::STORAGE,
                })
        };
        self.render_stats
            .runs
            .fetch_add(runs.len() as u64, std::sync::atomic::Ordering::Relaxed);
        for run in &runs {
            match run {
                DrawRun::Paths(indices) => {
                    self.render_stats
                        .path_runs
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.render_stats
                        .compute_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.render_stats
                        .dispatches
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some((_layer_texture, layer_view)) = &layer else {
                        continue;
                    };
                    let mut path_data = Vec::with_capacity(indices.len() * 176);
                    for index in indices {
                        let path = &paths[*index];
                        for value in [path.start, path.count, path.rule, path.geometry] {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.color {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        path_data.extend_from_slice(&path.width.to_ne_bytes());
                        for value in [path.clip_start, path.clip_count, path.clip_rule] {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.end_color {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.gradient {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.bbox {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.radial_start {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.radial_end {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.ellipse {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in path.shading {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                        for value in [path.stop_start, path.stop_count, path.paint, 0] {
                            path_data.extend_from_slice(&value.to_ne_bytes());
                        }
                    }
                    let Some(edge_buffer) = &edge_buffer else {
                        continue;
                    };
                    let path_buffer = self.context.device.create_buffer_init(
                        &wgpu_lib::util::BufferInitDescriptor {
                            label: Some("ofdbox-path-buffer"),
                            contents: &path_data,
                            usage: wgpu_lib::BufferUsages::STORAGE,
                        },
                    );
                    let params = [
                        target.width,
                        target.height,
                        u32::try_from(indices.len())
                            .map_err(|_| RenderError::Backend("too many paths".into()))?,
                        1.0_f32.to_bits(),
                    ];
                    let mut params_bytes = Vec::with_capacity(16);
                    for value in params {
                        params_bytes.extend_from_slice(&value.to_ne_bytes());
                    }
                    let params_buffer = self.context.device.create_buffer_init(
                        &wgpu_lib::util::BufferInitDescriptor {
                            label: Some("ofdbox-layer-params"),
                            contents: &params_bytes,
                            usage: wgpu_lib::BufferUsages::STORAGE,
                        },
                    );
                    let bind_group =
                        self.context
                            .device
                            .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                                label: Some("ofdbox-layer-bind-group"),
                                layout: &self.layout,
                                entries: &[
                                    wgpu_lib::BindGroupEntry {
                                        binding: 0,
                                        resource: edge_buffer.as_entire_binding(),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 1,
                                        resource: path_buffer.as_entire_binding(),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 2,
                                        resource: params_buffer.as_entire_binding(),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 3,
                                        resource: wgpu_lib::BindingResource::TextureView(
                                            layer_view,
                                        ),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 4,
                                        resource: stop_buffer.as_entire_binding(),
                                    },
                                ],
                            });
                    {
                        let mut pass =
                            encoder.begin_compute_pass(&wgpu_lib::ComputePassDescriptor::default());
                        pass.set_pipeline(&self.pipeline);
                        pass.set_bind_group(0, &bind_group, &[]);
                        pass.dispatch_workgroups(
                            target.width.div_ceil(8),
                            target.height.div_ceil(8),
                            1,
                        );
                    }
                    let mut composite_params = Vec::with_capacity(48);
                    for value in [
                        target.width as f32,
                        target.height as f32,
                        0.0,
                        0.0,
                        target.width as f32,
                        0.0,
                        0.0,
                        target.height as f32,
                        1.0,
                        0.0,
                        0.0,
                        0.0,
                    ] {
                        composite_params.extend_from_slice(&value.to_ne_bytes());
                    }
                    let composite_buffer = self.context.device.create_buffer_init(
                        &wgpu_lib::util::BufferInitDescriptor {
                            label: Some("ofdbox-layer-composite-params"),
                            contents: &composite_params,
                            usage: wgpu_lib::BufferUsages::UNIFORM,
                        },
                    );
                    let composite_group =
                        self.context
                            .device
                            .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                                label: Some("ofdbox-layer-composite"),
                                layout: self.image_pipeline.layout(),
                                entries: &[
                                    wgpu_lib::BindGroupEntry {
                                        binding: 0,
                                        resource: composite_buffer.as_entire_binding(),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 1,
                                        resource: wgpu_lib::BindingResource::TextureView(
                                            layer_view,
                                        ),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 2,
                                        resource: wgpu_lib::BindingResource::Sampler(
                                            &self.image_sampler,
                                        ),
                                    },
                                    wgpu_lib::BindGroupEntry {
                                        binding: 3,
                                        resource: clip_buffer.as_entire_binding(),
                                    },
                                ],
                            });
                    let attachment = Some(wgpu_lib::RenderPassColorAttachment {
                        view: &target.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu_lib::Operations {
                            load: wgpu_lib::LoadOp::Load,
                            store: wgpu_lib::StoreOp::Store,
                        },
                    });
                    let descriptor = wgpu_lib::RenderPassDescriptor {
                        label: Some("ofdbox-layer-composite-pass"),
                        color_attachments: &[attachment],
                        ..Default::default()
                    };
                    self.render_stats
                        .render_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let mut pass = encoder.begin_render_pass(&descriptor);
                    pass.set_pipeline(self.image_pipeline.pipeline());
                    pass.set_bind_group(0, &composite_group, &[]);
                    pass.set_scissor_rect(0, 0, target.width, target.height);
                    pass.draw(0..6, 0..1);
                }
                DrawRun::Decor(indices) => {
                    self.render_stats
                        .decor_runs
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    self.render_stats
                        .render_passes
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let attachment = Some(wgpu_lib::RenderPassColorAttachment {
                        view: &target.view,
                        depth_slice: None,
                        resolve_target: None,
                        ops: wgpu_lib::Operations {
                            load: wgpu_lib::LoadOp::Load,
                            store: wgpu_lib::StoreOp::Store,
                        },
                    });
                    let descriptor = wgpu_lib::RenderPassDescriptor {
                        label: Some("ofdbox-decoration-pass"),
                        color_attachments: &[attachment],
                        ..Default::default()
                    };
                    let mut pass = encoder.begin_render_pass(&descriptor);
                    for index in indices {
                        match &decor_draws[*index] {
                            DecorDraw::Text { range, scissor } => {
                                if range.is_empty() {
                                    continue;
                                }
                                let Some(bind_group) = &text_bind_group else {
                                    continue;
                                };
                                pass.set_scissor_rect(
                                    scissor.x,
                                    scissor.y,
                                    scissor.width,
                                    scissor.height,
                                );
                                pass.set_pipeline(self.text_pipeline.pipeline());
                                pass.set_bind_group(0, bind_group, &[]);
                                pass.draw(0..6, range.clone());
                                self.render_stats
                                    .draws
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                            DecorDraw::Image { index, scissor } => {
                                let Some(Some(bind_group)) = image_batches.get(*index) else {
                                    continue;
                                };
                                pass.set_scissor_rect(
                                    scissor.x,
                                    scissor.y,
                                    scissor.width,
                                    scissor.height,
                                );
                                pass.set_pipeline(self.image_pipeline.pipeline());
                                pass.set_bind_group(0, bind_group, &[]);
                                pass.draw(0..6, 0..1);
                                self.render_stats
                                    .draws
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                    }
                }
            }
        }
        self.context.queue.submit([encoder.finish()]);
        self.context
            .device
            .poll(wgpu_lib::PollType::wait_indefinitely())
            .map_err(|error| RenderError::Backend(format!("wgpu poll: {error}")))?;
        if let Some((texture, _)) = layer {
            self.recycle_path_layer(texture, target.width, target.height);
        }
        Ok(())
    }
}

impl WgpuBackend {
    /// Decodes and uploads an image once, then reuses the GPU texture.
    fn cached_image(&self, image: &Arc<ImageAsset>, max_dim: u32) -> Option<Arc<CachedImage>> {
        let key = (Arc::as_ptr(image) as usize, max_dim);
        if let Some(cached) = SharedByteCache::get(&self.image_cache, &key) {
            return Some(cached);
        }
        let mut decoded =
            decode_image_tier(image.format, &image.encoded, 64_000_000, max_dim).ok()?;
        if !image.effects.is_empty() {
            apply_image_effects(&mut decoded.rgba, &image.effects);
        }
        if let Some(mask) = &image.mask
            && let Ok(mask) = decode_image(mask.format, &mask.encoded, 64_000_000)
        {
            let _ = decoded.apply_mask(&mask);
        }
        if decoded.width == 0 || decoded.height == 0 {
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
        WgpuCapabilities {
            solid_paths: true,
            strokes: true,
            linear_gradients: true,
            radial_gradients: true,
            clips: true,
            text_outlines: true,
            images: true,
            blend_modes: true,
        }
    }

    /// Takes a pending device-lost message from the backend context.
    pub fn take_device_lost(&self) -> Option<String> {
        self.context.take_device_lost()
    }

    /// Returns the shared wgpu context.
    pub fn context(&self) -> &WgpuContext {
        &self.context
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

/// A clip path retained for per-fragment testing.
#[derive(Clone)]
struct ClipDraw {
    path: Arc<Path>,
    transform: Matrix,
    rule: FillRule,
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
            let color = scaled_color(*color, opacity);
            PathPaint {
                paint: 0,
                color,
                end_color: color,
                ..Default::default()
            }
        }
        Paint::LinearGradient(linear) => {
            let start_color = linear.stops.first().map_or(Rgba::BLACK, |stop| stop.color);
            let end_color = linear.stops.last().map_or(start_color, |stop| stop.color);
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
    let first = radial.stops.first().map_or(Rgba::BLACK, |stop| stop.color);
    let last = radial.stops.last().map_or(first, |stop| stop.color);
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
        let color = scaled_color(stop.color, opacity);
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

fn collect_paths(
    prepared: &PreparedScene,
    device_plan: Option<&crate::prepared::DevicePlan>,
    dpi: f64,
    origin_px: (f64, f64),
    width: u32,
    height: u32,
) -> (Vec<[f32; 4]>, Vec<DrawPath>, Vec<[f32; 4]>) {
    let scale = dpi / 25.4;
    let mut edges = Vec::new();
    let mut paths = Vec::new();
    let mut gradient_stops = Vec::new();
    let mut order = 0_u32;
    let viewport = Viewport {
        min_x: -1.0,
        min_y: -1.0,
        max_x: width as f32 + 1.0,
        max_y: height as f32 + 1.0,
    };
    let mut frames = vec![PathFrame {
        clip: None,
        opacity: 1.0,
    }];
    let mut skip_depth = 0_usize;
    for (command_index, command) in prepared.commands.iter().enumerate() {
        if device_plan.is_some_and(|plan| !plan.is_visible(command_index)) {
            if command.bounds().is_some() {
                order += 1;
            }
            continue;
        }
        match command {
            PreparedCommand::DrawKnockoutGroup { .. } | PreparedCommand::DrawTiling { .. } => {
                continue;
            }
            PreparedCommand::PushLayer {
                clip,
                opacity,
                blend: _,
                isolated: _,
                mask: _,
            } => {
                if skip_depth > 0 {
                    skip_depth += 1;
                    continue;
                }
                let parent = frames.last().expect("root path frame");
                let combined_opacity = parent.opacity * opacity.clamp(0.0, 1.0);
                if combined_opacity <= 0.0 {
                    skip_depth = 1;
                    continue;
                }
                let mut frame = PathFrame {
                    clip: parent.clip,
                    opacity: combined_opacity,
                };
                if let Some(clip) = clip {
                    let start = u32::try_from(edges.len()).unwrap_or(u32::MAX);
                    flatten_path(
                        &clip.path,
                        clip.transform,
                        scale,
                        origin_px,
                        true,
                        &mut edges,
                    );
                    let count = u32::try_from(edges.len()).unwrap_or(u32::MAX) - start;
                    if count == 0
                        || !viewport
                            .intersects(edge_bounds(&edges[start as usize..]).unwrap_or([0.0; 4]))
                    {
                        skip_depth = 1;
                        continue;
                    }
                    frame.clip = Some((start, count, u32::from(clip.rule == FillRule::EvenOdd)));
                }
                frames.push(frame);
            }
            PreparedCommand::PopLayer => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                } else if frames.len() > 1 {
                    frames.pop();
                }
            }
            PreparedCommand::FillPath {
                path,
                transform,
                paint,
                rule,
                ..
            } => {
                if skip_depth > 0 {
                    order += 1;
                    continue;
                }
                let frame = frames.last().expect("root path frame");
                let start = u32::try_from(edges.len()).unwrap_or(u32::MAX);
                flatten_path(path, *transform, scale, origin_px, true, &mut edges);
                let count = u32::try_from(edges.len()).unwrap_or(u32::MAX) - start;
                if count == 0 {
                    order += 1;
                    continue;
                }
                let Some(bounds) = edge_bounds(&edges[start as usize..]) else {
                    order += 1;
                    continue;
                };
                if viewport.intersects(bounds) {
                    let paint = path_paint(
                        paint,
                        *transform,
                        scale,
                        origin_px,
                        frame.opacity,
                        &mut gradient_stops,
                    );
                    paths.push(DrawPath {
                        start,
                        count,
                        rule: u32::from(*rule == FillRule::EvenOdd),
                        geometry: 0,
                        paint: paint.paint,
                        color: paint.color,
                        width: 0.0,
                        clip_start: frame.clip.map_or(0, |value| value.0),
                        clip_count: frame.clip.map_or(0, |value| value.1),
                        clip_rule: frame.clip.map_or(0, |value| value.2),
                        end_color: paint.end_color,
                        gradient: paint.gradient,
                        radial_start: paint.radial_start,
                        radial_end: paint.radial_end,
                        ellipse: paint.ellipse,
                        shading: paint.shading,
                        stop_start: paint.stop_start,
                        stop_count: paint.stop_count,
                        bbox: bounds,
                        order,
                    });
                }
                order += 1;
            }
            PreparedCommand::StrokePath {
                path,
                transform,
                stroke,
                ..
            } => {
                if skip_depth > 0 {
                    order += 1;
                    continue;
                }
                let frame = frames.last().expect("root path frame");
                let start = u32::try_from(edges.len()).unwrap_or(u32::MAX);
                flatten_path(path, *transform, scale, origin_px, false, &mut edges);
                let count = u32::try_from(edges.len()).unwrap_or(u32::MAX) - start;
                if count == 0 {
                    order += 1;
                    continue;
                }
                let Some(bounds) = edge_bounds(&edges[start as usize..]) else {
                    order += 1;
                    continue;
                };
                let width = (stroke.style.width * scale) as f32;
                let stroke_bounds = expand_bounds(bounds, width * 0.5);
                if viewport.intersects(stroke_bounds) {
                    let paint = path_paint(
                        &stroke.paint,
                        *transform,
                        scale,
                        origin_px,
                        frame.opacity,
                        &mut gradient_stops,
                    );
                    paths.push(DrawPath {
                        start,
                        count,
                        rule: 0,
                        geometry: 1,
                        paint: paint.paint,
                        color: paint.color,
                        width,
                        clip_start: frame.clip.map_or(0, |value| value.0),
                        clip_count: frame.clip.map_or(0, |value| value.1),
                        clip_rule: frame.clip.map_or(0, |value| value.2),
                        end_color: paint.end_color,
                        gradient: paint.gradient,
                        radial_start: paint.radial_start,
                        radial_end: paint.radial_end,
                        ellipse: paint.ellipse,
                        shading: paint.shading,
                        stop_start: paint.stop_start,
                        stop_count: paint.stop_count,
                        bbox: stroke_bounds,
                        order,
                    });
                }
                order += 1;
            }
            PreparedCommand::DrawText { .. } | PreparedCommand::DrawImage { .. } => {
                order += 1;
            }
        }
    }
    (edges, paths, gradient_stops)
}

#[derive(Clone, Copy)]
struct PathFrame {
    clip: Option<(u32, u32, u32)>,
    opacity: f32,
}

/// One ordered text or image draw from the prepared scene.
enum Decoration {
    Text {
        text: Box<ofdbox_folio_ir::TextElement>,
        world: Matrix,
        opacity: f32,
        clip: Option<[f32; 4]>,
        clip_path: Option<ClipDraw>,
        _order: u32,
    },
    Image {
        draw: ImageDraw,
        clip: Option<[f32; 4]>,
        clip_path: Option<ClipDraw>,
        _order: u32,
    },
}

#[derive(Clone)]
struct DecorationFrame {
    clip: Option<[f32; 4]>,
    clip_path: Option<ClipDraw>,
    opacity: f32,
}

/// Collect text and image draws from a prepared scene.
///
/// Paths are still collected separately and drawn first; this ordering is used to
/// preserve the relative stacking of images and text.
#[allow(clippy::too_many_arguments)]
fn collect_decorations(
    prepared: &PreparedScene,
    device_plan: Option<&crate::prepared::DevicePlan>,
    dpi: f64,
    origin_px: (f64, f64),
    width: u32,
    height: u32,
) -> Vec<Decoration> {
    let viewport = Viewport {
        min_x: -1.0,
        min_y: -1.0,
        max_x: width as f32 + 1.0,
        max_y: height as f32 + 1.0,
    };
    let scale = dpi / 25.4;
    let mut decorations = Vec::new();
    let mut frames = vec![DecorationFrame {
        clip: None,
        clip_path: None,
        opacity: 1.0,
    }];
    let mut skip_depth = 0_usize;
    let mut order = 0_u32;
    for (command_index, command) in prepared.commands.iter().enumerate() {
        if device_plan.is_some_and(|plan| !plan.is_visible(command_index)) {
            if command.bounds().is_some() {
                order += 1;
            }
            continue;
        }
        match command {
            PreparedCommand::DrawKnockoutGroup { .. } | PreparedCommand::DrawTiling { .. } => {
                continue;
            }
            PreparedCommand::PushLayer {
                clip,
                opacity,
                blend: _,
                isolated: _,
                mask: _,
            } => {
                if skip_depth > 0 {
                    skip_depth += 1;
                    continue;
                }
                let parent = frames.last().expect("root decoration frame");
                let combined_opacity = parent.opacity * opacity.clamp(0.0, 1.0);
                if combined_opacity <= 0.0 {
                    skip_depth = 1;
                    continue;
                }
                let mut frame = DecorationFrame {
                    clip: parent.clip,
                    clip_path: parent.clip_path.clone(),
                    opacity: combined_opacity,
                };
                if let Some(clip) = clip {
                    let Some((intersected, clip_path)) =
                        prepared_clip(clip, scale, origin_px, viewport, frame.clip)
                    else {
                        skip_depth = 1;
                        continue;
                    };
                    frame.clip = Some(intersected);
                    frame.clip_path = Some(clip_path);
                }
                frames.push(frame);
            }
            PreparedCommand::PopLayer => {
                if skip_depth > 0 {
                    skip_depth -= 1;
                } else if frames.len() > 1 {
                    frames.pop();
                }
            }
            PreparedCommand::DrawText {
                font,
                font_size,
                transform,
                run,
                fill,
                stroke,
                ..
            } => {
                if skip_depth > 0 {
                    order += 1;
                    continue;
                }
                let frame = frames.last().expect("root decoration frame");
                let element = ofdbox_folio_ir::TextElement {
                    font: Arc::clone(font),
                    font_size: *font_size,
                    transform: *transform,
                    run: Arc::clone(run),
                    fill: fill.clone(),
                    stroke: stroke.clone(),
                };
                decorations.push(Decoration::Text {
                    text: Box::new(element),
                    world: *transform,
                    opacity: frame.opacity,
                    clip: frame.clip,
                    clip_path: frame.clip_path.clone(),
                    _order: order,
                });
                order += 1;
            }
            PreparedCommand::DrawImage {
                image,
                rect,
                transform,
                alpha,
                ..
            } => {
                if skip_depth > 0 {
                    order += 1;
                    continue;
                }
                let frame = frames.last().expect("root decoration frame");
                let element = ofdbox_folio_ir::ImageElement {
                    image: Arc::clone(image),
                    rect: *rect,
                    transform: *transform,
                    alpha: *alpha,
                };
                if let Some(draw) = image_draw(
                    &element,
                    Matrix::IDENTITY,
                    frame.opacity,
                    frame.clip,
                    scale,
                    origin_px,
                    viewport,
                ) {
                    decorations.push(Decoration::Image {
                        draw,
                        clip: frame.clip,
                        clip_path: frame.clip_path.clone(),
                        _order: order,
                    });
                }
                order += 1;
            }
            PreparedCommand::FillPath { .. } | PreparedCommand::StrokePath { .. } => {
                if skip_depth == 0 {
                    order += 1;
                }
            }
        }
    }
    decorations
}

fn prepared_clip(
    clip: &PreparedClip,
    scale: f64,
    origin_px: (f64, f64),
    viewport: Viewport,
    parent: Option<[f32; 4]>,
) -> Option<([f32; 4], ClipDraw)> {
    let mut edges = Vec::new();
    flatten_path(
        &clip.path,
        clip.transform,
        scale,
        origin_px,
        true,
        &mut edges,
    );
    let bounds = edge_bounds(&edges)?;
    let intersected = intersect_bounds(parent.unwrap_or(bounds), bounds)?;
    if !viewport.intersects(intersected) {
        return None;
    }
    Some((
        intersected,
        ClipDraw {
            path: Arc::clone(&clip.path),
            transform: clip.transform,
            rule: clip.rule,
        },
    ))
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
            let color = scaled_color(*color, opacity);
            Some(TextPaint {
                color,
                end_color: color,
                ..Default::default()
            })
        }
        Paint::LinearGradient(linear) => {
            let start_color = linear.stops.first().map_or(Rgba::BLACK, |stop| stop.color);
            let end_color = linear.stops.last().map_or(start_color, |stop| stop.color);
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
            let first = radial.stops.first().map_or(Rgba::BLACK, |stop| stop.color);
            let last = radial.stops.last().map_or(first, |stop| stop.color);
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
    opacity: f32,
    clip: Option<[f32; 4]>,
    scale: f64,
    origin_px: (f64, f64),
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
    // Rasterize at the size the glyph occupies on the page, including any scale
    // in the text transform. Rotations/shears are applied by the quad axes below.
    let em_px = text.font_size * scale * determinant.sqrt();
    let Some(pixel_size) = glyph_pixel_size(em_px) else {
        return;
    };
    let font_key = font_key as usize;
    let fill_paint = text
        .fill
        .as_ref()
        .and_then(|fill| text_paint(fill, world, scale, origin_px, opacity, gradient_stops));
    let stroke_pass = text.stroke.as_ref().and_then(|stroke| {
        let (style, hash) = text_stroke_style_key(&stroke.style, units, text.font_size)?;
        let paint = text_paint(
            &stroke.paint,
            world,
            scale,
            origin_px,
            opacity,
            gradient_stops,
        )?;
        Some((paint, style, hash))
    });
    if fill_paint.is_none() && stroke_pass.is_none() {
        return;
    }
    let mut emit =
        |paint: &TextPaint, variant: GlyphVariant, stroke_style: Option<&StrokeStyle>| {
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
                let factor = scale * text.font_size / f64::from(raster_size);
                let x_axis = (world.a * factor, world.b * factor);
                let y_axis = (world.c * factor, world.d * factor);
                let baseline = world.apply(Point::new(glyph.x, glyph.y));
                let origin_x = baseline.x * scale - origin_px.0
                    + x_axis.0 * f64::from(packed.left)
                    + y_axis.0 * f64::from(packed.top);
                let origin_y = baseline.y * scale - origin_px.1
                    + x_axis.1 * f64::from(packed.left)
                    + y_axis.1 * f64::from(packed.top);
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
                if let Some(clip) = clip
                    && intersect_bounds(bounds, clip).is_none()
                {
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
                    clip_start: 0,
                    clip_count: 0,
                    clip_rule: 0,
                    _clip_pad: 0,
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

fn image_draw(
    element: &ImageElement,
    parent: Matrix,
    opacity: f32,
    clip: Option<[f32; 4]>,
    scale: f64,
    origin_px: (f64, f64),
    viewport: Viewport,
) -> Option<ImageDraw> {
    let width = element
        .rect
        .width
        .is_finite()
        .then_some(element.rect.width)
        .filter(|width| *width > 0.0)
        .unwrap_or(f64::from(element.image.pixel_width));
    let height = element
        .rect
        .height
        .is_finite()
        .then_some(element.rect.height)
        .filter(|height| *height > 0.0)
        .unwrap_or(f64::from(element.image.pixel_height));
    if width <= 0.0 || height <= 0.0 {
        return None;
    }
    let world = element.transform.then(parent);
    let x_axis = (world.a * width * scale, world.b * width * scale);
    let y_axis = (world.c * height * scale, world.d * height * scale);
    let origin = (world.e * scale - origin_px.0, world.f * scale - origin_px.1);
    let corners = [
        (origin.0, origin.1),
        (origin.0 + x_axis.0, origin.1 + x_axis.1),
        (
            origin.0 + x_axis.0 + y_axis.0,
            origin.1 + x_axis.1 + y_axis.1,
        ),
        (origin.0 + y_axis.0, origin.1 + y_axis.1),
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
        return None;
    }
    if let Some(clip) = clip
        && intersect_bounds(bounds, clip).is_none()
    {
        return None;
    }
    Some(ImageDraw {
        origin: [origin.0 as f32, origin.1 as f32],
        x_axis: [x_axis.0 as f32, x_axis.1 as f32],
        y_axis: [y_axis.0 as f32, y_axis.1 as f32],
        alpha: element.alpha.clamp(0.0, 1.0) * opacity,
        image: Arc::clone(&element.image),
        clip_start: 0,
        clip_count: 0,
        clip_rule: 0,
    })
}

fn intersect_bounds(a: [f32; 4], b: [f32; 4]) -> Option<[f32; 4]> {
    let bounds = [
        a[0].max(b[0]),
        a[1].max(b[1]),
        a[2].min(b[2]),
        a[3].min(b[3]),
    ];
    (bounds[0] < bounds[2] && bounds[1] < bounds[3]).then_some(bounds)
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

fn expand_bounds(bounds: [f32; 4], padding: f32) -> [f32; 4] {
    [
        bounds[0] - padding,
        bounds[1] - padding,
        bounds[2] + padding,
        bounds[3] + padding,
    ]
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
    let mut current = Point::default();
    let mut start = Point::default();
    let push = |edges: &mut Vec<[f32; 4]>, from: Point, to: Point| {
        let from = transform.apply(from);
        let to = transform.apply(to);
        edges.push([
            (from.x * scale - origin_px.0) as f32,
            (from.y * scale - origin_px.1) as f32,
            (to.x * scale - origin_px.0) as f32,
            (to.y * scale - origin_px.1) as f32,
        ]);
    };
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(point) => {
                if close && current != start {
                    push(edges, current, start);
                }
                current = *point;
                start = *point;
            }
            PathSegment::LineTo(point) => {
                push(edges, current, *point);
                current = *point;
            }
            PathSegment::QuadTo(control, to) => {
                let from = current;
                for index in 1..=8 {
                    let t = f64::from(index) / 8.0;
                    let point = quadratic(from, *control, *to, t);
                    push(edges, current, point);
                    current = point;
                }
            }
            PathSegment::CubicTo(control1, control2, to) => {
                let from = current;
                for index in 1..=16 {
                    let t = f64::from(index) / 16.0;
                    let point = cubic(from, *control1, *control2, *to, t);
                    push(edges, current, point);
                    current = point;
                }
            }
            PathSegment::ArcTo { to, .. } => {
                push(edges, current, *to);
                current = *to;
            }
            PathSegment::Close => {
                push(edges, current, start);
                current = start;
            }
            _ => {}
        }
    }
    if close && current != start {
        push(edges, current, start);
    }
}

fn quadratic(from: Point, control: Point, to: Point, t: f64) -> Point {
    let mt = 1.0 - t;
    Point::new(
        mt * mt * from.x + 2.0 * mt * t * control.x + t * t * to.x,
        mt * mt * from.y + 2.0 * mt * t * control.y + t * t * to.y,
    )
}

fn cubic(from: Point, c1: Point, c2: Point, to: Point, t: f64) -> Point {
    let mt = 1.0 - t;
    Point::new(
        mt * mt * mt * from.x
            + 3.0 * mt * mt * t * c1.x
            + 3.0 * mt * t * t * c2.x
            + t * t * t * to.x,
        mt * mt * mt * from.y
            + 3.0 * mt * mt * t * c1.y
            + 3.0 * mt * t * t * c2.y
            + t * t * t * to.y,
    )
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
struct PathInfo { start: u32, count: u32, rule: u32, geometry: u32, color: vec4f, width: f32, clip_start: u32, clip_count: u32, clip_rule: u32, end_color: vec4f, gradient: vec4f, bbox: vec4f, radial_start: vec4f, radial_end: vec4f, ellipse: vec4f, shading: vec4f, stop_start: u32, stop_count: u32, paint: u32, _pad: u32 };
struct Params { width: u32, height: u32, count: u32, scale: f32 };

@group(0) @binding(0) var<storage, read> edges: array<Edge>;
@group(0) @binding(1) var<storage, read> paths: array<PathInfo>;
@group(0) @binding(2) var<storage, read> params: Params;
@group(0) @binding(3) var output: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(4) var<storage, read> gradient_stops: array<vec4f>;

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
    if (info.clip_count == 0u) { return true; }
    return inside_range(p, info.clip_start, info.clip_count, info.clip_rule);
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
    if (layer && result.a > 0.0) {
        result = vec4f(result.rgb / result.a, result.a);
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

    use super::{CachedGlyph, GlyphCache, WgpuBackend, WgpuContext, WgpuTarget, collect_paths};
    use crate::prepared::PreparedScene;
    use ofdbox_folio_ir::{
        BlendMode, Element, FillRule, GradientExtend, GradientStop, Group, LinearGradient, Matrix,
        Paint, Path, PathElement, Point, RadialGradient, RadialShading, Rgba, Scene, Size,
    };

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
    fn renders_blend_mode_groups_via_cpu_fallback() {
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
    }

    #[test]
    fn renders_group_shadow_via_cpu_fallback() {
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
        let (_, paths, _) = collect_paths(&prepared, None, 96.0, (0.0, 0.0), 100, 100);
        assert_eq!(paths.len(), 1, "the right-hand path is outside the tile");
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
}
