//! Software renderer built on `tiny-skia`.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ofdbox_folio_ir::{
    BlendMode, Diagnostic, DiagnosticCode, FillRule, FontAsset, GradientExtend, ImageAsset,
    ImageElement, LineCap, LineJoin, Matrix, Page, Paint, Path, PathElement, PathSegment, Point,
    Rgba, Scene, SoftMaskMode, StrokePaint, StrokeStyle, TextElement, apply_image_effects,
};
use owned_ttf_parser::AsFaceRef;
use tiny_skia::{
    BlendMode as SkBlendMode, Color, FillRule as SkFillRule, IntSize, LinearGradient, Mask,
    Paint as SkPaint, PathBuilder, Pixmap, PixmapPaint, Point as SkPoint, RadialGradient, Shader,
    SpreadMode, Stroke, Transform,
};

use crate::cache_budget::{CacheBudget, SharedByteCache};
use crate::error::RenderError;
use crate::image::{decode_image, decode_image_tier};
use crate::options::RenderOptions;
use crate::prepared::{
    PreparedClip, PreparedCommand, PreparedScene, RenderCommand, RenderMask, ShadowPaint,
    coverage_commands, scene_fingerprint,
};
use crate::renderer::{PixelRect, RasterTarget, RenderCacheStats, RenderRegion};

type TinyLayerState = (Option<PreparedClip>, Option<Mask>, f32, bool, BlendMode);

/// A software renderer that rasterizes Fixed IR with `tiny-skia`.
pub struct TinySkiaRenderer {
    options: RenderOptions,
    report: Report,
    glyphs: HashMap<(usize, u16), Arc<tiny_skia::Path>>,
    faces: HashMap<(usize, u32), Arc<owned_ttf_parser::OwnedFace>>,
    /// Decoded image pixmaps; optionally charged to a shared [`CacheBudget`].
    images: Arc<Mutex<SharedByteCache<(u64, u32), Pixmap>>>,
    prepared: Option<(usize, u64, Arc<PreparedScene>)>,
    device_plans: crate::prepared::DevicePlanCache,
}

#[derive(Default)]
struct Report {
    diagnostics: Vec<Diagnostic>,
}

impl TinySkiaRenderer {
    /// Creates a renderer with the given options.
    pub fn new(options: RenderOptions) -> Self {
        Self::new_with_budget(options, None)
    }

    /// Creates a renderer whose decoded-image cache shares `budget` with other
    /// backends.
    pub fn with_shared_budget(options: RenderOptions, budget: CacheBudget) -> Self {
        Self::new_with_budget(options, Some(budget))
    }

    fn new_with_budget(options: RenderOptions, budget: Option<CacheBudget>) -> Self {
        let max_image_cache_bytes = options.max_image_cache_bytes;
        Self {
            options,
            report: Report::default(),
            glyphs: HashMap::new(),
            faces: HashMap::new(),
            images: SharedByteCache::new(max_image_cache_bytes, budget),
            prepared: None,
            device_plans: crate::prepared::DevicePlanCache::default(),
        }
    }

    /// Creates a renderer with default options.
    pub fn with_defaults() -> Self {
        Self::new(RenderOptions::default())
    }

    /// Takes the diagnostics collected by the last render.
    pub fn take_report(&mut self) -> ofdbox_folio_ir::Report {
        let diagnostics = std::mem::take(&mut self.report.diagnostics);
        ofdbox_folio_ir::Report { diagnostics }
    }

    /// Current cache occupancy.
    pub fn cache_stats(&self) -> RenderCacheStats {
        let (images, image_bytes) = SharedByteCache::stats(&self.images);
        RenderCacheStats {
            fonts: 0,
            glyphs: self.glyphs.len(),
            images,
            image_bytes,
            prepared_scene: self.prepared.is_some(),
        }
    }

    /// Drops cached glyph outlines and decoded images.
    pub fn clear_caches(&mut self) {
        self.prepared = None;
        self.device_plans.clear();
        self.glyphs.clear();
        self.faces.clear();
        SharedByteCache::clear(&self.images);
    }

    /// Renders one Fixed IR page into a raster target.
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

    /// Renders a scene into a raster target.
    pub fn render_scene(
        &mut self,
        scene: &Scene,
        target: &mut RasterTarget,
    ) -> Result<(), RenderError> {
        let scale = target.dpi() / 25.4;
        self.render_scene_with(scene, target, Matrix::scale(scale, scale))
    }

    /// Renders a union rectangle of a scene once, for later cropping.
    pub fn render_union(
        &mut self,
        scene: &Scene,
        dpi: f64,
        rect: PixelRect,
    ) -> Result<RasterTarget, RenderError> {
        if !(dpi.is_finite() && dpi > 0.0) || rect.is_empty() {
            return Err(RenderError::InvalidRegion);
        }
        let mut target = RasterTarget::from_pixels(rect.width, rect.height, dpi)?;
        self.render_scene_region(
            scene,
            &mut target,
            RenderRegion::new((f64::from(rect.x), f64::from(rect.y)), dpi),
        )?;
        Ok(target)
    }

    /// Renders the given region of a scene into the target.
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
        let scale = target.dpi() / 25.4;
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

