//! Backend-neutral prepared scene.
//!
//! A [`RenderPlan`] is a flat command list derived from a Fixed IR
//! [`Scene`](ofdbox_folio_ir::Scene). It resolves group transforms, emits an
//! explicit layer stack for clips and group opacity, and keeps paints and
//! resources in page space. Rendering backends can consume the same list
//! instead of walking the semantic scene tree themselves.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

use crate::RenderError;
use ofdbox_folio_ir::{
    BlendMode, Diagnostic, Element, FillRule, FontAsset, GlyphRun, Group, ImageAsset, LinkArea,
    Matrix, Page, PageInfo, Paint, Path, Point, Rect, Rgba, Scene, Size, SoftMaskMode, StrokePaint,
    TextLayer, TilingElement,
};

/// A drop shadow to draw beneath a command's content, in page space.
#[derive(Clone, Debug, PartialEq)]
pub struct ShadowPaint {
    /// Shadow colour, alpha included.
    pub color: Rgba,
    /// Offset from the drawn content, x to the right and y down, in millimetres.
    pub offset: (f64, f64),
    /// Blur radius in millimetres.
    pub blur: f64,
}

/// A clip path resolved into page space.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderClip {
    /// Clipping path in page space.
    pub path: Arc<Path>,
    /// Fill rule for the clip path.
    pub rule: FillRule,
    /// Transform from the path's local space to page space.
    pub transform: Matrix,
}

/// A soft mask flattened into page-space commands.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderMask {
    /// Commands whose rendered pixels provide mask coverage.
    pub commands: Vec<RenderCommand>,
    /// How rendered pixels are converted into coverage.
    pub mode: SoftMaskMode,
    /// Opaque backdrop colour for luminosity masks; `None` means black.
    pub backdrop: Option<Rgba>,
    /// Optional 256-entry transfer table; `None` means identity.
    pub transfer: Option<Vec<u8>>,
}

/// A tiling pattern cell flattened in pattern space for device-aware expansion.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderTiling {
    /// Commands for one pattern cell in pattern space.
    pub commands: Vec<RenderCommand>,
    /// Transform from pattern space to page space.
    pub transform: Matrix,
    /// Pattern bounding box in pattern space.
    pub bbox: Option<Rect>,
    /// Horizontal cell spacing in pattern space.
    pub cell_width: f64,
    /// Vertical cell spacing in pattern space.
    pub cell_height: f64,
    /// PDF tiling type (`1`, `2` or `3`).
    pub tiling_type: u8,
    /// Page-space bounds of the painted area, if known.
    pub paint_bounds: Option<Rect>,
    /// Page scene size.
    pub scene_size: Size,
    /// Conservative page-space bounds of the expanded pattern.
    pub bounds: Option<Rect>,
}

impl RenderTiling {
    /// Returns one pattern-space-to-device transform per visible tile.
    ///
    /// This compatibility wrapper returns an empty list when the visible cell
    /// count exceeds the renderer limit. Rendering callers should use
    /// [`Self::tile_device_transforms_checked`] to receive the explicit error.
    pub fn tile_device_transforms(&self, device: Matrix, width: u32, height: u32) -> Vec<Matrix> {
        self.tile_device_transforms_checked(device, width, height)
            .unwrap_or_default()
    }

    /// Returns one pattern-space-to-device transform per visible tile.
    ///
    /// Only cells intersecting both the painted area and the target viewport
    /// are returned. Extremely dense patterns fail explicitly instead of
    /// silently dropping cells.
    pub fn tile_device_transforms_checked(
        &self,
        device: Matrix,
        width: u32,
        height: u32,
    ) -> Result<Vec<Matrix>, RenderError> {
        const MAX_TILING_CELLS: u64 = 262_144;
        let Some(bbox) = self.bbox else {
            return Ok(vec![self.transform.then(device)]);
        };
        let Some(inverse) = self.transform.invert() else {
            return Ok(vec![self.transform.then(device)]);
        };
        let mut area = match self.paint_bounds {
            Some(bounds) if bounds.width > 0.0 && bounds.height > 0.0 => {
                inverse.transform_rect(bounds)
            }
            _ => inverse.transform_rect(Rect::new(
                0.0,
                0.0,
                self.scene_size.width,
                self.scene_size.height,
            )),
        };
        let full = self.transform.then(device);
        if let Some(inverse_full) = full.invert() {
            let visible = inverse_full.transform_rect(Rect::new(
                0.0,
                0.0,
                f64::from(width),
                f64::from(height),
            ));
            let left = area.x.max(visible.x);
            let top = area.y.max(visible.y);
            let right = (area.x + area.width).min(visible.x + visible.width);
            let bottom = (area.y + area.height).min(visible.y + visible.height);
            if right <= left || bottom <= top {
                return Ok(Vec::new());
            }
            area = Rect::new(left, top, right - left, bottom - top);
        }
        if !(area.width > 0.0 && area.height > 0.0)
            || !(self.cell_width > 1.0e-6 && self.cell_height > 1.0e-6)
        {
            return Ok(vec![self.transform.then(device)]);
        }
        let columns_start = ((area.x - bbox.right()) / self.cell_width).floor() as i64;
        let columns_end = ((area.x + area.width - bbox.x) / self.cell_width).ceil() as i64;
        let rows_start = ((area.y - bbox.bottom()) / self.cell_height).floor() as i64;
        let rows_end = ((area.y + area.height - bbox.y) / self.cell_height).ceil() as i64;
        let columns = columns_end - columns_start;
        let rows = rows_end - rows_start;
        if columns <= 0 || rows <= 0 {
            return Ok(Vec::new());
        }
        let cell_count = (columns as u128).saturating_mul(rows as u128);
        if cell_count > u128::from(MAX_TILING_CELLS) {
            return Err(RenderError::Backend(format!(
                "tiling pattern requires {cell_count} visible cells (limit {MAX_TILING_CELLS})"
            )));
        }
        let full = self.transform.then(device);
        let mut transforms = Vec::with_capacity(
            (columns_end - columns_start) as usize * (rows_end - rows_start) as usize,
        );
        let base_origin = full.transform_point(Point::new(0.0, 0.0));
        let base_origin_x = base_origin.x.round();
        let base_origin_y = base_origin.y.round();
        let step_x = (full.a * self.cell_width, full.b * self.cell_width);
        let step_y = (full.c * self.cell_height, full.d * self.cell_height);
        let snapped_step_x = (step_x.0.round(), step_x.1.round());
        let snapped_step_y = (step_y.0.round(), step_y.1.round());
        let type3 = if self.tiling_type == 3 {
            Some(Matrix::new(
                snapped_step_x.0 / self.cell_width,
                snapped_step_x.1 / self.cell_width,
                snapped_step_y.0 / self.cell_height,
                snapped_step_y.1 / self.cell_height,
                0.0,
                0.0,
            ))
        } else {
            None
        };
        for row in rows_start..rows_end {
            for column in columns_start..columns_end {
                let transform = match self.tiling_type {
                    2 => {
                        let origin = full.transform_point(Point::new(
                            column as f64 * self.cell_width,
                            row as f64 * self.cell_height,
                        ));
                        Matrix::new(
                            full.a,
                            full.b,
                            full.c,
                            full.d,
                            origin.x.round(),
                            origin.y.round(),
                        )
                    }
                    3 => {
                        let linear = type3.as_ref().expect("type 3 linear transform");
                        let origin_x = base_origin_x
                            + column as f64 * snapped_step_x.0
                            + row as f64 * snapped_step_y.0;
                        let origin_y = base_origin_y
                            + column as f64 * snapped_step_x.1
                            + row as f64 * snapped_step_y.1;
                        Matrix::new(linear.a, linear.b, linear.c, linear.d, origin_x, origin_y)
                    }
                    _ => {
                        let origin = full.transform_point(Point::new(
                            column as f64 * self.cell_width,
                            row as f64 * self.cell_height,
                        ));
                        Matrix::new(full.a, full.b, full.c, full.d, origin.x, origin.y)
                    }
                };
                transforms.push(transform);
            }
        }
        Ok(transforms)
    }
}

