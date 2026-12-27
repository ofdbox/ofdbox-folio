//! CPU bitmap renderer built on `vello_cpu`.
//!
//! The renderer consumes only Fixed IR and is unaware of the source document
//! format. Page geometry is mapped to pixel coordinates via the device scale;
//! fonts and images are cached by resource ID.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ofdbox_folio_ir::{
    BlendMode, Diagnostic, DiagnosticCode, FillRule, FontAsset, GradientExtend, GradientStop,
    ImageElement, LineCap, LineJoin, Matrix, Page, Paint, Path, PathElement, PathSegment,
    RadialGradient, RadialShading, Rect, Report, Rgba, Scene, Size, SoftMaskMode, StrokePaint,
    StrokeStyle, TextElement, apply_image_effects,
};
use vello_cpu::filter_effects::{Filter, FilterFunction};
use vello_cpu::kurbo::{
    Affine, Arc as KurboArc, BezPath, Point, Rect as KurboRect, Stroke, SvgArc, Vec2,
};
use vello_cpu::peniko::color::{AlphaColor, DynamicColor, Srgb};
use vello_cpu::peniko::{
    BlendMode as PenikoBlendMode, Blob, Brush, ColorStop, Compose, Extend, FontData, Gradient,
    ImageBrush, ImageSampler, Mix,
};
use vello_cpu::peniko::{Fill, ImageAlphaType};
use vello_cpu::{
    Glyph, ImageSource, Mask, PaintType, PixelMetadata, Pixmap, RenderContext, Resources,
};

use crate::cache_budget::{CacheBudget, SharedByteCache};
use crate::error::RenderError;
use crate::image::{decode_image, decode_image_tier};
use crate::options::RenderOptions;
use crate::prepared::{
    PreparedCommand, PreparedScene, RenderClip, RenderCommand, RenderMask, ShadowPaint,
    coverage_commands, scene_fingerprint,
};

/// Backend-neutral renderer cache statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RenderCacheStats {
    /// Cached parsed fonts.
    pub fonts: usize,
    /// Cached glyph outlines.
    pub glyphs: usize,
    /// Cached decoded images.
    pub images: usize,
    /// Decoded image bytes.
    pub image_bytes: u64,
    /// Whether a prepared scene is cached.
    pub prepared_scene: bool,
}

/// An RGBA8 pixel target.
#[derive(Clone, Debug)]
pub struct RasterTarget {
    width: u16,
    height: u16,
    dpi: f64,
    data: Vec<u8>,
}

/// A rectangle in whole-page device pixel coordinates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PixelRect {
    /// Left edge.
    pub x: u32,
    /// Top edge.
    pub y: u32,
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
}

impl PixelRect {
    /// Creates a pixel rectangle.
    pub const fn new(x: u32, y: u32, width: u32, height: u32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    /// Right edge (exclusive).
    pub const fn right(self) -> u32 {
        self.x.saturating_add(self.width)
    }

    /// Bottom edge (exclusive).
    pub const fn bottom(self) -> u32 {
        self.y.saturating_add(self.height)
    }

    /// Whether the rectangle has no area.
    pub const fn is_empty(self) -> bool {
        self.width == 0 || self.height == 0
    }
}

/// Raster parameters for a region within a page.
///
/// After the display core splits a page into tiles it calls
/// [`CpuRenderer::render_scene_region`] tile by tile: `origin_px` is the
/// position of this tile's top-left corner in "whole-page device pixel
/// coordinates" and `dpi` is the current render resolution (usually
/// 96 × zoom × device pixel ratio).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RenderRegion {
    /// Position of the region's top-left corner in whole-page device pixel coordinates.
    pub origin_px: (f64, f64),
    /// Render DPI.
    pub dpi: f64,
}

impl RenderRegion {
    /// Creates region parameters.
    pub fn new(origin_px: (f64, f64), dpi: f64) -> Self {
        Self { origin_px, dpi }
    }
}

impl RasterTarget {
    /// Creates a target from a device pixel size.
    ///
    /// Used for the display core's tile raster: the size is dictated by the tile
    /// size (usually 512×512), so DPI is not applied again.
    pub fn from_pixels(width: u32, height: u32, dpi: f64) -> Result<Self, RenderError> {
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidPage);
        }
        if width > u32::from(u16::MAX) || height > u32::from(u16::MAX) {
            return Err(RenderError::Backend(
                "target size exceeds the u16 range".to_owned(),
            ));
        }
        Ok(Self::new(width as u16, height as u16, dpi))
    }

    /// Creates a target with the given pixel size.
    pub fn new(width: u16, height: u16, dpi: f64) -> Self {
        Self {
            width,
            height,
            dpi,
            data: vec![0; usize::from(width) * usize::from(height) * 4],
        }
    }

    /// Creates a target from a millimeter size and a DPI.
    pub fn from_size(size: Size, dpi: f64) -> Result<Self, RenderError> {
        if !(dpi.is_finite() && dpi > 0.0)
            || !(size.width.is_finite() && size.width > 0.0)
            || !(size.height.is_finite() && size.height > 0.0)
        {
            return Err(RenderError::InvalidPage);
        }
        let width = (size.width * dpi / 25.4).ceil();
        let height = (size.height * dpi / 25.4).ceil();
        if width > f64::from(u16::MAX) || height > f64::from(u16::MAX) {
            return Err(RenderError::Backend(
                "target size exceeds the u16 range".to_owned(),
            ));
        }
        Ok(Self::new(width as u16, height as u16, dpi))
    }

    /// Width in pixels.
    pub fn width(&self) -> u16 {
        self.width
    }

    /// Height in pixels.
    pub fn height(&self) -> u16 {
        self.height
    }

    /// Resolution.
    pub fn dpi(&self) -> f64 {
        self.dpi
    }

    /// Non-premultiplied RGBA8 data.
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    #[cfg(feature = "tiny-skia")]
    pub(crate) fn data_mut(&mut self) -> &mut [u8] {
        &mut self.data
    }

    /// Takes out the pixel data.
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// Copies a sub-rectangle of this target into a new target.
    ///
    /// The rectangle is in this target's pixel coordinates and must be fully
    /// inside it.
    pub fn crop(&self, rect: PixelRect) -> Result<Self, RenderError> {
        if rect.is_empty()
            || rect.right() > u32::from(self.width)
            || rect.bottom() > u32::from(self.height)
        {
            return Err(RenderError::InvalidRegion);
        }
        let mut target = Self::from_pixels(rect.width, rect.height, self.dpi)?;
        let source_stride = usize::from(self.width) * 4;
        let dest_stride = usize::try_from(rect.width).unwrap_or(0) * 4;
        let row_bytes = dest_stride;
        for row in 0..usize::try_from(rect.height).unwrap_or(0) {
            let source_start = usize::try_from(rect.y).unwrap_or(0) + row;
            let source_index =
                source_start * source_stride + usize::try_from(rect.x).unwrap_or(0) * 4;
            let dest_index = row * dest_stride;
            target.data[dest_index..dest_index + row_bytes]
                .copy_from_slice(&self.data[source_index..source_index + row_bytes]);
        }
        Ok(target)
    }
}

/// CPU renderer built on `vello_cpu`.
pub struct CpuRenderer {
    options: RenderOptions,
    resources: Resources,
    fonts: HashMap<u64, FontData>,
    /// Glyph count of each cached font, so a glyph id past the end can be dropped.
    glyph_counts: HashMap<u64, u16>,
    /// Decoded image pixmaps; optionally charged to a shared [`CacheBudget`].
    pixmaps: Arc<Mutex<SharedByteCache<(u64, u32), Pixmap>>>,
    report: Report,
    prepared: Option<(usize, u64, Arc<PreparedScene>)>,
    device_plans: crate::prepared::DevicePlanCache,
}

/// One local CPU layer, with the commands and backdrop needed to snapshot it.
#[derive(Clone)]
struct CpuLayerFrame {
    commands: Vec<RenderCommand>,
    device: Matrix,
    seed: Option<Arc<Pixmap>>,
}

fn pixmap_bytes(pixmap: &Pixmap) -> u64 {
    u64::from(pixmap.width()) * u64::from(pixmap.height()) * 4
}

/// Pushes the layer a shadow is drawn in: whatever is painted until the matching
/// pop is blurred by the shadow radius and composited back.
fn push_shadow_layer(context: &mut RenderContext, shadow: &ShadowPaint, device: Matrix) {
    let scale = device.a.abs().max(device.d.abs());
    // `blurRad` is the radius of the blur, which maps to the blur's standard deviation.
    let sigma = shadow.blur * scale;
    let filter = (sigma > 0.01).then(|| {
        Filter::from_function(FilterFunction::Blur {
            radius: sigma as f32,
        })
    });
    context.push_layer(None, None, None, None, filter);
}

/// The silhouette of an image in the shadow colour: its alpha kept, its colour
/// replaced. The pixmap is premultiplied.
fn shadow_pixmap(pixmap: &Pixmap, color: Rgba) -> Pixmap {
    let mut data = pixmap.data_as_u8_slice().to_vec();
    for pixel in data.as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        let channel = |value: u8| -> u8 {
            u8::try_from((u32::from(value) * alpha + 127) / 255).unwrap_or(255)
        };
        pixel[0] = channel(color.r);
        pixel[1] = channel(color.g);
        pixel[2] = channel(color.b);
    }
    Pixmap::from_parts(
        data,
        pixmap.width(),
        pixmap.height(),
        PixelMetadata::new(ImageAlphaType::AlphaPremultiplied, true),
    )
}

/// The premultiplied shadow silhouette of an offscreen group render.
fn shadow_target_silhouette(target: &RasterTarget, color: Rgba) -> Pixmap {
    let mut data = Vec::with_capacity(target.data().len());
    for pixel in target.data().as_chunks::<4>().0 {
        let alpha = (u32::from(pixel[3]) * u32::from(color.a) + 127) / 255;
        let channel = |value: u8| -> u8 {
            u8::try_from((u32::from(value) * alpha + 127) / 255).unwrap_or(255)
        };
        data.extend_from_slice(&[
            channel(color.r),
            channel(color.g),
            channel(color.b),
            alpha as u8,
        ]);
    }
    Pixmap::from_parts(
        data,
        target.width(),
        target.height(),
        PixelMetadata::new(ImageAlphaType::AlphaPremultiplied, true),
    )
}

impl CpuRenderer {
    /// Creates a renderer.
    pub fn new(options: RenderOptions) -> Self {
        Self::new_with_budget(options, None)
    }

    /// Creates a renderer whose decoded-image cache shares `budget` with other
    /// backends.
    ///
    /// The local [`RenderOptions::max_image_cache_bytes`] limit still applies;
    /// the shared budget bounds the combined footprint of every participating
    /// cache.
    pub fn with_shared_budget(options: RenderOptions, budget: CacheBudget) -> Self {
        Self::new_with_budget(options, Some(budget))
    }

    fn new_with_budget(options: RenderOptions, budget: Option<CacheBudget>) -> Self {
        let max_image_cache_bytes = options.max_image_cache_bytes;
        Self {
            options,
            resources: Resources::new(),
            fonts: HashMap::new(),
            glyph_counts: HashMap::new(),
            pixmaps: SharedByteCache::new(max_image_cache_bytes, budget),
            report: Report::new(),
            prepared: None,
            device_plans: crate::prepared::DevicePlanCache::default(),
        }
    }

    /// Creates a renderer with default options.
    pub fn with_defaults() -> Self {
        Self::new(RenderOptions::default())
    }

    /// Current cache occupancy.
    pub fn cache_stats(&self) -> RenderCacheStats {
        let (images, image_bytes) = SharedByteCache::stats(&self.pixmaps);
        RenderCacheStats {
            fonts: self.fonts.len(),
            glyphs: 0,
            images,
            image_bytes,
            prepared_scene: self.prepared.is_some(),
        }
    }

    /// Clears the font, image and rendering resource caches.
    pub fn clear_caches(&mut self) {
        self.prepared = None;
        self.device_plans.clear();
        self.fonts.clear();
        SharedByteCache::clear(&self.pixmaps);
        self.resources = Resources::new();
    }

    /// Diagnostics produced while rendering; a single failed image only records a diagnostic and does not abort the page.
    pub fn report(&self) -> &Report {
        &self.report
    }

    /// Takes the diagnostics produced while rendering.
    pub fn take_report(&mut self) -> Report {
        std::mem::take(&mut self.report)
    }

    /// Records an image diagnostic.
    fn warn(&mut self, message: impl Into<String>) {
        self.report
            .diagnostics
            .push(Diagnostic::warning(DiagnosticCode::Image, message));
    }

    /// Renders a page into the target.
    pub fn render_page(
        &mut self,
        page: &Page,
        target: &mut RasterTarget,
    ) -> Result<(), RenderError> {
        if page.templates.is_empty() {
            self.render_scene(&page.content, target)
        } else {
            self.render_scene(&page.composed_scene(), target)
        }
    }

    /// Renders a scene into the target.
    pub fn render_scene(
        &mut self,
        scene: &Scene,
        target: &mut RasterTarget,
    ) -> Result<(), RenderError> {
        let device = Matrix::scale(target.dpi / 25.4, target.dpi / 25.4);
        self.render_scene_with(scene, target, device)
    }

    /// Renders a union rectangle of a scene once, for later cropping.
    ///
    /// `rect` is expressed in whole-page device pixels; the scene is traversed
    /// once and rasterized into the returned target. Callers can then use
    /// [`RasterTarget::crop`] to cut individual tiles out of it.
    pub fn render_union(
        &mut self,
        scene: &Scene,
        dpi: f64,
        rect: PixelRect,
    ) -> Result<RasterTarget, RenderError> {
        if !(dpi.is_finite() && dpi > 0.0) || rect.is_empty() {
            return Err(RenderError::InvalidRegion);
        }
        let device_width = (scene.size.width * dpi / 25.4).ceil().max(1.0);
        let device_height = (scene.size.height * dpi / 25.4).ceil().max(1.0);
        if f64::from(rect.x) >= device_width || f64::from(rect.y) >= device_height {
            return Err(RenderError::InvalidRegion);
        }
        let width = rect
            .width
            .min((device_width - f64::from(rect.x)).max(0.0).ceil() as u32);
        let height = rect
            .height
            .min((device_height - f64::from(rect.y)).max(0.0).ceil() as u32);
        if width == 0 || height == 0 {
            return Err(RenderError::InvalidRegion);
        }
        let clipped = PixelRect::new(rect.x, rect.y, width, height);
        let mut target = RasterTarget::from_pixels(clipped.width, clipped.height, dpi)?;
        self.render_scene_region(
            scene,
            &mut target,
            RenderRegion::new((f64::from(clipped.x), f64::from(clipped.y)), dpi),
        )?;
        Ok(target)
    }