    fn render_prepared_with(
        &mut self,
        prepared: &PreparedScene,
        target: &mut RasterTarget,
        device: Matrix,
        device_plan: Option<&crate::prepared::DevicePlan>,
    ) -> Result<(), RenderError> {
        let width = u32::from(target.width());
        let height = u32::from(target.height());
        let mut frames = vec![Some(
            Pixmap::new(width, height).ok_or(RenderError::InvalidPage)?,
        )];
        fill_background(
            frames
                .last_mut()
                .and_then(|frame| frame.as_mut())
                .expect("base frame"),
            self.options.background.clone(),
        );
        let mut layers: Vec<TinyLayerState> = Vec::new();
        self.draw_commands_into_frames(
            &prepared.commands,
            device,
            &mut frames,
            &mut layers,
            width,
            height,
            device_plan,
        )?;
        let data = frames[0].as_ref().expect("base frame").data();
        let out = target.data_mut();
        for (target_pixel, source) in out
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(data.as_chunks::<4>().0)
        {
            let alpha = source[3];
            if alpha == 0 {
                target_pixel.copy_from_slice(&[0, 0, 0, 0]);
            } else if alpha == 255 {
                target_pixel.copy_from_slice(source);
            } else {
                let unpremultiply = |value: u8| {
                    u8::try_from((u32::from(value) * 255 + u32::from(alpha) / 2) / u32::from(alpha))
                        .unwrap_or(255)
                };
                target_pixel.copy_from_slice(&[
                    unpremultiply(source[0]),
                    unpremultiply(source[1]),
                    unpremultiply(source[2]),
                    alpha,
                ]);
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_commands_into_frames(
        &mut self,
        commands: &[PreparedCommand],
        device: Matrix,
        frames: &mut Vec<Option<Pixmap>>,
        layers: &mut Vec<TinyLayerState>,
        width: u32,
        height: u32,
        device_plan: Option<&crate::prepared::DevicePlan>,
    ) -> Result<(), RenderError> {
        for (index, command) in commands.iter().enumerate() {
            if device_plan.is_some_and(|plan| !plan.is_visible(index)) {
                continue;
            }
            if let Some(bounds) = command.bounds()
                && !crate::prepared::bounds_visible(bounds, device, width, height)
            {
                continue;
            }
            match command {
                PreparedCommand::PushLayer {
                    clip,
                    opacity,
                    blend,
                    isolated,
                    mask,
                } => {
                    let soft_mask = match mask {
                        Some(mask) => Some(self.render_mask(mask, device, width, height)?),
                        None => None,
                    };
                    let needs_layer = clip.is_some()
                        || soft_mask.is_some()
                        || *opacity < 1.0
                        || *blend != BlendMode::Normal
                        || *isolated;
                    let backdrop = if needs_layer && !*isolated {
                        frames
                            .iter()
                            .rev()
                            .find_map(|frame| frame.as_ref())
                            .map(|frame| frame.data().to_vec())
                    } else {
                        None
                    };
                    let mut frame = if needs_layer {
                        Some(Pixmap::new(width, height).ok_or(RenderError::InvalidPage)?)
                    } else {
                        None
                    };
                    if let (Some(layer), Some(backdrop)) = (frame.as_mut(), backdrop) {
                        layer.data_mut().copy_from_slice(&backdrop);
                    }
                    frames.push(frame);
                    layers.push((clip.clone(), soft_mask, *opacity, needs_layer, *blend));
                }
                PreparedCommand::ShadowGroup {
                    shadow, children, ..
                } => {
                    self.draw_shadow_group(
                        frames, layers, shadow, children, device, width, height,
                    )?;
                }
                PreparedCommand::PopLayer => {
                    let Some(layer) = frames.pop() else {
                        continue;
                    };
                    let Some((clip, soft_mask, opacity, needs_layer, blend)) = layers.pop() else {
                        continue;
                    };
                    if !needs_layer {
                        continue;
                    }
                    let Some(layer) = layer else {
                        continue;
                    };
                    let Some(parent) = frames.last_mut().and_then(|frame| frame.as_mut()) else {
                        continue;
                    };
                    let clip_mask = clip.as_ref().map(|clip| {
                        let mut mask = Mask::new(width, height)
                            .expect("mask dimensions are checked by the target");
                        if let Some(path) = to_skia_path(&clip.path) {
                            mask.fill_path(
                                &path,
                                match clip.rule {
                                    FillRule::NonZero => SkFillRule::Winding,
                                    FillRule::EvenOdd => SkFillRule::EvenOdd,
                                },
                                true,
                                to_skia_transform(clip.transform.then(device)),
                            );
                        }
                        mask
                    });
                    let combined_mask = match (clip_mask, soft_mask) {
                        (Some(mut clip), Some(soft)) => {
                            for (coverage, soft_coverage) in
                                clip.data_mut().iter_mut().zip(soft.data())
                            {
                                *coverage = ((u16::from(*coverage) * u16::from(*soft_coverage)
                                    + 127)
                                    / 255) as u8;
                            }
                            Some(clip)
                        }
                        (Some(clip), None) => Some(clip),
                        (None, Some(soft)) => Some(soft),
                        (None, None) => None,
                    };
                    parent.draw_pixmap(
                        0,
                        0,
                        layer.as_ref(),
                        &PixmapPaint {
                            opacity,
                            blend_mode: skia_blend(blend),
                            ..PixmapPaint::default()
                        },
                        Transform::identity(),
                        combined_mask.as_ref(),
                    );
                }
                PreparedCommand::DrawTiling { tiling } => {
                    for tile_device in
                        tiling.tile_device_transforms_checked(device, width, height)?
                    {
                        self.draw_commands_into_frames(
                            &tiling.commands,
                            tile_device,
                            frames,
                            layers,
                            width,
                            height,
                            None,
                        )?;
                    }
                }
                PreparedCommand::DrawKnockoutGroup {
                    clip,
                    opacity,
                    blend,
                    isolated,
                    mask,
                    children,
                } => {
                    let Some(parent) = frames.last_mut().and_then(|frame| frame.as_mut()) else {
                        continue;
                    };
                    self.draw_knockout_group(
                        parent,
                        clip.as_ref(),
                        *opacity,
                        *blend,
                        *isolated,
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
                    let frame = frames
                        .last_mut()
                        .and_then(|frame| frame.as_mut())
                        .expect("current frame");
                    if let Some(shadow) = shadow {
                        let element = PathElement {
                            path: Arc::clone(path),
                            transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                .then((*transform).then(device)),
                            fill: Some(Paint::Color(shadow.color.clone())),
                            stroke: None,
                            rule: *rule,
                        };
                        self.draw_blurred_shadow(frame, shadow, device, None, |renderer, layer| {
                            renderer.draw_path(layer, &element, Matrix::IDENTITY, None);
                        });
                    }
                    let element = PathElement {
                        path: Arc::clone(path),
                        transform: (*transform).then(device),
                        fill: Some(paint.clone()),
                        stroke: None,
                        rule: *rule,
                    };
                    self.draw_path(frame, &element, Matrix::IDENTITY, None);
                }
                PreparedCommand::StrokePath {
                    path,
                    transform,
                    stroke,
                    shadow,
                    ..
                } => {
                    let frame = frames
                        .last_mut()
                        .and_then(|frame| frame.as_mut())
                        .expect("current frame");
                    if let Some(shadow) = shadow {
                        let element = PathElement {
                            path: Arc::clone(path),
                            transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                .then((*transform).then(device)),
                            fill: None,
                            stroke: Some(StrokePaint {
                                paint: Paint::Color(shadow.color.clone()),
                                style: stroke.style.clone(),
                            }),
                            rule: FillRule::NonZero,
                        };
                        self.draw_blurred_shadow(frame, shadow, device, None, |renderer, layer| {
                            renderer.draw_path(layer, &element, Matrix::IDENTITY, None);
                        });
                    }
                    let element = PathElement {
                        path: Arc::clone(path),
                        transform: (*transform).then(device),
                        fill: None,
                        stroke: Some(stroke.clone()),
                        rule: FillRule::NonZero,
                    };
                    self.draw_path(frame, &element, Matrix::IDENTITY, None);
                }
                PreparedCommand::DrawImage {
                    image,
                    rect,
                    transform,
                    alpha,
                    shadow,
                    ..
                } => {
                    let element = ImageElement {
                        image: Arc::clone(image),
                        rect: *rect,
                        transform: (*transform).then(device),
                        alpha: *alpha,
                    };
                    let shadow_sigma = shadow
                        .as_ref()
                        .map_or(0.0, |shadow| shadow_blur_sigma(shadow, device));
                    self.draw_image(
                        frames
                            .last_mut()
                            .and_then(|frame| frame.as_mut())
                            .expect("current frame"),
                        &element,
                        Matrix::IDENTITY,
                        None,
                        shadow.as_ref(),
                        shadow_sigma,
                    );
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
                    let frame = frames
                        .last_mut()
                        .and_then(|frame| frame.as_mut())
                        .expect("current frame");
                    if let Some(shadow) = shadow {
                        let element = TextElement {
                            font: Arc::clone(font),
                            font_size: *font_size,
                            transform: Matrix::translate(shadow.offset.0, shadow.offset.1)
                                .then((*transform).then(device)),
                            run: Arc::clone(run),
                            fill: Some(Paint::Color(shadow.color.clone())),
                            stroke: None,
                        };
                        self.draw_blurred_shadow(frame, shadow, device, None, |renderer, layer| {
                            renderer.draw_text(layer, &element, Matrix::IDENTITY, None);
                        });
                    }
                    let element = TextElement {
                        font: Arc::clone(font),
                        font_size: *font_size,
                        transform: (*transform).then(device),
                        run: Arc::clone(run),
                        fill: fill.clone(),
                        stroke: stroke.clone(),
                    };
                    self.draw_text(frame, &element, Matrix::IDENTITY, None);
                }
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_shadow_group(
        &mut self,
        frames: &mut Vec<Option<Pixmap>>,
        layers: &mut Vec<TinyLayerState>,
        shadow: &ShadowPaint,
        children: &[RenderCommand],
        device: Matrix,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        if shadow.color.a > 0 {
            let shadow_device = Matrix::translate(shadow.offset.0, shadow.offset.1).then(device);
            let content = self.render_commands_target(children, shadow_device, width, height)?;
            let mut silhouette = shadow_target_pixmap(&content, shadow.color.clone())
                .ok_or(RenderError::InvalidPage)?;
            blur_shadow_pixmap(&mut silhouette, shadow_blur_sigma(shadow, device));
            if let Some(frame) = frames.last_mut().and_then(|frame| frame.as_mut()) {
                frame.draw_pixmap(
                    0,
                    0,
                    silhouette.as_ref(),
                    &PixmapPaint::default(),
                    Transform::identity(),
                    None,
                );
            }
        }
        self.draw_commands_into_frames(children, device, frames, layers, width, height, None)
    }

    fn render_commands_target(
        &mut self,
        commands: &[RenderCommand],
        device: Matrix,
        width: u32,
        height: u32,
    ) -> Result<RasterTarget, RenderError> {
        let prepared = PreparedScene::from_commands(commands.to_vec());
        let mut target = RasterTarget::from_pixels(width, height, 25.4)?;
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
        parent: &mut Pixmap,
        clip: Option<&PreparedClip>,
        opacity: f32,
        blend: BlendMode,
        isolated: bool,
        mask: Option<&RenderMask>,
        children: &[Vec<RenderCommand>],
        device: Matrix,
        width: u32,
        height: u32,
    ) -> Result<(), RenderError> {
        let mut accumulated = vec![0.0_f32; width as usize * height as usize * 4];
        if !isolated {
            for (destination, source) in accumulated
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(parent.data().as_chunks::<4>().0)
            {
                for channel in 0..4 {
                    destination[channel] = f32::from(source[channel]);
                }
            }
        }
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
        let mut pixmap = Pixmap::new(width, height).ok_or(RenderError::InvalidPage)?;
        for (pixel, source) in pixmap
            .data_mut()
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(accumulated.as_chunks::<4>().0)
        {
            for channel in 0..4 {
                pixel[channel] = source[channel].round().clamp(0.0, 255.0) as u8;
            }
        }
        let clip_mask = clip.map(|clip| {
            let mut mask =
                Mask::new(width, height).expect("mask dimensions are checked by the target");
            if let Some(path) = to_skia_path(&clip.path) {
                mask.fill_path(
                    &path,
                    match clip.rule {
                        FillRule::NonZero => SkFillRule::Winding,
                        FillRule::EvenOdd => SkFillRule::EvenOdd,
                    },
                    true,
                    to_skia_transform(clip.transform.then(device)),
                );
            }
            mask
        });
        let soft_mask = match mask {
            Some(mask) => Some(self.render_mask(mask, device, width, height)?),
            None => None,
        };
        let combined_mask = match (clip_mask, soft_mask) {
            (Some(mut clip), Some(soft)) => {
                for (coverage, soft_coverage) in clip.data_mut().iter_mut().zip(soft.data()) {
                    *coverage =
                        ((u16::from(*coverage) * u16::from(*soft_coverage) + 127) / 255) as u8;
                }
                Some(clip)
            }
            (Some(clip), None) => Some(clip),
            (None, Some(soft)) => Some(soft),
            (None, None) => None,
        };
        parent.draw_pixmap(
            0,
            0,
            pixmap.as_ref(),
            &PixmapPaint {
                opacity,
                blend_mode: skia_blend(blend),
                ..PixmapPaint::default()
            },
            Transform::identity(),
            combined_mask.as_ref(),
        );
        Ok(())
    }

    fn render_mask(
        &mut self,
        mask: &RenderMask,
        device: Matrix,
        width: u32,
        height: u32,
    ) -> Result<Mask, RenderError> {
        let prepared = PreparedScene::from_commands(mask.commands.clone());
        let mut target = RasterTarget::from_pixels(width, height, 25.4)?;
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
        Mask::from_vec(
            data,
            IntSize::from_wh(width, height).ok_or(RenderError::InvalidPage)?,
        )
        .ok_or(RenderError::InvalidPage)
    }

    fn draw_path(
        &mut self,
        pixmap: &mut Pixmap,
        element: &PathElement,
        parent: Matrix,
        mask: Option<&Mask>,
    ) {
        let Some(path) = to_skia_path(&element.path) else {
            return;
        };
        let transform = element.transform.then(parent);
        let device = to_skia_transform(transform);
        if let Some(fill) = &element.fill {
            let mut paint = self.skia_paint(fill);
            paint.anti_alias = true;
            pixmap.fill_path(
                &path,
                &paint,
                match element.rule {
                    FillRule::NonZero => SkFillRule::Winding,
                    FillRule::EvenOdd => SkFillRule::EvenOdd,
                },
                device,
                mask,
            );
        }
        if let Some(stroke) = &element.stroke {
            let mut paint = self.skia_paint(&stroke.paint);
            paint.anti_alias = true;
            let width = stroke.style.width as f32;
            if width > 0.0 {
                let stroke = to_skia_stroke(&stroke.style, width);
                pixmap.stroke_path(&path, &paint, &stroke, device, mask);
            }
        }
    }

    fn draw_text(
        &mut self,
        pixmap: &mut Pixmap,
        element: &TextElement,
        parent: Matrix,
        mask: Option<&Mask>,
    ) {
        if element.fill.is_none() && element.stroke.is_none() {
            return;
        }
        let Some(face) = self.face(&element.font) else {
            return;
        };
        let face = face.as_face_ref();
        let units = f64::from(face.units_per_em());
        if units == 0.0 {
            return;
        }
        let glyph_scale = element.font_size / units;
        let text_transform = element.transform.then(parent);
        #[cfg(debug_assertions)]
        if element.run.text == "F" {
            eprintln!(
                "BODY F size={} transform={:?} glyphs={:?}",
                element.font_size, text_transform, element.run.glyphs
            );
        }
        let mut draws = Vec::new();
        for glyph in &element.run.glyphs {
            let Ok(glyph_id) = u16::try_from(glyph.id) else {
                continue;
            };
            let Some(glyph_path) = self.glyph_path(&element.font, face, glyph_id) else {
                continue;
            };
            let transform = Matrix::scale(glyph_scale, -glyph_scale)
                .then(Matrix::translate(glyph.x, glyph.y))
                .then(text_transform);
            draws.push((glyph_path, transform));
        }
        let fill_paint = element.fill.as_ref().map(|fill| {
            let mut paint = self.skia_paint(fill);
            paint.anti_alias = true;
            paint
        });
        let stroke_paint = element.stroke.as_ref().map(|stroke| {
            let mut paint = self.skia_paint(&stroke.paint);
            paint.anti_alias = true;
            paint
        });
        // Glyph paths are in font units while stroke styles are in document
        // units, so scale the style into glyph space before stroking.
        let glyph_stroke = element.stroke.as_ref().and_then(|stroke| {
            if !(glyph_scale.is_finite() && glyph_scale > 0.0) {
                return None;
            }
            let mut style = stroke.style.clone();
            style.width /= glyph_scale;
            style.dash = style
                .dash
                .into_iter()
                .map(|value| value / glyph_scale)
                .collect();
            style.dash_offset /= glyph_scale;
            (style.width.is_finite() && style.width > 0.0)
                .then(|| to_skia_stroke(&style, style.width as f32))
        });
        for (glyph_path, transform) in draws {
            let device = to_skia_transform(transform);
            if let Some(paint) = &fill_paint {
                pixmap.fill_path(&glyph_path, paint, SkFillRule::Winding, device, mask);
            }
            if let (Some(paint), Some(stroke)) = (&stroke_paint, &glyph_stroke) {
                pixmap.stroke_path(&glyph_path, paint, stroke, device, mask);
            }
        }
    }

    fn draw_blurred_shadow<F>(
        &mut self,
        frame: &mut Pixmap,
        shadow: &ShadowPaint,
        device: Matrix,
        mask: Option<&Mask>,
        draw: F,
    ) where
        F: FnOnce(&mut Self, &mut Pixmap),
    {
        let Some(mut layer) = Pixmap::new(frame.width(), frame.height()) else {
            return;
        };
        draw(self, &mut layer);
        blur_shadow_pixmap(&mut layer, shadow_blur_sigma(shadow, device));
        frame.draw_pixmap(
            0,
            0,
            layer.as_ref(),
            &PixmapPaint::default(),
            Transform::identity(),
            mask,
        );
    }

    fn draw_image(
        &mut self,
        pixmap: &mut Pixmap,
        element: &ImageElement,
        parent: Matrix,
        mask: Option<&Mask>,
        shadow: Option<&ShadowPaint>,
        shadow_sigma: f64,
    ) {
        let tier = Self::image_tier(element, element.transform.then(parent));
        let Some(image) = self.image(&element.image, tier) else {
            return;
        };
        let width = if element.rect.width.is_finite() && element.rect.width > 0.0 {
            element.rect.width
        } else {
            f64::from(image.width())
        };
        let height = if element.rect.height.is_finite() && element.rect.height > 0.0 {
            element.rect.height
        } else {
            f64::from(image.height())
        };
        let transform = Matrix::scale(
            width / f64::from(image.width()),
            height / f64::from(image.height()),
        )
        .then(Matrix::translate(element.rect.x, element.rect.y))
        .then(element.transform)
        .then(parent);
        if let Some(shadow) = shadow {
            let Some(mut layer) = Pixmap::new(pixmap.width(), pixmap.height()) else {
                return;
            };
            let silhouette = shadow_silhouette(image.as_ref(), shadow.color.clone());
            let shadow_transform =
                Matrix::translate(shadow.offset.0, shadow.offset.1).then(transform);
            layer.draw_pixmap(
                0,
                0,
                silhouette.as_ref(),
                &PixmapPaint {
                    opacity: element.alpha.clamp(0.0, 1.0),
                    ..PixmapPaint::default()
                },
                to_skia_transform(shadow_transform),
                None,
            );
            blur_shadow_pixmap(&mut layer, shadow_sigma);
            pixmap.draw_pixmap(
                0,
                0,
                layer.as_ref(),
                &PixmapPaint::default(),
                Transform::identity(),
                mask,
            );
        }
        pixmap.draw_pixmap(
            0,
            0,
            image.as_ref().as_ref(),
            &PixmapPaint {
                opacity: element.alpha.clamp(0.0, 1.0),
                ..PixmapPaint::default()
            },
            to_skia_transform(transform),
            mask,
        );
    }

    fn face(&mut self, font: &Arc<FontAsset>) -> Option<Arc<owned_ttf_parser::OwnedFace>> {
        let key = (Arc::as_ptr(font) as usize, font.face_index());
        if let Some(face) = self.faces.get(&key) {
            return Some(Arc::clone(face));
        }
        let face = Arc::new(
            owned_ttf_parser::OwnedFace::from_vec(font.data().to_vec(), font.face_index()).ok()?,
        );
        self.faces.insert(key, Arc::clone(&face));
        Some(face)
    }

    fn glyph_path(
        &mut self,
        font: &Arc<FontAsset>,
        face: &ttf_parser::Face<'_>,
        glyph_id: u16,
    ) -> Option<Arc<tiny_skia::Path>> {
        let key = (Arc::as_ptr(font) as usize, glyph_id);
        if let Some(path) = self.glyphs.get(&key) {
            return Some(Arc::clone(path));
        }
        let mut builder = GlyphBuilder::default();
        face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut builder)?;
        let path = Arc::new(builder.builder.finish()?);
        self.glyphs.insert(key, Arc::clone(&path));
        Some(path)
    }

    fn image(&mut self, asset: &Arc<ImageAsset>, max_dim: u32) -> Option<Arc<Pixmap>> {
        let key = (asset.id().get(), max_dim);
        if let Some(image) = SharedByteCache::get(&self.images, &key) {
            return Some(image);
        }
        let mut decoded = decode_image_tier(
            asset.format,
            &asset.encoded,
            self.options.max_image_pixels,
            max_dim,
        )
        .map_err(|error| {
            self.report.diagnostics.push(Diagnostic::warning(
                DiagnosticCode::Image,
                error.to_string(),
            ));
        })
        .ok()?;
        if !asset.effects.is_empty() {
            apply_image_effects(&mut decoded.rgba, &asset.effects);
        }
        if let Some(mask) = &asset.mask
            && let Ok(mask) =
                decode_image(mask.format, &mask.encoded, self.options.max_image_pixels)
        {
            let _ = decoded.apply_mask(&mask);
        }
        let size = IntSize::from_wh(decoded.width, decoded.height)?;
        let mut data = decoded.rgba;
        for pixel in data.as_chunks_mut::<4>().0 {
            let alpha = u32::from(pixel[3]);
            for channel in &mut pixel[..3] {
                *channel = u8::try_from((u32::from(*channel) * alpha + 127) / 255).unwrap_or(255);
            }
        }
        let pixmap = Pixmap::from_vec(data, size)?;
        let bytes = pixmap.data().len() as u64;
        let image = Arc::new(pixmap);
        SharedByteCache::insert(&self.images, key, Arc::clone(&image), bytes);
        Some(image)
    }

    fn image_tier(element: &ImageElement, transform: Matrix) -> u32 {
        if !(element.rect.width.is_finite()
            && element.rect.height.is_finite()
            && element.rect.width > 0.0
            && element.rect.height > 0.0)
        {
            return 0;
        }
        let scale = (transform.a * transform.d - transform.b * transform.c)
            .abs()
            .sqrt();
        if !(scale.is_finite() && scale > 0.0) {
            return 0;
        }
        let pixels = element.rect.width.max(element.rect.height) * scale;
        if !(pixels.is_finite() && pixels >= 1.0) {
            return 0;
        }
        let mut tier = 64_u32;
        while f64::from(tier) < pixels && tier < 4096 {
            tier *= 2;
        }
        tier
    }

    fn skia_paint(&self, paint: &Paint) -> SkPaint<'_> {
        let shader = match paint {
            Paint::Color(color) => Shader::SolidColor(to_skia_color(color.clone())),
            Paint::LinearGradient(gradient) => {
                let stops = to_skia_stops(&gradient.stops);
                LinearGradient::new(
                    SkPoint::from_xy(gradient.start.x as f32, gradient.start.y as f32),
                    SkPoint::from_xy(gradient.end.x as f32, gradient.end.y as f32),
                    stops,
                    to_spread(gradient.extend),
                    Transform::identity(),
                )
                .unwrap_or(Shader::SolidColor(Color::BLACK))
            }
            Paint::RadialGradient(gradient) => {
                let stops = to_skia_stops(&gradient.stops);
                RadialGradient::new(
                    SkPoint::from_xy(
                        gradient.start_center.x as f32,
                        gradient.start_center.y as f32,
                    ),
                    SkPoint::from_xy(gradient.end_center.x as f32, gradient.end_center.y as f32),
                    gradient.start_radius.max(0.0001) as f32,
                    stops,
                    to_spread(gradient.extend),
                    Transform::identity(),
                )
                .unwrap_or(Shader::SolidColor(Color::BLACK))
            }
            _ => Shader::SolidColor(Color::BLACK),
        };
        SkPaint {
            shader,
            anti_alias: true,
            ..SkPaint::default()
        }
    }
}

fn fill_background(pixmap: &mut Pixmap, color: Rgba) {
    let paint = SkPaint {
        shader: Shader::SolidColor(to_skia_color(color)),
        ..SkPaint::default()
    };
    if let Some(rect) =
        tiny_skia::Rect::from_xywh(0.0, 0.0, pixmap.width() as f32, pixmap.height() as f32)
    {
        pixmap.fill_rect(rect, &paint, Transform::identity(), None);
    }
}

fn to_skia_color(color: Rgba) -> Color {
    Color::from_rgba8(color.r, color.g, color.b, color.a)
}

fn to_skia_stops(stops: &[ofdbox_folio_ir::GradientStop]) -> Vec<tiny_skia::GradientStop> {
    stops
        .iter()
        .map(|stop| {
            tiny_skia::GradientStop::new(
                stop.offset.clamp(0.0, 1.0) as f32,
                to_skia_color(stop.color.clone()),
            )
        })
        .collect()
}

fn to_spread(extend: GradientExtend) -> SpreadMode {
    match extend {
        GradientExtend::Pad => SpreadMode::Pad,
        GradientExtend::Repeat => SpreadMode::Repeat,
        GradientExtend::Reflect => SpreadMode::Reflect,
    }
}

fn to_skia_transform(matrix: Matrix) -> Transform {
    Transform::from_row(
        matrix.a as f32,
        matrix.b as f32,
        matrix.c as f32,
        matrix.d as f32,
        matrix.e as f32,
        matrix.f as f32,
    )
}

fn skia_blend(mode: BlendMode) -> SkBlendMode {
    match mode {
        BlendMode::Normal => SkBlendMode::SourceOver,
        BlendMode::Multiply => SkBlendMode::Multiply,
        BlendMode::Screen => SkBlendMode::Screen,
        BlendMode::Overlay => SkBlendMode::Overlay,
        BlendMode::Darken => SkBlendMode::Darken,
        BlendMode::Lighten => SkBlendMode::Lighten,
        BlendMode::ColorDodge => SkBlendMode::ColorDodge,
        BlendMode::ColorBurn => SkBlendMode::ColorBurn,
        BlendMode::HardLight => SkBlendMode::HardLight,
        BlendMode::SoftLight => SkBlendMode::SoftLight,
        BlendMode::Difference => SkBlendMode::Difference,
        BlendMode::Exclusion => SkBlendMode::Exclusion,
        BlendMode::Hue => SkBlendMode::Hue,
        BlendMode::Saturation => SkBlendMode::Saturation,
        BlendMode::Color => SkBlendMode::Color,
        BlendMode::Luminosity => SkBlendMode::Luminosity,
        _ => SkBlendMode::SourceOver,
    }
}

fn to_skia_stroke(style: &StrokeStyle, width: f32) -> Stroke {
    let mut stroke = Stroke {
        width,
        line_cap: match style.cap {
            LineCap::Butt => tiny_skia::LineCap::Butt,
            LineCap::Round => tiny_skia::LineCap::Round,
            LineCap::Square => tiny_skia::LineCap::Square,
        },
        line_join: match style.join {
            LineJoin::Miter => tiny_skia::LineJoin::Miter,
            LineJoin::Round => tiny_skia::LineJoin::Round,
            LineJoin::Bevel => tiny_skia::LineJoin::Bevel,
        },
        miter_limit: style.miter_limit as f32,
        dash: None,
    };
    if !style.dash.is_empty() {
        stroke.dash = tiny_skia::StrokeDash::new(
            style.dash.iter().map(|value| *value as f32).collect(),
            style.dash_offset as f32,
        );
    }
    stroke
}

fn to_skia_path(path: &Path) -> Option<tiny_skia::Path> {
    let mut builder = PathBuilder::new();
    let mut current = Point::default();
    let mut start = Point::default();
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(point) => {
                builder.move_to(point.x as f32, point.y as f32);
                current = *point;
                start = *point;
            }
            PathSegment::LineTo(point) => {
                builder.line_to(point.x as f32, point.y as f32);
                current = *point;
            }
            PathSegment::QuadTo(control, to) => {
                builder.quad_to(control.x as f32, control.y as f32, to.x as f32, to.y as f32);
                current = *to;
            }
            PathSegment::CubicTo(control1, control2, to) => {
                builder.cubic_to(
                    control1.x as f32,
                    control1.y as f32,
                    control2.x as f32,
                    control2.y as f32,
                    to.x as f32,
                    to.y as f32,
                );
                current = *to;
            }
            PathSegment::ArcTo { to, .. } => {
                builder.line_to(to.x as f32, to.y as f32);
                current = *to;
            }
            PathSegment::Close => {
                builder.close();
                current = start;
            }
            _ => {}
        }
    }
    let _ = current;
    builder.finish()
}

#[derive(Default)]
struct GlyphBuilder {
    builder: PathBuilder,
}

impl ttf_parser::OutlineBuilder for GlyphBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.builder.move_to(x, y);
    }
    fn line_to(&mut self, x: f32, y: f32) {
        self.builder.line_to(x, y);
    }
    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.builder.quad_to(x1, y1, x, y);
    }
    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.builder.cubic_to(x1, y1, x2, y2, x, y);
    }
    fn close(&mut self) {
        self.builder.close();
    }
}

