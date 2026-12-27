//! GPU scene planning and execution.
//!
//! The planner turns a prepared command list into a flat sequence of GPU
//! operations without touching the CPU renderer. Group layers, clipping,
//! blending, masks, knockout groups, tiling, shadows and nested clips all stay
//! on the GPU; only glyph coverage rasterization into the atlas remains a CPU
//! preparation step.

use std::ops::Range;
use std::sync::Arc;

use ofdbox_folio_ir::{
    BlendMode, FillRule, ImageAsset, Matrix, Paint, Path, Rect, Rgba, SoftMaskMode, StrokePaint,
    TextElement,
};

use super::wgpu_lib;
use super::{
    CachedImage, DrawPath, GlyphInstance, ImageDraw, Viewport, WgpuBackend, WgpuTarget,
    color_float, edge_bounds, emit_text_instances, flatten_path, image_draw_tier, path_paint,
};

use crate::RenderError;
use crate::prepared::{PreparedScene, RenderClip, RenderCommand, RenderMask, coverage_commands};

use wgpu_lib::util::DeviceExt;

/// One clip path flattened to device coordinates.
#[derive(Clone, Copy)]
struct ClipEntry {
    edge_start: u32,
    edge_count: u32,
    rule: u32,
}

/// One text leaf in a planned scene.
struct TextLeaf {
    id: u32,
    text: TextElement,
    /// Transform from text local space directly to target pixels.
    world: Matrix,
    clip_range_start: u32,
    clip_range_count: u32,
}

/// One decoration leaf in a planned scene.
enum DecorLeaf {
    Text(Box<TextLeaf>),
    Image(ImageDraw),
}

/// One pending leaf before it is flushed into a path or decoration batch.
enum PendingLeaf {
    Path(usize),
    Text(Box<TextLeaf>),
    Image(ImageDraw),
}

/// One GPU operation in a planned frame.
enum PlanOp {
    Clear {
        dest: usize,
        color: [f32; 4],
    },
    PathRun {
        dest: usize,
        layer: usize,
        paths: Vec<usize>,
    },
    DecorRun {
        dest: usize,
        leaves: Vec<DecorLeaf>,
    },
    Composite {
        dest: usize,
        src: usize,
        opacity: f32,
        blend: BlendMode,
        mask: Option<usize>,
        clip_range_start: u32,
        clip_range_count: u32,
    },
    MaskConvert {
        src: usize,
        dest: usize,
        mode: SoftMaskMode,
        has_backdrop: bool,
        transfer: Box<[u8; 256]>,
    },
    Blur {
        src: usize,
        dest: usize,
        sigma: f32,
        horizontal: bool,
        /// When set, replace sampled RGB with this shadow colour while
        /// preserving source alpha (`alpha` is multiplied by the colour alpha).
        colorize: Option<Rgba>,
    },
    KnockoutAccum {
        accum_src: usize,
        accum_dest: usize,
        child: usize,
        coverage: usize,
    },
}

/// A tile-independent GPU plan for one prepared command list.
pub(super) struct FramePlan {
    edges: Vec<[f32; 4]>,
    clip_ranges: Vec<[u32; 4]>,
    path_stops: Vec<[f32; 4]>,
    pub(super) paths: Vec<DrawPath>,
    ops: Vec<PlanOp>,
    slot_count: usize,
    text_leaf_count: usize,
}

struct PlanBuilder {
    width: u32,
    height: u32,
    viewport: Viewport,
    edges: Vec<[f32; 4]>,
    clip_ranges: Vec<[u32; 4]>,
    path_stops: Vec<[f32; 4]>,
    paths: Vec<DrawPath>,
    ops: Vec<PlanOp>,
    slot_count: usize,
    free_slots: Vec<usize>,
    path_layer: Option<usize>,
    text_leaf_count: usize,
    error: Option<RenderError>,
}

impl FramePlan {
    /// Build a GPU plan for one prepared command list.
    pub(super) fn build(
        commands: &[RenderCommand],
        width: u32,
        height: u32,
        dpi: f64,
        origin_px: (f64, f64),
    ) -> Result<Self, RenderError> {
        let scale = dpi / 25.4;
        let device =
            Matrix::scale(scale, scale).then(Matrix::translate(-origin_px.0, -origin_px.1));
        let mut builder = PlanBuilder::new(width, height);
        let mut pending = Vec::new();
        builder.plan_commands(commands, device, &[], 0, &mut pending);
        builder.flush_pending(0, &mut pending);
        if let Some(error) = builder.error {
            return Err(error);
        }
        let bytes = u128::from(width)
            .saturating_mul(u128::from(height))
            .saturating_mul(4)
            .saturating_mul(builder.slot_count as u128);
        const MAX_FRAME_LAYER_BYTES: u128 = 256 * 1024 * 1024;
        if bytes > MAX_FRAME_LAYER_BYTES {
            return Err(RenderError::Backend(format!(
                "GPU scene needs {} full-target layers ({:.1} MiB, limit 256 MiB)",
                builder.slot_count,
                bytes as f64 / (1024.0 * 1024.0)
            )));
        }
        Ok(Self {
            edges: builder.edges,
            clip_ranges: builder.clip_ranges,
            path_stops: builder.path_stops,
            paths: builder.paths,
            ops: builder.ops,
            slot_count: builder.slot_count,
            text_leaf_count: builder.text_leaf_count,
        })
    }
}

fn contains_non_normal_blend(commands: &[RenderCommand]) -> bool {
    for command in commands {
        match command {
            RenderCommand::PushLayer { blend, .. } if *blend != BlendMode::Normal => {
                return true;
            }
            RenderCommand::DrawKnockoutGroup {
                blend, children, ..
            } => {
                if *blend != BlendMode::Normal
                    || children
                        .iter()
                        .any(|child| contains_non_normal_blend(child))
                {
                    return true;
                }
            }
            RenderCommand::DrawTiling { tiling } if contains_non_normal_blend(&tiling.commands) => {
                return true;
            }
            RenderCommand::ShadowGroup { children, .. } if contains_non_normal_blend(children) => {
                return true;
            }
            _ => {}
        }
    }
    false
}