    /// Renders the given region of a scene into the target.
    ///
    /// The target only needs to cover the `region` area; `origin_px` is expressed
    /// in "whole-page device pixel coordinates" so the display core can refresh
    /// individual tiles.
    pub fn render_scene_region(
        &mut self,
        scene: &Scene,
        target: &mut RasterTarget,
        region: RenderRegion,
    ) -> Result<(), RenderError> {
        if !(region.dpi.is_finite() && region.dpi > 0.0)
            || !(region.origin_px.0.is_finite() && region.origin_px.1.is_finite())
        {
            return Err(RenderError::InvalidPage);
        }
        let k = region.dpi / 25.4;
        let device =
            Matrix::scale(k, k).then(Matrix::translate(-region.origin_px.0, -region.origin_px.1));
        self.render_scene_with(scene, target, device)
    }

    fn prepared_scene(&mut self, scene: &Scene) -> Arc<PreparedScene> {
        let key = (scene as *const Scene as usize, scene_fingerprint(scene));
        if let Some((cached_key, fingerprint, prepared)) = &self.prepared
            && *cached_key == key.0
            && *fingerprint == key.1
        {
            return Arc::clone(prepared);
        }
        let prepared = Arc::new(PreparedScene::from_scene(scene));
        self.prepared = Some((key.0, key.1, Arc::clone(&prepared)));
        prepared
    }

    fn render_scene_with(
        &mut self,
        scene: &Scene,
        target: &mut RasterTarget,
        device: Matrix,
    ) -> Result<(), RenderError> {
        let prepared = self.prepared_scene(scene);
        self.render_prepared_with(&prepared, target, device, None)
    }

    /// Renders a RenderPlan into a raster target.
    pub fn render_plan(
        &mut self,
        plan: &crate::prepared::RenderPlan,
        target: &mut RasterTarget,
    ) -> Result<(), RenderError> {
        self.render_prepared(plan, target)
    }

    /// Renders a region of a RenderPlan.
    pub fn render_plan_region(
        &mut self,
        plan: &crate::prepared::RenderPlan,
        target: &mut RasterTarget,
        region: RenderRegion,
    ) -> Result<(), RenderError> {
        self.render_prepared_region(plan, target, region)
    }

    /// Renders an already prepared scene into a raster target.
    pub fn render_prepared(
        &mut self,
        prepared: &PreparedScene,
        target: &mut RasterTarget,
    ) -> Result<(), RenderError> {
        let scale = target.dpi / 25.4;
        self.render_prepared_with(prepared, target, Matrix::scale(scale, scale), None)
    }

    /// Renders a region of an already prepared scene into the target.
    pub fn render_prepared_region(
        &mut self,
        prepared: &PreparedScene,
        target: &mut RasterTarget,
        region: RenderRegion,
    ) -> Result<(), RenderError> {
        if !(region.dpi.is_finite() && region.dpi > 0.0)
            || !(region.origin_px.0.is_finite() && region.origin_px.1.is_finite())
        {
            return Err(RenderError::InvalidPage);
        }
        let device_plan = self.device_plans.get_or_build(
            prepared,
            region.dpi,
            region.origin_px,
            u32::from(target.width()),
            u32::from(target.height()),
        );
        self.render_prepared_with(prepared, target, device_plan.device(), Some(&device_plan))
    }