/// Converts a shadow blur from page millimetres into device pixels.
fn shadow_blur_sigma(shadow: &ShadowPaint, device: Matrix) -> f64 {
    let scale = device.a.abs().max(device.d.abs());
    if shadow.blur.is_finite() && shadow.blur > 0.0 && scale.is_finite() && scale > 0.0 {
        shadow.blur * scale
    } else {
        0.0
    }
}

/// Separable Gaussian blur matching the GPU shadow blur parameters.
///
/// The kernel radius is `3 * sigma`, sampled in at most 129 taps with the same
/// step rule as the compositor; samples outside the target contribute zero
/// coverage.
fn blur_shadow_pixmap(pixmap: &mut Pixmap, sigma: f64) {
    if !(sigma.is_finite() && sigma > 0.0) {
        return;
    }
    let sigma = sigma.max(0.0001);
    let width = pixmap.width() as usize;
    let height = pixmap.height() as usize;
    if width == 0 || height == 0 {
        return;
    }
    let radius = ((sigma * 3.0).ceil() as i64).clamp(1, 1_048_576);
    let step = ((radius + 63) / 64).max(1);
    let mut source = vec![[0.0_f32; 4]; width * height];
    for (pixel, source_pixel) in pixmap
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .zip(source.iter_mut())
    {
        *source_pixel = [
            f32::from(pixel[0]),
            f32::from(pixel[1]),
            f32::from(pixel[2]),
            f32::from(pixel[3]),
        ];
    }
    let mut horizontal = vec![[0.0_f32; 4]; width * height];
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0.0_f64; 4];
            let mut total = 0.0_f64;
            let mut offset = -radius;
            while offset <= radius {
                let sample = offset as f64;
                let weight = (-0.5 * sample * sample / (sigma * sigma)).exp();
                total += weight;
                let sample_x = x as i64 + offset;
                if sample_x >= 0 && (sample_x as usize) < width {
                    let source_pixel = source[y * width + sample_x as usize];
                    for channel in 0..4 {
                        sum[channel] += f64::from(source_pixel[channel]) * weight;
                    }
                }
                offset += step;
            }
            let inverse = 1.0 / total.max(0.000001);
            let target = &mut horizontal[y * width + x];
            for channel in 0..4 {
                target[channel] = (sum[channel] * inverse) as f32;
            }
        }
    }
    let mut output = source;
    for y in 0..height {
        for x in 0..width {
            let mut sum = [0.0_f64; 4];
            let mut total = 0.0_f64;
            let mut offset = -radius;
            while offset <= radius {
                let sample = offset as f64;
                let weight = (-0.5 * sample * sample / (sigma * sigma)).exp();
                total += weight;
                let sample_y = y as i64 + offset;
                if sample_y >= 0 && (sample_y as usize) < height {
                    let source_pixel = horizontal[sample_y as usize * width + x];
                    for channel in 0..4 {
                        sum[channel] += f64::from(source_pixel[channel]) * weight;
                    }
                }
                offset += step;
            }
            let inverse = 1.0 / total.max(0.000001);
            for channel in 0..4 {
                output[y * width + x][channel] = (sum[channel] * inverse) as f32;
            }
        }
    }
    for (pixel, source_pixel) in pixmap
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(output)
    {
        for channel in 0..4 {
            pixel[channel] = source_pixel[channel].round().clamp(0.0, 255.0) as u8;
        }
    }
}