/// One command in a prepared scene.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum RenderCommand {
    /// Begin an isolated layer with an optional clip, opacity and blend mode.
    PushLayer {
        /// Clip path in page space, if the group was clipped.
        clip: Option<RenderClip>,
        /// Layer opacity in `0.0..=1.0`.
        opacity: f32,
        /// Blend mode applied when compositing the layer.
        blend: BlendMode,
        /// Whether the layer is isolated from its backdrop.
        isolated: bool,
        /// Soft mask applied to the layer, if any.
        mask: Option<RenderMask>,
    },
    /// End the most recently pushed layer.
    PopLayer,
    /// Draw a knockout transparency group whose top-level elements are listed separately.
    DrawKnockoutGroup {
        /// Clip path in page space, if the group was clipped.
        clip: Option<RenderClip>,
        /// Group opacity in `0.0..=1.0`.
        opacity: f32,
        /// Blend mode applied when compositing the group.
        blend: BlendMode,
        /// Whether the group's initial backdrop is transparent.
        isolated: bool,
        /// Soft mask applied to the group, if any.
        mask: Option<RenderMask>,
        /// Flattened command lists for each top-level group element.
        children: Vec<Vec<RenderCommand>>,
    },
    /// Draw a tiling pattern expanded against the device pixel grid.
    DrawTiling {
        /// Pattern cell template and replication parameters.
        tiling: Arc<RenderTiling>,
    },
    /// Fill a path.
    FillPath {
        /// Path in local space.
        path: Arc<Path>,
        /// Transform from local to page space.
        transform: Matrix,
        /// Fill paint.
        paint: Paint,
        /// Fill rule.
        rule: FillRule,
        /// Page-space bounds.
        bounds: Rect,
        /// Shadow to draw beneath the fill.
        shadow: Option<ShadowPaint>,
    },
    /// Stroke a path.
    StrokePath {
        /// Path in local space.
        path: Arc<Path>,
        /// Transform from local to page space.
        transform: Matrix,
        /// Stroke paint and style.
        stroke: StrokePaint,
        /// Page-space bounds.
        bounds: Rect,
        /// Shadow to draw beneath the stroke.
        shadow: Option<ShadowPaint>,
    },
    /// Draw an image.
    DrawImage {
        /// Image resource.
        image: Arc<ImageAsset>,
        /// Image rectangle in local space.
        rect: Rect,
        /// Transform from local to page space.
        transform: Matrix,
        /// Image opacity in `0.0..=1.0`.
        alpha: f32,
        /// Page-space bounds.
        bounds: Rect,
        /// Shadow to draw beneath the picture.
        shadow: Option<ShadowPaint>,
    },
    /// Draw a shaped text run.
    DrawText {
        /// Font resource.
        font: Arc<FontAsset>,
        /// Font size in millimetres.
        font_size: f64,
        /// Transform from text local space to page space.
        transform: Matrix,
        /// Positioned glyphs and character mapping.
        run: Arc<GlyphRun>,
        /// Fill paint.
        fill: Option<Paint>,
        /// Stroke paint and style.
        stroke: Option<StrokePaint>,
        /// Page-space bounds.
        bounds: Rect,
        /// Shadow to draw beneath the glyphs.
        shadow: Option<ShadowPaint>,
    },
    /// Draw a group whose children cast one shared drop shadow.
    ShadowGroup {
        /// Shadow parameters in page space.
        shadow: ShadowPaint,
        /// Group commands rendered once as the shadow silhouette and once normally.
        children: Vec<RenderCommand>,
        /// Page-space bounds including the shadow offset and blur.
        bounds: Rect,
    },
}

/// A page-sized, backend-neutral command list.
#[derive(Clone, Debug, PartialEq)]
pub struct RenderPlan {
    /// Page display size, in millimetres.
    pub size: Size,
    /// Flattened commands in painting order.
    pub commands: Vec<RenderCommand>,
    /// Conservative page-space bounds of the whole plan.
    pub bounds: Option<Rect>,
    /// Page-space tile index used for candidate lookup.
    index: HashMap<(i32, i32), Vec<usize>>,
}

impl RenderPlan {
    /// Builds a command list with no spatial index, used for offscreen mask passes.
    pub fn from_commands(commands: Vec<RenderCommand>) -> Self {
        let mut bounds = None;
        for command in &commands {
            if let Some(command_bounds) = command.bounds() {
                bounds = Some(bounds.map_or(command_bounds, |current: Rect| {
                    rect_union(current, command_bounds)
                }));
            }
        }
        Self {
            size: Size::new(0.0, 0.0),
            commands,
            bounds,
            index: HashMap::new(),
        }
    }

    /// Resolves a Fixed IR scene into a prepared command list.
    pub fn from_scene(scene: &Scene) -> Self {
        let mut commands = Vec::new();
        walk_group(&scene.root, Matrix::IDENTITY, &mut commands);
        let mut bounds = None;
        for command in &commands {
            if let Some(command_bounds) = command.bounds() {
                bounds = Some(bounds.map_or(command_bounds, |current: Rect| {
                    rect_union(current, command_bounds)
                }));
            }
        }
        let bounds = bounds.or_else(|| {
            (scene.size.is_valid() && !scene.size.is_empty()).then_some(Rect::new(
                0.0,
                0.0,
                scene.size.width,
                scene.size.height,
            ))
        });
        let index = build_index(&commands);
        Self {
            size: scene.size,
            commands,
            bounds,
            index,
        }
    }

    /// Conservative per-side capture margin needed to keep shadows continuous
    /// across tiles at the given DPI.
    ///
    /// The value accounts for every shadow offset and blur in the plan, using
    /// the same `3 * sigma` blur radius the renderers use, plus one spare pixel.
    /// Use it with `WgpuBackend::create_capture_with_margin` when rendering
    /// fixed-size tiles.
    pub fn shadow_margin_px(&self, dpi: f64) -> u32 {
        if !(dpi.is_finite() && dpi > 0.0) {
            return 0;
        }
        let scale = dpi / 25.4;
        let mut margin = 0.0_f64;
        collect_shadow_margin(&self.commands, scale, &mut margin);
        if !(margin.is_finite() && margin > 0.0) {
            return 0;
        }
        (margin.ceil() + 1.0).clamp(0.0, f64::from(u32::MAX)) as u32
    }

    /// Number of emitted commands.
    pub fn len(&self) -> usize {
        self.commands.len()
    }