    fn paint_backdrop(
        &self,
        context: &mut RenderContext,
        backdrop: Arc<Pixmap>,
        width: u16,
        height: u16,
    ) {
        context.set_transform(Affine::IDENTITY);
        context.set_paint_transform(Affine::IDENTITY);
        context.set_paint(Brush::Image(ImageBrush {
            image: ImageSource::Pixmap(backdrop),
            sampler: ImageSampler {
                alpha: 1.0,
                ..Default::default()
            },
        }));
        context.fill_rect(&KurboRect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
        context.set_paint_transform(Affine::IDENTITY);
    }

    /// Renders one local layer's accumulated content, including its seeded backdrop,
    /// so a nested non-isolated group can inherit it while the parent layer is open.
    fn snapshot_local_frame(
        &mut self,
        frame: &CpuLayerFrame,
        width: u16,
        height: u16,
    ) -> Result<Arc<Pixmap>, RenderError> {
        let mut context = RenderContext::new(width, height);
        context.set_transform(Affine::IDENTITY);
        if let Some(seed) = frame.seed.clone() {
            self.paint_backdrop(&mut context, seed, width, height);
        }
        self.draw_command_list(
            &mut context,
            &frame.commands,
            frame.device,
            width,
            height,
            None,
            0,
            &[],
        )?;
        context.flush();
        let mut pixmap = Pixmap::new(width, height);
        context.render(&mut pixmap, &mut self.resources);
        Ok(Arc::new(pixmap))
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_command_list(
        &mut self,
        context: &mut RenderContext,
        commands: &[RenderCommand],
        device: Matrix,
        width: u16,
        height: u16,
        device_plan: Option<&crate::prepared::DevicePlan>,
        outer_layers: usize,
        initial_frames: &[CpuLayerFrame],
    ) -> Result<(), RenderError> {
        let mut layer_depth = outer_layers;
        let mut layer_pushes = Vec::new();
        let mut frames: Vec<CpuLayerFrame> = initial_frames.to_vec();
        let base_frames = frames.len();
        for (index, command) in commands.iter().enumerate() {
            if device_plan.is_some_and(|plan| !plan.is_visible(index)) {
                continue;
            }
            if let Some(bounds) = command.bounds()
                && !crate::prepared::bounds_visible(
                    bounds,
                    device,
                    u32::from(width),
                    u32::from(height),
                )
            {
                continue;
            }
            let frames_before = matches!(
                command,
                PreparedCommand::DrawTiling { .. } | PreparedCommand::ShadowGroup { .. }
            )
            .then(|| frames.clone());
            if !matches!(command, PreparedCommand::PushLayer { .. }) {
                for frame in &mut frames {
                    frame.commands.push(command.clone());
                }
            }
            match command {
                PreparedCommand::PushLayer {
                    clip,
                    opacity,
                    blend,
                    isolated,
                    mask,
                } => {
                    let clip_only = !*isolated
                        && clip.is_some()
                        && *opacity >= 1.0
                        && *blend == BlendMode::Normal
                        && mask.is_none();
                    if clip_only {
                        let path = clip.as_ref().map(|clip| {
                            let mut path = to_bez_path(&clip.path);
                            path.apply_affine(affine(clip.transform.then(device)));
                            path
                        });
                        if let Some(path) = path {
                            context.set_transform(Affine::IDENTITY);
                            context.set_fill_rule(match clip.as_ref().map(|clip| clip.rule) {
                                Some(FillRule::EvenOdd) => vello_cpu::peniko::Fill::EvenOdd,
                                _ => vello_cpu::peniko::Fill::NonZero,
                            });
                            context.push_clip_path(&path);
                            layer_pushes.push(false);
                            for frame in &mut frames {
                                frame.commands.push(command.clone());
                            }
                            continue;
                        }
                    }
                    let mask = match mask {
                        Some(mask) => Some(self.render_mask(mask, device, width, height)?),
                        None => None,
                    };
                    context.set_transform(Affine::IDENTITY);
                    let clip_path = clip.as_ref().map(|clip| {
                        let mut path = to_bez_path(&clip.path);
                        path.apply_affine(affine(clip.transform.then(device)));
                        path
                    });
                    let backdrop = if !*isolated {
                        if let Some(frame) = frames.last() {
                            let frame = frame.clone();
                            Some(self.snapshot_local_frame(&frame, width, height)?)
                        } else if layer_depth == 0 {
                            context.flush();
                            let mut pixmap = Pixmap::new(width, height);
                            context.render(&mut pixmap, &mut self.resources);
                            Some(Arc::new(pixmap))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    for frame in &mut frames {
                        frame.commands.push(command.clone());
                    }
                    context.push_layer(
                        clip_path.as_ref(),
                        (*blend != BlendMode::Normal).then(|| peniko_blend(*blend)),
                        (*opacity < 1.0).then_some(*opacity),
                        mask,
                        None,
                    );
                    layer_depth += 1;
                    layer_pushes.push(true);
                    frames.push(CpuLayerFrame {
                        commands: Vec::new(),
                        device,
                        seed: backdrop.clone(),
                    });
                    if let Some(backdrop) = backdrop {
                        self.paint_backdrop(context, backdrop, width, height);
                    }
                }
                PreparedCommand::ShadowGroup {
                    shadow, children, ..
                } => {
                    self.draw_shadow_group(
                        context,
                        shadow,
                        children,
                        device,
                        width,
                        height,
                        layer_depth,
                        frames_before.as_deref().unwrap_or(&[]),
                    )?;
                }
                PreparedCommand::PopLayer => {
                    if layer_pushes.pop().unwrap_or(true) {
                        context.pop_layer();
                        layer_depth = layer_depth.saturating_sub(1);
                        if frames.len() > base_frames {
                            frames.pop();
                        }
                    } else {
                        context.pop_clip();
                    }
                }
                PreparedCommand::DrawTiling { tiling } => {
                    let transforms = tiling.tile_device_transforms_checked(
                        device,
                        u32::from(width),
                        u32::from(height),
                    )?;
                    let parent_frames = frames_before.as_deref().unwrap_or(&[]);
                    let baseline = if layer_depth > 0 {
                        if let Some(frame) = parent_frames.last() {
                            Some(self.snapshot_local_frame(frame, width, height)?)
                        } else {
                            context.flush();
                            let mut pixmap = Pixmap::new(width, height);
                            context.render(&mut pixmap, &mut self.resources);
                            Some(Arc::new(pixmap))
                        }
                    } else {
                        None
                    };
                    for tile_device in transforms {
                        let initial = baseline
                            .clone()
                            .map(|seed| CpuLayerFrame {
                                commands: Vec::new(),
                                device: tile_device,
                                seed: Some(seed),
                            })
                            .into_iter()
                            .collect::<Vec<_>>();
                        self.draw_command_list(
                            context,
                            &tiling.commands,
                            tile_device,
                            width,
                            height,
                            None,
                            layer_depth,
                            &initial,
                        )?;
                    }
                }
                PreparedCommand::DrawKnockoutGroup {
                    clip,
                    opacity,
                    blend,
                    isolated: _,
                    mask,
                    children,
                } => {
                    self.draw_knockout_group(
                        context,
                        clip.as_ref(),
                        *opacity,
                        *blend,
                        mask.as_ref(),
                        children,
                        device,
                        width,
                        height,
                    )?;
                }
                PreparedCommand::FillPath {
                    path,
                    transform,
                    paint,
                    rule,
                    shadow,
                    ..
                } => {
                    let full = (*transform).then(device);
                    if let Some(shadow) = shadow {
                        push_shadow_layer(context, shadow, device);
                        let element = PathElement {
                            path: Arc::clone(path),
                            transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                .then(full),
                            fill: Some(Paint::Color(shadow.color.clone())),
                            stroke: None,
                            rule: *rule,
                        };
                        self.draw_path(context, &element, Matrix::IDENTITY, (width, height))?;
                        context.pop_layer();
                    }
                    let element = PathElement {
                        path: Arc::clone(path),
                        transform: full,
                        fill: Some(paint.clone()),
                        stroke: None,
                        rule: *rule,
                    };
                    self.draw_path(context, &element, Matrix::IDENTITY, (width, height))?;
                }
                PreparedCommand::StrokePath {
                    path,
                    transform,
                    stroke,
                    shadow,
                    ..
                } => {
                    let full = (*transform).then(device);
                    if let Some(shadow) = shadow {
                        push_shadow_layer(context, shadow, device);
                        let element = PathElement {
                            path: Arc::clone(path),
                            transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                .then(full),
                            fill: None,
                            stroke: Some(StrokePaint {
                                paint: Paint::Color(shadow.color.clone()),
                                style: stroke.style.clone(),
                            }),
                            rule: FillRule::NonZero,
                        };
                        self.draw_path(context, &element, Matrix::IDENTITY, (width, height))?;
                        context.pop_layer();
                    }
                    let element = PathElement {
                        path: Arc::clone(path),
                        transform: full,
                        fill: None,
                        stroke: Some(stroke.clone()),
                        rule: FillRule::NonZero,
                    };
                    self.draw_path(context, &element, Matrix::IDENTITY, (width, height))?;
                }
                PreparedCommand::DrawImage {
                    image,
                    rect,
                    transform,
                    alpha,
                    shadow,
                    ..
                } => {
                    let full = (*transform).then(device);
                    let element = ImageElement {
                        image: Arc::clone(image),
                        rect: *rect,
                        transform: full,
                        alpha: *alpha,
                    };
                    if let Some(shadow) = shadow {
                        let max_dim = image_tier(&element, full);
                        match self.pixmap(&element, max_dim) {
                            Ok(pixmap) => {
                                push_shadow_layer(context, shadow, device);
                                let silhouette =
                                    Arc::new(shadow_pixmap(&pixmap, shadow.color.clone()));
                                let shadowed = ImageElement {
                                    transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                        .then(full),
                                    ..element.clone()
                                };
                                self.paint_image(context, &shadowed, Matrix::IDENTITY, &silhouette);
                                context.pop_layer();
                            }
                            Err(error) => {
                                self.warn(format!(
                                    "image could not be drawn, skipping it: {error}"
                                ));
                                continue;
                            }
                        }
                    }
                    self.draw_image(context, &element, Matrix::IDENTITY)?;
                }
                PreparedCommand::DrawText {
                    font,
                    font_size,
                    transform,
                    run,
                    fill,
                    stroke,
                    shadow,
                    ..
                } => {
                    let full = (*transform).then(device);
                    if let Some(shadow) = shadow {
                        push_shadow_layer(context, shadow, device);
                        let element = TextElement {
                            font: Arc::clone(font),
                            font_size: *font_size,
                            transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                .then(full),
                            run: Arc::clone(run),
                            fill: Some(Paint::Color(shadow.color.clone())),
                            stroke: None,
                        };
                        self.draw_text(context, &element, Matrix::IDENTITY, (width, height))?;
                        context.pop_layer();
                    }
                    let element = TextElement {
                        font: Arc::clone(font),
                        font_size: *font_size,
                        transform: full,
                        run: Arc::clone(run),
                        fill: fill.clone(),
                        stroke: stroke.clone(),
                    };
                    self.draw_text(context, &element, Matrix::IDENTITY, (width, height))?;
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shadow_group(
        &mut self,
        context: &mut RenderContext,
        shadow: &ShadowPaint,
        children: &[RenderCommand],
        device: Matrix,
        width: u16,
        height: u16,
        outer_layers: usize,
        outer_frames: &[CpuLayerFrame],
    ) -> Result<(), RenderError> {
        if shadow.color.a > 0 {
            let shadow_device = Matrix::translate(shadow.offset.0, shadow.offset.1).then(device);
            let content = self.render_commands_target(children, shadow_device, width, height)?;
            let silhouette = Arc::new(shadow_target_silhouette(&content, shadow.color.clone()));
            push_shadow_layer(context, shadow, device);
            context.set_transform(Affine::IDENTITY);
            context.set_paint_transform(Affine::IDENTITY);
            context.set_paint(Brush::Image(ImageBrush {
                image: ImageSource::Pixmap(silhouette),
                sampler: ImageSampler {
                    alpha: 1.0,
                    ..ImageSampler::default()
                },
            }));
            context.fill_rect(&KurboRect::new(
                0.0,
                0.0,
                f64::from(width),
                f64::from(height),
            ));
            context.pop_layer();
        }
        self.draw_command_list(
            context,
            children,
            device,
            width,
            height,
            None,
            outer_layers,
            outer_frames,
        )
    }

    fn render_prepared_with(
        &mut self,
        prepared: &PreparedScene,
        target: &mut RasterTarget,
        device: Matrix,
        device_plan: Option<&crate::prepared::DevicePlan>,
    ) -> Result<(), RenderError> {
        let mut context = RenderContext::new(target.width, target.height);
        context.set_transform(Affine::IDENTITY);
        context.set_paint(color(self.options.background.clone()));
        context.fill_rect(&KurboRect::new(
            0.0,
            0.0,
            f64::from(target.width),
            f64::from(target.height),
        ));
        self.draw_command_list(
            &mut context,
            &prepared.commands,
            device,
            target.width,
            target.height,
            device_plan,
            0,
            &[],
        )?;

        context.flush();
        let mut pixmap = Pixmap::new(target.width, target.height);
        context.render(&mut pixmap, &mut self.resources);
        for (pixel, source) in target
            .data
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(pixmap.data().iter().copied())
        {
            let alpha = source.a;
            if alpha == 0 {
                pixel.copy_from_slice(&[0, 0, 0, 0]);
            } else {
                let unpremultiply = |value: u8| {
                    u8::try_from((u32::from(value) * 255 + u32::from(alpha) / 2) / u32::from(alpha))
                        .unwrap_or(255)
                };
                pixel.copy_from_slice(&[
                    unpremultiply(source.r),
                    unpremultiply(source.g),
                    unpremultiply(source.b),
                    alpha,
                ]);
            }
        }
        Ok(())
    }

    fn render_commands_target(
        &mut self,
        commands: &[RenderCommand],
        device: Matrix,
        width: u16,
        height: u16,
    ) -> Result<RasterTarget, RenderError> {
        let prepared = PreparedScene::from_commands(commands.to_vec());
        let mut target = RasterTarget::from_pixels(u32::from(width), u32::from(height), 25.4)?;
        let background = self.options.background.clone();
        self.options.background = Rgba::TRANSPARENT;
        let result = self.render_prepared_with(&prepared, &mut target, device, None);
        self.options.background = background;
        result?;
        Ok(target)
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_knockout_group(
        &mut self,
        context: &mut RenderContext,
        clip: Option<&RenderClip>,
        opacity: f32,
        blend: BlendMode,
        mask: Option<&RenderMask>,
        children: &[Vec<RenderCommand>],
        device: Matrix,
        width: u16,
        height: u16,
    ) -> Result<(), RenderError> {
        let width_px = usize::from(width);
        let height_px = usize::from(height);
        let mut accumulated = vec![0.0_f32; width_px * height_px * 4];
        for child in children {
            let layer = self.render_commands_target(child, device, width, height)?;
            let coverage_commands = coverage_commands(child);
            let coverage =
                self.render_commands_target(&coverage_commands, device, width, height)?;
            for ((destination, layer), coverage) in accumulated
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(layer.data().as_chunks::<4>().0)
                .zip(coverage.data().as_chunks::<4>().0)
            {
                let alpha = f32::from(layer[3]) / 255.0;
                let coverage_alpha = f32::from(coverage[3]) / 255.0;
                let keep = 1.0 - coverage_alpha;
                destination[0] = f32::from(layer[0]) * alpha + keep * destination[0];
                destination[1] = f32::from(layer[1]) * alpha + keep * destination[1];
                destination[2] = f32::from(layer[2]) * alpha + keep * destination[2];
                destination[3] = alpha * 255.0 + keep * destination[3];
            }
        }
        let mut pixmap = Pixmap::new(width, height);
        for (pixel, source) in pixmap
            .data_mut()
            .iter_mut()
            .zip(accumulated.as_chunks::<4>().0)
        {
            pixel.r = source[0].round().clamp(0.0, 255.0) as u8;
            pixel.g = source[1].round().clamp(0.0, 255.0) as u8;
            pixel.b = source[2].round().clamp(0.0, 255.0) as u8;
            pixel.a = source[3].round().clamp(0.0, 255.0) as u8;
        }
        let mask = match mask {
            Some(mask) => Some(self.render_mask(mask, device, width, height)?),
            None => None,
        };
        let clip_path = clip.map(|clip| {
            let mut path = to_bez_path(&clip.path);
            path.apply_affine(affine(clip.transform.then(device)));
            path
        });
        let layered =
            clip_path.is_some() || opacity < 1.0 || blend != BlendMode::Normal || mask.is_some();
        context.set_transform(Affine::IDENTITY);
        if layered {
            context.push_layer(
                clip_path.as_ref(),
                (blend != BlendMode::Normal).then(|| peniko_blend(blend)),
                (opacity < 1.0).then_some(opacity),
                mask,
                None,
            );
        }
        context.set_paint_transform(Affine::IDENTITY);
        context.set_paint(Brush::Image(ImageBrush {
            image: ImageSource::Pixmap(Arc::new(pixmap)),
            sampler: ImageSampler {
                alpha: 1.0,
                ..ImageSampler::default()
            },
        }));
        context.fill_rect(&KurboRect::new(
            0.0,
            0.0,
            f64::from(width),
            f64::from(height),
        ));
        context.set_paint_transform(Affine::IDENTITY);
        if layered {
            context.pop_layer();
        }
        Ok(())
    }

    fn render_mask(
        &mut self,
        mask: &RenderMask,
        device: Matrix,
        width: u16,
        height: u16,
    ) -> Result<Mask, RenderError> {
        let prepared = PreparedScene::from_commands(mask.commands.clone());
        let mut target = RasterTarget::from_pixels(u32::from(width), u32::from(height), 25.4)?;
        let backdrop = (mask.mode == SoftMaskMode::Luminosity)
            .then(|| mask.backdrop.clone())
            .flatten()
            .map(|color| Rgba::from_rgb(color.r, color.g, color.b));
        let background = self.options.background.clone();
        self.options.background = backdrop.clone().unwrap_or(Rgba::TRANSPARENT);
        let result = self.render_prepared_with(&prepared, &mut target, device, None);
        self.options.background = background;
        result?;
        let mut data = Vec::with_capacity(target.data().len() / 4);
        for pixel in target.data().as_chunks::<4>().0 {
            let coverage = match mask.mode {
                SoftMaskMode::Alpha => pixel[3],
                SoftMaskMode::Luminosity => {
                    let alpha = if backdrop.is_some() {
                        1.0
                    } else {
                        f64::from(pixel[3]) / 255.0
                    };
                    let luminance = (0.3 * f64::from(pixel[0])
                        + 0.59 * f64::from(pixel[1])
                        + 0.11 * f64::from(pixel[2]))
                        / 255.0
                        * alpha;
                    (luminance * 255.0).round().clamp(0.0, 255.0) as u8
                }
            };
            let coverage = mask.transfer.as_ref().map_or(coverage, |table| {
                table
                    .get(usize::from(coverage))
                    .copied()
                    .unwrap_or(coverage)
            });
            data.push(coverage);
        }
        Ok(Mask::from_parts(data, width, height))
    }

    fn draw_path(
        &mut self,
        context: &mut RenderContext,
        element: &PathElement,
        parent: Matrix,
        viewport: (u16, u16),
    ) -> Result<(), RenderError> {
        let path = to_bez_path(&element.path);
        let transform = element.transform.then(parent);
        if let Some(paint) = &element.fill {
            if let Paint::RadialGradient(radial) = paint
                && radial.shading.is_some()
            {
                draw_radial_shading(context, radial, &path, transform, element.rule, viewport);
            } else if let Paint::RadialGradient(radial) = paint
                && let Some(ellipse) = ellipse_transform(radial)
                && let Some(inverse) = ellipse.invert()
            {
                let mut ellipse_path = path.clone();
                ellipse_path.apply_affine(affine(inverse));
                context.set_transform(affine(ellipse.then(transform)));
                context.set_fill_rule(rule(element.rule));
                context.set_paint(Brush::Gradient(gradient_radial_transformed(
                    radial, inverse,
                )));
                context.fill_path(&ellipse_path);
                context.set_transform(affine(transform));
            } else {
                context.set_transform(affine(transform));
                context.set_fill_rule(rule(element.rule));
                context.set_paint(brush(paint));
                context.fill_path(&path);
            }
        }
        if let Some(stroke) = &element.stroke {
            let handled = radial_image_paint(&stroke.paint).is_some_and(|radial| {
                draw_radial_stroke(context, radial, &path, &stroke.style, transform, viewport)
            });
            if !handled {
                context.set_transform(affine(transform));
                context.set_paint(brush(&stroke.paint));
                context.set_stroke(kurbo_stroke(&stroke.style));
                context.stroke_path(&path);
            }
        }
        Ok(())
    }

    fn draw_text(
        &mut self,
        context: &mut RenderContext,
        element: &TextElement,
        parent: Matrix,
        viewport: (u16, u16),
    ) -> Result<(), RenderError> {
        if element.run.glyphs.is_empty() {
            return Ok(());
        }
        let transform = element.transform.then(parent);
        context.set_transform(affine(transform));
        let Some(font) = self.font_data(&element.font) else {
            return Ok(());
        };
        let glyphs = element.run.glyphs.iter().map(|glyph| Glyph {
            id: glyph.id,
            x: glyph.x as f32,
            y: glyph.y as f32,
        });
        // A glyph id past the end of the font is not a harmless miss: the outline reader panics
        // on it (a CFF charstring index out of range), which takes the whole process down. The
        // scene should never carry one, so drop it here rather than trusting every producer.
        let count = u32::from(
            self.glyph_counts
                .get(&element.font.id().get())
                .copied()
                .unwrap_or(0),
        );
        let glyphs = glyphs.filter(move |glyph| count == 0 || glyph.id < count);
        // Font sizes are in user units (millimeters) and the text transform scales them up to
        // device pixels. Hinting/grid-fitting inside the glyph renderer would run at the
        // un-scaled size and then be upscaled by the transform, which distorts outlines (a
        // hinted SimSun "M" snapped a point below the baseline). Render unhinted outlines and
        // let the transform scale them.
        let fill_radial = element.fill.as_ref().and_then(radial_image_paint);
        let stroke_radial = element
            .stroke
            .as_ref()
            .and_then(|stroke| radial_image_paint(&stroke.paint));
        let bounds = if fill_radial.is_some() || stroke_radial.is_some() {
            text_image_bounds(element)
        } else {
            None
        };
        if let Some(fill) = &element.fill {
            let mut image_painted = false;
            if let Some(radial) = fill_radial
                && let Some(bounds) = bounds
                && let Some((image, paint_transform)) = radial_shading_image(
                    radial,
                    radial.shading.as_ref(),
                    bounds,
                    transform,
                    viewport,
                )
            {
                context.set_paint_transform(paint_transform);
                context.set_paint(Brush::Image(image));
                let _ = context
                    .glyph_run(&mut self.resources, &font)
                    .font_size(element.font_size as f32)
                    .hint(false)
                    .fill_glyphs(glyphs.clone());
                context.set_paint_transform(Affine::IDENTITY);
                image_painted = true;
            }
            if !image_painted {
                context.set_paint(brush(fill));
                let _ = context
                    .glyph_run(&mut self.resources, &font)
                    .font_size(element.font_size as f32)
                    .hint(false)
                    .fill_glyphs(glyphs.clone());
            }
        }
        if let Some(stroke) = &element.stroke {
            context.set_paint(brush(&stroke.paint));
            context.set_stroke(kurbo_stroke(&stroke.style));
            let mut image_painted = false;
            if let Some(radial) = stroke_radial
                && let Some(bounds) = bounds
                && let Some((image, paint_transform)) = radial_shading_image(
                    radial,
                    radial.shading.as_ref(),
                    bounds,
                    transform,
                    viewport,
                )
            {
                context.set_paint_transform(paint_transform);
                context.set_paint(Brush::Image(image));
                let _ = context
                    .glyph_run(&mut self.resources, &font)
                    .font_size(element.font_size as f32)
                    .hint(false)
                    .stroke_glyphs(glyphs.clone());
                context.set_paint_transform(Affine::IDENTITY);
                image_painted = true;
            }
            if !image_painted {
                context.set_paint(brush(&stroke.paint));
                let _ = context
                    .glyph_run(&mut self.resources, &font)
                    .font_size(element.font_size as f32)
                    .hint(false)
                    .stroke_glyphs(glyphs);
            }
        }
        Ok(())
    }

    fn draw_image(
        &mut self,
        context: &mut RenderContext,
        element: &ImageElement,
        parent: Matrix,
    ) -> Result<(), RenderError> {
        let max_dim = image_tier(element, element.transform.then(parent));
        let pixmap = match self.pixmap(element, max_dim) {
            Ok(pixmap) => pixmap,
            Err(error) => {
                self.warn(format!("image could not be drawn, skipping it: {error}"));
                return Ok(());
            }
        };
        self.paint_image(context, element, parent, &pixmap);
        Ok(())
    }

    /// Draws an already decoded image through the element's rectangle.
    fn paint_image(
        &self,
        context: &mut RenderContext,
        element: &ImageElement,
        parent: Matrix,
        pixmap: &Arc<Pixmap>,
    ) {
        // The local rectangle keeps the image's pixel size even when the pixmap was decoded at a
        // smaller display tier: the brush stretches it over the rectangle, while the fallback to
        // the pixmap size would shrink the quad by the tier ratio.
        let width = element
            .rect
            .width
            .is_finite()
            .then_some(element.rect.width)
            .filter(|width| *width > 0.0)
            .unwrap_or_else(|| f64::from(element.image.pixel_width));
        let height = element
            .rect
            .height
            .is_finite()
            .then_some(element.rect.height)
            .filter(|height| *height > 0.0)
            .unwrap_or_else(|| f64::from(element.image.pixel_height));
        let target = element.transform.then(parent);
        context.set_transform(affine(target));
        let image = ImageBrush {
            image: ImageSource::Pixmap(Arc::clone(pixmap)),
            sampler: ImageSampler {
                alpha: element.alpha.clamp(0.0, 1.0),
                ..Default::default()
            },
        };
        // The decoded pixmap may be a downscaled tier; map its pixel space onto the local
        // rectangle so the tier ratio does not shrink the drawn quad.
        context.set_paint_transform(Affine::scale_non_uniform(
            width / f64::from(pixmap.width()),
            height / f64::from(pixmap.height()),
        ));
        context.set_paint(Brush::Image(image));
        context.fill_rect(&KurboRect::new(0.0, 0.0, width, height));
        context.set_paint_transform(Affine::IDENTITY);
    }

    fn font_data(&mut self, font: &FontAsset) -> Option<FontData> {
        if let Some(data) = self.fonts.get(&font.id().get()) {
            return Some(data.clone());
        }
        let Ok(parsed) = skrifa::FontRef::from_index(font.data(), font.face_index()) else {
            return None;
        };
        let count = glyph_count(&parsed);
        let blob = Blob::new(Arc::new(font.data().to_vec()));
        let data = FontData::new(blob, font.face_index());
        self.fonts.insert(font.id().get(), data.clone());
        self.glyph_counts.insert(font.id().get(), count);
        Some(data)
    }

    fn pixmap(&mut self, element: &ImageElement, max_dim: u32) -> Result<Arc<Pixmap>, RenderError> {
        let key = (element.image.id().get(), max_dim);
        if let Some(pixmap) = SharedByteCache::get(&self.pixmaps, &key) {
            return Ok(pixmap);
        }
        let mut decoded = decode_image_tier(
            element.image.format,
            &element.image.encoded,
            self.options.max_image_pixels,
            max_dim,
        )?;
        if !element.image.effects.is_empty() {
            apply_image_effects(&mut decoded.rgba, &element.image.effects);
        }
        if let Some(mask) = &element.image.mask {
            match decode_image(mask.format, &mask.encoded, self.options.max_image_pixels) {
                Ok(mask) => {
                    if let Err(error) = decoded.apply_mask(&mask) {
                        self.warn(format!(
                            "image mask could not be applied, drawing without it: {error}"
                        ));
                    }
                }
                Err(error) => {
                    self.warn(format!(
                        "image mask could not be decoded, drawing without it: {error}"
                    ));
                }
            }
        }
        let pixmap = Arc::new(create_pixmap(&decoded)?);
        let bytes = pixmap_bytes(&pixmap);
        SharedByteCache::insert(&self.pixmaps, key, Arc::clone(&pixmap), bytes);
        Ok(pixmap)
    }
}

/// Quantize the on-screen image size into a cache tier; 0 means full size.
///
/// The image local space is the rectangle the renderer fills; when the element leaves it empty
/// the image's pixel size is used (PDF images are drawn as a unit square scaled by the matrix),
/// so the tier still follows the on-screen size instead of falling back to full resolution.
fn image_tier(element: &ImageElement, transform: Matrix) -> u32 {
    let (width, height) = if element.rect.width.is_finite()
        && element.rect.height.is_finite()
        && element.rect.width > 0.0
        && element.rect.height > 0.0
    {
        (element.rect.width, element.rect.height)
    } else {
        (
            f64::from(element.image.pixel_width),
            f64::from(element.image.pixel_height),
        )
    };
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return 0;
    }
    let scale_x = (transform.a * transform.a + transform.b * transform.b).sqrt();
    let scale_y = (transform.c * transform.c + transform.d * transform.d).sqrt();
    let pixels = (width * scale_x).max(height * scale_y);
    if !(pixels.is_finite() && pixels >= 1.0) {
        return 0;
    }
    let mut tier = 64_u32;
    while f64::from(tier) < pixels && tier < 4096 {
        tier *= 2;
    }
    tier
}

fn create_pixmap(decoded: &crate::image::DecodedImage) -> Result<Pixmap, RenderError> {
    if decoded.width > u32::from(u16::MAX) || decoded.height > u32::from(u16::MAX) {
        return Err(RenderError::Image(
            "image size exceeds the u16 range".to_owned(),
        ));
    }
    Ok(Pixmap::from_parts(
        decoded.rgba.clone(),
        decoded.width as u16,
        decoded.height as u16,
        PixelMetadata::new(ImageAlphaType::Alpha, true),
    ))
}

fn peniko_blend(mode: BlendMode) -> PenikoBlendMode {
    let mix = match mode {
        BlendMode::Normal => Mix::Normal,
        BlendMode::Multiply => Mix::Multiply,
        BlendMode::Screen => Mix::Screen,
        BlendMode::Overlay => Mix::Overlay,
        BlendMode::Darken => Mix::Darken,
        BlendMode::Lighten => Mix::Lighten,
        BlendMode::ColorDodge => Mix::ColorDodge,
        BlendMode::ColorBurn => Mix::ColorBurn,
        BlendMode::HardLight => Mix::HardLight,
        BlendMode::SoftLight => Mix::SoftLight,
        BlendMode::Difference => Mix::Difference,
        BlendMode::Exclusion => Mix::Exclusion,
        BlendMode::Hue => Mix::Hue,
        BlendMode::Saturation => Mix::Saturation,
        BlendMode::Color => Mix::Color,
        BlendMode::Luminosity => Mix::Luminosity,
        _ => Mix::Normal,
    };
    PenikoBlendMode::new(mix, Compose::SrcOver)
}

fn affine(matrix: Matrix) -> Affine {
    Affine::new([matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f])
}

/// Glyph count of a parsed font; zero when the font has no `maxp` table.
fn glyph_count(font: &skrifa::FontRef<'_>) -> u16 {
    use skrifa::raw::TableProvider as _;
    font.maxp().map(|maxp| maxp.num_glyphs()).unwrap_or(0)
}

fn color(color: Rgba) -> AlphaColor<Srgb> {
    let [r, g, b, a] = color.to_rgba8();
    AlphaColor::from_rgba8(r, g, b, a)
}

fn rule(rule: FillRule) -> Fill {
    match rule {
        FillRule::NonZero => Fill::NonZero,
        FillRule::EvenOdd => Fill::EvenOdd,
    }
}

fn kurbo_stroke(style: &StrokeStyle) -> Stroke {
    kurbo_stroke_scaled(style, 1.0)
}

pub(crate) fn kurbo_stroke_scaled(style: &StrokeStyle, scale: f64) -> Stroke {
    let mut stroke = Stroke::new(style.width * scale);
    stroke.miter_limit = style.miter_limit;
    stroke.start_cap = match style.cap {
        LineCap::Butt => vello_cpu::kurbo::Cap::Butt,
        LineCap::Round => vello_cpu::kurbo::Cap::Round,
        LineCap::Square => vello_cpu::kurbo::Cap::Square,
    };
    stroke.end_cap = stroke.start_cap;
    stroke.join = match style.join {
        LineJoin::Miter => vello_cpu::kurbo::Join::Miter,
        LineJoin::Round => vello_cpu::kurbo::Join::Round,
        LineJoin::Bevel => vello_cpu::kurbo::Join::Bevel,
    };
    if !style.dash.is_empty() {
        stroke.dash_pattern = style.dash.iter().map(|value| *value * scale).collect();
        stroke.dash_offset = style.dash_offset * scale;
    }
    stroke
}

fn brush(paint: &Paint) -> PaintType {
    match paint {
        Paint::Color(value) => Brush::Solid(color(value.clone())),
        Paint::LinearGradient(gradient) => {
            let mut value = Gradient::new_linear(
                Point::new(gradient.start.x, gradient.start.y),
                Point::new(gradient.end.x, gradient.end.y),
            );
            value.extend = extend(gradient.extend);
            value.stops = stops(&gradient.stops);
            Brush::Gradient(value)
        }
        Paint::RadialGradient(radial) => Brush::Gradient(gradient_radial(radial)),
        _ => Brush::Solid(color(Rgba::BLACK)),
    }
}

fn gradient_radial(radial: &RadialGradient) -> Gradient {
    gradient_radial_transformed(radial, Matrix::IDENTITY)
}

fn gradient_radial_transformed(radial: &RadialGradient, transform: Matrix) -> Gradient {
    let start = transform.apply(radial.start_center);
    let end = transform.apply(radial.end_center);
    let mut value = Gradient::new_two_point_radial(
        Point::new(start.x, start.y),
        radial.start_radius as f32,
        Point::new(end.x, end.y),
        radial.end_radius as f32,
    );
    value.extend = extend(radial.extend);
    value.stops = stops(&radial.stops);
    value
}

/// Build an image brush and paint transform for a radial shading in `bounds`.
///
/// The radial image is only generated for the object-space region visible in
/// the current target. The full-image pixel grid is still used for sampling so
/// tile renders match whole-page renders, but off-target pixels are not
/// evaluated or allocated.
fn radial_shading_image(
    radial: &RadialGradient,
    shading: Option<&RadialShading>,
    bounds: KurboRect,
    transform: Matrix,
    viewport: (u16, u16),
) -> Option<(ImageBrush<ImageSource>, Affine)> {
    let fallback = RadialShading {
        parameter_start: f64::NEG_INFINITY,
        parameter_end: f64::INFINITY,
        color_frequency: 1.0,
    };
    let shading = shading.unwrap_or(&fallback);
    let width = bounds.width();
    let height = bounds.height();
    if !(width.is_finite()
        && height.is_finite()
        && width > 0.0
        && height > 0.0
        && transform.a.is_finite()
        && transform.b.is_finite()
        && transform.c.is_finite()
        && transform.d.is_finite())
    {
        return None;
    }
    let scale = (transform.a * transform.a + transform.b * transform.b)
        .sqrt()
        .max((transform.c * transform.c + transform.d * transform.d).sqrt());
    if !scale.is_finite() || scale <= 1.0e-6 {
        return None;
    }
    const MAX_IMAGE_DIMENSION: f64 = 4096.0;
    let mut scale = scale;
    let mut pixel_width = (width * scale).ceil().max(1.0);
    let mut pixel_height = (height * scale).ceil().max(1.0);
    let largest = pixel_width.max(pixel_height);
    if largest > MAX_IMAGE_DIMENSION {
        scale *= MAX_IMAGE_DIMENSION / largest;
        pixel_width = (width * scale).ceil().max(1.0);
        pixel_height = (height * scale).ceil().max(1.0);
    }
    let pixel_width = pixel_width as usize;
    let pixel_height = pixel_height as usize;
    if pixel_width == 0
        || pixel_height == 0
        || pixel_width > usize::from(u16::MAX)
        || pixel_height > usize::from(u16::MAX)
    {
        return None;
    }
    let pixel_size_x = width / pixel_width as f64;
    let pixel_size_y = height / pixel_height as f64;
    let visible = radial_visible_bounds(bounds, transform, viewport)?;
    let start_x = (((visible.x0 - bounds.x0) / pixel_size_x).floor() as i64 - 2)
        .clamp(0, pixel_width as i64) as usize;
    let end_x = (((visible.x1 - bounds.x0) / pixel_size_x).ceil() as i64 + 2)
        .clamp(0, pixel_width as i64) as usize;
    let start_y = (((visible.y0 - bounds.y0) / pixel_size_y).floor() as i64 - 2)
        .clamp(0, pixel_height as i64) as usize;
    let end_y = (((visible.y1 - bounds.y0) / pixel_size_y).ceil() as i64 + 2)
        .clamp(0, pixel_height as i64) as usize;
    if end_x <= start_x || end_y <= start_y {
        return None;
    }
    let crop_width = end_x - start_x;
    let crop_height = end_y - start_y;
    let mut pixmap = Pixmap::new(crop_width as u16, crop_height as u16);
    for (index, pixel) in pixmap.data_mut().iter_mut().enumerate() {
        let x = start_x + index % crop_width;
        let y = start_y + index / crop_width;
        let point = Point::new(
            bounds.x0 + (x as f64 + 0.5) * pixel_size_x,
            bounds.y0 + (y as f64 + 0.5) * pixel_size_y,
        );
        if let Some(color) = radial_pixel_color(
            radial,
            shading,
            ofdbox_folio_ir::Point::new(point.x, point.y),
        ) {
            let alpha = u32::from(color.a);
            if alpha != 0 {
                pixel.r = ((u32::from(color.r) * alpha + 127) / 255) as u8;
                pixel.g = ((u32::from(color.g) * alpha + 127) / 255) as u8;
                pixel.b = ((u32::from(color.b) * alpha + 127) / 255) as u8;
                pixel.a = color.a;
            }
        }
    }
    Some((
        ImageBrush {
            image: ImageSource::Pixmap(Arc::new(pixmap)),
            sampler: ImageSampler {
                alpha: 1.0,
                ..Default::default()
            },
        },
        Affine::scale_non_uniform(pixel_size_x, pixel_size_y).then_translate(Vec2::new(
            bounds.x0 + start_x as f64 * pixel_size_x,
            bounds.y0 + start_y as f64 * pixel_size_y,
        )),
    ))
}

/// Intersect the object bounds with the inverse of the target rectangle.
fn radial_visible_bounds(
    bounds: KurboRect,
    transform: Matrix,
    viewport: (u16, u16),
) -> Option<KurboRect> {
    if viewport.0 == 0 || viewport.1 == 0 {
        return None;
    }
    let Some(inverse) = transform.invert() else {
        return Some(bounds);
    };
    let device = Rect::new(0.0, 0.0, f64::from(viewport.0), f64::from(viewport.1));
    let visible = inverse.transform_rect(device);
    let x0 = bounds.x0.max(visible.x);
    let y0 = bounds.y0.max(visible.y);
    let x1 = bounds.x1.min(visible.right());
    let y1 = bounds.y1.min(visible.bottom());
    (x1 > x0 && y1 > y0).then_some(KurboRect::new(x0, y0, x1, y1))
}

/// Renders a radial shading whose allowed circle-family parameter interval and
/// color-cycle frequency are explicit. The backend's peniko gradient selects a
/// root of the circle equation without knowing the OFD Extend interval, so this
/// path evaluates the quadratic per pixel and keeps the largest allowed root.
fn draw_radial_shading(
    context: &mut RenderContext,
    radial: &RadialGradient,
    path: &BezPath,
    transform: Matrix,
    fill_rule: FillRule,
    viewport: (u16, u16),
) {
    let Some(shading) = radial.shading.as_ref() else {
        return;
    };
    let Some((image, paint_transform)) = radial_shading_image(
        radial,
        Some(shading),
        path.control_box(),
        transform,
        viewport,
    ) else {
        return;
    };
    context.set_transform(affine(transform));
    context.set_fill_rule(rule(fill_rule));
    context.set_paint_transform(paint_transform);
    context.set_paint(Brush::Image(image));
    context.fill_path(path);
    context.set_paint_transform(Affine::IDENTITY);
}

fn radial_image_paint(paint: &Paint) -> Option<&RadialGradient> {
    let Paint::RadialGradient(radial) = paint else {
        return None;
    };
    (radial.shading.is_some() || radial.eccentricity > 1.0e-6).then_some(radial)
}

fn stroke_image_bounds(path: &BezPath, style: &StrokeStyle) -> Option<KurboRect> {
    if !(style.width.is_finite() && style.width > 0.0) {
        return None;
    }
    let bounds = path.control_box();
    let margin = style.width * (style.miter_limit.max(2.0) * 0.5 + 0.5);
    if !(margin.is_finite() && margin > 0.0) {
        return None;
    }
    let bounds = KurboRect::new(
        bounds.x0 - margin,
        bounds.y0 - margin,
        bounds.x1 + margin,
        bounds.y1 + margin,
    );
    (bounds.width().is_finite()
        && bounds.height().is_finite()
        && bounds.width() > 0.0
        && bounds.height() > 0.0)
        .then_some(bounds)
}

fn text_image_bounds(text: &TextElement) -> Option<KurboRect> {
    if text.run.glyphs.is_empty() || !(text.font_size.is_finite() && text.font_size > 0.0) {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    let mut any = false;
    if let Ok(face) = ttf_parser::Face::parse(text.font.data(), text.font.face_index()) {
        let units = face.units_per_em();
        if units > 0 {
            let scale = text.font_size / f64::from(units);
            for glyph in &text.run.glyphs {
                let Ok(id) = u16::try_from(glyph.id) else {
                    continue;
                };
                if let Some(rect) = face.glyph_bounding_box(ttf_parser::GlyphId(id)) {
                    let x0 = glyph.x + f64::from(rect.x_min) * scale;
                    let y0 = glyph.y - f64::from(rect.y_max) * scale;
                    let x1 = glyph.x + f64::from(rect.x_max) * scale;
                    let y1 = glyph.y - f64::from(rect.y_min) * scale;
                    min_x = min_x.min(x0.min(x1));
                    min_y = min_y.min(y0.min(y1));
                    max_x = max_x.max(x0.max(x1));
                    max_y = max_y.max(y0.max(y1));
                    any = true;
                }
            }
        }
    }
    if !any {
        for glyph in &text.run.glyphs {
            let advance = glyph.advance.abs().max(text.font_size * 0.5);
            let x0 = glyph.x;
            let y0 = glyph.y - text.font_size;
            let x1 = glyph.x + advance;
            let y1 = glyph.y + text.font_size * 0.25;
            min_x = min_x.min(x0.min(x1));
            min_y = min_y.min(y0.min(y1));
            max_x = max_x.max(x0.max(x1));
            max_y = max_y.max(y0.max(y1));
            any = true;
        }
    }
    if !any {
        return None;
    }
    let stroke_margin = text.stroke.as_ref().map_or(0.0, |stroke| {
        if stroke.style.width.is_finite() && stroke.style.width > 0.0 {
            stroke.style.width * (stroke.style.miter_limit.max(2.0) * 0.5 + 0.5)
        } else {
            0.0
        }
    });
    let margin = text.font_size * 0.1 + stroke_margin;
    let bounds = KurboRect::new(
        min_x - margin,
        min_y - margin,
        max_x + margin,
        max_y + margin,
    );
    (bounds.width().is_finite()
        && bounds.height().is_finite()
        && bounds.width() > 0.0
        && bounds.height() > 0.0)
        .then_some(bounds)
}

fn draw_radial_stroke(
    context: &mut RenderContext,
    radial: &RadialGradient,
    path: &BezPath,
    style: &StrokeStyle,
    transform: Matrix,
    viewport: (u16, u16),
) -> bool {
    let Some(bounds) = stroke_image_bounds(path, style) else {
        return false;
    };
    let Some((image, paint_transform)) =
        radial_shading_image(radial, radial.shading.as_ref(), bounds, transform, viewport)
    else {
        return false;
    };
    context.set_transform(affine(transform));
    context.set_stroke(kurbo_stroke(style));
    context.set_paint_transform(paint_transform);
    context.set_paint(Brush::Image(image));
    context.stroke_path(path);
    context.set_paint_transform(Affine::IDENTITY);
    true
}

fn radial_pixel_color(
    radial: &RadialGradient,
    shading: &RadialShading,
    mut point: ofdbox_folio_ir::Point,
) -> Option<Rgba> {
    let mut start_center = radial.start_center;
    let mut end_center = radial.end_center;
    if let Some(inverse) = ellipse_transform(radial).and_then(|ellipse| ellipse.invert()) {
        point = inverse.apply(point);
        start_center = inverse.apply(start_center);
        end_center = inverse.apply(end_center);
    }
    let start_radius = radial.start_radius;
    let end_radius = radial.end_radius;
    let delta_radius = end_radius - start_radius;
    let dx = end_center.x - start_center.x;
    let dy = end_center.y - start_center.y;
    let ax = point.x - start_center.x;
    let ay = point.y - start_center.y;
    let a = dx * dx + dy * dy - delta_radius * delta_radius;
    let b = -2.0 * (ax * dx + ay * dy + start_radius * delta_radius);
    let c = ax * ax + ay * ay - start_radius * start_radius;
    let mut roots = [f64::NAN; 2];
    let mut root_count = 0;
    if a.abs() <= 1.0e-12 {
        if b.abs() > 1.0e-12 {
            roots[0] = -c / b;
            root_count = 1;
        }
    } else {
        let discriminant = b * b - 4.0 * a * c;
        if discriminant >= 0.0 {
            let square_root = discriminant.sqrt();
            let q = -0.5 * (b + b.signum() * square_root);
            if q.abs() > 1.0e-12 {
                roots[0] = q / a;
                roots[1] = c / q;
                root_count = 2;
            } else {
                roots[0] = -b / (2.0 * a);
                root_count = 1;
            }
        }
    }
    let mut best: Option<f64> = None;
    for root in &roots[..root_count] {
        if !root.is_finite()
            || *root < shading.parameter_start - 1.0e-9
            || *root > shading.parameter_end + 1.0e-9
            || start_radius + delta_radius * root < -1.0e-9
        {
            continue;
        }
        if best.is_none_or(|current| *root > current) {
            best = Some(*root);
        }
    }
    let parameter = best?;
    let frequency = if shading.color_frequency.is_finite() && shading.color_frequency > 0.0 {
        shading.color_frequency
    } else {
        1.0
    };
    let phase = match radial.extend {
        GradientExtend::Pad => parameter.clamp(0.0, 1.0),
        GradientExtend::Repeat => {
            let value = parameter * frequency;
            value - value.floor()
        }
        GradientExtend::Reflect => {
            let value = parameter * frequency;
            let wrapped = value.rem_euclid(2.0);
            if wrapped > 1.0 {
                2.0 - wrapped
            } else {
                wrapped
            }
        }
    };
    Some(gradient_color_at(&radial.stops, phase))
}

fn gradient_color_at(stops: &[GradientStop], phase: f64) -> Rgba {
    let Some(first) = stops.first() else {
        return Rgba::new(0, 0, 0, 0);
    };
    if phase <= first.offset {
        return first.color.clone();
    }
    for pair in stops.windows(2) {
        let (left, right) = (&pair[0], &pair[1]);
        if phase <= right.offset {
            let span = right.offset - left.offset;
            let mix = if span.abs() <= f64::EPSILON {
                0.0
            } else {
                ((phase - left.offset) / span).clamp(0.0, 1.0)
            };
            let channel = |a: u8, b: u8| -> u8 {
                (f64::from(a) + (f64::from(b) - f64::from(a)) * mix)
                    .round()
                    .clamp(0.0, 255.0) as u8
            };
            return Rgba::new(
                channel(left.color.r, right.color.r),
                channel(left.color.g, right.color.g),
                channel(left.color.b, right.color.b),
                channel(left.color.a, right.color.a),
            );
        }
    }
    stops
        .last()
        .map(|stop| stop.color.clone())
        .unwrap_or_else(|| first.color.clone())
}

/// Circle-to-ellipse transform: rotate by the major-axis angle and compress the minor axis by `sqrt(1 - e²)`.
fn ellipse_transform(radial: &RadialGradient) -> Option<Matrix> {
    let eccentricity = radial.eccentricity;
    if !(eccentricity.is_finite() && eccentricity > 1e-6) {
        return None;
    }
    let ratio = (1.0 - eccentricity.clamp(0.0, 0.999).powi(2))
        .max(1e-4)
        .sqrt();
    let (sin, cos) = radial.angle.to_radians().sin_cos();
    let rotation = Matrix::new(cos, sin, -sin, cos, 0.0, 0.0);
    Some(Matrix::scale(1.0, ratio).then(rotation))
}

fn stops(stops: &[GradientStop]) -> vello_cpu::peniko::ColorStops {
    let mut value = vello_cpu::peniko::ColorStops::new();
    for stop in stops {
        value.push(ColorStop {
            offset: stop.offset as f32,
            color: DynamicColor::from_alpha_color(color(stop.color.clone())),
        });
    }
    value
}

fn extend(extend: GradientExtend) -> Extend {
    match extend {
        GradientExtend::Pad => Extend::Pad,
        GradientExtend::Repeat => Extend::Repeat,
        GradientExtend::Reflect => Extend::Reflect,
    }
}

pub(crate) fn to_bez_path(path: &Path) -> BezPath {
    let mut output = BezPath::new();
    let mut current = Point::ZERO;
    let mut subpath_start = Point::ZERO;
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(point) => {
                current = Point::new(point.x, point.y);
                subpath_start = current;
                output.move_to(current);
            }
            PathSegment::LineTo(point) => {
                current = Point::new(point.x, point.y);
                output.line_to(current);
            }
            PathSegment::QuadTo(control, to) => {
                output.quad_to(Point::new(control.x, control.y), Point::new(to.x, to.y));
                current = Point::new(to.x, to.y);
            }
            PathSegment::CubicTo(control1, control2, to) => {
                output.curve_to(
                    Point::new(control1.x, control1.y),
                    Point::new(control2.x, control2.y),
                    Point::new(to.x, to.y),
                );
                current = Point::new(to.x, to.y);
            }
            PathSegment::ArcTo {
                rx,
                ry,
                rotation,
                large_arc,
                sweep,
                to,
            } => {
                let end = Point::new(to.x, to.y);
                let arc = SvgArc {
                    from: current,
                    to: end,
                    radii: Vec2::new(*rx, *ry),
                    x_rotation: *rotation,
                    large_arc: *large_arc,
                    sweep: *sweep,
                };
                if let Some(arc) = KurboArc::from_svg_arc(&arc) {
                    arc.to_cubic_beziers(0.1, |p1, p2, p3| {
                        output.curve_to(p1, p2, p3);
                    });
                } else {
                    output.line_to(end);
                }
                current = end;
            }
            PathSegment::Close => {
                output.close_path();
                current = subpath_start;
            }
            _ => {}
        }
    }
    output
}

#[cfg(any(feature = "wgpu27", feature = "wgpu30"))]
pub(crate) fn bez_to_path(bez: &BezPath) -> Path {
    let mut path = Path::new();
    for element in bez.elements() {
        match *element {
            vello_cpu::kurbo::PathEl::MoveTo(point) => {
                path.move_to(ofdbox_folio_ir::Point::new(point.x, point.y));
            }
            vello_cpu::kurbo::PathEl::LineTo(point) => {
                path.line_to(ofdbox_folio_ir::Point::new(point.x, point.y));
            }
            vello_cpu::kurbo::PathEl::QuadTo(control, to) => {
                path.quadratic_to(
                    ofdbox_folio_ir::Point::new(control.x, control.y),
                    ofdbox_folio_ir::Point::new(to.x, to.y),
                );
            }
            vello_cpu::kurbo::PathEl::CurveTo(control1, control2, to) => {
                path.cubic_to(
                    ofdbox_folio_ir::Point::new(control1.x, control1.y),
                    ofdbox_folio_ir::Point::new(control2.x, control2.y),
                    ofdbox_folio_ir::Point::new(to.x, to.y),
                );
            }
            vello_cpu::kurbo::PathEl::ClosePath => path.close(),
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::{CpuRenderer, PixelRect, RasterTarget, image_tier, radial_shading_image};
    use crate::options::RenderOptions;
    use ofdbox_folio_ir::{
        AnnotationElement, AnnotationInfo, DiagnosticCode, Element, FillRule, FontAsset, Glyph,
        GlyphRun, GradientExtend, GradientStop, Group, ImageAsset, ImageElement, ImageFormat,
        Matrix, OptionalContentElement, Page, PageInfo, Paint, Path, PathElement, Point,
        RadialGradient, RadialShading, Rect, Rgba, Rotation, Scene, Size, StrokePaint, StrokeStyle,
        TextElement,
    };
    use std::sync::Arc;

    /// Generates a solid-color PNG.
    fn png_bytes(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let mut bytes = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut bytes, width, height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().expect("png header");
            writer
                .write_image_data(&rgba.repeat((width * height) as usize))
                .expect("png data");
        }
        bytes
    }

    fn scene_with_image(image: ImageAsset) -> Scene {
        scene_with_shared_image(Arc::new(image))
    }

    fn scene_with_shared_image(image: Arc<ImageAsset>) -> Scene {
        let width = f64::from(image.pixel_width.max(1));
        let height = f64::from(image.pixel_height.max(1));
        Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Image(ImageElement {
                    image,
                    rect: Rect::default(),
                    transform: Matrix::scale(1.0 / width, 1.0 / height),
                    alpha: 1.0,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    fn render_scene(scene: &Scene) -> (Vec<u8>, u32, u32) {
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(scene, &mut target).expect("render");
        (
            target.data().to_vec(),
            u32::from(target.width()),
            u32::from(target.height()),
        )
    }

    fn solid_rect_scene_at(size: f64, rect: Rect, color: Rgba) -> Scene {
        let mut path = Path::new();
        path.move_to(Point::new(rect.x, rect.y));
        path.line_to(Point::new(rect.x + rect.width, rect.y));
        path.line_to(Point::new(rect.x + rect.width, rect.y + rect.height));
        path.line_to(Point::new(rect.x, rect.y + rect.height));
        path.close();
        Scene {
            size: Size::new(size, size),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::Color(color)),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn applies_non_isolated_group_backdrop_in_cpu_renderer() {
        let mut blue_path = Path::new();
        blue_path.move_to(Point::new(0.0, 0.0));
        blue_path.line_to(Point::new(20.0, 0.0));
        blue_path.line_to(Point::new(20.0, 20.0));
        blue_path.line_to(Point::new(0.0, 20.0));
        blue_path.close();
        let blue = Element::Path(PathElement {
            path: Arc::new(blue_path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 255))),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let mut red_path = Path::new();
        red_path.move_to(Point::new(5.0, 5.0));
        red_path.line_to(Point::new(15.0, 5.0));
        red_path.line_to(Point::new(15.0, 15.0));
        red_path.line_to(Point::new(5.0, 15.0));
        red_path.close();
        let red = Element::Path(PathElement {
            path: Arc::new(red_path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(0.0, 0.0));
        clip_path.line_to(Point::new(20.0, 0.0));
        clip_path.line_to(Point::new(20.0, 20.0));
        clip_path.line_to(Point::new(0.0, 20.0));
        clip_path.close();
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![
                    blue,
                    Element::Group(Group {
                        clip: Some(Arc::new(ofdbox_folio_ir::Clip {
                            path: Arc::new(clip_path),
                            rule: FillRule::NonZero,
                        })),
                        isolated: false,
                        children: vec![Element::Group(Group {
                            blend: ofdbox_folio_ir::BlendMode::Multiply,
                            children: vec![red],
                            ..Group::default()
                        })],
                        ..Group::default()
                    }),
                ],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (data, width, _) = render_scene(&scene);
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * width as usize + x) * 4;
        assert!(
            data[index] < 40 && data[index + 2] < 40,
            "multiply should inherit the blue backdrop: {:?}",
            &data[index..index + 4]
        );
    }

    #[test]
    fn applies_nested_non_isolated_group_backdrop_in_cpu_renderer() {
        let rect = |r: u8, g: u8, b: u8| {
            let mut path = Path::new();
            path.move_to(Point::new(0.0, 0.0));
            path.line_to(Point::new(20.0, 0.0));
            path.line_to(Point::new(20.0, 20.0));
            path.line_to(Point::new(0.0, 20.0));
            path.close();
            Element::Path(PathElement {
                path: Arc::new(path),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(Rgba::from_rgb(r, g, b))),
                stroke: None,
                rule: FillRule::NonZero,
            })
        };
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    opacity: 0.5,
                    isolated: false,
                    children: vec![
                        rect(0, 0, 255),
                        Element::Group(Group {
                            blend: ofdbox_folio_ir::BlendMode::Multiply,
                            children: vec![rect(255, 0, 0)],
                            ..Group::default()
                        }),
                    ],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (data, width, _) = render_scene(&scene);
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * width as usize + x) * 4;
        let pixel = &data[index..index + 4];
        assert!(
            pixel[0] < 200
                && pixel[1] < 200
                && pixel[2] < 200
                && (i16::from(pixel[0]) - i16::from(pixel[1])).abs() < 40,
            "nested multiply should inherit the outer layer's blue content: {pixel:?}"
        );
    }

    #[test]
    fn nested_non_isolated_group_inherits_backdrop_inside_tiling() {
        let rect = |r: u8, g: u8, b: u8| {
            let mut path = Path::new();
            path.move_to(Point::new(0.0, 0.0));
            path.line_to(Point::new(20.0, 0.0));
            path.line_to(Point::new(20.0, 20.0));
            path.line_to(Point::new(0.0, 20.0));
            path.close();
            Element::Path(PathElement {
                path: Arc::new(path),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(Rgba::from_rgb(r, g, b))),
                stroke: None,
                rule: FillRule::NonZero,
            })
        };
        let cell = Element::Group(Group {
            blend: ofdbox_folio_ir::BlendMode::Multiply,
            children: vec![rect(255, 0, 0)],
            ..Group::default()
        });
        let tiling = Element::Group(Group {
            tiling: Some(Arc::new(ofdbox_folio_ir::TilingElement {
                children: vec![cell],
                transform: Matrix::IDENTITY,
                bbox: Some(Rect::new(0.0, 0.0, 20.0, 20.0)),
                bbox_clip: None,
                cell_width: 20.0,
                cell_height: 20.0,
                tiling_type: 1,
                isolated: false,
                paint_bounds: Some(Rect::new(0.0, 0.0, 20.0, 20.0)),
                scene_size: Size::new(20.0, 20.0),
            })),
            ..Group::default()
        });
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    opacity: 0.5,
                    isolated: false,
                    children: vec![rect(0, 0, 255), tiling],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (data, width, _) = render_scene(&scene);
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * width as usize + x) * 4;
        let pixel = &data[index..index + 4];
        assert!(
            pixel[0] < 200 && pixel[1] < 200 && pixel[2] < 200,
            "nested multiply inside tiling should inherit the outer layer's blue content: {pixel:?}"
        );
    }

    #[test]
    fn nested_non_isolated_group_inherits_backdrop_inside_shadow_group() {
        let rect = |r: u8, g: u8, b: u8| {
            let mut path = Path::new();
            path.move_to(Point::new(0.0, 0.0));
            path.line_to(Point::new(20.0, 0.0));
            path.line_to(Point::new(20.0, 20.0));
            path.line_to(Point::new(0.0, 20.0));
            path.close();
            Element::Path(PathElement {
                path: Arc::new(path),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(Rgba::from_rgb(r, g, b))),
                stroke: None,
                rule: FillRule::NonZero,
            })
        };
        let shadowed = Element::Group(Group {
            shadow: Some(ofdbox_folio_ir::Shadow {
                color: Rgba::new(0, 0, 0, 0),
                offset: (0.0, 0.0),
                blur: 0.0,
            }),
            children: vec![Element::Group(Group {
                blend: ofdbox_folio_ir::BlendMode::Multiply,
                children: vec![rect(255, 0, 0)],
                ..Group::default()
            })],
            ..Group::default()
        });
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Group(Group {
                    opacity: 0.5,
                    isolated: false,
                    children: vec![rect(0, 0, 255), shadowed],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (data, width, _) = render_scene(&scene);
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * width as usize + x) * 4;
        let pixel = &data[index..index + 4];
        assert!(
            pixel[0] < 200 && pixel[1] < 200 && pixel[2] < 200,
            "nested multiply inside a shadow group should inherit the outer layer's blue content: {pixel:?}"
        );
    }

    #[test]
    fn render_page_draws_templates_around_page_content() {
        use ofdbox_folio_ir::{
            Page, PageInfo, Rotation, TemplateId, TemplateLayer, TemplateZOrder,
        };

        let size = 20.0;
        let background = solid_rect_scene_at(
            size,
            Rect::new(0.0, 0.0, size, size),
            Rgba::from_rgb(0, 0, 255),
        );
        let content = solid_rect_scene_at(
            size,
            Rect::new(10.0, 10.0, 10.0, 10.0),
            Rgba::from_rgb(255, 0, 0),
        );
        let foreground = solid_rect_scene_at(
            size,
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Rgba::from_rgb(0, 255, 0),
        );
        let page = Page {
            info: PageInfo {
                media_box: Rect::new(0.0, 0.0, size, size),
                crop_box: Rect::new(0.0, 0.0, size, size),
                rotation: Rotation::None,
                label: None,
            },
            content,
            text: Default::default(),
            templates: vec![
                Arc::new(TemplateLayer {
                    id: TemplateId::new(1),
                    name: Some("background".to_owned()),
                    z_order: TemplateZOrder::Background,
                    scene: background,
                }),
                Arc::new(TemplateLayer {
                    id: TemplateId::new(2),
                    name: Some("foreground".to_owned()),
                    z_order: TemplateZOrder::Foreground,
                    scene: foreground,
                }),
            ],
            links: Vec::new(),
        };
        let mut target = RasterTarget::from_size(page.display_size(), 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_page(&page, &mut target).expect("render");
        let pixels = target.data();
        let width = u32::from(target.width());
        let height = u32::from(target.height());

        assert_eq!(
            sample_pixel(pixels, width, height, 15.0, 15.0),
            [255, 0, 0, 255]
        );
        assert_eq!(
            sample_pixel(pixels, width, height, 5.0, 5.0),
            [0, 255, 0, 255]
        );
        assert_eq!(
            sample_pixel(pixels, width, height, 15.0, 5.0),
            [0, 0, 255, 255]
        );
    }

    #[test]
    fn render_page_draws_annotation_appearance_at_its_rect() {
        let size = 20.0;
        let mut content = solid_rect_scene_at(
            size,
            Rect::new(0.0, 0.0, size, size),
            Rgba::from_rgb(255, 255, 255),
        );
        let appearance = solid_rect_scene_at(
            10.0,
            Rect::new(0.0, 0.0, 10.0, 10.0),
            Rgba::from_rgb(0, 0, 255),
        );
        let hidden = solid_rect_scene_at(
            size,
            Rect::new(0.0, 0.0, size, size),
            Rgba::from_rgb(0, 255, 0),
        );
        content
            .root
            .children
            .push(Element::Annotation(AnnotationElement {
                info: AnnotationInfo {
                    rect: Rect::new(0.0, 0.0, size, size),
                    flags: 1 << 1,
                    has_appearance: true,
                    ..AnnotationInfo::default()
                },
                appearance: hidden.root,
                parameters: Vec::new(),
            }));
        content
            .root
            .children
            .push(Element::Annotation(AnnotationElement {
                info: AnnotationInfo {
                    rect: Rect::new(10.0, 10.0, 10.0, 10.0),
                    flags: 1 << 2,
                    has_appearance: true,
                    ..AnnotationInfo::default()
                },
                appearance: appearance.root,
                parameters: Vec::new(),
            }));
        let page = Page {
            info: PageInfo {
                media_box: Rect::new(0.0, 0.0, size, size),
                crop_box: Rect::new(0.0, 0.0, size, size),
                rotation: Rotation::None,
                label: None,
            },
            content,
            text: Default::default(),
            templates: Vec::new(),
            links: Vec::new(),
        };
        let mut target = RasterTarget::from_size(page.display_size(), 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_page(&page, &mut target).expect("render");
        let pixels = target.data();
        let width = u32::from(target.width());
        let height = u32::from(target.height());
        assert_eq!(
            sample_pixel(pixels, width, height, 15.0, 15.0),
            [0, 0, 255, 255]
        );
        assert_eq!(
            sample_pixel(pixels, width, height, 5.0, 5.0),
            [255, 255, 255, 255]
        );
    }

    #[test]
    fn render_scene_draws_optional_content_children() {
        let mut scene = solid_rect_scene_at(
            20.0,
            Rect::new(0.0, 0.0, 20.0, 20.0),
            Rgba::from_rgb(255, 255, 255),
        );
        let blue = solid_rect_scene_at(
            20.0,
            Rect::new(5.0, 5.0, 10.0, 10.0),
            Rgba::from_rgb(0, 0, 255),
        );
        scene
            .root
            .children
            .push(Element::OptionalContent(OptionalContentElement {
                groups: vec!["Layer".to_owned()],
                visible: true,
                children: blue.root.children,
            }));
        let (pixels, width, height) = render_scene(&scene);
        assert_eq!(
            sample_pixel(&pixels, width, height, 10.0, 10.0),
            [0, 0, 255, 255]
        );
        assert_eq!(
            sample_pixel(&pixels, width, height, 2.0, 2.0),
            [255, 255, 255, 255]
        );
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

    fn stroke_radial_scene(
        center_y: f64,
        eccentricity: f64,
        shading: Option<RadialShading>,
    ) -> Scene {
        let mut path = Path::new();
        path.move_to(Point::new(1.0, center_y));
        path.line_to(Point::new(9.0, center_y));
        Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: None,
                    stroke: Some(StrokePaint {
                        paint: Paint::RadialGradient(RadialGradient {
                            start_center: Point::new(5.0, 5.0),
                            start_radius: 1.0,
                            end_center: Point::new(5.0, 5.0),
                            end_radius: 4.0,
                            stops: vec![
                                GradientStop {
                                    offset: 0.0,
                                    color: Rgba::from_rgb(255, 0, 0),
                                },
                                GradientStop {
                                    offset: 1.0,
                                    color: Rgba::from_rgb(0, 0, 255),
                                },
                            ],
                            extend: GradientExtend::Pad,
                            extend_start: true,
                            extend_end: true,
                            eccentricity,
                            angle: 0.0,
                            shading,
                        }),
                        style: StrokeStyle {
                            width: 2.0,
                            ..Default::default()
                        },
                    }),
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    fn radial_text_scene(
        shading: Option<RadialShading>,
        eccentricity: f64,
        stroke_only: bool,
    ) -> Option<Scene> {
        let font_data = std::fs::read("C:/Windows/Fonts/arial.ttf").ok()?;
        let font = Arc::new(FontAsset::new(Arc::from(font_data.into_boxed_slice()), 0));
        let face = ttf_parser::Face::parse(font.data(), font.face_index()).ok()?;
        let glyph_id = face.glyph_index('A')?.0;
        let run = Arc::new(GlyphRun::new(
            "A".to_string(),
            vec![Glyph {
                id: u32::from(glyph_id),
                x: 5.0,
                y: 20.0,
                advance: 7.0,
            }],
            Vec::new(),
        ));
        let paint = Paint::RadialGradient(RadialGradient {
            start_center: Point::new(8.5, 17.5),
            start_radius: 1.0,
            end_center: Point::new(8.5, 17.5),
            end_radius: 4.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 0, 0),
                },
                GradientStop {
                    offset: 1.0,
                    color: Rgba::from_rgb(0, 0, 255),
                },
            ],
            extend: GradientExtend::Pad,
            extend_start: true,
            extend_end: true,
            eccentricity,
            angle: 0.0,
            shading,
        });
        let (fill, stroke) = if stroke_only {
            (
                None,
                Some(StrokePaint {
                    paint,
                    style: StrokeStyle {
                        width: 1.0,
                        ..Default::default()
                    },
                }),
            )
        } else {
            (Some(paint), None)
        };
        Some(Scene {
            size: Size::new(30.0, 30.0),
            root: Group {
                children: vec![Element::Text(TextElement {
                    font,
                    font_size: 10.0,
                    transform: Matrix::IDENTITY,
                    run,
                    fill,
                    stroke,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        })
    }

    fn nonwhite_count(pixels: &[u8]) -> usize {
        pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] != 255 || pixel[1] != 255 || pixel[2] != 255)
            .count()
    }

    #[test]
    fn text_fill_honors_radial_shading_range() {
        let Some(full) = radial_text_scene(
            Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 1.0,
                color_frequency: 1.0,
            }),
            0.0,
            false,
        ) else {
            return;
        };
        let Some(limited) = radial_text_scene(
            Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 0.5,
                color_frequency: 1.0,
            }),
            0.0,
            false,
        ) else {
            return;
        };
        let (full_pixels, _, _) = render_scene(&full);
        let (limited_pixels, _, _) = render_scene(&limited);
        let full_count = nonwhite_count(&full_pixels);
        let limited_count = nonwhite_count(&limited_pixels);
        assert!(full_count > 0, "radial text fill was not painted");
        assert!(
            limited_count < full_count,
            "radial shading range was ignored: {limited_count} vs {full_count}"
        );
    }

    #[test]
    fn text_fill_honors_radial_eccentricity() {
        let shading = Some(RadialShading {
            parameter_start: 0.0,
            parameter_end: 1.0,
            color_frequency: 1.0,
        });
        let Some(circular) = radial_text_scene(shading, 0.0, false) else {
            return;
        };
        let Some(elliptical) = radial_text_scene(shading, 0.8, false) else {
            return;
        };
        let (circular_pixels, _, _) = render_scene(&circular);
        let (elliptical_pixels, _, _) = render_scene(&elliptical);
        assert_ne!(circular_pixels, elliptical_pixels);
    }

    #[test]
    fn text_stroke_honors_radial_shading_range() {
        let Some(full) = radial_text_scene(
            Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 1.0,
                color_frequency: 1.0,
            }),
            0.0,
            true,
        ) else {
            return;
        };
        let Some(limited) = radial_text_scene(
            Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 0.5,
                color_frequency: 1.0,
            }),
            0.0,
            true,
        ) else {
            return;
        };
        let (full_pixels, _, _) = render_scene(&full);
        let (limited_pixels, _, _) = render_scene(&limited);
        let full_count = nonwhite_count(&full_pixels);
        let limited_count = nonwhite_count(&limited_pixels);
        assert!(full_count > 0, "radial text stroke was not painted");
        assert!(
            limited_count < full_count,
            "radial shading range was ignored for text strokes: {limited_count} vs {full_count}"
        );
    }

    #[test]
    fn fill_radial_shading_maps_to_the_path_bounds() {
        let mut path = Path::new();
        path.move_to(Point::new(60.0, 60.0));
        path.line_to(Point::new(90.0, 60.0));
        path.line_to(Point::new(90.0, 90.0));
        path.line_to(Point::new(60.0, 90.0));
        path.close();
        let scene = Scene {
            size: Size::new(100.0, 100.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::RadialGradient(RadialGradient {
                        start_center: Point::new(75.0, 75.0),
                        start_radius: 0.0,
                        end_center: Point::new(75.0, 75.0),
                        end_radius: 14.0,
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
                        shading: Some(RadialShading {
                            parameter_start: 0.0,
                            parameter_end: 1.0,
                            color_frequency: 1.0,
                        }),
                    })),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (pixels, width, height) = render_scene(&scene);
        let center = sample_pixel(&pixels, width, height, 75.0, 75.0);
        let edge = sample_pixel(&pixels, width, height, 88.0, 75.0);
        assert!(
            center[0] > 200 && center[2] < 60,
            "the offset radial fill center was misplaced: {center:?}"
        );
        assert!(
            edge[2] > 200 && edge[0] < 60,
            "the offset radial fill edge was misplaced: {edge:?}"
        );
    }

    #[test]
    fn radial_shading_image_crops_to_the_visible_viewport() {
        let shading = RadialShading {
            parameter_start: 0.0,
            parameter_end: 1.0,
            color_frequency: 1.0,
        };
        let radial = RadialGradient {
            start_center: Point::new(500.0, 500.0),
            start_radius: 0.0,
            end_center: Point::new(500.0, 500.0),
            end_radius: 200.0,
            stops: vec![
                GradientStop {
                    offset: 0.0,
                    color: Rgba::from_rgb(255, 0, 0),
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
            shading: Some(shading),
        };
        let bounds = vello_cpu::kurbo::Rect::new(0.0, 0.0, 1000.0, 1000.0);
        let transform = Matrix::scale(96.0 / 25.4, 96.0 / 25.4);
        let (image, _) = radial_shading_image(&radial, Some(&shading), bounds, transform, (32, 32))
            .expect("cropped radial image");
        let vello_cpu::ImageSource::Pixmap(pixmap) = image.image else {
            panic!("expected a pixmap radial image");
        };
        assert!(
            pixmap.width() <= 40 && pixmap.height() <= 40,
            "radial image was not cropped to the 32x32 viewport: {}x{}",
            pixmap.width(),
            pixmap.height()
        );
    }

    #[test]
    fn stroke_honors_radial_shading_parameter_range() {
        let scene = stroke_radial_scene(
            5.0,
            0.0,
            Some(RadialShading {
                parameter_start: 0.0,
                parameter_end: 0.5,
                color_frequency: 1.0,
            }),
        );
        let (pixels, width, height) = render_scene(&scene);
        let center = sample_pixel(&pixels, width, height, 5.0, 5.0);
        let inside = sample_pixel(&pixels, width, height, 7.0, 5.0);
        let outside = sample_pixel(&pixels, width, height, 8.5, 5.0);
        assert_eq!(center, [255, 255, 255, 255]);
        assert_ne!(inside, [255, 255, 255, 255]);
        assert_eq!(outside, [255, 255, 255, 255]);
    }

    #[test]
    fn stroke_honors_radial_eccentricity() {
        let scene = stroke_radial_scene(8.0, 0.8, None);
        let (pixels, width, height) = render_scene(&scene);
        let center = sample_pixel(&pixels, width, height, 5.0, 8.0);
        assert!(
            center[2] > 200 && center[0] < 60,
            "eccentricity was ignored for the radial stroke: {center:?}"
        );
    }

    #[test]
    fn renders_image_on_tiny_page() {
        // Mirrors the ICC image on the 6x6-pixel ImageMagick page: a 16x16 image
        // scaled by 0.24 mm/px starting at y=3.84 mm.
        let image = ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(16, 16, [200, 30, 30, 255])),
            16,
            16,
        );
        let scene = Scene {
            size: Size::new(1.3547, 1.3547),
            root: Group {
                children: vec![Element::Image(ImageElement {
                    image: Arc::new(image),
                    rect: Rect::new(0.0, 0.0, 16.0, 16.0),
                    transform: Matrix::new(0.24, 0.0, 0.0, -0.24, 0.0, 3.84),
                    alpha: 1.0,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        assert!(renderer.report().is_empty());
        assert!(
            target
                .data()
                .as_chunks::<4>()
                .0
                .contains(&[200, 30, 30, 255]),
            "image did not reach the tiny page: {:?}",
            target.data()
        );
    }

    #[test]
    fn renders_an_image_inside_a_scaled_group() {
        // A PowerPoint group keeps its children in child-space coordinates, so
        // the child's rectangle is tiny and the group matrix scales it up.
        let image = ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(4, 4, [200, 30, 30, 255])),
            4,
            4,
        );
        let scene = Scene {
            size: Size::new(254.0, 190.5),
            root: Group {
                children: vec![Element::Group(Group {
                    transform: Matrix::new(1464.6, 0.0, 0.0, 1586.7, 91.42, 47.0),
                    children: vec![Element::Image(ImageElement {
                        image: Arc::new(image),
                        rect: Rect::new(0.0, 0.0, 0.0228, 0.0782),
                        transform: Matrix::IDENTITY,
                        alpha: 1.0,
                    })],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        assert!(renderer.report().is_empty(), "{:?}", renderer.report());
        // The image covers x = 91.42..124.8 mm, y = 47.0..171.1 mm.
        let width = target.width() as usize;
        let x = (110.0 / 254.0 * target.width() as f64) as usize;
        let y = (110.0 / 190.5 * target.height() as f64) as usize;
        let pixel = &target.data()[(y * width + x) * 4..(y * width + x) * 4 + 4];
        assert_eq!(pixel, [200, 30, 30, 255], "scaled group image missing");
    }

    #[test]
    fn renders_mask_of_different_size() {
        // A 25×25 image with a 75×75 mask: after resampling it still renders normally and produces no diagnostic.
        let image = ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(4, 4, [200, 30, 30, 255])),
            4,
            4,
        );
        let mask = ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(12, 12, [0, 0, 0, 255])),
            12,
            12,
        );
        let scene = scene_with_image(image.with_mask(Arc::new(mask)));
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        assert!(renderer.report().is_empty());
        // The mask is fully black, so the image is completely hidden and only the white page background remains.
        assert_eq!(&target.data()[..4], [255, 255, 255, 255]);
    }

    #[test]
    fn degrades_when_mask_is_undecodable() {
        let image = ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(4, 4, [200, 30, 30, 255])),
            4,
            4,
        );
        let mask = ImageAsset::new(ImageFormat::Png, Arc::from(&b"not-a-png"[..]), 4, 4);
        let scene = scene_with_image(image.with_mask(Arc::new(mask)));
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        assert_eq!(renderer.report().diagnostics.len(), 1);
        assert_eq!(renderer.report().diagnostics[0].code, DiagnosticCode::Image);
        // A missing mask is only a degradation, the image itself is still drawn.
        assert_eq!(&target.data()[..4], [200, 30, 30, 255]);
    }

    #[test]
    fn skips_undecodable_image_without_failing_page() {
        let image = ImageAsset::new(ImageFormat::Png, Arc::from(&b"broken"[..]), 4, 4);
        let scene = scene_with_image(image);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        assert_eq!(renderer.report().diagnostics.len(), 1);
        // The whole page is still white; a single failed image does not raise an error.
        assert_eq!(&target.data()[..4], [255, 255, 255, 255]);
    }

    #[test]
    fn evicts_pixmaps_over_the_local_budget() {
        let cache = crate::cache_budget::SharedByteCache::new(2 * 2 * 4 * 2, None);
        crate::cache_budget::SharedByteCache::insert(
            &cache,
            (1, 64),
            Arc::new(vello_cpu::Pixmap::new(2, 2)),
            2 * 2 * 4,
        );
        crate::cache_budget::SharedByteCache::insert(
            &cache,
            (2, 64),
            Arc::new(vello_cpu::Pixmap::new(2, 2)),
            2 * 2 * 4,
        );
        assert!(crate::cache_budget::SharedByteCache::get(&cache, &(1, 64)).is_some());
        crate::cache_budget::SharedByteCache::insert(
            &cache,
            (3, 64),
            Arc::new(vello_cpu::Pixmap::new(2, 2)),
            2 * 2 * 4,
        );
        assert!(
            crate::cache_budget::SharedByteCache::get(&cache, &(2, 64)).is_none(),
            "the least recently used entry should be evicted"
        );
        assert!(crate::cache_budget::SharedByteCache::get(&cache, &(1, 64)).is_some());
        assert!(crate::cache_budget::SharedByteCache::get(&cache, &(3, 64)).is_some());
    }

    #[test]
    fn skips_cache_when_the_local_budget_is_zero() {
        let cache = crate::cache_budget::SharedByteCache::new(0, None);
        crate::cache_budget::SharedByteCache::insert(
            &cache,
            (1, 64),
            Arc::new(vello_cpu::Pixmap::new(2, 2)),
            2 * 2 * 4,
        );
        assert!(crate::cache_budget::SharedByteCache::get(&cache, &(1, 64)).is_none());
    }

    #[cfg(feature = "tiny-skia")]
    #[test]
    fn shared_budget_evicts_across_cpu_and_tiny_skia() {
        use crate::CacheBudget;
        use crate::TinySkiaRenderer;
        use ofdbox_folio_ir::ResourceStore;

        let mut store = ResourceStore::new();
        let first_id = store.add_image(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(4, 4, [200, 30, 30, 255])),
            4,
            4,
        ));
        let second_id = store.add_image(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(4, 4, [30, 200, 30, 255])),
            4,
            4,
        ));
        let third_id = store.add_image(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(4, 4, [30, 30, 200, 255])),
            4,
            4,
        ));
        let first = Arc::clone(store.image(first_id).expect("first image"));
        let second = Arc::clone(store.image(second_id).expect("second image"));
        let third = Arc::clone(store.image(third_id).expect("third image"));

        // Probe the decoded byte size of one image through the CPU path.
        let mut target = RasterTarget::from_size(Size::new(10.0, 10.0), 96.0).expect("target");
        let mut probe = CpuRenderer::with_defaults();
        probe
            .render_scene(&scene_with_shared_image(Arc::clone(&first)), &mut target)
            .expect("probe render");
        let image_bytes = probe.cache_stats().image_bytes;
        assert!(image_bytes > 0);

        let budget = CacheBudget::new(image_bytes * 2);
        let options = RenderOptions {
            max_image_cache_bytes: 1 << 20,
            ..RenderOptions::default()
        };
        let mut cpu = CpuRenderer::with_shared_budget(options.clone(), budget.clone());
        let mut skia = TinySkiaRenderer::with_shared_budget(options, budget.clone());

        cpu.render_scene(&scene_with_shared_image(Arc::clone(&first)), &mut target)
            .expect("cpu render");
        assert_eq!(budget.used(), image_bytes);
        skia.render_scene(&scene_with_shared_image(Arc::clone(&second)), &mut target)
            .expect("skia render");
        assert_eq!(budget.used(), image_bytes * 2);
        assert_eq!(cpu.cache_stats().images, 1);
        assert_eq!(skia.cache_stats().images, 1);

        // A third image exceeds the combined limit and evicts the oldest charge,
        // which belongs to the CPU renderer.
        cpu.render_scene(&scene_with_shared_image(Arc::clone(&third)), &mut target)
            .expect("cpu third render");
        assert_eq!(budget.used(), image_bytes * 2);
        assert_eq!(cpu.cache_stats().images, 1);
        assert_eq!(skia.cache_stats().images, 1);

        // Rendering the first image again evicts the tiny-skia entry, proving
        // that eviction crosses backends in both directions.
        cpu.render_scene(&scene_with_shared_image(Arc::clone(&first)), &mut target)
            .expect("cpu first rerender");
        assert_eq!(budget.used(), image_bytes * 2);
        assert_eq!(skia.cache_stats().images, 0);
    }

    fn solid_rect_scene() -> Scene {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(10.0, 0.0));
        path.line_to(Point::new(10.0, 10.0));
        path.line_to(Point::new(0.0, 10.0));
        path.close();
        Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn renders_region_at_origin_offset() {
        use super::RenderRegion;

        // A full-page 96 DPI render (10mm → 38px) matches the region (origin 8,8, 10×10) pixel for pixel.
        let scene = solid_rect_scene();
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        let mut full = RasterTarget::from_size(scene.size, 96.0).expect("full target");
        renderer
            .render_scene(&scene, &mut full)
            .expect("full render");

        let mut tile = RasterTarget::from_pixels(10, 10, 96.0).expect("tile");
        renderer
            .render_scene_region(&scene, &mut tile, RenderRegion::new((8.0, 8.0), 96.0))
            .expect("region render");

        let full_width = usize::from(full.width());
        for y in 0..10usize {
            for x in 0..10usize {
                let fi = ((y + 8) * full_width + (x + 8)) * 4;
                let ti = (y * 10 + x) * 4;
                assert_eq!(
                    &full.data()[fi..fi + 4],
                    &tile.data()[ti..ti + 4],
                    "pixel ({x},{y}) mismatch"
                );
            }
        }
    }

    #[test]
    fn radial_shading_region_matches_full_render() {
        use super::RenderRegion;

        let mut path = Path::new();
        path.move_to(Point::new(20.0, 20.0));
        path.line_to(Point::new(40.0, 20.0));
        path.line_to(Point::new(40.0, 40.0));
        path.line_to(Point::new(20.0, 40.0));
        path.close();
        let scene = Scene {
            size: Size::new(60.0, 60.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::RadialGradient(RadialGradient {
                        start_center: Point::new(30.0, 30.0),
                        start_radius: 0.0,
                        end_center: Point::new(30.0, 30.0),
                        end_radius: 16.0,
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
                        shading: Some(RadialShading {
                            parameter_start: 0.0,
                            parameter_end: 1.0,
                            color_frequency: 1.0,
                        }),
                    })),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let (full_pixels, full_width, _) = render_scene(&scene);
        let full_width = full_width as usize;
        let mut tile = RasterTarget::from_pixels(64, 64, 96.0).expect("tile");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer
            .render_scene_region(&scene, &mut tile, RenderRegion::new((96.0, 96.0), 96.0))
            .expect("region render");
        for y in 0..64usize {
            for x in 0..64usize {
                let full_index = ((y + 96) * full_width + (x + 96)) * 4;
                let tile_index = (y * 64 + x) * 4;
                for channel in 0..4 {
                    let difference = (i16::from(full_pixels[full_index + channel])
                        - i16::from(tile.data()[tile_index + channel]))
                    .abs();
                    assert!(
                        difference <= 2,
                        "pixel ({x},{y}) channel {channel} differs by {difference}"
                    );
                }
            }
        }
    }

    #[test]
    fn region_outside_page_is_background() {
        use super::RenderRegion;

        let scene = solid_rect_scene();
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        // The region outside the page's right edge contains only the white background.
        let mut tile = RasterTarget::from_pixels(8, 8, 96.0).expect("tile");
        renderer
            .render_scene_region(&scene, &mut tile, RenderRegion::new((60.0, 60.0), 96.0))
            .expect("region render");
        assert_eq!(&tile.data()[..4], [255, 255, 255, 255]);
    }

    #[test]
    fn union_crop_matches_direct_region_render() {
        use super::RenderRegion;

        let mut path = Path::new();
        path.move_to(Point::new(2.0, 3.0));
        path.line_to(Point::new(18.0, 3.0));
        path.line_to(Point::new(18.0, 17.0));
        path.line_to(Point::new(2.0, 17.0));
        path.close();
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::Color(Rgba::from_rgb(20, 120, 220))),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        let union = renderer
            .render_union(&scene, 96.0, PixelRect::new(5, 5, 50, 50))
            .expect("union render");

        let mut direct = RasterTarget::from_pixels(20, 15, 96.0).expect("direct");
        renderer
            .render_scene_region(&scene, &mut direct, RenderRegion::new((20.0, 25.0), 96.0))
            .expect("direct region");

        let cropped = union.crop(PixelRect::new(15, 20, 20, 15)).expect("crop");
        assert_eq!(cropped.data(), direct.data());
        assert!(matches!(
            union.crop(PixelRect::new(49, 5, 2, 2)),
            Err(crate::RenderError::InvalidRegion)
        ));
    }

    #[test]
    fn compacted_disjoint_paths_render_identically() {
        let mut first_path = Path::new();
        first_path.move_to(Point::new(0.0, 0.0));
        first_path.line_to(Point::new(4.0, 0.0));
        first_path.line_to(Point::new(4.0, 4.0));
        first_path.line_to(Point::new(0.0, 4.0));
        first_path.close();
        let mut second_path = Path::new();
        second_path.move_to(Point::new(10.0, 0.0));
        second_path.line_to(Point::new(14.0, 0.0));
        second_path.line_to(Point::new(14.0, 4.0));
        second_path.line_to(Point::new(10.0, 4.0));
        second_path.close();
        let scene = Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children: vec![
                    Element::Path(PathElement {
                        path: Arc::new(first_path),
                        transform: Matrix::IDENTITY,
                        fill: Some(Paint::Color(Rgba::from_rgb(20, 120, 220))),
                        stroke: None,
                        rule: FillRule::NonZero,
                    }),
                    Element::Path(PathElement {
                        path: Arc::new(second_path),
                        transform: Matrix::IDENTITY,
                        fill: Some(Paint::Color(Rgba::from_rgb(20, 120, 220))),
                        stroke: None,
                        rule: FillRule::NonZero,
                    }),
                ],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        let mut before = RasterTarget::from_size(scene.size, 96.0).expect("before");
        renderer
            .render_scene(&scene, &mut before)
            .expect("render before");
        let (compacted, stats) = scene.compact();
        assert_eq!(stats.after, 1);
        let mut after = RasterTarget::from_size(scene.size, 96.0).expect("after");
        renderer
            .render_scene(&compacted, &mut after)
            .expect("render after");
        assert_eq!(before.data(), after.data());
    }

    #[test]
    fn compacted_nested_transforms_render_identically() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(5.0, 0.0));
        path.line_to(Point::new(5.0, 5.0));
        path.line_to(Point::new(0.0, 5.0));
        path.close();
        let scene = Scene {
            size: Size::new(40.0, 40.0),
            root: Group {
                children: vec![Element::Group(Group {
                    transform: Matrix::translate(10.0, 10.0),
                    children: vec![Element::Group(Group {
                        transform: Matrix::scale(2.0, 2.0),
                        children: vec![Element::Path(PathElement {
                            path: Arc::new(path),
                            transform: Matrix::IDENTITY,
                            fill: Some(Paint::Color(Rgba::from_rgb(20, 120, 220))),
                            stroke: None,
                            rule: FillRule::NonZero,
                        })],
                        ..Group::default()
                    })],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        let mut before = RasterTarget::from_size(scene.size, 96.0).expect("before");
        renderer
            .render_scene(&scene, &mut before)
            .expect("render before");
        let (compacted, _stats) = scene.compact();
        let mut after = RasterTarget::from_size(scene.size, 96.0).expect("after");
        renderer
            .render_scene(&compacted, &mut after)
            .expect("render after");
        assert_eq!(before.data(), after.data());
    }

    #[test]
    fn a_group_shadow_is_drawn_beneath_its_shape() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(10.0, 0.0));
        path.line_to(Point::new(10.0, 10.0));
        path.line_to(Point::new(0.0, 10.0));
        path.close();
        let scene = Scene {
            size: Size::new(40.0, 40.0),
            root: Group {
                children: vec![Element::Group(Group {
                    children: vec![Element::Path(PathElement {
                        path: Arc::new(path),
                        transform: Matrix::translate(5.0, 5.0),
                        fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                        stroke: None,
                        rule: FillRule::NonZero,
                    })],
                    shadow: Some(ofdbox_folio_ir::Shadow {
                        color: Rgba::new(0, 0, 0, 255),
                        offset: (4.0, 4.0),
                        blur: 0.0,
                    }),
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(Size::new(40.0, 40.0), 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let pixel = |x_mm: f64, y_mm: f64| -> [u8; 4] {
            let scale = 96.0 / 25.4;
            let x = (x_mm * scale) as usize;
            let y = (y_mm * scale) as usize;
            let start = (y * width + x) * 4;
            let bytes = &target.data()[start..start + 4];
            [bytes[0], bytes[1], bytes[2], bytes[3]]
        };
        // The red square sits at (5,5)-(15,15) mm; the shadow is the same square
        // moved to (9,9)-(19,19), so (17,17) is shadow only and (5,17) is empty.
        assert_eq!(pixel(10.0, 10.0), [255, 0, 0, 255]);
        assert_eq!(pixel(17.0, 17.0), [0, 0, 0, 255]);
        assert_eq!(pixel(2.0, 2.0), [255, 255, 255, 255]);
    }

    #[test]
    fn overlapping_group_children_render_one_shadow() {
        let rect = |x: f64, y: f64, color: Rgba| {
            let mut path = Path::new();
            path.move_to(Point::new(x, y));
            path.line_to(Point::new(x + 10.0, y));
            path.line_to(Point::new(x + 10.0, y + 10.0));
            path.line_to(Point::new(x, y + 10.0));
            path.close();
            Element::Path(PathElement {
                path: Arc::new(path),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(color)),
                stroke: None,
                rule: FillRule::NonZero,
            })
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
                        rect(5.0, 5.0, Rgba::from_rgb(255, 0, 0)),
                        rect(10.0, 10.0, Rgba::from_rgb(0, 0, 255)),
                    ],
                    ..Group::default()
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let height = usize::from(target.height());
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = ((x_mm / 25.4 * 96.0) as usize).min(width - 1);
            let y = ((y_mm / 25.4 * 96.0) as usize).min(height - 1);
            let index = (y * width + x) * 4;
            [
                target.data()[index],
                target.data()[index + 1],
                target.data()[index + 2],
                target.data()[index + 3],
            ]
        };
        let single = pixel(15.0, 21.0);
        let overlap = pixel(21.0, 21.0);
        assert!(
            single[0] > 90 && single[0] < 170 && single[0] == single[1] && single[1] == single[2],
            "single shadow should be translucent gray: {single:?}"
        );
        assert!(
            overlap[0].abs_diff(single[0]) <= 4,
            "overlapping children must cast one silhouette, single={single:?} overlap={overlap:?}"
        );
    }

    #[test]
    fn renders_solid_path_pixels() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(10.0, 0.0));
        path.line_to(Point::new(10.0, 10.0));
        path.line_to(Point::new(0.0, 10.0));
        path.close();
        let scene = Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                    stroke: None,
                    rule: FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(Size::new(10.0, 10.0), 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        assert_eq!(target.data()[..4], [255, 0, 0, 255]);
        assert_eq!(target.width(), 38);
        assert_eq!(target.height(), 38);
    }

    #[test]
    fn tiered_image_fills_its_whole_local_rectangle() {
        let store_image = Arc::new(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(png_bytes(256, 256, [200, 30, 30, 255])),
            256,
            256,
        ));
        let transform = Matrix::scale(0.1323, 0.1323);
        let scene = Scene {
            size: Size::new(100.0, 100.0),
            root: Group {
                children: vec![Element::Image(ImageElement {
                    image: store_image,
                    rect: Rect::default(),
                    transform,
                    alpha: 1.0,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(Size::new(100.0, 100.0), 96.0).expect("target");
        let mut renderer = CpuRenderer::new(RenderOptions::default());
        renderer.render_scene(&scene, &mut target).expect("render");
        let pixel = |x: u32, y: u32| {
            let index = ((y * u32::from(target.width()) + x) * 4) as usize;
            target.data()[index..index + 4].to_vec()
        };
        // The quad is about 128 px wide; a tiered pixmap must still cover all of it.
        assert_eq!(pixel(96, 96), [200, 30, 30, 255]);
        assert_eq!(pixel(200, 200), [255, 255, 255, 255]);
    }

    #[test]
    fn image_tier_follows_the_rendered_size_for_unit_square_images() {
        let store_image = Arc::new(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(&[][..]),
            4000,
            5000,
        ));
        let element = ImageElement {
            image: store_image,
            rect: Rect::default(),
            transform: Matrix::scale(0.1, 0.1),
            alpha: 1.0,
        };
        // 5000 * 0.1 = 500 device pixels -> the next power-of-two tier.
        assert_eq!(image_tier(&element, Matrix::scale(0.1, 0.1)), 512);
    }
}