/// The premultiplied shadow silhouette of an offscreen group render.
fn shadow_target_pixmap(target: &RasterTarget, color: Rgba) -> Option<Pixmap> {
    let mut silhouette = Pixmap::new(u32::from(target.width()), u32::from(target.height()))?;
    for (pixel, source) in silhouette
        .data_mut()
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip(target.data().as_chunks::<4>().0)
    {
        let alpha = (u32::from(source[3]) * u32::from(color.a) + 127) / 255;
        let channel = |value: u8| -> u8 {
            u8::try_from((u32::from(value) * alpha + 127) / 255).unwrap_or(255)
        };
        pixel[0] = channel(color.r);
        pixel[1] = channel(color.g);
        pixel[2] = channel(color.b);
        pixel[3] = alpha as u8;
    }
    Some(silhouette)
}

/// The premultiplied silhouette of an image in the shadow colour.
fn shadow_silhouette(image: &Pixmap, color: Rgba) -> Pixmap {
    let mut silhouette = Pixmap::new(image.width(), image.height()).expect("shadow pixmap");
    silhouette.data_mut().copy_from_slice(image.data());
    for pixel in silhouette.data_mut().as_chunks_mut::<4>().0 {
        let alpha = u32::from(pixel[3]);
        let combined = (alpha * u32::from(color.a) + 127) / 255;
        let channel = |value: u8| -> u8 {
            u8::try_from((u32::from(value) * combined + 127) / 255).unwrap_or(255)
        };
        pixel[0] = channel(color.r);
        pixel[1] = channel(color.g);
        pixel[2] = channel(color.b);
        pixel[3] = combined as u8;
    }
    silhouette
}