    /// Whether the scene contains no commands.
    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
    }

    /// Command indices whose bounds intersect the page-space rectangle.
    pub fn candidate_commands(&self, rect: Rect) -> Vec<usize> {
        if self.index.is_empty() {
            return self
                .commands
                .iter()
                .enumerate()
                .filter_map(|(index, command)| command.bounds().map(|_| index))
                .collect();
        }
        let x0 = (rect.x / CELL_MM).floor() as i32;
        let y0 = (rect.y / CELL_MM).floor() as i32;
        let x1 = (rect.right() / CELL_MM).floor() as i32;
        let y1 = (rect.bottom() / CELL_MM).floor() as i32;
        let mut candidates = Vec::new();
        for y in y0..=y1 {
            for x in x0..=x1 {
                if let Some(indices) = self.index.get(&(x, y)) {
                    candidates.extend_from_slice(indices);
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        candidates
    }
}

impl RenderCommand {
    /// Page-space bounds of this command, if it draws something.
    pub fn bounds(&self) -> Option<Rect> {
        match self {
            Self::FillPath { bounds, .. }
            | Self::StrokePath { bounds, .. }
            | Self::DrawImage { bounds, .. }
            | Self::DrawText { bounds, .. }
            | Self::ShadowGroup { bounds, .. } => Some(*bounds),
            Self::DrawKnockoutGroup { children, .. } => children
                .iter()
                .filter_map(|child| commands_bounds(child))
                .reduce(rect_union),
            Self::DrawTiling { tiling } => tiling.bounds,
            Self::PushLayer { .. } | Self::PopLayer => None,
        }
    }
}

/// Accumulates the largest shadow reach in device pixels.
fn collect_shadow_margin(commands: &[RenderCommand], scale: f64, margin: &mut f64) {
    for command in commands {
        match command {
            RenderCommand::FillPath { shadow, .. }
            | RenderCommand::StrokePath { shadow, .. }
            | RenderCommand::DrawImage { shadow, .. }
            | RenderCommand::DrawText { shadow, .. } => {
                if let Some(shadow) = shadow {
                    shadow_margin_for(shadow, scale, margin);
                }
            }
            RenderCommand::ShadowGroup {
                shadow, children, ..
            } => {
                shadow_margin_for(shadow, scale, margin);
                collect_shadow_margin(children, scale, margin);
            }
            RenderCommand::DrawKnockoutGroup { children, .. } => {
                for child in children {
                    collect_shadow_margin(child, scale, margin);
                }
            }
            RenderCommand::DrawTiling { tiling } => {
                collect_shadow_margin(&tiling.commands, scale, margin);
            }
            RenderCommand::PushLayer { .. } | RenderCommand::PopLayer => {}
        }
    }
}

fn shadow_margin_for(shadow: &ShadowPaint, scale: f64, margin: &mut f64) {
    if !(shadow.blur.is_finite()
        && shadow.blur >= 0.0
        && shadow.offset.0.is_finite()
        && shadow.offset.1.is_finite())
    {
        return;
    }
    let offset = shadow.offset.0.abs().max(shadow.offset.1.abs());
    let reach = (offset + 3.0 * shadow.blur) * scale;
    if reach.is_finite() {
        *margin = margin.max(reach);
    }
}

/// Rewrites a prepared command list into opaque-white geometry coverage commands.
pub(crate) fn coverage_commands(commands: &[RenderCommand]) -> Vec<RenderCommand> {
    let white = Paint::Color(Rgba::WHITE);
    commands
        .iter()
        .flat_map(|command| match command {
            RenderCommand::ShadowGroup { children, .. } => coverage_commands(children),
            other => vec![coverage_single(other, &white)],
        })
        .collect()
}

fn coverage_single(command: &RenderCommand, white: &Paint) -> RenderCommand {
    match command {
        RenderCommand::ShadowGroup { .. } => {
            unreachable!("shadow groups are flattened before coverage conversion")
        }
        RenderCommand::PushLayer { clip, mask, .. } => RenderCommand::PushLayer {
            clip: clip.clone(),
            opacity: 1.0,
            blend: BlendMode::Normal,
            isolated: true,
            mask: mask.clone(),
        },
        RenderCommand::PopLayer => RenderCommand::PopLayer,
        RenderCommand::DrawKnockoutGroup {
            clip,
            mask,
            children,
            ..
        } => RenderCommand::DrawKnockoutGroup {
            clip: clip.clone(),
            opacity: 1.0,
            blend: BlendMode::Normal,
            isolated: true,
            mask: mask.clone(),
            children: children
                .iter()
                .map(|child| coverage_commands(child))
                .collect(),
        },
        RenderCommand::DrawTiling { tiling } => RenderCommand::DrawTiling {
            tiling: Arc::new(RenderTiling {
                commands: coverage_commands(&tiling.commands),
                ..tiling.as_ref().clone()
            }),
        },
        RenderCommand::FillPath {
            path,
            transform,
            rule,
            bounds,
            ..
        } => RenderCommand::FillPath {
            path: Arc::clone(path),
            transform: *transform,
            paint: (*white).clone(),
            rule: *rule,
            bounds: *bounds,
            shadow: None,
        },
        RenderCommand::StrokePath {
            path,
            transform,
            stroke,
            bounds,
            ..
        } => RenderCommand::StrokePath {
            path: Arc::clone(path),
            transform: *transform,
            stroke: StrokePaint {
                paint: (*white).clone(),
                style: stroke.style.clone(),
            },
            bounds: *bounds,
            shadow: None,
        },
        RenderCommand::DrawImage {
            image,
            rect,
            transform,
            bounds,
            ..
        } => RenderCommand::DrawImage {
            image: Arc::clone(image),
            rect: *rect,
            transform: *transform,
            alpha: 1.0,
            bounds: *bounds,
            shadow: None,
        },
        RenderCommand::DrawText {
            font,
            font_size,
            transform,
            run,
            fill,
            stroke,
            bounds,
            ..
        } => RenderCommand::DrawText {
            font: Arc::clone(font),
            font_size: *font_size,
            transform: *transform,
            run: Arc::clone(run),
            fill: fill.as_ref().map(|_| (*white).clone()),
            stroke: stroke.as_ref().map(|stroke| StrokePaint {
                paint: (*white).clone(),
                style: stroke.style.clone(),
            }),
            bounds: *bounds,
            shadow: None,
        },
    }
}

/// Whether a page-space rectangle intersects a device-space target.
pub(crate) fn bounds_visible(bounds: Rect, device: Matrix, width: u32, height: u32) -> bool {
    let rect = device.transform_rect(bounds);
    rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
        && rect.right() > 0.0
        && rect.bottom() > 0.0
        && rect.x < f64::from(width)
        && rect.y < f64::from(height)
}

const CELL_MM: f64 = 64.0;

fn build_index(commands: &[RenderCommand]) -> HashMap<(i32, i32), Vec<usize>> {
    let mut index = HashMap::new();
    for (command_index, command) in commands.iter().enumerate() {
        let Some(bounds) = command.bounds() else {
            continue;
        };
        let x0 = (bounds.x / CELL_MM).floor() as i32;
        let y0 = (bounds.y / CELL_MM).floor() as i32;
        let x1 = (bounds.right() / CELL_MM).floor() as i32;
        let y1 = (bounds.bottom() / CELL_MM).floor() as i32;
        let cells = (i64::from(x1 - x0 + 1) * i64::from(y1 - y0 + 1)).max(0);
        if cells > 4096 {
            continue;
        }
        for y in y0..=y1 {
            for x in x0..=x1 {
                index
                    .entry((x, y))
                    .or_insert_with(Vec::new)
                    .push(command_index);
            }
        }
    }
    index
}

fn commands_bounds(commands: &[RenderCommand]) -> Option<Rect> {
    commands
        .iter()
        .filter_map(|command| command.bounds())
        .reduce(rect_union)
}

fn rect_union(a: Rect, b: Rect) -> Rect {
    let x0 = a.x.min(b.x);
    let y0 = a.y.min(b.y);
    let x1 = a.right().max(b.right());
    let y1 = a.bottom().max(b.bottom());
    Rect::new(x0, y0, x1 - x0, y1 - y0)
}

fn uniform_scale(matrix: Matrix) -> f64 {
    (matrix.a * matrix.d - matrix.b * matrix.c).abs().sqrt()
}

fn path_bounds(path: &Path, transform: Matrix, stroke_width: f64, miter_limit: f64) -> Rect {
    let Some(local) = path.bounds() else {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    };
    let rect = transform.transform_rect(local);
    if stroke_width > 0.0 {
        let padding = stroke_width * uniform_scale(transform) * 0.5 * miter_limit.max(1.0);
        Rect::new(
            rect.x - padding,
            rect.y - padding,
            rect.width + padding * 2.0,
            rect.height + padding * 2.0,
        )
    } else {
        rect
    }
}

fn image_bounds(image: &ofdbox_folio_ir::ImageElement, transform: Matrix) -> Rect {
    let width = if image.rect.width.is_finite() && image.rect.width > 0.0 {
        image.rect.width
    } else {
        f64::from(image.image.pixel_width)
    };
    let height = if image.rect.height.is_finite() && image.rect.height > 0.0 {
        image.rect.height
    } else {
        f64::from(image.image.pixel_height)
    };
    transform.transform_rect(Rect::new(image.rect.x, image.rect.y, width, height))
}

fn text_bounds(text: &ofdbox_folio_ir::TextElement, transform: Matrix) -> Rect {
    if text.run.glyphs.is_empty() {
        return Rect::new(0.0, 0.0, 0.0, 0.0);
    }
    let height = text.font_size.max(0.1);
    let face = (text.font_size.is_finite() && text.font_size > 0.0)
        .then(|| ttf_parser::Face::parse(text.font.data(), text.font.face_index()).ok())
        .flatten();
    let scale = face.as_ref().and_then(|face| {
        let units = face.units_per_em();
        (units > 0).then_some(text.font_size / f64::from(units))
    });
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for glyph in &text.run.glyphs {
        // Advance widths alone under-report ink: the last glyph often has a zero advance in
        // shaped runs, and glyphs can overhang their advance box. Use the ink box when the
        // font provides one so render culling never drops the visible part of a tile.
        let ink = if let (Some(face), Some(scale)) = (face.as_ref(), scale)
            && let Ok(id) = u16::try_from(glyph.id)
            && let Some(rect) = face.glyph_bounding_box(ttf_parser::GlyphId(id))
        {
            let x0 = glyph.x + f64::from(rect.x_min) * scale;
            let y0 = glyph.y - f64::from(rect.y_max) * scale;
            let x1 = glyph.x + f64::from(rect.x_max) * scale;
            let y1 = glyph.y - f64::from(rect.y_min) * scale;
            Some((x0.min(x1), y0.min(y1), x0.max(x1), y0.max(y1)))
        } else {
            None
        };
        let (x0, y0, x1, y1) = ink.unwrap_or((
            glyph.x,
            glyph.y - height,
            glyph.x + glyph.advance.max(height),
            glyph.y + height * 0.2,
        ));
        min_x = min_x.min(x0);
        max_x = max_x.max(x1);
        min_y = min_y.min(y0);
        max_y = max_y.max(y1);
    }
    let stroke_margin = text.stroke.as_ref().map_or(0.0, |stroke| {
        if stroke.style.width.is_finite() && stroke.style.width > 0.0 {
            stroke.style.width * (stroke.style.miter_limit.max(2.0) * 0.5 + 0.5)
        } else {
            0.0
        }
    });
    let margin = height * 0.1 + stroke_margin;
    let bounds = Rect::new(
        min_x - margin,
        min_y - margin,
        (max_x - min_x) + margin * 2.0,
        (max_y - min_y) + margin * 2.0,
    );
    transform.transform_rect(bounds)
}

/// Small LRU cache for page snapshots.
pub struct PageSnapshotCache {
    entries: std::collections::HashMap<usize, Arc<PageSnapshot>>,
    order: VecDeque<usize>,
    capacity: usize,
}

impl PageSnapshotCache {
    /// Creates a cache holding at most `capacity` pages.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: std::collections::HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    /// Returns a cached snapshot and marks it recently used.
    pub fn get(&mut self, page: usize) -> Option<Arc<PageSnapshot>> {
        let snapshot = Arc::clone(self.entries.get(&page)?);
        self.order.retain(|value| *value != page);
        self.order.push_back(page);
        Some(snapshot)
    }

    /// Inserts a snapshot, evicting the least recently used one.
    pub fn insert(&mut self, page: usize, snapshot: Arc<PageSnapshot>) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.insert(page, snapshot).is_some() {
            self.order.retain(|value| *value != page);
        }
        self.order.push_back(page);
        while self.entries.len() > self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
    }

    /// Drops all snapshots.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// Number of cached snapshots.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no snapshot is cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

type DevicePlanKey = (usize, u64, u64, u64, u32, u32);

/// LRU cache for per-DPI/tile DevicePlans.
pub struct DevicePlanCache {
    entries: HashMap<DevicePlanKey, Arc<DevicePlan>>,
    order: VecDeque<DevicePlanKey>,
    capacity: usize,
}

impl Default for DevicePlanCache {
    fn default() -> Self {
        Self::new(4)
    }
}

impl DevicePlanCache {
    /// Creates a cache holding at most `capacity` device plans.
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity,
        }
    }

    /// Returns the cached device plan or culls and stores a new one.
    pub fn get_or_build(
        &mut self,
        plan: &RenderPlan,
        dpi: f64,
        origin_px: (f64, f64),
        width: u32,
        height: u32,
    ) -> Arc<DevicePlan> {
        let key = (
            plan as *const RenderPlan as usize,
            dpi.to_bits(),
            origin_px.0.to_bits(),
            origin_px.1.to_bits(),
            width,
            height,
        );
        if let Some(device) = self.entries.get(&key) {
            let device = Arc::clone(device);
            self.order.retain(|value| *value != key);
            self.order.push_back(key);
            return device;
        }
        if self.capacity == 0 {
            return Arc::new(DevicePlan::new(plan, dpi, origin_px, width, height));
        }
        let device = Arc::new(DevicePlan::new(plan, dpi, origin_px, width, height));
        while self.entries.len() >= self.capacity {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.entries.remove(&oldest);
        }
        self.entries.insert(key, Arc::clone(&device));
        self.order.push_back(key);
        device
    }

    /// Drops all cached plans.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    /// Number of cached plans.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether no plan is cached.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// A RenderPlan culled for one DPI / tile.
#[derive(Clone, Debug)]
pub struct DevicePlan {
    /// Target width in pixels.
    pub width: u32,
    /// Target height in pixels.
    pub height: u32,
    /// Tile origin in whole-page device pixels.
    pub origin_px: (f64, f64),
    /// DPI used to build the plan.
    pub dpi: f64,
    visible: Vec<bool>,
}

impl DevicePlan {
    /// Culls a plan to the target tile.
    pub fn new(
        plan: &RenderPlan,
        dpi: f64,
        origin_px: (f64, f64),
        width: u32,
        height: u32,
    ) -> Self {
        let k = dpi / 25.4;
        let device = Matrix::scale(k, k).then(Matrix::translate(-origin_px.0, -origin_px.1));
        let page_rect = Rect::new(
            origin_px.0 / k,
            origin_px.1 / k,
            f64::from(width) / k,
            f64::from(height) / k,
        );
        let candidates = plan.candidate_commands(page_rect);
        let mut visible = vec![true; plan.commands.len()];
        for (index, command) in plan.commands.iter().enumerate() {
            if command.bounds().is_some() {
                visible[index] = false;
            }
        }
        for index in candidates {
            if let Some(command) = plan.commands.get(index)
                && let Some(bounds) = command.bounds()
                && bounds_visible(bounds, device, width, height)
            {
                visible[index] = true;
            }
        }
        Self {
            width,
            height,
            origin_px,
            dpi,
            visible,
        }
    }

    /// Whether the command at `index` intersects this tile.
    pub fn is_visible(&self, index: usize) -> bool {
        self.visible.get(index).copied().unwrap_or(false)
    }

    /// Number of commands in the source plan.
    pub fn len(&self) -> usize {
        self.visible.len()
    }

    /// Whether the source plan is empty.
    pub fn is_empty(&self) -> bool {
        self.visible.is_empty()
    }

    /// The device transform for this tile.
    pub fn device(&self) -> Matrix {
        let k = self.dpi / 25.4;
        Matrix::scale(k, k).then(Matrix::translate(-self.origin_px.0, -self.origin_px.1))
    }
}

/// Alias kept for the previous display-list name.
pub type PreparedScene = RenderPlan;
/// Alias kept for the previous command name.
pub type PreparedCommand = RenderCommand;
/// Alias kept for the previous clip name.
pub type PreparedClip = RenderClip;

/// Immutable page data crossing the parse/render boundary.
#[derive(Clone, Debug)]
pub struct PageSnapshot {
    /// Page information.
    pub info: PageInfo,
    /// Backend-neutral render plan.
    pub plan: Arc<RenderPlan>,
    /// Text layer for selection, search and hit testing.
    pub text: Arc<TextLayer>,
    /// Link areas.
    pub links: Arc<[LinkArea]>,
    /// Page diagnostics.
    pub diagnostics: Vec<Diagnostic>,
}

impl PageSnapshot {
    /// Builds a snapshot, consuming the page so parser-owned state cannot cross threads.
    pub fn from_page(page: Page) -> Self {
        let plan = if page.templates.is_empty() {
            Arc::new(RenderPlan::from_scene(&page.content))
        } else {
            Arc::new(RenderPlan::from_scene(&page.composed_scene()))
        };
        Self {
            info: page.info,
            plan,
            text: Arc::new(page.text),
            links: page.links.into(),
            diagnostics: page.content.diagnostics,
        }
    }

    /// Builds a snapshot from a borrowed page.
    pub fn from_page_ref(page: &Page) -> Self {
        let plan = if page.templates.is_empty() {
            Arc::new(RenderPlan::from_scene(&page.content))
        } else {
            Arc::new(RenderPlan::from_scene(&page.composed_scene()))
        };
        Self {
            info: page.info.clone(),
            plan,
            text: Arc::new(page.text.clone()),
            links: page.links.clone().into(),
            diagnostics: page.content.diagnostics.clone(),
        }
    }

    /// Builds a render-only snapshot from an already parsed plan.
    ///
    /// Text and links are intentionally empty; readers that need them should
    /// keep their own document session and use this only for rendering.
    pub fn from_plan(plan: Arc<RenderPlan>) -> Self {
        Self {
            info: PageInfo::default(),
            plan,
            text: Arc::new(TextLayer::default()),
            links: Arc::from([]),
            diagnostics: Vec::new(),
        }
    }

    /// The render plan.
    pub fn plan(&self) -> &RenderPlan {
        &self.plan
    }
}

fn tiling_bounds(tiling: &TilingElement) -> Option<Rect> {
    tiling.paint_bounds.or_else(|| {
        Some(Rect::new(
            0.0,
            0.0,
            tiling.scene_size.width,
            tiling.scene_size.height,
        ))
    })
}

fn walk_group(group: &Group, parent: Matrix, commands: &mut Vec<RenderCommand>) {
    let transform = group.transform.then(parent);
    if let Some(shadow) = &group.shadow {
        // The shadow of a group is the union of everything the group paints.
        // Keep the group commands as one shadowed unit so backends render one
        // silhouette instead of darkening overlaps child by child.
        let mut inner = Vec::new();
        walk_group_body(group, transform, &mut inner);
        let scale = (transform.a * transform.d - transform.b * transform.c)
            .abs()
            .sqrt();
        let paint = ShadowPaint {
            color: shadow.color.clone(),
            offset: (
                transform.a * shadow.offset.0 + transform.c * shadow.offset.1,
                transform.b * shadow.offset.0 + transform.d * shadow.offset.1,
            ),
            blur: shadow.blur * scale,
        };
        if let Some(children_bounds) = commands_bounds(&inner) {
            let blur = 3.0 * paint.blur;
            let pad_x = paint.offset.0.abs() + blur;
            let pad_y = paint.offset.1.abs() + blur;
            let bounds = Rect::new(
                children_bounds.x - pad_x,
                children_bounds.y - pad_y,
                children_bounds.width + 2.0 * pad_x,
                children_bounds.height + 2.0 * pad_y,
            );
            commands.push(RenderCommand::ShadowGroup {
                shadow: paint,
                children: inner,
                bounds,
            });
        } else {
            commands.append(&mut inner);
        }
        return;
    }
    walk_group_body(group, transform, commands);
}

/// Emit the commands of a group's children, between its layer markers.
fn walk_group_body(group: &Group, transform: Matrix, commands: &mut Vec<RenderCommand>) {
    if let Some(tiling) = &group.tiling {
        let cell_group = Group {
            transform: Matrix::IDENTITY,
            clip: tiling.bbox_clip.clone(),
            isolated: tiling.isolated,
            children: tiling.children.clone(),
            ..Group::default()
        };
        let mut cell_commands = Vec::new();
        walk_group(&cell_group, Matrix::IDENTITY, &mut cell_commands);
        if !cell_commands.is_empty() {
            commands.push(RenderCommand::DrawTiling {
                tiling: Arc::new(RenderTiling {
                    commands: cell_commands,
                    transform: tiling.transform.then(transform),
                    bbox: tiling.bbox,
                    cell_width: tiling.cell_width,
                    cell_height: tiling.cell_height,
                    tiling_type: tiling.tiling_type,
                    paint_bounds: tiling.paint_bounds,
                    scene_size: tiling.scene_size,
                    bounds: tiling_bounds(tiling),
                }),
            });
        }
        return;
    }
    let mask = group.mask.as_ref().map(|mask| {
        let mut mask_commands = Vec::new();
        walk_group(&mask.group, transform, &mut mask_commands);
        RenderMask {
            commands: mask_commands,
            mode: mask.mode,
            backdrop: mask.backdrop.clone(),
            transfer: mask.transfer.clone(),
        }
    });
    let clip = group.clip.as_ref().map(|clip| RenderClip {
        path: Arc::clone(&clip.path),
        rule: clip.rule,
        transform,
    });
    if group.knockout {
        let mut children = Vec::with_capacity(group.children.len());
        for element in &group.children {
            let mut child_commands = Vec::new();
            walk_element(element, transform, &mut child_commands);
            if !child_commands.is_empty() {
                children.push(child_commands);
            }
        }
        if !children.is_empty() {
            commands.push(RenderCommand::DrawKnockoutGroup {
                clip,
                opacity: group.opacity.clamp(0.0, 1.0),
                blend: group.blend,
                isolated: group.isolated,
                mask,
                children,
            });
        }
        return;
    }
    let layered = clip.is_some()
        || group.opacity < 1.0
        || group.blend != BlendMode::Normal
        || group.isolated
        || mask.is_some();
    if layered {
        commands.push(RenderCommand::PushLayer {
            clip,
            opacity: group.opacity.clamp(0.0, 1.0),
            blend: group.blend,
            isolated: group.isolated,
            mask,
        });
    }
    for element in &group.children {
        walk_element(element, transform, commands);
    }
    if layered {
        commands.push(RenderCommand::PopLayer);
    }
}

fn walk_element(element: &Element, transform: Matrix, commands: &mut Vec<RenderCommand>) {
    match element {
        Element::Group(child) => walk_group(child, transform, commands),
        Element::Path(path) => {
            let transform = path.transform.then(transform);
            if let Some(paint) = &path.fill {
                commands.push(RenderCommand::FillPath {
                    path: Arc::clone(&path.path),
                    transform,
                    paint: paint.clone(),
                    rule: path.rule,
                    bounds: path_bounds(&path.path, transform, 0.0, 1.0),
                    shadow: None,
                });
            }
            if let Some(stroke) = &path.stroke {
                let miter_limit = if matches!(stroke.style.join, ofdbox_folio_ir::LineJoin::Miter) {
                    stroke.style.miter_limit.max(1.0)
                } else {
                    1.0
                };
                commands.push(RenderCommand::StrokePath {
                    path: Arc::clone(&path.path),
                    transform,
                    stroke: stroke.clone(),
                    bounds: path_bounds(&path.path, transform, stroke.style.width, miter_limit),
                    shadow: None,
                });
            }
        }
        Element::Image(image) => commands.push(RenderCommand::DrawImage {
            image: Arc::clone(&image.image),
            rect: image.rect,
            transform: image.transform.then(transform),
            alpha: image.alpha.clamp(0.0, 1.0),
            bounds: image_bounds(image, image.transform.then(transform)),
            shadow: None,
        }),
        Element::Text(text) => commands.push(RenderCommand::DrawText {
            font: Arc::clone(&text.font),
            font_size: text.font_size,
            transform: text.transform.then(transform),
            run: Arc::clone(&text.run),
            fill: text.fill.clone(),
            stroke: text.stroke.clone(),
            bounds: text_bounds(text, text.transform.then(transform)),
            shadow: None,
        }),
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            let transform =
                Matrix::translate(annotation.info.rect.x, annotation.info.rect.y).then(transform);
            walk_group(&annotation.appearance, transform, commands);
        }
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                walk_element(child, transform, commands);
            }
        }
        _ => {}
    }
}