fn matching_pop(commands: &[RenderCommand], push_index: usize) -> usize {
    let mut depth = 0_usize;
    for (index, command) in commands.iter().enumerate().skip(push_index + 1) {
        match command {
            RenderCommand::PushLayer { .. } => depth += 1,
            RenderCommand::PopLayer => {
                if depth == 0 {
                    return index;
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    commands.len()
}

fn uniform_scale(matrix: Matrix) -> f64 {
    (matrix.a * matrix.d - matrix.b * matrix.c).abs().sqrt()
}

impl PlanBuilder {
    fn new(width: u32, height: u32) -> Self {
        Self {
            width,
            height,
            viewport: Viewport {
                min_x: -1.0,
                min_y: -1.0,
                max_x: width as f32 + 1.0,
                max_y: height as f32 + 1.0,
            },
            edges: Vec::new(),
            clip_ranges: Vec::new(),
            path_stops: Vec::new(),
            paths: Vec::new(),
            ops: Vec::new(),
            // Slot 0 is the root target layer.
            slot_count: 1,
            free_slots: Vec::new(),
            path_layer: None,
            text_leaf_count: 0,
            error: None,
        }
    }

    fn alloc_slot(&mut self) -> usize {
        if let Some(slot) = self.free_slots.pop() {
            slot
        } else {
            let slot = self.slot_count;
            self.slot_count += 1;
            slot
        }
    }

    fn alloc_layer(&mut self, clear: [f32; 4]) -> usize {
        let slot = self.alloc_slot();
        self.ops.push(PlanOp::Clear {
            dest: slot,
            color: clear,
        });
        slot
    }

    fn release_slot(&mut self, slot: usize) {
        self.free_slots.push(slot);
    }

    fn path_layer_slot(&mut self) -> usize {
        if let Some(slot) = self.path_layer {
            return slot;
        }
        // The path layer is never released so its slot remains dedicated.
        let slot = self.alloc_slot();
        self.path_layer = Some(slot);
        slot
    }

    fn clip_entry(&mut self, clip: &RenderClip, device: Matrix) -> Option<ClipEntry> {
        let start = self.edges.len();
        flatten_path(
            &clip.path,
            clip.transform.then(device),
            1.0,
            (0.0, 0.0),
            true,
            &mut self.edges,
        );
        let count = self.edges.len().saturating_sub(start);
        if count == 0 {
            return None;
        }
        let Some(bounds) = edge_bounds(&self.edges[start..]) else {
            self.edges.truncate(start);
            return None;
        };
        if !self.viewport.intersects(bounds) {
            self.edges.truncate(start);
            return None;
        }
        Some(ClipEntry {
            edge_start: start as u32,
            edge_count: count as u32,
            rule: u32::from(clip.rule == FillRule::EvenOdd),
        })
    }

    fn bounds_visible(&self, bounds: Rect, device: Matrix) -> bool {
        let rect = device.transform_rect(bounds);
        if !(rect.x.is_finite()
            && rect.y.is_finite()
            && rect.width.is_finite()
            && rect.height.is_finite())
        {
            return false;
        }
        self.viewport.intersects([
            rect.x as f32,
            rect.y as f32,
            rect.right() as f32,
            rect.bottom() as f32,
        ])
    }

    fn clip_ranges(&mut self, clips: &[ClipEntry]) -> (u32, u32) {
        if clips.is_empty() {
            return (0, 0);
        }
        let start = self.clip_ranges.len() as u32;
        for clip in clips {
            self.clip_ranges
                .push([clip.edge_start, clip.edge_count, clip.rule, 0]);
        }
        (start, clips.len() as u32)
    }

    fn flush_pending(&mut self, dest: usize, pending: &mut Vec<PendingLeaf>) {
        let leaves = std::mem::take(pending);
        let mut iter = leaves.into_iter().peekable();
        while let Some(first) = iter.next() {
            match first {
                PendingLeaf::Path(index) => {
                    let mut paths = vec![index];
                    while matches!(iter.peek(), Some(PendingLeaf::Path(_))) {
                        if let Some(PendingLeaf::Path(next)) = iter.next() {
                            paths.push(next);
                        }
                    }
                    let layer = self.path_layer_slot();
                    self.ops.push(PlanOp::PathRun { dest, layer, paths });
                }
                PendingLeaf::Text(text) => {
                    let mut decor = vec![DecorLeaf::Text(text)];
                    while matches!(
                        iter.peek(),
                        Some(PendingLeaf::Text(_) | PendingLeaf::Image(_))
                    ) {
                        match iter.next() {
                            Some(PendingLeaf::Text(next)) => decor.push(DecorLeaf::Text(next)),
                            Some(PendingLeaf::Image(next)) => decor.push(DecorLeaf::Image(next)),
                            _ => break,
                        }
                    }
                    self.ops.push(PlanOp::DecorRun {
                        dest,
                        leaves: decor,
                    });
                }
                PendingLeaf::Image(image) => {
                    let mut decor = vec![DecorLeaf::Image(image)];
                    while matches!(
                        iter.peek(),
                        Some(PendingLeaf::Text(_) | PendingLeaf::Image(_))
                    ) {
                        match iter.next() {
                            Some(PendingLeaf::Text(next)) => decor.push(DecorLeaf::Text(next)),
                            Some(PendingLeaf::Image(next)) => decor.push(DecorLeaf::Image(next)),
                            _ => break,
                        }
                    }
                    self.ops.push(PlanOp::DecorRun {
                        dest,
                        leaves: decor,
                    });
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn push_text_leaf(
        &mut self,
        pending: &mut Vec<PendingLeaf>,
        clips: &[ClipEntry],
        device: Matrix,
        font: Arc<ofdbox_folio_ir::FontAsset>,
        font_size: f64,
        transform: Matrix,
        run: Arc<ofdbox_folio_ir::GlyphRun>,
        fill: Option<Paint>,
        stroke: Option<StrokePaint>,
    ) {
        let world = transform.then(device);
        let (clip_range_start, clip_range_count) = self.clip_ranges(clips);
        let id = self.text_leaf_count as u32;
        self.text_leaf_count += 1;
        let text = TextElement {
            font,
            font_size,
            transform: Matrix::IDENTITY,
            run,
            fill,
            stroke,
        };
        pending.push(PendingLeaf::Text(Box::new(TextLeaf {
            id,
            text,
            world,
            clip_range_start,
            clip_range_count,
        })));
    }

    #[allow(clippy::too_many_arguments)]
    fn push_fill_leaf(
        &mut self,
        pending: &mut Vec<PendingLeaf>,
        clips: &[ClipEntry],
        device: Matrix,
        path: &Arc<Path>,
        transform: Matrix,
        paint: &Paint,
        rule: FillRule,
    ) {
        let full = transform.then(device);
        let start = self.edges.len();
        flatten_path(path, full, 1.0, (0.0, 0.0), true, &mut self.edges);
        let count = self.edges.len().saturating_sub(start);
        if count == 0 {
            return;
        }
        let Some(bounds) = edge_bounds(&self.edges[start..]) else {
            self.edges.truncate(start);
            return;
        };
        if !self.viewport.intersects(bounds) {
            self.edges.truncate(start);
            return;
        }
        let paint = path_paint(paint, full, 1.0, (0.0, 0.0), 1.0, &mut self.path_stops);
        let (clip_range_start, clip_range_count) = self.clip_ranges(clips);
        let index = self.paths.len();
        self.paths.push(DrawPath {
            start: start as u32,
            count: count as u32,
            rule: u32::from(rule == FillRule::EvenOdd),
            geometry: 0,
            paint: paint.paint,
            color: paint.color,
            width: 0.0,
            clip_range_start,
            clip_range_count,
            _clip_pad: 0,
            end_color: paint.end_color,
            gradient: paint.gradient,
            radial_start: paint.radial_start,
            radial_end: paint.radial_end,
            ellipse: paint.ellipse,
            shading: paint.shading,
            stop_start: paint.stop_start,
            stop_count: paint.stop_count,
            bbox: bounds,
        });
        pending.push(PendingLeaf::Path(index));
    }

    fn push_stroke_leaf(
        &mut self,
        pending: &mut Vec<PendingLeaf>,
        clips: &[ClipEntry],
        device: Matrix,
        path: &Arc<Path>,
        transform: Matrix,
        stroke: &StrokePaint,
    ) {
        let full = transform.then(device);
        let scale = uniform_scale(full);
        if !(scale.is_finite() && scale > 1.0e-12)
            || !(stroke.style.width.is_finite() && stroke.style.width > 1.0e-9)
        {
            return;
        }
        let start = self.edges.len();
        let outline = vello_cpu::kurbo::stroke(
            crate::renderer::to_bez_path(path)
                .elements()
                .iter()
                .copied(),
            &crate::renderer::kurbo_stroke_scaled(&stroke.style, 1.0),
            &vello_cpu::kurbo::StrokeOpts::default(),
            (0.25 / scale).max(1.0e-6),
        );
        if outline.elements().is_empty() {
            return;
        }
        let outline_path = crate::renderer::bez_to_path(&outline);
        flatten_path(&outline_path, full, 1.0, (0.0, 0.0), true, &mut self.edges);
        let count = self.edges.len().saturating_sub(start);
        if count == 0 {
            return;
        }
        let Some(bounds) = edge_bounds(&self.edges[start..]) else {
            self.edges.truncate(start);
            return;
        };
        if !self.viewport.intersects(bounds) {
            self.edges.truncate(start);
            return;
        }
        let paint = path_paint(
            &stroke.paint,
            full,
            1.0,
            (0.0, 0.0),
            1.0,
            &mut self.path_stops,
        );
        let (clip_range_start, clip_range_count) = self.clip_ranges(clips);
        let index = self.paths.len();
        self.paths.push(DrawPath {
            start: start as u32,
            count: count as u32,
            rule: 0,
            geometry: 0,
            paint: paint.paint,
            color: paint.color,
            width: 0.0,
            clip_range_start,
            clip_range_count,
            _clip_pad: 0,
            end_color: paint.end_color,
            gradient: paint.gradient,
            radial_start: paint.radial_start,
            radial_end: paint.radial_end,
            ellipse: paint.ellipse,
            shading: paint.shading,
            stop_start: paint.stop_start,
            stop_count: paint.stop_count,
            bbox: bounds,
        });
        pending.push(PendingLeaf::Path(index));
    }

    #[allow(clippy::too_many_arguments)]
    fn push_image_leaf(
        &mut self,
        pending: &mut Vec<PendingLeaf>,
        clips: &[ClipEntry],
        device: Matrix,
        image: &Arc<ImageAsset>,
        rect: Rect,
        transform: Matrix,
        alpha: f32,
        tint: Option<Rgba>,
    ) {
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
            return;
        }
        let world = transform.then(device);
        let x_axis = (world.a * width, world.b * width);
        let y_axis = (world.c * height, world.d * height);
        let origin = (world.e, world.f);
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
        if !bounds.iter().all(|value| value.is_finite()) || !self.viewport.intersects(bounds) {
            return;
        }
        let (clip_range_start, clip_range_count) = self.clip_ranges(clips);
        let (mode, tint) = match tint {
            Some(color) => (1, color_float(color)),
            None => (0, [0.0; 4]),
        };
        pending.push(PendingLeaf::Image(ImageDraw {
            origin: [origin.0 as f32, origin.1 as f32],
            x_axis: [x_axis.0 as f32, x_axis.1 as f32],
            y_axis: [y_axis.0 as f32, y_axis.1 as f32],
            alpha: alpha.clamp(0.0, 1.0),
            image: Arc::clone(image),
            clip_range_start,
            clip_range_count,
            mode,
            tint,
        }));
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_shadow(
        &mut self,
        dest: usize,
        clips: &[ClipEntry],
        device: Matrix,
        shadow: &super::ShadowPaint,
        layer: usize,
        colorize: bool,
    ) {
        let sigma = shadow.blur * device.a.abs().max(device.d.abs());
        if colorize && sigma <= 0.01 {
            // A zero-radius pass still converts the content layer's alpha to
            // the shadow colour before compositing.
            let temp = self.alloc_slot();
            self.ops.push(PlanOp::Blur {
                src: layer,
                dest: temp,
                sigma: 0.0,
                horizontal: true,
                colorize: Some(shadow.color.clone()),
            });
            self.composite_shadow_layer(dest, clips, temp);
            self.release_slot(temp);
            self.release_slot(layer);
            return;
        }
        if sigma > 0.01 {
            let temp = self.alloc_slot();
            self.ops.push(PlanOp::Blur {
                src: layer,
                dest: temp,
                sigma: sigma as f32,
                horizontal: true,
                colorize: colorize.then(|| shadow.color.clone()),
            });
            self.ops.push(PlanOp::Blur {
                src: temp,
                dest: layer,
                sigma: sigma as f32,
                horizontal: false,
                colorize: None,
            });
            self.release_slot(temp);
        }
        self.composite_shadow_layer(dest, clips, layer);
        self.release_slot(layer);
    }

    fn composite_shadow_layer(&mut self, dest: usize, clips: &[ClipEntry], src: usize) {
        let (clip_range_start, clip_range_count) = self.clip_ranges(clips);
        self.ops.push(PlanOp::Composite {
            dest,
            src,
            opacity: 1.0,
            blend: BlendMode::Normal,
            mask: None,
            clip_range_start,
            clip_range_count,
        });
    }

    fn plan_mask(&mut self, mask: &RenderMask, device: Matrix) -> usize {
        let clear = match (mask.mode, mask.backdrop.as_ref()) {
            (SoftMaskMode::Luminosity, Some(color)) => {
                let color = Rgba::from_rgb(color.r, color.g, color.b);
                let value = color_float(color);
                [value[0], value[1], value[2], 1.0]
            }
            _ => [0.0; 4],
        };
        let color_layer = self.alloc_layer(clear);
        let mut pending = Vec::new();
        self.plan_commands(&mask.commands, device, &[], color_layer, &mut pending);
        self.flush_pending(color_layer, &mut pending);
        let coverage = self.alloc_slot();
        let mut transfer = [0_u8; 256];
        for (index, entry) in transfer.iter_mut().enumerate() {
            *entry = mask
                .transfer
                .as_ref()
                .and_then(|table| table.get(index).copied())
                .unwrap_or(index as u8);
        }
        self.ops.push(PlanOp::MaskConvert {
            src: color_layer,
            dest: coverage,
            mode: mask.mode,
            has_backdrop: mask.backdrop.is_some(),
            transfer: Box::new(transfer),
        });
        self.release_slot(color_layer);
        coverage
    }

    fn plan_commands(
        &mut self,
        commands: &[RenderCommand],
        device: Matrix,
        clips: &[ClipEntry],
        dest: usize,
        pending: &mut Vec<PendingLeaf>,
    ) {
        if self.error.is_some() {
            return;
        }
        let mut index = 0_usize;
        while index < commands.len() {
            match &commands[index] {
                RenderCommand::PushLayer {
                    clip,
                    opacity,
                    blend,
                    isolated,
                    mask,
                } => {
                    let child_end = matching_pop(commands, index);
                    let children = &commands[index + 1..child_end];
                    let flattenable = *opacity >= 1.0
                        && *blend == BlendMode::Normal
                        && mask.is_none()
                        && !contains_non_normal_blend(children);
                    if flattenable {
                        let Some(clip) = clip else {
                            self.plan_commands(children, device, clips, dest, pending);
                            index = child_end + 1;
                            continue;
                        };
                        let Some(entry) = self.clip_entry(clip, device) else {
                            index = child_end + 1;
                            continue;
                        };
                        let mut combined = clips.to_vec();
                        combined.push(entry);
                        self.plan_commands(children, device, &combined, dest, pending);
                        index = child_end + 1;
                        continue;
                    }

                    self.flush_pending(dest, pending);
                    let mut composite_clips = clips.to_vec();
                    if let Some(clip) = clip {
                        let Some(entry) = self.clip_entry(clip, device) else {
                            index = child_end + 1;
                            continue;
                        };
                        composite_clips.push(entry);
                    }
                    let mask_slot = mask.as_ref().map(|mask| self.plan_mask(mask, device));
                    let layer = self.alloc_layer([0.0; 4]);
                    if !*isolated {
                        self.ops.push(PlanOp::Composite {
                            dest: layer,
                            src: dest,
                            opacity: 1.0,
                            blend: BlendMode::Normal,
                            mask: None,
                            clip_range_start: 0,
                            clip_range_count: 0,
                        });
                    }
                    let mut child_pending = Vec::new();
                    self.plan_commands(children, device, &[], layer, &mut child_pending);
                    self.flush_pending(layer, &mut child_pending);
                    let (clip_range_start, clip_range_count) = self.clip_ranges(&composite_clips);
                    self.ops.push(PlanOp::Composite {
                        dest,
                        src: layer,
                        opacity: opacity.clamp(0.0, 1.0),
                        blend: *blend,
                        mask: mask_slot,
                        clip_range_start,
                        clip_range_count,
                    });
                    self.release_slot(layer);
                    if let Some(mask_slot) = mask_slot {
                        self.release_slot(mask_slot);
                    }
                    index = child_end + 1;
                }
                RenderCommand::PopLayer => {
                    index += 1;
                }
                RenderCommand::ShadowGroup {
                    shadow,
                    children,
                    bounds,
                } => {
                    if !self.bounds_visible(*bounds, device) {
                        index += 1;
                        continue;
                    }
                    self.flush_pending(dest, pending);
                    let layer = self.alloc_layer([0.0; 4]);
                    let mut shadow_pending = Vec::new();
                    let shadow_device =
                        Matrix::translate(shadow.offset.0, shadow.offset.1).then(device);
                    self.plan_commands(children, shadow_device, clips, layer, &mut shadow_pending);
                    self.flush_pending(layer, &mut shadow_pending);
                    self.finish_shadow(dest, clips, device, shadow, layer, true);
                    self.plan_commands(children, device, clips, dest, pending);
                    index += 1;
                }
                RenderCommand::DrawTiling { tiling } => {
                    match tiling.tile_device_transforms_checked(device, self.width, self.height) {
                        Ok(transforms) => {
                            for tile_device in transforms {
                                self.plan_commands(
                                    &tiling.commands,
                                    tile_device,
                                    clips,
                                    dest,
                                    pending,
                                );
                            }
                        }
                        Err(error) => {
                            if self.error.is_none() {
                                self.error = Some(error);
                            }
                        }
                    }
                    index += 1;
                }
                RenderCommand::DrawKnockoutGroup {
                    clip,
                    opacity,
                    blend,
                    isolated,
                    mask,
                    children,
                } => {
                    self.flush_pending(dest, pending);
                    let mut composite_clips = clips.to_vec();
                    if let Some(clip) = clip {
                        let Some(entry) = self.clip_entry(clip, device) else {
                            index += 1;
                            continue;
                        };
                        composite_clips.push(entry);
                    }
                    let mask_slot = mask.as_ref().map(|mask| self.plan_mask(mask, device));
                    let mut accum = self.alloc_layer([0.0; 4]);
                    if !*isolated {
                        self.ops.push(PlanOp::Composite {
                            dest: accum,
                            src: dest,
                            opacity: 1.0,
                            blend: BlendMode::Normal,
                            mask: None,
                            clip_range_start: 0,
                            clip_range_count: 0,
                        });
                    }
                    let mut next = self.alloc_slot();
                    for child in children {
                        let child_layer = self.alloc_layer([0.0; 4]);
                        let mut child_pending = Vec::new();
                        self.plan_commands(child, device, &[], child_layer, &mut child_pending);
                        self.flush_pending(child_layer, &mut child_pending);
                        let coverage_layer = self.alloc_layer([0.0; 4]);
                        let coverage = coverage_commands(child);
                        let mut coverage_pending = Vec::new();
                        self.plan_commands(
                            &coverage,
                            device,
                            &[],
                            coverage_layer,
                            &mut coverage_pending,
                        );
                        self.flush_pending(coverage_layer, &mut coverage_pending);
                        self.ops.push(PlanOp::KnockoutAccum {
                            accum_src: accum,
                            accum_dest: next,
                            child: child_layer,
                            coverage: coverage_layer,
                        });
                        self.release_slot(child_layer);
                        self.release_slot(coverage_layer);
                        std::mem::swap(&mut accum, &mut next);
                    }
                    self.release_slot(next);
                    let (clip_range_start, clip_range_count) = self.clip_ranges(&composite_clips);
                    self.ops.push(PlanOp::Composite {
                        dest,
                        src: accum,
                        opacity: opacity.clamp(0.0, 1.0),
                        blend: *blend,
                        mask: mask_slot,
                        clip_range_start,
                        clip_range_count,
                    });
                    self.release_slot(accum);
                    if let Some(mask_slot) = mask_slot {
                        self.release_slot(mask_slot);
                    }
                    index += 1;
                }
                RenderCommand::FillPath {
                    path,
                    transform,
                    paint,
                    rule,
                    bounds,
                    shadow,
                } => {
                    if !self.bounds_visible(*bounds, device) {
                        index += 1;
                        continue;
                    }
                    if let Some(shadow) = shadow {
                        self.flush_pending(dest, pending);
                        let layer = self.alloc_layer([0.0; 4]);
                        let mut shadow_pending = Vec::new();
                        let shadow_paint = Paint::Color(shadow.color.clone());
                        self.push_fill_leaf(
                            &mut shadow_pending,
                            &[],
                            device,
                            path,
                            Matrix::translate(shadow.offset.0, shadow.offset.1).then(*transform),
                            &shadow_paint,
                            *rule,
                        );
                        self.flush_pending(layer, &mut shadow_pending);
                        self.finish_shadow(dest, clips, device, shadow, layer, false);
                    }
                    self.push_fill_leaf(pending, clips, device, path, *transform, paint, *rule);
                    index += 1;
                }
                RenderCommand::StrokePath {
                    path,
                    transform,
                    stroke,
                    bounds,
                    shadow,
                } => {
                    if !self.bounds_visible(*bounds, device) {
                        index += 1;
                        continue;
                    }
                    if let Some(shadow) = shadow {
                        self.flush_pending(dest, pending);
                        let layer = self.alloc_layer([0.0; 4]);
                        let mut shadow_pending = Vec::new();
                        let shadow_stroke = StrokePaint {
                            paint: Paint::Color(shadow.color.clone()),
                            style: stroke.style.clone(),
                        };
                        self.push_stroke_leaf(
                            &mut shadow_pending,
                            &[],
                            device,
                            path,
                            Matrix::translate(shadow.offset.0, shadow.offset.1).then(*transform),
                            &shadow_stroke,
                        );
                        self.flush_pending(layer, &mut shadow_pending);
                        self.finish_shadow(dest, clips, device, shadow, layer, false);
                    }
                    self.push_stroke_leaf(pending, clips, device, path, *transform, stroke);
                    index += 1;
                }
                RenderCommand::DrawImage {
                    image,
                    rect,
                    transform,
                    alpha,
                    bounds,
                    shadow,
                } => {
                    if !self.bounds_visible(*bounds, device) {
                        index += 1;
                        continue;
                    }
                    if let Some(shadow) = shadow {
                        self.flush_pending(dest, pending);
                        let layer = self.alloc_layer([0.0; 4]);
                        let mut shadow_pending = Vec::new();
                        self.push_image_leaf(
                            &mut shadow_pending,
                            &[],
                            device,
                            image,
                            *rect,
                            Matrix::translate(shadow.offset.0, shadow.offset.1).then(*transform),
                            *alpha,
                            Some(shadow.color.clone()),
                        );
                        self.flush_pending(layer, &mut shadow_pending);
                        self.finish_shadow(dest, clips, device, shadow, layer, false);
                    }
                    self.push_image_leaf(
                        pending, clips, device, image, *rect, *transform, *alpha, None,
                    );
                    index += 1;
                }
                RenderCommand::DrawText {
                    font,
                    font_size,
                    transform,
                    run,
                    fill,
                    stroke,
                    bounds,
                    shadow,
                } => {
                    if !self.bounds_visible(*bounds, device) {
                        index += 1;
                        continue;
                    }
                    if let Some(shadow) = shadow {
                        self.flush_pending(dest, pending);
                        let layer = self.alloc_layer([0.0; 4]);
                        let mut shadow_pending = Vec::new();
                        self.push_text_leaf(
                            &mut shadow_pending,
                            &[],
                            device,
                            Arc::clone(font),
                            *font_size,
                            Matrix::translate(shadow.offset.0, shadow.offset.1).then(*transform),
                            Arc::clone(run),
                            Some(Paint::Color(shadow.color.clone())),
                            None,
                        );
                        self.flush_pending(layer, &mut shadow_pending);
                        self.finish_shadow(dest, clips, device, shadow, layer, false);
                    }
                    self.push_text_leaf(
                        pending,
                        clips,
                        device,
                        Arc::clone(font),
                        *font_size,
                        *transform,
                        Arc::clone(run),
                        fill.clone(),
                        stroke.clone(),
                    );
                    index += 1;
                }
            }
        }
    }
}

fn blend_mode_code(mode: BlendMode) -> u32 {
    match mode {
        BlendMode::Normal => 0,
        BlendMode::Multiply => 1,
        BlendMode::Screen => 2,
        BlendMode::Overlay => 3,
        BlendMode::Darken => 4,
        BlendMode::Lighten => 5,
        BlendMode::ColorDodge => 6,
        BlendMode::ColorBurn => 7,
        BlendMode::HardLight => 8,
        BlendMode::SoftLight => 9,
        BlendMode::Difference => 10,
        BlendMode::Exclusion => 11,
        BlendMode::Hue => 12,
        BlendMode::Saturation => 13,
        BlendMode::Color => 14,
        BlendMode::Luminosity => 15,
        _ => 0,
    }
}

fn premultiplied_color(color: wgpu_lib::Color) -> wgpu_lib::Color {
    wgpu_lib::Color {
        r: color.r * color.a,
        g: color.g * color.a,
        b: color.b * color.a,
        a: color.a,
    }
}

fn create_data_buffer(
    device: &wgpu_lib::Device,
    label: &str,
    data: &[u8],
    usage: wgpu_lib::BufferUsages,
) -> wgpu_lib::Buffer {
    let fallback = [0_u8; 16];
    let bytes = if data.is_empty() { &fallback[..] } else { data };
    device.create_buffer_init(&wgpu_lib::util::BufferInitDescriptor {
        label: Some(label),
        contents: bytes,
        usage,
    })
}

fn encode_clear(
    encoder: &mut wgpu_lib::CommandEncoder,
    view: &wgpu_lib::TextureView,
    color: wgpu_lib::Color,
) {
    let attachment = Some(wgpu_lib::RenderPassColorAttachment {
        view,
        depth_slice: None,
        resolve_target: None,
        ops: wgpu_lib::Operations {
            load: wgpu_lib::LoadOp::Clear(color),
            store: wgpu_lib::StoreOp::Store,
        },
    });
    let descriptor = wgpu_lib::RenderPassDescriptor {
        label: Some("ofdbox-wgpu-clear"),
        color_attachments: &[attachment],
        ..Default::default()
    };
    let _pass = encoder.begin_render_pass(&descriptor);
}

#[allow(clippy::too_many_arguments)]
fn encode_composite(
    backend: &WgpuBackend,
    encoder: &mut wgpu_lib::CommandEncoder,
    slot_textures: &[wgpu_lib::Texture],
    views: &[wgpu_lib::TextureView],
    edge_buffer: &wgpu_lib::Buffer,
    clip_range_buffer: &wgpu_lib::Buffer,
    keep_buffers: &mut Vec<wgpu_lib::Buffer>,
    keep_bind_groups: &mut Vec<wgpu_lib::BindGroup>,
    scratch: &mut Option<(wgpu_lib::Texture, wgpu_lib::TextureView)>,
    dest: usize,
    src: usize,
    opacity: f32,
    blend: BlendMode,
    mask: Option<usize>,
    clip_range_start: u32,
    clip_range_count: u32,
) -> Result<(), RenderError> {
    let blend_code = blend_mode_code(blend);
    let mut params = Vec::with_capacity(32);
    params.extend_from_slice(&opacity.to_ne_bytes());
    for value in [
        u32::from(mask.is_some()),
        clip_range_start,
        clip_range_count,
        blend_code,
        0,
        0,
        0,
    ] {
        params.extend_from_slice(&value.to_ne_bytes());
    }
    let params_buffer = create_data_buffer(
        &backend.context.device,
        "ofdbox-composite-params",
        &params,
        wgpu_lib::BufferUsages::UNIFORM,
    );
    keep_buffers.push(params_buffer);
    let params_buffer = keep_buffers.last().expect("params buffer");

    let use_backdrop = blend_code != 0;
    if use_backdrop {
        if scratch.is_none() {
            let width = slot_textures[dest].width();
            let height = slot_textures[dest].height();
            let texture = backend.take_path_layer(width, height);
            let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
            *scratch = Some((texture, view));
        }
        let scratch_texture = &scratch.as_ref().expect("scratch texture").0;
        encoder.copy_texture_to_texture(
            wgpu_lib::TexelCopyTextureInfo {
                texture: &slot_textures[dest],
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            wgpu_lib::TexelCopyTextureInfo {
                texture: scratch_texture,
                mip_level: 0,
                origin: wgpu_lib::Origin3d::ZERO,
                aspect: wgpu_lib::TextureAspect::All,
            },
            wgpu_lib::Extent3d {
                width: slot_textures[dest].width(),
                height: slot_textures[dest].height(),
                depth_or_array_layers: 1,
            },
        );
    }
    let backdrop_view: &wgpu_lib::TextureView = if let Some(scratch) = scratch.as_ref() {
        &scratch.1
    } else {
        &views[src]
    };
    let mask_view = mask.map_or(&views[src], |index| &views[index]);
    let bind_group = backend
        .context
        .device
        .create_bind_group(&wgpu_lib::BindGroupDescriptor {
            label: Some("ofdbox-composite-bind-group"),
            layout: &backend.compositor.composite_layout,
            entries: &[
                wgpu_lib::BindGroupEntry {
                    binding: 0,
                    resource: params_buffer.as_entire_binding(),
                },
                wgpu_lib::BindGroupEntry {
                    binding: 1,
                    resource: wgpu_lib::BindingResource::TextureView(&views[src]),
                },
                wgpu_lib::BindGroupEntry {
                    binding: 2,
                    resource: wgpu_lib::BindingResource::TextureView(mask_view),
                },
                wgpu_lib::BindGroupEntry {
                    binding: 3,
                    resource: wgpu_lib::BindingResource::TextureView(backdrop_view),
                },
                wgpu_lib::BindGroupEntry {
                    binding: 4,
                    resource: edge_buffer.as_entire_binding(),
                },
                wgpu_lib::BindGroupEntry {
                    binding: 5,
                    resource: clip_range_buffer.as_entire_binding(),
                },
            ],
        });
    keep_bind_groups.push(bind_group);

    let attachment = Some(wgpu_lib::RenderPassColorAttachment {
        view: &views[dest],
        depth_slice: None,
        resolve_target: None,
        ops: wgpu_lib::Operations {
            load: wgpu_lib::LoadOp::Load,
            store: wgpu_lib::StoreOp::Store,
        },
    });
    let descriptor = wgpu_lib::RenderPassDescriptor {
        label: Some("ofdbox-composite-pass"),
        color_attachments: &[attachment],
        ..Default::default()
    };
    let mut pass = encoder.begin_render_pass(&descriptor);
    let pipeline = if use_backdrop {
        &backend.compositor.blend_pipeline
    } else {
        &backend.compositor.normal_pipeline
    };
    pass.set_pipeline(pipeline);
    pass.set_bind_group(
        0,
        keep_bind_groups.last().expect("composite bind group"),
        &[],
    );
    pass.set_scissor_rect(
        0,
        0,
        slot_textures[dest].width(),
        slot_textures[dest].height(),
    );
    pass.draw(0..6, 0..1);
    Ok(())
}

/// GPU resources retained until the encoded frame has completed.
pub(super) struct FrameResources {
    slot_textures: Vec<wgpu_lib::Texture>,
    views: Vec<wgpu_lib::TextureView>,
    scratch: Option<(wgpu_lib::Texture, wgpu_lib::TextureView)>,
    keep_buffers: Vec<wgpu_lib::Buffer>,
    keep_bind_groups: Vec<wgpu_lib::BindGroup>,
    keep_images: Vec<Arc<CachedImage>>,
    width: u32,
    height: u32,
}

impl FrameResources {
    pub(super) fn recycle(self, pool: &std::sync::Mutex<Vec<(u32, u32, wgpu_lib::Texture)>>) {
        let FrameResources {
            slot_textures,
            views,
            scratch,
            keep_buffers,
            keep_bind_groups,
            keep_images,
            width,
            height,
        } = self;
        drop(keep_bind_groups);
        drop(keep_buffers);
        drop(keep_images);
        drop(views);
        for texture in slot_textures {
            super::recycle_path_layer_to(pool, texture, width, height);
        }
        if let Some((texture, _)) = scratch {
            super::recycle_path_layer_to(pool, texture, width, height);
        }
    }
}

/// One encoded frame and the resources that must stay alive until it completes.
pub(super) struct EncodedFrame {
    pub(super) encoder: wgpu_lib::CommandEncoder,
    pub(super) resources: FrameResources,
}

/// Encodes a prepared command list into a GPU command encoder without submitting it.
///
/// Callers submit the encoder (optionally after appending a readback copy), wait for
/// completion, and then recycle [`FrameResources`] through the owning backend pool.
pub(super) fn encode_prepared(
    backend: &WgpuBackend,
    prepared: &Arc<PreparedScene>,
    target: &WgpuTarget,
    origin_px: (f64, f64),
) -> Result<EncodedFrame, RenderError> {
    backend.record_prepared_diagnostics_once(prepared);
    let key = (
        Arc::as_ptr(prepared) as usize,
        target.dpi.to_bits(),
        (origin_px.0.to_bits(), origin_px.1.to_bits()),
        target.width,
        target.height,
    );
    let plan = {
        let mut cache = backend
            .path_cache
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some((cached, _)) = cache.get(&key) {
            Arc::clone(cached)
        } else {
            let plan = Arc::new(FramePlan::build(
                &prepared.commands,
                target.width,
                target.height,
                target.dpi,
                origin_px,
            )?);
            if cache.len() > backend.options.max_tile_cache_entries {
                cache.clear();
            }
            cache.insert(key, (Arc::clone(&plan), Arc::clone(prepared)));
            plan
        }
    };

    let mut slot_textures = Vec::with_capacity(plan.slot_count);
    let mut views = Vec::with_capacity(plan.slot_count);
    for _ in 0..plan.slot_count {
        let texture = backend.take_path_layer(target.width, target.height);
        let view = texture.create_view(&wgpu_lib::TextureViewDescriptor::default());
        slot_textures.push(texture);
        views.push(view);
    }

    let width = target.width;
    let height = target.height;
    let viewport = Viewport {
        min_x: -1.0,
        min_y: -1.0,
        max_x: width as f32 + 1.0,
        max_y: height as f32 + 1.0,
    };

    let mut instances: Vec<GlyphInstance> = Vec::new();
    let mut stops = plan.path_stops.clone();
    let mut text_ranges: Vec<Option<Range<u32>>> = vec![None; plan.text_leaf_count];
    let mut atlas = backend
        .atlas
        .lock()
        .unwrap_or_else(|error| error.into_inner());
    atlas.begin_frame();
    for op in &plan.ops {
        if let PlanOp::DecorRun { leaves, .. } = op {
            for leaf in leaves {
                if let DecorLeaf::Text(text) = leaf {
                    let start = u32::try_from(instances.len())
                        .map_err(|_| RenderError::Backend("too many text glyphs".into()))?;
                    emit_text_instances(
                        &text.text,
                        text.world,
                        text.clip_range_start,
                        text.clip_range_count,
                        viewport,
                        &backend.glyph_cache,
                        &backend.font_faces,
                        &backend.font_hashes,
                        &mut atlas,
                        &mut instances,
                        &mut stops,
                    );
                    let end = u32::try_from(instances.len())
                        .map_err(|_| RenderError::Backend("too many text glyphs".into()))?;
                    text_ranges[text.id as usize] = Some(start..end);
                }
            }
        }
    }
    atlas.end_frame();

    let mut edge_data = Vec::with_capacity(plan.edges.len() * 16);
    for edge in &plan.edges {
        for value in edge {
            edge_data.extend_from_slice(&value.to_ne_bytes());
        }
    }
    let edge_buffer = create_data_buffer(
        &backend.context.device,
        "ofdbox-wgpu-edges",
        &edge_data,
        wgpu_lib::BufferUsages::STORAGE,
    );
    let mut clip_range_data = Vec::with_capacity(plan.clip_ranges.len() * 16);
    for range in &plan.clip_ranges {
        for value in range {
            clip_range_data.extend_from_slice(&value.to_ne_bytes());
        }
    }
    let clip_range_buffer = create_data_buffer(
        &backend.context.device,
        "ofdbox-wgpu-clip-ranges",
        &clip_range_data,
        wgpu_lib::BufferUsages::STORAGE,
    );
    let mut stop_data = Vec::with_capacity(stops.len() * 16);
    for stop in &stops {
        for value in stop {
            stop_data.extend_from_slice(&value.to_ne_bytes());
        }
    }
    let stop_buffer = create_data_buffer(
        &backend.context.device,
        "ofdbox-wgpu-gradient-stops",
        &stop_data,
        wgpu_lib::BufferUsages::STORAGE,
    );

    let mut keep_buffers: Vec<wgpu_lib::Buffer> = Vec::new();
    let mut keep_bind_groups: Vec<wgpu_lib::BindGroup> = Vec::new();
    let mut keep_images: Vec<Arc<CachedImage>> = Vec::new();
    let text_bind_group = if instances.is_empty() {
        None
    } else {
        let mut instance_data = Vec::with_capacity(instances.len() * 208);
        for instance in &instances {
            instance.write_bytes(&mut instance_data);
        }
        let instance_buffer = create_data_buffer(
            &backend.context.device,
            "ofdbox-text-instances",
            &instance_data,
            wgpu_lib::BufferUsages::STORAGE,
        );
        let mut params = Vec::with_capacity(16);
        for value in [width as f32, height as f32, 0.0, 0.0] {
            params.extend_from_slice(&value.to_ne_bytes());
        }
        let params_buffer = create_data_buffer(
            &backend.context.device,
            "ofdbox-text-params",
            &params,
            wgpu_lib::BufferUsages::UNIFORM,
        );
        keep_buffers.push(instance_buffer);
        keep_buffers.push(params_buffer);
        let instance_buffer = &keep_buffers[keep_buffers.len() - 2];
        let params_buffer = &keep_buffers[keep_buffers.len() - 1];
        let bind_group = backend
            .context
            .device
            .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                label: Some("ofdbox-text-bind-group"),
                layout: backend.text_pipeline.layout(),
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
                        resource: edge_buffer.as_entire_binding(),
                    },
                    wgpu_lib::BindGroupEntry {
                        binding: 5,
                        resource: stop_buffer.as_entire_binding(),
                    },
                    wgpu_lib::BindGroupEntry {
                        binding: 6,
                        resource: clip_range_buffer.as_entire_binding(),
                    },
                ],
            });
        keep_bind_groups.push(bind_group);
        Some(keep_bind_groups.len() - 1)
    };

    let mut encoder = backend
        .context
        .device
        .create_command_encoder(&Default::default());
    atlas.flush(
        &backend.context.device,
        &backend.context.queue,
        &mut encoder,
    );
    drop(atlas);

    encode_clear(
        &mut encoder,
        &views[0],
        premultiplied_color(target.background),
    );
    backend
        .render_stats
        .clear_passes
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    backend
        .render_stats
        .render_passes
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    let mut scratch: Option<(wgpu_lib::Texture, wgpu_lib::TextureView)> = None;

    for op in &plan.ops {
        match op {
            PlanOp::Clear { dest, color } => {
                encode_clear(
                    &mut encoder,
                    &views[*dest],
                    wgpu_lib::Color {
                        r: f64::from(color[0]),
                        g: f64::from(color[1]),
                        b: f64::from(color[2]),
                        a: f64::from(color[3]),
                    },
                );
                backend
                    .render_stats
                    .clear_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .render_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PlanOp::PathRun { dest, layer, paths } => {
                backend
                    .render_stats
                    .runs
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .path_runs
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let mut path_data = Vec::with_capacity(paths.len() * 176);
                for index in paths {
                    let path = &plan.paths[*index];
                    for value in [path.start, path.count, path.rule, path.geometry] {
                        path_data.extend_from_slice(&value.to_ne_bytes());
                    }
                    for value in path.color {
                        path_data.extend_from_slice(&value.to_ne_bytes());
                    }
                    path_data.extend_from_slice(&path.width.to_ne_bytes());
                    for value in [path.clip_range_start, path.clip_range_count, path._clip_pad] {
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
                let path_buffer = create_data_buffer(
                    &backend.context.device,
                    "ofdbox-path-buffer",
                    &path_data,
                    wgpu_lib::BufferUsages::STORAGE,
                );
                let mut params_data = Vec::with_capacity(16);
                for value in [
                    width,
                    height,
                    u32::try_from(paths.len()).unwrap_or(u32::MAX),
                    1.0_f32.to_bits(),
                ] {
                    params_data.extend_from_slice(&value.to_ne_bytes());
                }
                let params_buffer = create_data_buffer(
                    &backend.context.device,
                    "ofdbox-path-params",
                    &params_data,
                    wgpu_lib::BufferUsages::STORAGE,
                );
                let bind_group =
                    backend
                        .context
                        .device
                        .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                            label: Some("ofdbox-path-bind-group"),
                            layout: &backend.layout,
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
                                        &views[*layer],
                                    ),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 4,
                                    resource: stop_buffer.as_entire_binding(),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 5,
                                    resource: clip_range_buffer.as_entire_binding(),
                                },
                            ],
                        });
                keep_buffers.push(path_buffer);
                keep_buffers.push(params_buffer);
                keep_bind_groups.push(bind_group);
                {
                    let mut pass =
                        encoder.begin_compute_pass(&wgpu_lib::ComputePassDescriptor::default());
                    pass.set_pipeline(&backend.pipeline);
                    pass.set_bind_group(0, keep_bind_groups.last().expect("path bind group"), &[]);
                    pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
                }
                backend
                    .render_stats
                    .compute_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .dispatches
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                encode_composite(
                    backend,
                    &mut encoder,
                    &slot_textures,
                    &views,
                    &edge_buffer,
                    &clip_range_buffer,
                    &mut keep_buffers,
                    &mut keep_bind_groups,
                    &mut scratch,
                    *dest,
                    *layer,
                    1.0,
                    BlendMode::Normal,
                    None,
                    0,
                    0,
                )?;
                backend
                    .render_stats
                    .render_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .draws
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PlanOp::DecorRun { dest, leaves } => {
                backend
                    .render_stats
                    .runs
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .decor_runs
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let attachment = Some(wgpu_lib::RenderPassColorAttachment {
                    view: &views[*dest],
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
                for leaf in leaves {
                    match leaf {
                        DecorLeaf::Text(text) => {
                            let Some(range) = text_ranges[text.id as usize].clone() else {
                                continue;
                            };
                            if range.is_empty() {
                                continue;
                            }
                            let Some(bind_group_index) = text_bind_group else {
                                continue;
                            };
                            pass.set_scissor_rect(0, 0, width, height);
                            pass.set_pipeline(backend.text_pipeline.pipeline());
                            pass.set_bind_group(0, &keep_bind_groups[bind_group_index], &[]);
                            pass.draw(0..6, range.clone());
                            backend
                                .render_stats
                                .draws
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        DecorLeaf::Image(image) => {
                            let tier = image_draw_tier(image);
                            let Some(cached) = backend.cached_image(&image.image, tier) else {
                                continue;
                            };
                            let mut params = Vec::with_capacity(64);
                            for value in [
                                width as f32,
                                height as f32,
                                image.origin[0],
                                image.origin[1],
                                image.x_axis[0],
                                image.x_axis[1],
                                image.y_axis[0],
                                image.y_axis[1],
                                image.alpha,
                            ] {
                                params.extend_from_slice(&value.to_ne_bytes());
                            }
                            for value in
                                [image.clip_range_start, image.clip_range_count, image.mode]
                            {
                                params.extend_from_slice(&value.to_ne_bytes());
                            }
                            for value in image.tint {
                                params.extend_from_slice(&value.to_ne_bytes());
                            }
                            let params_buffer = create_data_buffer(
                                &backend.context.device,
                                "ofdbox-image-params",
                                &params,
                                wgpu_lib::BufferUsages::UNIFORM,
                            );
                            keep_buffers.push(params_buffer);
                            let params_buffer = keep_buffers.last().expect("image params buffer");
                            let bind_group = backend.context.device.create_bind_group(
                                &wgpu_lib::BindGroupDescriptor {
                                    label: Some("ofdbox-image-bind-group"),
                                    layout: backend.image_pipeline.layout(),
                                    entries: &[
                                        wgpu_lib::BindGroupEntry {
                                            binding: 0,
                                            resource: params_buffer.as_entire_binding(),
                                        },
                                        wgpu_lib::BindGroupEntry {
                                            binding: 1,
                                            resource: wgpu_lib::BindingResource::TextureView(
                                                &cached.view,
                                            ),
                                        },
                                        wgpu_lib::BindGroupEntry {
                                            binding: 2,
                                            resource: wgpu_lib::BindingResource::Sampler(
                                                &backend.image_sampler,
                                            ),
                                        },
                                        wgpu_lib::BindGroupEntry {
                                            binding: 3,
                                            resource: edge_buffer.as_entire_binding(),
                                        },
                                        wgpu_lib::BindGroupEntry {
                                            binding: 4,
                                            resource: clip_range_buffer.as_entire_binding(),
                                        },
                                    ],
                                },
                            );
                            keep_images.push(cached);
                            keep_bind_groups.push(bind_group);
                            pass.set_scissor_rect(0, 0, width, height);
                            pass.set_pipeline(backend.image_pipeline.pipeline());
                            pass.set_bind_group(
                                0,
                                keep_bind_groups.last().expect("image bind group"),
                                &[],
                            );
                            pass.draw(0..6, 0..1);
                            backend
                                .render_stats
                                .draws
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                backend
                    .render_stats
                    .render_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PlanOp::Composite {
                dest,
                src,
                opacity,
                blend,
                mask,
                clip_range_start,
                clip_range_count,
            } => {
                encode_composite(
                    backend,
                    &mut encoder,
                    &slot_textures,
                    &views,
                    &edge_buffer,
                    &clip_range_buffer,
                    &mut keep_buffers,
                    &mut keep_bind_groups,
                    &mut scratch,
                    *dest,
                    *src,
                    *opacity,
                    *blend,
                    *mask,
                    *clip_range_start,
                    *clip_range_count,
                )?;
                backend
                    .render_stats
                    .render_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .draws
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PlanOp::MaskConvert {
                src,
                dest,
                mode,
                has_backdrop,
                transfer,
            } => {
                let mut params_data = Vec::with_capacity(16);
                for value in [
                    u32::from(*mode == SoftMaskMode::Luminosity),
                    u32::from(*has_backdrop),
                    0,
                    0,
                ] {
                    params_data.extend_from_slice(&value.to_ne_bytes());
                }
                let params_buffer = create_data_buffer(
                    &backend.context.device,
                    "ofdbox-mask-params",
                    &params_data,
                    wgpu_lib::BufferUsages::UNIFORM,
                );
                let mut transfer_data = Vec::with_capacity(256 * 4);
                for value in transfer.iter() {
                    transfer_data.extend_from_slice(&u32::from(*value).to_ne_bytes());
                }
                let transfer_buffer = create_data_buffer(
                    &backend.context.device,
                    "ofdbox-mask-transfer",
                    &transfer_data,
                    wgpu_lib::BufferUsages::STORAGE,
                );
                let bind_group =
                    backend
                        .context
                        .device
                        .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                            label: Some("ofdbox-mask-bind-group"),
                            layout: &backend.compositor.mask_layout,
                            entries: &[
                                wgpu_lib::BindGroupEntry {
                                    binding: 0,
                                    resource: params_buffer.as_entire_binding(),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu_lib::BindingResource::TextureView(&views[*src]),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 2,
                                    resource: transfer_buffer.as_entire_binding(),
                                },
                            ],
                        });
                keep_buffers.push(params_buffer);
                keep_buffers.push(transfer_buffer);
                keep_bind_groups.push(bind_group);
                let attachment = Some(wgpu_lib::RenderPassColorAttachment {
                    view: &views[*dest],
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu_lib::Operations {
                        load: wgpu_lib::LoadOp::Load,
                        store: wgpu_lib::StoreOp::Store,
                    },
                });
                let descriptor = wgpu_lib::RenderPassDescriptor {
                    label: Some("ofdbox-mask-pass"),
                    color_attachments: &[attachment],
                    ..Default::default()
                };
                let mut pass = encoder.begin_render_pass(&descriptor);
                pass.set_pipeline(&backend.compositor.mask_pipeline);
                pass.set_bind_group(0, keep_bind_groups.last().expect("mask bind group"), &[]);
                pass.set_scissor_rect(0, 0, width, height);
                pass.draw(0..6, 0..1);
                backend
                    .render_stats
                    .render_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .draws
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PlanOp::Blur {
                src,
                dest,
                sigma,
                horizontal,
                colorize,
            } => {
                let raw_sigma = sigma.max(0.0);
                let sigma = raw_sigma.max(0.0001_f32);
                let radius = if raw_sigma <= 0.0 {
                    0
                } else {
                    ((raw_sigma * 3.0).ceil() as i64).clamp(1, 1_048_576) as i32
                };
                let step = ((radius + 63) / 64).max(1);
                let mut params = Vec::with_capacity(48);
                for value in [
                    sigma,
                    radius as f32,
                    step as f32,
                    if colorize.is_some() { 1.0 } else { 0.0 },
                    if *horizontal { 1.0 } else { 0.0 },
                    if *horizontal { 0.0 } else { 1.0 },
                    width as f32,
                    height as f32,
                ] {
                    params.extend_from_slice(&value.to_ne_bytes());
                }
                let color = colorize
                    .as_ref()
                    .map(|color| color_float(color.clone()))
                    .unwrap_or([0.0; 4]);
                for value in color {
                    params.extend_from_slice(&value.to_ne_bytes());
                }
                let params_buffer = create_data_buffer(
                    &backend.context.device,
                    "ofdbox-blur-params",
                    &params,
                    wgpu_lib::BufferUsages::UNIFORM,
                );
                keep_buffers.push(params_buffer);
                let params_buffer = keep_buffers.last().expect("blur params buffer");
                let bind_group =
                    backend
                        .context
                        .device
                        .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                            label: Some("ofdbox-blur-bind-group"),
                            layout: &backend.compositor.blur_layout,
                            entries: &[
                                wgpu_lib::BindGroupEntry {
                                    binding: 0,
                                    resource: params_buffer.as_entire_binding(),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu_lib::BindingResource::TextureView(&views[*src]),
                                },
                            ],
                        });
                keep_bind_groups.push(bind_group);
                let attachment = Some(wgpu_lib::RenderPassColorAttachment {
                    view: &views[*dest],
                    depth_slice: None,
                    resolve_target: None,
                    ops: wgpu_lib::Operations {
                        load: wgpu_lib::LoadOp::Load,
                        store: wgpu_lib::StoreOp::Store,
                    },
                });
                let descriptor = wgpu_lib::RenderPassDescriptor {
                    label: Some("ofdbox-blur-pass"),
                    color_attachments: &[attachment],
                    ..Default::default()
                };
                let mut pass = encoder.begin_render_pass(&descriptor);
                pass.set_pipeline(&backend.compositor.blur_pipeline);
                pass.set_bind_group(0, keep_bind_groups.last().expect("blur bind group"), &[]);
                pass.set_scissor_rect(0, 0, width, height);
                pass.draw(0..6, 0..1);
                backend
                    .render_stats
                    .render_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .draws
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            PlanOp::KnockoutAccum {
                accum_src,
                accum_dest,
                child,
                coverage,
            } => {
                let bind_group =
                    backend
                        .context
                        .device
                        .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                            label: Some("ofdbox-knockout-bind-group"),
                            layout: &backend.compositor.knockout_layout,
                            entries: &[
                                wgpu_lib::BindGroupEntry {
                                    binding: 0,
                                    resource: wgpu_lib::BindingResource::TextureView(
                                        &views[*child],
                                    ),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 1,
                                    resource: wgpu_lib::BindingResource::TextureView(
                                        &views[*coverage],
                                    ),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 2,
                                    resource: wgpu_lib::BindingResource::TextureView(
                                        &views[*accum_src],
                                    ),
                                },
                                wgpu_lib::BindGroupEntry {
                                    binding: 3,
                                    resource: wgpu_lib::BindingResource::TextureView(
                                        &views[*accum_dest],
                                    ),
                                },
                            ],
                        });
                keep_bind_groups.push(bind_group);
                let mut pass =
                    encoder.begin_compute_pass(&wgpu_lib::ComputePassDescriptor::default());
                pass.set_pipeline(&backend.compositor.knockout_pipeline);
                pass.set_bind_group(
                    0,
                    keep_bind_groups.last().expect("knockout bind group"),
                    &[],
                );
                pass.dispatch_workgroups(width.div_ceil(8), height.div_ceil(8), 1);
                backend
                    .render_stats
                    .compute_passes
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                backend
                    .render_stats
                    .dispatches
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    let blit_bind_group =
        backend
            .context
            .device
            .create_bind_group(&wgpu_lib::BindGroupDescriptor {
                label: Some("ofdbox-blit-bind-group"),
                layout: &backend.compositor.blit_layout,
                entries: &[wgpu_lib::BindGroupEntry {
                    binding: 0,
                    resource: wgpu_lib::BindingResource::TextureView(&views[0]),
                }],
            });
    keep_bind_groups.push(blit_bind_group);
    let attachment = Some(wgpu_lib::RenderPassColorAttachment {
        view: target.view(),
        depth_slice: None,
        resolve_target: None,
        ops: wgpu_lib::Operations {
            load: wgpu_lib::LoadOp::Load,
            store: wgpu_lib::StoreOp::Store,
        },
    });
    let descriptor = wgpu_lib::RenderPassDescriptor {
        label: Some("ofdbox-blit-pass"),
        color_attachments: &[attachment],
        ..Default::default()
    };
    {
        let mut pass = encoder.begin_render_pass(&descriptor);
        pass.set_pipeline(&backend.compositor.blit_pipeline);
        pass.set_bind_group(0, keep_bind_groups.last().expect("blit bind group"), &[]);
        pass.set_scissor_rect(0, 0, width, height);
        pass.draw(0..6, 0..1);
    }
    backend
        .render_stats
        .render_passes
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    backend
        .render_stats
        .draws
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    Ok(EncodedFrame {
        encoder,
        resources: FrameResources {
            slot_textures,
            views,
            scratch,
            keep_buffers,
            keep_bind_groups,
            keep_images,
            width,
            height,
        },
    })
}

/// Renders a prepared command list entirely on the GPU.
pub(super) fn render_prepared(
    backend: &WgpuBackend,
    prepared: &Arc<PreparedScene>,
    target: &WgpuTarget,
    origin_px: (f64, f64),
) -> Result<(), RenderError> {
    let encoded = encode_prepared(backend, prepared, target, origin_px)?;
    backend.context.queue.submit([encoded.encoder.finish()]);
    backend
        .context
        .device
        .poll(wgpu_lib::PollType::wait_indefinitely())
        .map_err(|error| RenderError::Backend(format!("wgpu poll: {error}")))?;
    encoded.resources.recycle(backend.path_layer_pool.as_ref());
    Ok(())
}