#[cfg(test)]
mod tests {
    use super::*;
    use ofdbox_folio_ir::{Element, Group, Rect, SoftMask, TilingElement};
    use ofdbox_folio_ir::{PathElement, Size};

    fn rect_element(x: f64, y: f64, width: f64, height: f64) -> Element {
        let mut path = Path::new();
        path.move_to(Point::new(x, y));
        path.line_to(Point::new(x + width, y));
        path.line_to(Point::new(x + width, y + height));
        path.line_to(Point::new(x, y + height));
        path.close();
        Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
            stroke: None,
            rule: FillRule::NonZero,
        })
    }

    fn scene(children: Vec<Element>) -> Scene {
        Scene {
            size: Size::new(20.0, 20.0),
            root: Group {
                children,
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    #[test]
    fn renders_solid_rectangle() {
        let scene = scene(vec![rect_element(5.0, 5.0, 10.0, 10.0)]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * usize::from(target.width()) + x) * 4;
        assert!(target.data()[index] > 200);
        assert!(target.data()[index + 1] < 40);
    }

    #[test]
    fn overlapping_group_children_render_one_shadow() {
        let shadowed = Element::Group(Group {
            shadow: Some(ofdbox_folio_ir::Shadow {
                color: Rgba::new(0, 0, 0, 128),
                offset: (8.0, 8.0),
                blur: 0.0,
            }),
            children: vec![
                rect_element(5.0, 5.0, 10.0, 10.0),
                rect_element(10.0, 10.0, 10.0, 10.0),
            ],
            ..Group::default()
        });
        let mut scene = scene(vec![shadowed]);
        scene.size = Size::new(40.0, 40.0);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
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
    fn blurred_group_shadow_extends_beyond_three_by_three_spread() {
        let shadowed = Element::Group(Group {
            shadow: Some(ofdbox_folio_ir::Shadow {
                color: Rgba::new(0, 0, 0, 255),
                offset: (0.0, 0.0),
                blur: 1.0,
            }),
            children: vec![rect_element(5.0, 5.0, 10.0, 10.0)],
            ..Group::default()
        });
        let scene = scene(vec![shadowed]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let x = ((16.0_f64 / 25.4 * 96.0) as usize).min(width - 1);
        let y = ((10.0_f64 / 25.4 * 96.0) as usize).min(usize::from(target.height()) - 1);
        let index = (y * width + x) * 4;
        let shadowed_pixel = target.data()[index];
        assert!(
            shadowed_pixel < 250,
            "real blur should reach one blur radius outside the edge, got {shadowed_pixel}"
        );
    }

    #[test]
    fn renders_outer_shadow_under_a_path() {
        let shadowed = Element::Group(Group {
            shadow: Some(ofdbox_folio_ir::Shadow {
                color: Rgba::new(0, 0, 0, 255),
                offset: (4.0, 4.0),
                blur: 0.0,
            }),
            children: vec![rect_element(5.0, 5.0, 10.0, 10.0)],
            ..Group::default()
        });
        let scene = scene(vec![shadowed]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = (x_mm / 25.4 * 96.0) as usize;
            let y = (y_mm / 25.4 * 96.0) as usize;
            let index = (y * width + x) * 4;
            [
                target.data()[index],
                target.data()[index + 1],
                target.data()[index + 2],
                target.data()[index + 3],
            ]
        };
        assert_eq!(pixel(17.0, 17.0), [0, 0, 0, 255]);
        assert_eq!(pixel(2.0, 2.0), [255, 255, 255, 255]);
    }

    #[test]
    fn applies_group_soft_mask() {
        let mask = Group {
            children: vec![rect_element(0.0, 0.0, 10.0, 20.0)],
            ..Group::default()
        };
        let masked = Element::Group(Group {
            mask: Some(Arc::new(SoftMask {
                group: Arc::new(mask),
                mode: SoftMaskMode::Alpha,
                backdrop: None,
                transfer: None,
            })),
            children: vec![rect_element(0.0, 0.0, 20.0, 20.0)],
            ..Group::default()
        });
        let scene = scene(vec![masked]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = (x_mm / 25.4 * 96.0) as usize;
            let y = (y_mm / 25.4 * 96.0) as usize;
            let index = (y * width + x) * 4;
            &target.data()[index..index + 4]
        };
        let inside = pixel(5.0, 10.0);
        assert!(inside[0] > 200 && inside[1] < 40, "masked red: {inside:?}");
        let outside = pixel(15.0, 10.0);
        assert!(
            outside[0] > 200 && outside[1] > 200 && outside[2] > 200,
            "masked-out area should stay white: {outside:?}"
        );
    }

    #[test]
    fn applies_soft_mask_backdrop_and_transfer() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(10.0, 0.0));
        path.line_to(Point::new(10.0, 20.0));
        path.line_to(Point::new(0.0, 20.0));
        path.close();
        let black = Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 0))),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let mask = Group {
            isolated: true,
            children: vec![black],
            ..Group::default()
        };
        let masked = Element::Group(Group {
            mask: Some(Arc::new(SoftMask {
                group: Arc::new(mask),
                mode: SoftMaskMode::Luminosity,
                backdrop: Some(Rgba::WHITE),
                transfer: Some((0..=255).map(|value| 255 - value as u8).collect()),
            })),
            children: vec![rect_element(0.0, 0.0, 20.0, 20.0)],
            ..Group::default()
        });
        let scene = scene(vec![masked]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = (x_mm / 25.4 * 96.0) as usize;
            let y = (y_mm / 25.4 * 96.0) as usize;
            let index = (y * width + x) * 4;
            &target.data()[index..index + 4]
        };
        let inside = pixel(5.0, 10.0);
        assert!(
            inside[0] > 200 && inside[1] < 40,
            "inverted black mask content should keep red: {inside:?}"
        );
        let outside = pixel(15.0, 10.0);
        assert!(
            outside[0] > 200 && outside[1] > 200 && outside[2] > 200,
            "inverted white backdrop should hide the paint: {outside:?}"
        );
    }

    #[test]
    fn applies_knockout_group_semantics() {
        let mut blue = Path::new();
        blue.move_to(Point::new(0.0, 0.0));
        blue.line_to(Point::new(20.0, 0.0));
        blue.line_to(Point::new(20.0, 20.0));
        blue.line_to(Point::new(0.0, 20.0));
        blue.close();
        let blue = Element::Path(PathElement {
            path: Arc::new(blue),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 255))),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let top = Element::Group(Group {
            opacity: 0.5,
            children: vec![blue],
            ..Group::default()
        });
        let knockout = Element::Group(Group {
            isolated: true,
            knockout: true,
            children: vec![rect_element(0.0, 0.0, 20.0, 20.0), top],
            ..Group::default()
        });
        let scene = scene(vec![knockout]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * width + x) * 4;
        let pixel = &target.data()[index..index + 4];
        assert!(
            (90..=180).contains(&pixel[0]) && (90..=180).contains(&pixel[1]) && pixel[2] > 200,
            "knockout top element should replace prior red with half-blue over white: {pixel:?}"
        );
    }

    #[test]
    fn applies_non_isolated_group_backdrop_to_child_blends() {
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
        let blend = Element::Group(Group {
            blend: BlendMode::Multiply,
            children: vec![rect_element(5.0, 5.0, 10.0, 10.0)],
            ..Group::default()
        });
        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(0.0, 0.0));
        clip_path.line_to(Point::new(20.0, 0.0));
        clip_path.line_to(Point::new(20.0, 20.0));
        clip_path.line_to(Point::new(0.0, 20.0));
        clip_path.close();
        let group = Element::Group(Group {
            clip: Some(Arc::new(ofdbox_folio_ir::Clip {
                path: Arc::new(clip_path),
                rule: FillRule::NonZero,
            })),
            isolated: false,
            children: vec![blend],
            ..Group::default()
        });
        let scene = scene(vec![blue, group]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let width = usize::from(target.width());
        let pixel = |x_mm: f64, y_mm: f64| {
            let x = (x_mm / 25.4 * 96.0) as usize;
            let y = (y_mm / 25.4 * 96.0) as usize;
            let index = (y * width + x) * 4;
            [
                target.data()[index],
                target.data()[index + 1],
                target.data()[index + 2],
                target.data()[index + 3],
            ]
        };
        let multiplied = pixel(10.0, 10.0);
        assert!(
            multiplied[0] < 20 && multiplied[1] < 20 && multiplied[2] < 20,
            "multiply should blend red against the inherited blue backdrop: {multiplied:?}"
        );
        let outside = pixel(2.0, 2.0);
        assert!(
            outside[2] > 200 && outside[0] < 40,
            "backdrop outside the child should stay blue: {outside:?}"
        );
    }

    #[test]
    fn renders_tiling_groups() {
        let tiling = TilingElement {
            children: vec![rect_element(0.0, 0.0, 10.0, 10.0)],
            transform: Matrix::IDENTITY,
            bbox: Some(Rect::new(0.0, 0.0, 10.0, 10.0)),
            bbox_clip: None,
            cell_width: 10.0,
            cell_height: 10.0,
            tiling_type: 2,
            isolated: false,
            paint_bounds: Some(Rect::new(0.0, 0.0, 20.0, 20.0)),
            scene_size: Size::new(20.0, 20.0),
        };
        let scene = scene(vec![Element::Group(Group {
            tiling: Some(Arc::new(tiling)),
            ..Group::default()
        })]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let red = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
            .count();
        assert!(red > 100, "tiling cells should paint red: {red}");
    }

    #[test]
    fn applies_region_origin() {
        let scene = scene(vec![rect_element(5.0, 5.0, 10.0, 10.0)]);
        let mut target = RasterTarget::from_pixels(32, 32, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer
            .render_scene_region(&scene, &mut target, RenderRegion::new((10.0, 10.0), 96.0))
            .expect("render");
        let red = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 40)
            .count();
        assert!(red > 20, "expected red pixels in the tile, got {red}");
    }

    #[test]
    fn applies_group_clip() {
        let mut clip = Path::new();
        clip.move_to(Point::new(0.0, 0.0));
        clip.line_to(Point::new(5.0, 0.0));
        clip.line_to(Point::new(5.0, 20.0));
        clip.line_to(Point::new(0.0, 20.0));
        clip.close();
        let group = Group {
            clip: Some(Arc::new(ofdbox_folio_ir::Clip {
                path: Arc::new(clip),
                rule: FillRule::NonZero,
            })),
            children: vec![rect_element(0.0, 0.0, 20.0, 20.0)],
            ..Group::default()
        };
        let scene = scene(vec![Element::Group(group)]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let clip_x = (5.0_f64 / 25.4 * 96.0).ceil() as usize + 2;
        for y in 0..usize::from(target.height()) {
            for x in clip_x..usize::from(target.width()) {
                let index = (y * usize::from(target.width()) + x) * 4;
                assert!(
                    target.data()[index] > 200,
                    "pixel ({x}, {y}) escaped the clip"
                );
            }
        }
    }

    #[test]
    fn renders_text_outline() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let font = Arc::new(FontAsset::new(Arc::from(font_data.into_boxed_slice()), 0));
        let face = ttf_parser::Face::parse(font.data(), 0).expect("face");
        let glyph_id = face.glyph_index('A').expect("glyph").0;
        let run = Arc::new(ofdbox_folio_ir::GlyphRun::new(
            "A",
            vec![ofdbox_folio_ir::Glyph {
                id: u32::from(glyph_id),
                x: 0.0,
                y: 0.0,
                advance: 6.0,
            }],
            Vec::new(),
        ));
        let element = Element::Text(TextElement {
            font,
            font_size: 10.0,
            transform: Matrix::translate(5.0, 15.0),
            run,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 0))),
            stroke: None,
        });
        let scene = scene(vec![element]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let dark = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] < 128)
            .count();
        assert!(dark > 5, "expected glyph pixels, got {dark}");
    }
    #[test]
    fn renders_text_stroke_without_fill() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let font = Arc::new(FontAsset::new(Arc::from(font_data.into_boxed_slice()), 0));
        let face = ttf_parser::Face::parse(font.data(), 0).expect("face");
        let glyph_id = face.glyph_index('A').expect("glyph").0;
        let run = Arc::new(ofdbox_folio_ir::GlyphRun::new(
            "A",
            vec![ofdbox_folio_ir::Glyph {
                id: u32::from(glyph_id),
                x: 0.0,
                y: 0.0,
                advance: 6.0,
            }],
            Vec::new(),
        ));
        let render = |width: f64| {
            let element = Element::Text(TextElement {
                font: Arc::clone(&font),
                font_size: 10.0,
                transform: Matrix::translate(5.0, 15.0),
                run: Arc::clone(&run),
                fill: None,
                stroke: Some(StrokePaint {
                    paint: Paint::Color(Rgba::from_rgb(220, 0, 0)),
                    style: StrokeStyle {
                        width,
                        ..StrokeStyle::default()
                    },
                }),
            });
            let scene = scene(vec![element]);
            let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
            let mut renderer = TinySkiaRenderer::with_defaults();
            renderer.render_scene(&scene, &mut target).expect("render");
            target
                .data()
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|pixel| pixel[0] > 150 && pixel[1] < 120 && pixel[2] < 120)
                .count()
        };
        let thin = render(0.4);
        let thick = render(1.2);
        assert!(thin > 5, "stroke-only text should paint pixels: {thin}");
        assert!(
            thick > thin,
            "a wider text stroke should paint more pixels: {thin} vs {thick}"
        );
    }

    #[test]
    fn renders_image_quad() {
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
        let image = Arc::new(ImageAsset::new(
            ofdbox_folio_ir::ImageFormat::Png,
            Arc::from(encoded.into_boxed_slice()),
            2,
            2,
        ));
        let element = Element::Image(ImageElement {
            image,
            rect: ofdbox_folio_ir::Rect::new(0.0, 0.0, 10.0, 10.0),
            transform: Matrix::translate(5.0, 5.0),
            alpha: 1.0,
        });
        let scene = scene(vec![element]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let x = (10.0_f64 / 25.4 * 96.0) as usize;
        let y = (10.0_f64 / 25.4 * 96.0) as usize;
        let index = (y * usize::from(target.width()) + x) * 4;
        assert!(target.data()[index] > 200);
        assert!(target.data()[index + 1] < 40);
    }

    #[test]
    fn renders_linear_gradient_path() {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(20.0, 0.0));
        path.line_to(Point::new(20.0, 20.0));
        path.line_to(Point::new(0.0, 20.0));
        path.close();
        let element = Element::Path(PathElement {
            path: Arc::new(path),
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
        });
        let scene = scene(vec![element]);
        let mut target = RasterTarget::from_size(scene.size, 96.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let red = (
            (2.0_f64 / 25.4 * 96.0) as usize,
            (10.0_f64 / 25.4 * 96.0) as usize,
        );
        let blue = (
            (18.0_f64 / 25.4 * 96.0) as usize,
            (10.0_f64 / 25.4 * 96.0) as usize,
        );
        let red_index = (red.1 * usize::from(target.width()) + red.0) * 4;
        let blue_index = (blue.1 * usize::from(target.width()) + blue.0) * 4;
        assert!(target.data()[red_index] > 180, "red gradient side missing");
        assert!(
            target.data()[blue_index + 2] > 180,
            "blue gradient side missing"
        );
    }
    #[test]
    fn renders_scaled_down_text() {
        let Ok(font_data) = std::fs::read("C:/Windows/Fonts/arial.ttf") else {
            return;
        };
        let font = Arc::new(FontAsset::new(Arc::from(font_data.into_boxed_slice()), 0));
        let face = ttf_parser::Face::parse(font.data(), 0).expect("face");
        let glyph_id = face.glyph_index('A').expect("glyph").0;
        let run = Arc::new(ofdbox_folio_ir::GlyphRun::new(
            "A",
            vec![ofdbox_folio_ir::Glyph {
                id: u32::from(glyph_id),
                x: 0.0,
                y: 0.0,
                advance: 1500.0,
            }],
            Vec::new(),
        ));
        let element = Element::Text(TextElement {
            font,
            font_size: 200.0,
            transform: Matrix::scale(0.06, 0.06).then(Matrix::translate(300.0, 150.0)),
            run,
            fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 0))),
            stroke: None,
        });
        let scene = Scene {
            size: Size::new(358.0, 507.0),
            root: Group {
                children: vec![element],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        let mut target = RasterTarget::from_size(scene.size, 72.0).expect("target");
        let mut renderer = TinySkiaRenderer::with_defaults();
        renderer.render_scene(&scene, &mut target).expect("render");
        let dark = target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] < 128)
            .count();
        assert!(dark > 5, "expected scaled glyph pixels, got {dark}");
    }
}