impl RenderCommand {}

pub(crate) fn scene_fingerprint(scene: &Scene) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    scene.size.width.to_bits().hash(&mut hasher);
    scene.size.height.to_bits().hash(&mut hasher);
    hash_group(&scene.root, &mut hasher);
    hasher.finish()
}

fn hash_group(group: &Group, hasher: &mut impl Hasher) {
    for value in [
        group.transform.a,
        group.transform.b,
        group.transform.c,
        group.transform.d,
        group.transform.e,
        group.transform.f,
    ] {
        value.to_bits().hash(hasher);
    }
    group.opacity.to_bits().hash(hasher);
    group.blend.hash(hasher);
    group.isolated.hash(hasher);
    group.knockout.hash(hasher);
    group
        .mask
        .as_ref()
        .map(|mask| (Arc::as_ptr(&mask.group) as usize, mask.mode))
        .hash(hasher);
    group
        .tiling
        .as_ref()
        .map(|tiling| Arc::as_ptr(tiling) as usize)
        .hash(hasher);
    group
        .shadow
        .as_ref()
        .map(|shadow| {
            (
                shadow.color.r,
                shadow.color.g,
                shadow.color.b,
                shadow.color.a,
                shadow.offset.0.to_bits(),
                shadow.offset.1.to_bits(),
                shadow.blur.to_bits(),
            )
        })
        .hash(hasher);
    group
        .clip
        .as_ref()
        .map(|clip| (Arc::as_ptr(&clip.path) as usize, clip.rule))
        .hash(hasher);
    group.children.len().hash(hasher);
    for element in &group.children {
        hash_element(element, hasher);
    }
}

fn hash_f64(value: f64, hasher: &mut impl Hasher) {
    value.to_bits().hash(hasher);
}

fn hash_paint_option(paint: &Option<Paint>, hasher: &mut impl Hasher) {
    let Some(paint) = paint else {
        0_u8.hash(hasher);
        return;
    };
    1_u8.hash(hasher);
    hash_paint_ref(paint, hasher);
}

fn hash_paint_ref(paint: &Paint, hasher: &mut impl Hasher) {
    match paint {
        Paint::Color(color) => {
            0_u8.hash(hasher);
            color.hash(hasher);
        }
        Paint::LinearGradient(gradient) => {
            1_u8.hash(hasher);
            for value in [
                gradient.start.x,
                gradient.start.y,
                gradient.end.x,
                gradient.end.y,
            ] {
                hash_f64(value, hasher);
            }
            gradient.extend.hash(hasher);
            gradient.extend_start.hash(hasher);
            gradient.extend_end.hash(hasher);
            gradient.stops.len().hash(hasher);
            for stop in &gradient.stops {
                hash_f64(stop.offset, hasher);
                stop.color.hash(hasher);
            }
        }
        Paint::RadialGradient(gradient) => {
            2_u8.hash(hasher);
            for value in [
                gradient.start_center.x,
                gradient.start_center.y,
                gradient.start_radius,
                gradient.end_center.x,
                gradient.end_center.y,
                gradient.end_radius,
                gradient.eccentricity,
                gradient.angle,
            ] {
                hash_f64(value, hasher);
            }
            gradient.extend.hash(hasher);
            gradient.extend_start.hash(hasher);
            gradient.extend_end.hash(hasher);
            match gradient.shading {
                Some(shading) => {
                    1_u8.hash(hasher);
                    for value in [
                        shading.parameter_start,
                        shading.parameter_end,
                        shading.color_frequency,
                    ] {
                        hash_f64(value, hasher);
                    }
                }
                None => 0_u8.hash(hasher),
            }
            gradient.stops.len().hash(hasher);
            for stop in &gradient.stops {
                hash_f64(stop.offset, hasher);
                stop.color.hash(hasher);
            }
        }
        _ => 255_u8.hash(hasher),
    }
}

fn hash_stroke_option(stroke: &Option<StrokePaint>, hasher: &mut impl Hasher) {
    let Some(stroke) = stroke else {
        0_u8.hash(hasher);
        return;
    };
    1_u8.hash(hasher);
    hash_paint_ref(&stroke.paint, hasher);
    hash_f64(stroke.style.width, hasher);
    stroke.style.cap.hash(hasher);
    stroke.style.join.hash(hasher);
    stroke.style.dash.len().hash(hasher);
    for value in &stroke.style.dash {
        hash_f64(*value, hasher);
    }
    hash_f64(stroke.style.dash_offset, hasher);
    hash_f64(stroke.style.miter_limit, hasher);
}

fn hash_element(element: &Element, hasher: &mut impl Hasher) {
    match element {
        Element::Group(child) => {
            1_u8.hash(hasher);
            hash_group(child, hasher);
        }
        Element::Path(path) => {
            2_u8.hash(hasher);
            (Arc::as_ptr(&path.path) as usize).hash(hasher);
            for value in [
                path.transform.a,
                path.transform.b,
                path.transform.c,
                path.transform.d,
                path.transform.e,
                path.transform.f,
            ] {
                value.to_bits().hash(hasher);
            }
            hash_paint_option(&path.fill, hasher);
            hash_stroke_option(&path.stroke, hasher);
            path.rule.hash(hasher);
        }
        Element::Text(text) => {
            3_u8.hash(hasher);
            (Arc::as_ptr(&text.font) as usize).hash(hasher);
            (Arc::as_ptr(&text.run) as usize).hash(hasher);
            text.font_size.to_bits().hash(hasher);
            for value in [
                text.transform.a,
                text.transform.b,
                text.transform.c,
                text.transform.d,
                text.transform.e,
                text.transform.f,
            ] {
                value.to_bits().hash(hasher);
            }
            hash_paint_option(&text.fill, hasher);
            hash_stroke_option(&text.stroke, hasher);
        }
        Element::Image(image) => {
            4_u8.hash(hasher);
            (Arc::as_ptr(&image.image) as usize).hash(hasher);
            for value in [
                image.rect.x,
                image.rect.y,
                image.rect.width,
                image.rect.height,
                image.transform.a,
                image.transform.b,
                image.transform.c,
                image.transform.d,
                image.transform.e,
                image.transform.f,
                f64::from(image.alpha),
            ] {
                hash_f64(value, hasher);
            }
        }
        Element::Annotation(annotation) => {
            5_u8.hash(hasher);
            for value in [
                annotation.info.rect.x,
                annotation.info.rect.y,
                annotation.info.rect.width,
                annotation.info.rect.height,
            ] {
                value.to_bits().hash(hasher);
            }
            annotation.info.flags.hash(hasher);
            annotation.info.opacity.map(f32::to_bits).hash(hasher);
            hash_group(&annotation.appearance, hasher);
        }
        Element::OptionalContent(optional) => {
            6_u8.hash(hasher);
            optional.groups.hash(hasher);
            optional.visible.hash(hasher);
            for child in &optional.children {
                hash_element(child, hasher);
            }
        }
        _ => 0_u8.hash(hasher),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ofdbox_folio_ir::{Clip, PathElement};

    fn path_element(x: f64) -> Element {
        let mut path = Path::new();
        path.move_to(ofdbox_folio_ir::Point::new(x, 0.0));
        path.line_to(ofdbox_folio_ir::Point::new(x + 1.0, 0.0));
        Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::translate(1.0, 2.0),
            fill: Some(Paint::Color(ofdbox_folio_ir::Rgba::BLACK)),
            stroke: None,
            rule: FillRule::NonZero,
        })
    }

    fn scene(children: Vec<Element>) -> Scene {
        Scene {
            size: Size::new(10.0, 10.0),
            root: Group {
                children,
                ..Group::default()
            },
            diagnostics: Vec::new(),
        }
    }

    fn system_font() -> Option<FontAsset> {
        [
            "C:/Windows/Fonts/arial.ttf",
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
            "/usr/share/fonts/truetype/liberation/LiberationSans-Regular.ttf",
        ]
        .into_iter()
        .find_map(|path| std::fs::read(path).ok())
        .map(|bytes| FontAsset::new(Arc::from(bytes.into_boxed_slice()), 0))
    }

    #[test]
    fn text_bounds_cover_ink_past_a_zero_advance() {
        use ofdbox_folio_ir::{Glyph, TextElement};

        let Some(font) = system_font() else {
            return;
        };
        let face = ttf_parser::Face::parse(font.data.as_ref(), font.face_index)
            .expect("parse the test font");
        let glyph_id = face.glyph_index('g').expect("the test font has a g glyph");
        let box_ = face
            .glyph_bounding_box(glyph_id)
            .expect("the test font has a glyph outline");
        let units = f64::from(face.units_per_em());
        let font_size = 34.0;
        let ink_right = 10.0 + f64::from(box_.x_max) * font_size / units;
        let text = TextElement {
            font: Arc::new(font),
            font_size,
            transform: Matrix::IDENTITY,
            run: Arc::new(GlyphRun::new(
                "g",
                vec![Glyph {
                    id: u32::from(glyph_id.0),
                    x: 10.0,
                    y: 118.0,
                    advance: 0.0,
                }],
                Vec::new(),
            )),
            fill: Some(Paint::Color(Rgba::BLACK)),
            stroke: None,
        };
        let bounds = text_bounds(&text, Matrix::IDENTITY);
        assert!(
            bounds.right() >= ink_right,
            "text bounds {}..{} do not cover glyph ink ending at {ink_right}",
            bounds.x,
            bounds.right()
        );
        assert!(bounds.x < 10.0, "text bounds lost the glyph origin");
    }

    #[test]
    fn tiling_types_align_tile_origins_to_device_pixels() {
        let base = RenderTiling {
            commands: Vec::new(),
            transform: Matrix::IDENTITY,
            bbox: Some(Rect::new(0.0, 0.0, 10.0, 10.0)),
            cell_width: 10.0,
            cell_height: 10.0,
            tiling_type: 2,
            paint_bounds: Some(Rect::new(0.0, 0.0, 30.0, 30.0)),
            scene_size: Size::new(30.0, 30.0),
            bounds: None,
        };
        let device = Matrix::scale(1.25, 1.25);
        let type2 = base.tile_device_transforms(device, 100, 100);
        assert_eq!(type2.len(), 16);
        let type2_x: Vec<f64> = type2.iter().take(4).map(|transform| transform.e).collect();
        assert_eq!(type2_x, vec![-13.0, 0.0, 13.0, 25.0]);
        assert_eq!(type2[0].a, 1.25);
        let type3 = RenderTiling {
            tiling_type: 3,
            ..base.clone()
        };
        let type3 = type3.tile_device_transforms(device, 100, 100);
        let type3_x: Vec<f64> = type3.iter().take(4).map(|transform| transform.e).collect();
        assert_eq!(type3_x, vec![-13.0, 0.0, 13.0, 26.0]);
        assert_eq!(type3[0].a, 1.3);
        let type1 = RenderTiling {
            tiling_type: 1,
            ..base
        };
        let type1 = type1.tile_device_transforms(device, 100, 100);
        let type1_x: Vec<f64> = type1.iter().take(4).map(|transform| transform.e).collect();
        assert_eq!(type1_x, vec![-12.5, 0.0, 12.5, 25.0]);
    }

    fn dense_tiling(cell: f64, paint_bounds: Rect) -> RenderTiling {
        RenderTiling {
            commands: Vec::new(),
            transform: Matrix::IDENTITY,
            bbox: Some(Rect::new(0.0, 0.0, cell, cell)),
            cell_width: cell,
            cell_height: cell,
            tiling_type: 1,
            paint_bounds: Some(paint_bounds),
            scene_size: Size::new(10.0, 10.0),
            bounds: Some(paint_bounds),
        }
    }

    #[test]
    fn tiling_returns_all_visible_cells_instead_of_collapsing_to_one() {
        let tiling = dense_tiling(0.1, Rect::new(0.0, 0.0, 10.0, 10.0));
        let transforms = tiling
            .tile_device_transforms_checked(Matrix::IDENTITY, 7, 7)
            .expect("tiling transforms");
        assert_eq!(transforms.len(), 71 * 71);
        assert!(transforms.len() > 4096);
        let bounded = dense_tiling(0.1, Rect::new(0.0, 0.0, 100.0, 100.0));
        let transforms = bounded
            .tile_device_transforms_checked(Matrix::IDENTITY, 7, 7)
            .expect("bounded tiling transforms");
        assert_eq!(transforms.len(), 71 * 71);
        let empty = bounded
            .tile_device_transforms_checked(Matrix::IDENTITY, 0, 7)
            .expect("empty viewport");
        assert!(empty.is_empty());
    }

    #[test]
    fn tiling_rejects_extremely_dense_visible_cells() {
        let tiling = dense_tiling(0.001, Rect::new(0.0, 0.0, 10.0, 10.0));
        let error = tiling
            .tile_device_transforms_checked(Matrix::IDENTITY, 7, 7)
            .expect_err("dense tiling should fail explicitly");
        assert!(
            error.to_string().contains("visible cells"),
            "unexpected tiling error: {error}"
        );
    }

    #[test]
    fn device_plan_cache_reuses_same_tile() {
        let plan = RenderPlan::from_scene(&scene(vec![path_element(0.0)]));
        let mut cache = DevicePlanCache::default();
        let first = cache.get_or_build(&plan, 96.0, (0.0, 0.0), 100, 100);
        let second = cache.get_or_build(&plan, 96.0, (0.0, 0.0), 100, 100);
        assert!(Arc::ptr_eq(&first, &second));
        let other = cache.get_or_build(&plan, 96.0, (10.0, 10.0), 100, 100);
        assert!(!Arc::ptr_eq(&first, &other));
    }

    #[test]
    fn page_snapshot_cache_evicts_lru() {
        let page = || Page::new(PageInfo::default(), scene(vec![path_element(0.0)]));
        let mut cache = PageSnapshotCache::new(1);
        cache.insert(0, Arc::new(PageSnapshot::from_page(page())));
        let first = cache.get(0).expect("first");
        cache.insert(1, Arc::new(PageSnapshot::from_page(page())));
        assert!(cache.get(0).is_none());
        assert!(cache.get(1).is_some());
        assert_eq!(cache.len(), 1);
        drop(first);
    }

    #[test]
    fn device_plan_cache_evicts_lru() {
        let plan = RenderPlan::from_scene(&scene(vec![path_element(0.0)]));
        let mut cache = DevicePlanCache::new(1);
        let first = cache.get_or_build(&plan, 96.0, (0.0, 0.0), 100, 100);
        let second = cache.get_or_build(&plan, 96.0, (10.0, 10.0), 100, 100);
        let first_again = cache.get_or_build(&plan, 96.0, (0.0, 0.0), 100, 100);
        assert!(!Arc::ptr_eq(&first, &second));
        assert!(!Arc::ptr_eq(&first, &first_again));
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn device_plan_culls_offscreen_commands() {
        let plan = RenderPlan::from_scene(&scene(vec![path_element(0.0)]));
        let full = DevicePlan::new(&plan, 96.0, (0.0, 0.0), 100, 100);
        assert!(full.is_visible(0));
        let outside = DevicePlan::new(&plan, 96.0, (1000.0, 1000.0), 10, 10);
        assert!(!outside.is_visible(0));
    }

    #[test]
    fn spatial_index_filters_far_commands() {
        let plan = RenderPlan::from_scene(&scene(vec![path_element(0.0), path_element(200.0)]));
        let candidates = plan.candidate_commands(Rect::new(0.0, 0.0, 10.0, 10.0));
        assert_eq!(candidates, vec![0]);
    }

    #[test]
    fn page_snapshot_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<PageSnapshot>();
    }

    #[test]
    fn page_snapshot_owns_the_plan_and_text_layer() {
        let page = Page::new(PageInfo::default(), scene(vec![path_element(0.0)]));
        let snapshot = PageSnapshot::from_page(page);
        assert_eq!(snapshot.plan.commands.len(), 1);
        assert!(snapshot.plan.bounds.is_some());
        assert!(snapshot.text.items.is_empty());
    }

    #[test]
    fn page_snapshot_includes_template_layers() {
        use ofdbox_folio_ir::{TemplateId, TemplateLayer, TemplateZOrder};

        let mut page = Page::new(PageInfo::default(), scene(vec![path_element(0.0)]));
        page.templates.push(Arc::new(TemplateLayer {
            id: TemplateId::new(1),
            name: None,
            z_order: TemplateZOrder::Background,
            scene: scene(vec![path_element(5.0)]),
        }));
        let snapshot = PageSnapshot::from_page(page);
        assert_eq!(snapshot.plan.commands.len(), 2);
    }

    #[test]
    fn group_shadow_emits_one_shared_silhouette_command() {
        let plan = RenderPlan::from_scene(&scene(vec![Element::Group(Group {
            shadow: Some(ofdbox_folio_ir::Shadow {
                color: ofdbox_folio_ir::Rgba::new(0, 0, 0, 128),
                offset: (2.0, 3.0),
                blur: 1.0,
            }),
            children: vec![path_element(0.0), path_element(5.0)],
            ..Group::default()
        })]));
        assert_eq!(plan.commands.len(), 1);
        let RenderCommand::ShadowGroup {
            shadow, children, ..
        } = &plan.commands[0]
        else {
            panic!("group shadow should be planned as one ShadowGroup command");
        };
        assert_eq!(shadow.color.a, 128);
        assert_eq!(children.len(), 2);
    }

    #[test]
    fn shadow_margin_covers_offset_and_blur_at_dpi() {
        let plan = RenderPlan::from_scene(&scene(vec![Element::Group(Group {
            shadow: Some(ofdbox_folio_ir::Shadow {
                color: ofdbox_folio_ir::Rgba::new(0, 0, 0, 128),
                offset: (2.0, 3.0),
                blur: 1.0,
            }),
            children: vec![path_element(0.0)],
            ..Group::default()
        })]));
        // (max(2, 3) + 3 * 1) mm at 96 dpi is 22.68 px, ceil 23 plus one spare.
        assert_eq!(plan.shadow_margin_px(96.0), 24);
        assert_eq!(plan.shadow_margin_px(0.0), 0);
        assert_eq!(plan.shadow_margin_px(f64::NAN), 0);
        let plain = RenderPlan::from_scene(&scene(vec![path_element(0.0)]));
        assert_eq!(plain.shadow_margin_px(96.0), 0);
    }

    #[test]
    fn resolves_nested_transforms() {
        let group = Group {
            transform: Matrix::translate(3.0, 4.0),
            children: vec![path_element(0.0)],
            ..Group::default()
        };
        let prepared = RenderPlan::from_scene(&scene(vec![Element::Group(group)]));
        let RenderCommand::FillPath { transform, .. } = &prepared.commands[0] else {
            panic!("expected a fill command");
        };
        let point = transform.apply(ofdbox_folio_ir::Point::new(0.0, 0.0));
        assert!((point.x - 4.0).abs() < 1e-9);
        assert!((point.y - 6.0).abs() < 1e-9);
    }

    #[test]
    fn emits_one_layer_per_clipped_or_translucent_group() {
        let clip = Arc::new(Clip {
            path: Arc::new(Path::new()),
            rule: FillRule::EvenOdd,
        });
        let clipped = Group {
            clip: Some(clip),
            children: vec![path_element(0.0)],
            ..Group::default()
        };
        let translucent = Group {
            opacity: 0.5,
            children: vec![path_element(2.0)],
            ..Group::default()
        };
        let prepared = RenderPlan::from_scene(&scene(vec![
            Element::Group(clipped),
            Element::Group(translucent),
        ]));
        assert_eq!(prepared.len(), 6);
        assert!(matches!(
            prepared.commands[0],
            RenderCommand::PushLayer { clip: Some(_), .. }
        ));
        assert!(matches!(prepared.commands[2], RenderCommand::PopLayer));
        assert!(matches!(
            prepared.commands[3],
            RenderCommand::PushLayer { clip: None, opacity, .. } if (opacity - 0.5).abs() < 1e-6
        ));
        assert!(matches!(prepared.commands[5], RenderCommand::PopLayer));
    }

    #[test]
    fn splits_fill_and_stroke_into_ordered_commands() {
        let mut path = Path::new();
        path.move_to(ofdbox_folio_ir::Point::new(0.0, 0.0));
        path.line_to(ofdbox_folio_ir::Point::new(1.0, 1.0));
        let element = Element::Path(PathElement {
            path: Arc::new(path),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(ofdbox_folio_ir::Rgba::BLACK)),
            stroke: Some(StrokePaint {
                paint: Paint::Color(ofdbox_folio_ir::Rgba::BLACK),
                style: Default::default(),
            }),
            rule: FillRule::NonZero,
        });
        let prepared = RenderPlan::from_scene(&scene(vec![element]));
        assert!(matches!(
            prepared.commands[0],
            RenderCommand::FillPath { .. }
        ));
        assert!(matches!(
            prepared.commands[1],
            RenderCommand::StrokePath { .. }
        ));
    }
}
