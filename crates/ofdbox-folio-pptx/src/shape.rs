//! Shape properties: transform, geometry, fill and line.
//!
//! Everything here works on one `p:sp`'s `p:spPr` subtree and converts EMU to
//! millimetres on the way out, so the rest of the adapter never sees a DrawingML
//! unit.
//!
//! Approximations, all recorded through [`ParseCtx`] instead of being dropped
//! silently:
//!
//! - a preset geometry this slice does not implement yet falls back to its
//!   bounding rectangle;
//! - `a:custGeom` is not read yet;
//! - theme colours (`a:schemeClr`) need the theme part, which is not read yet;
//! - line gradients, pattern fills and effect lists are ignored.

use std::collections::BTreeSet;
use std::sync::Arc;

use ofdbox_folio_ir::{
    Diagnostic, DiagnosticCode, GradientStop, LinearGradient, Matrix, Paint, Path, Point,
    RadialGradient, Rgba, Shadow, Size, StrokePaint, StrokeStyle,
};

use crate::PptxError;
use crate::presentation::emu_to_mm;
use crate::slide::PageBackground;
use crate::theme::{ColorMap, Theme, apply_color_transform};
use crate::xml::{XmlReader, attr, attr_f64, attr_u64, skip_element, xml_error};

/// Resolves the relationship ids a part points at into images and charts (see
/// [`crate::slide::ImageResolver`]).
pub(crate) type ImageLookup<'a> = crate::slide::ImageResolver<'a>;

/// Accumulated state for one part being parsed.
#[derive(Default)]
pub(crate) struct ParseCtx {
    /// Diagnostics collected while parsing.
    pub diagnostics: Vec<Diagnostic>,
    /// The deck's theme, shared by every part.
    pub theme: Option<Arc<Theme>>,
    /// The colour map in effect for this part.
    pub color_map: ColorMap,
    /// Preset geometry names that fell back to a rectangle.
    pub unsupported_presets: BTreeSet<String>,
    /// Preset shapes skipped because their geometry has no outline here.
    pub skipped_presets: BTreeSet<String>,
    /// Number of shapes whose text body was skipped.
    pub skipped_text: usize,
    /// Number of colours that needed the theme.
    pub theme_colours: usize,
    /// Number of custom geometries that were skipped.
    pub skipped_custom_geometry: usize,
    /// Number of graphic frames (charts, diagrams) that were skipped.
    pub skipped_frames: usize,
    /// Number of tables whose style sheet was replaced by a plain grid.
    pub table_styles_ignored: usize,
    /// Chart kinds this reader does not draw yet.
    pub unsupported_charts: BTreeSet<String>,
    /// Chart features drawn in an approximated form.
    pub approximated_charts: BTreeSet<String>,
    /// Number of `mc:AlternateContent` blocks that were skipped.
    pub skipped_alternate_content: usize,
    /// Number of shapes without a placement of their own.
    pub unplaced_shapes: usize,
    /// Number of runs that had no explicit size.
    pub default_text_size_runs: usize,
    /// Number of runs that referenced a theme font.
    pub theme_font_runs: usize,
    /// Number of runs with an explicit baseline shift.
    pub baseline_shifts: usize,
    /// Number of runs with small caps or all caps.
    pub small_caps_runs: usize,
    /// Number of runs with a highlight.
    pub highlighted_runs: usize,
    /// Number of runs with a text outline.
    pub text_outline_runs: usize,
    /// Number of runs with a text effect list.
    pub text_effect_runs: usize,
    /// Number of run-level hyperlinks that were skipped.
    pub skipped_run_links: usize,
    /// Number of paragraphs whose spacing was given as a percentage.
    pub percent_paragraph_spacing: usize,
    /// Number of paragraphs with a distributed alignment.
    pub distributed_paragraphs: usize,
    /// Number of text bodies with a warp.
    pub text_warps: usize,
    /// Number of bodies whose anchoring degraded to top.
    pub approximated_anchors: usize,
    /// Number of bodies whose writing mode degraded to horizontal.
    pub approximated_writing_modes: usize,
    /// Number of bullet pictures.
    pub bullet_pictures: usize,
    /// Number of fields drawn from their cached text.
    pub cached_fields: usize,
    /// Bullet numbering schemes that fell back to arabic numbering.
    pub unsupported_bullets: BTreeSet<String>,
    /// Colour bound to `phClr` while a theme fill style is parsed.
    pub placeholder_colour: Option<Rgba>,
    /// Outer shadow declared by the last `a:rPr` or `a:defRPr` parsed.
    pub text_shadow: Option<Shadow>,
    /// Outer shadow the text body being parsed carries.
    pub body_text_shadow: Option<Shadow>,
    /// Number of text runs whose shadow differs from the body's.
    pub conflicting_text_shadows: usize,
    /// Number of shape effects that are not drawn yet.
    pub unsupported_effects: usize,
    /// The presentation's own default text style (`p:defaultTextStyle`), laid
    /// over the master's `otherStyle` for shapes that are not placeholders.
    pub default_text_style: Option<crate::text::TemplateText>,
}

impl ParseCtx {
    /// Record a warning.
    pub fn warn(&mut self, code: DiagnosticCode, message: impl Into<String>) {
        self.diagnostics
            .push(Diagnostic::warning(code, message));
    }

    /// Turn the accumulated counters into one diagnostic per category.
    pub fn finish(&mut self) {
        if self.unsupported_effects > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} inner-shadow, glow, reflection or soft-edge effect(s) are not drawn yet",
                    self.unsupported_effects
                ),
            );
        }
        if !self.unsupported_presets.is_empty() {
            let names: Vec<&str> = self
                .unsupported_presets
                .iter()
                .map(String::as_str)
                .collect();
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "preset shapes without a geometry yet were drawn as rectangles: {}",
                    names.join(", ")
                ),
            );
        }
        if !self.skipped_presets.is_empty() {
            let names: Vec<&str> = self
                .skipped_presets
                .iter()
                .map(String::as_str)
                .collect();
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "preset shapes without a usable outline were skipped: {}",
                    names.join(", ")
                ),
            );
        }
        if self.skipped_custom_geometry > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} custom geometry path(s) were not read and were drawn as rectangles",
                    self.skipped_custom_geometry
                ),
            );
        }
        if self.theme_colours > 0 {
            self.warn(
                DiagnosticCode::Paint,
                format!(
                    "{} shape colour(s) could not be resolved from the theme; those fills are missing",
                    self.theme_colours
                ),
            );
        }
        if self.skipped_text > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!("{} text body/bodies were not read yet", self.skipped_text),
            );
        }
        if self.skipped_frames > 0 {
            self.warn(
                DiagnosticCode::UnsupportedObject,
                format!(
                    "{} chart/diagram frame(s) could not be drawn",
                    self.skipped_frames
                ),
            );
        }
        if !self.unsupported_charts.is_empty() {
            self.warn(
                DiagnosticCode::UnsupportedObject,
                format!(
                    "chart kind(s) not drawn yet: {}",
                    self.unsupported_charts
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            );
        }
        if !self.approximated_charts.is_empty() {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "chart feature(s) drawn approximately: {}",
                    self.approximated_charts
                        .iter()
                        .cloned()
                        .collect::<Vec<_>>()
                        .join("; ")
                ),
            );
        }
        if self.table_styles_ignored > 0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} table style(s) were not applied; a plain grid was drawn instead",
                    self.table_styles_ignored
                ),
            );
        }
        if self.skipped_alternate_content > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} mc:AlternateContent block(s) were skipped to avoid drawing a shape twice",
                    self.skipped_alternate_content
                ),
            );
        }
        if self.unplaced_shapes > 0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} shape(s) inherit their placement from the slide layout, which is not read yet; they were skipped",
                    self.unplaced_shapes
                ),
            );
        }
        if self.default_text_size_runs > 0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} run(s) had no explicit size; PowerPoint's 18 pt text-box default was used",
                    self.default_text_size_runs
                ),
            );
        }
        if self.theme_font_runs > 0 {
            self.warn(
                DiagnosticCode::Font,
                format!(
                    "{} run(s) reference a theme font, which is not read yet; the font provider's default face was used",
                    self.theme_font_runs
                ),
            );
        }
        let decorations =
            self.highlighted_runs + self.text_outline_runs + self.text_effect_runs;
        if decorations > 0 {
            self.warn(
                DiagnosticCode::Paint,
                format!(
                    "{decorations} run(s) carry a highlight, outline or text effect that is not drawn"
                ),
            );
        }
        if self.small_caps_runs > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} run(s) set capitals, which are not reproduced",
                    self.small_caps_runs
                ),
            );
        }
        if self.baseline_shifts > 0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} run(s) set a baseline shift; only superscript and subscript are reproduced",
                    self.baseline_shifts
                ),
            );
        }
        if !self.unsupported_bullets.is_empty() {
            let names: Vec<&str> = self
                .unsupported_bullets
                .iter()
                .map(String::as_str)
                .collect();
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "bullet numbering scheme(s) without a formatter were numbered with arabic numerals: {}",
                    names.join(", ")
                ),
            );
        }
        if self.bullet_pictures > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!("{} bullet picture(s) were ignored", self.bullet_pictures),
            );
        }
        if self.percent_paragraph_spacing > 0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} paragraph spacing(s) given as a percentage of the line height were dropped",
                    self.percent_paragraph_spacing
                ),
            );
        }
        if self.cached_fields > 0 {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} field(s) were drawn from their cached text; field values are not evaluated",
                    self.cached_fields
                ),
            );
        }
        if self.skipped_run_links > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} run-level hyperlink(s) were skipped",
                    self.skipped_run_links
                ),
            );
        }
        if self.text_warps > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} text warp(s) were ignored; the text is drawn straight",
                    self.text_warps
                ),
            );
        }
        if self.approximated_anchors > 0
            || self.approximated_writing_modes > 0
            || self.distributed_paragraphs > 0
        {
            self.warn(
                DiagnosticCode::Approximation,
                format!(
                    "{} justify/distribute anchor(s), {} writing mode(s) and {} distributed paragraph(s) were approximated",
                    self.approximated_anchors,
                    self.approximated_writing_modes,
                    self.distributed_paragraphs
                ),
            );
        }
    }
}

/// A shape transform: placement, size, rotation and flips.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Xfrm {
    /// Offset from the parent origin, in millimetres.
    pub offset: Point,
    /// Extent in millimetres.
    pub extent: Size,
    /// Rotation in radians, clockwise, about the shape's centre.
    pub rotation: f64,
    /// Horizontal flip about the shape's centre.
    pub flip_h: bool,
    /// Vertical flip about the shape's centre.
    pub flip_v: bool,
    /// Child coordinate-space offset (`a:chOff`), groups only.
    pub child_offset: Option<Point>,
    /// Child coordinate-space extent (`a:chExt`), groups only.
    pub child_extent: Option<Size>,
}

impl Xfrm {
    /// The matrix from the shape's local space to its parent's space.
    pub fn matrix(&self) -> Matrix {
        let centre = Point::new(self.extent.width / 2.0, self.extent.height / 2.0);
        let mut local = Matrix::IDENTITY;
        if self.flip_h || self.flip_v {
            let flip = Matrix::scale(
                if self.flip_h { -1.0 } else { 1.0 },
                if self.flip_v { -1.0 } else { 1.0 },
            );
            local = local.then(about(centre, flip));
        }
        if self.rotation != 0.0 {
            local = local.then(about(centre, Matrix::rotate(self.rotation)));
        }
        local.then(Matrix::translate(self.offset.x, self.offset.y))
    }

    /// The matrix for the shape's text: placement and rotation without the
    /// flips, because PowerPoint mirrors a flipped shape's outline but keeps
    /// its glyphs upright.
    pub fn text_matrix(&self) -> Matrix {
        let centre = Point::new(self.extent.width / 2.0, self.extent.height / 2.0);
        let mut local = Matrix::IDENTITY;
        if self.rotation != 0.0 {
            local = local.then(about(centre, Matrix::rotate(self.rotation)));
        }
        local.then(Matrix::translate(self.offset.x, self.offset.y))
    }

    /// The matrix from a group's child space to the group's own parent.
    pub fn group_matrix(&self) -> Matrix {
        let (Some(child_offset), Some(child_extent)) = (self.child_offset, self.child_extent) else {
            return self.matrix();
        };
        let scale_x = if child_extent.width > 0.0 {
            self.extent.width / child_extent.width
        } else {
            1.0
        };
        let scale_y = if child_extent.height > 0.0 {
            self.extent.height / child_extent.height
        } else {
            1.0
        };
        let translate = Matrix::translate(
            self.offset.x - child_offset.x * scale_x,
            self.offset.y - child_offset.y * scale_y,
        );
        // Scale first, then move into place.
        let mut matrix = Matrix::scale(scale_x, scale_y).then(translate);
        if self.rotation != 0.0 {
            let centre = Point::new(
                self.offset.x + self.extent.width / 2.0,
                self.offset.y + self.extent.height / 2.0,
            );
            matrix = matrix.then(about(centre, Matrix::rotate(self.rotation)));
        }
        matrix
    }

    /// Whether the transform carries anything that places the shape.
    pub fn is_placed(&self) -> bool {
        self.extent.width > 0.0 || self.extent.height > 0.0
    }
}

/// A transform that happens about `centre`.
fn about(centre: Point, operation: Matrix) -> Matrix {
    Matrix::translate(-centre.x, -centre.y)
        .then(operation)
        .then(Matrix::translate(centre.x, centre.y))
}

/// The geometry of a shape before it is resolved against its extent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum GeometryKind {
    /// An axis-aligned rectangle.
    Rect,
    /// A rectangle with rounded corners; the value is the corner fraction.
    RoundRect {
        /// Corner radius as a fraction of the shorter side.
        adjust: f64,
    },
    /// An ellipse inscribed in the shape box.
    Ellipse,
    /// A straight line from the top-left to the bottom-right of the box.
    Line,
    /// A preset that [`crate::preset`] draws as a path.
    Preset {
        /// The `prst` name.
        name: String,
        /// Its guides, in hundred-thousandths.
        adjust: crate::preset::Adjust,
    },
    /// A preset this slice does not implement.
    Unsupported(String),
}

impl GeometryKind {
    /// Resolve into a geometry and whether it is an approximation.
    pub fn build(&self, extent: Size) -> (ofdbox_folio_ir::Geometry, bool) {
        let width = extent.width.max(0.0);
        let height = extent.height.max(0.0);
        let rect = ofdbox_folio_ir::Rect::new(0.0, 0.0, width, height);
        match self {
            Self::Rect => (ofdbox_folio_ir::Geometry::Rect(rect), false),
            Self::RoundRect { adjust } => (
                ofdbox_folio_ir::Geometry::RoundRect {
                    rect,
                    radius: adjust.clamp(0.0, 0.5) * width.min(height),
                },
                false,
            ),
            Self::Ellipse => (ofdbox_folio_ir::Geometry::Ellipse(rect), false),
            Self::Line => {
                let mut path = Path::new();
                path.move_to(Point::new(0.0, 0.0));
                path.line_to(Point::new(width, height));
                (ofdbox_folio_ir::Geometry::Path(std::sync::Arc::new(path)), false)
            }
            Self::Unsupported(_) => (ofdbox_folio_ir::Geometry::Rect(rect), true),
            Self::Preset { name, adjust } => match crate::preset::build(name, width, height, adjust)
            {
                Some(path) => (ofdbox_folio_ir::Geometry::Path(std::sync::Arc::new(path)), false),
                None => (ofdbox_folio_ir::Geometry::Rect(rect), true),
            },
        }
    }
}

/// The fill of a shape before it is resolved against its extent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FillSpec {
    /// A solid colour.
    Solid(Rgba),
    /// A gradient: linear with an angle, or a path gradient whose focus is a
    /// point in fractions of the box.
    Gradient {
        /// Colour stops.
        stops: Vec<GradientStop>,
        /// Angle in radians, clockwise from the positive x axis.
        angle: f64,
        /// Focus of a path gradient (`a:path`) in fractions of the box; `None`
        /// for a linear one.
        radial: Option<(f64, f64)>,
    },
}

impl FillSpec {
    /// Resolve into a paint over a box of the given extent.
    pub fn build(&self, extent: Size) -> Paint {
        match self {
            Self::Solid(color) => Paint::Color(*color),
            Self::Gradient {
                stops,
                angle,
                radial,
            } => {
                if stops.len() < 2 {
                    return Paint::Color(stops.first().map_or(Rgba::BLACK, |stop| stop.color));
                }
                if let Some((focus_x, focus_y)) = *radial {
                    return radial_gradient(stops, extent, focus_x, focus_y);
                }
                let (start, end) = gradient_line(extent, *angle);
                Paint::LinearGradient(LinearGradient {
                    start,
                    end,
                    stops: stops.clone(),
                    extend: ofdbox_folio_ir::GradientExtend::Pad,
                })
            }
        }
    }
}

/// A DrawingML path gradient: concentric circles around a focus.
///
/// PowerPoint reaches the last stop at the box's farthest corner and measures
/// its ramp by the squared distance from the focus (`t = (distance / reach)²`
/// in the pixels its renderer produces), while the IR's radial gradient is
/// linear in the distance. The ramp is therefore resampled over the distance so
/// that the squared parameter is drawn as a piecewise-linear one.
fn radial_gradient(
    stops: &[GradientStop],
    extent: Size,
    focus_x: f64,
    focus_y: f64,
) -> Paint {
    let width = extent.width.max(0.0);
    let height = extent.height.max(0.0);
    let centre = Point::new(focus_x * width, focus_y * height);
    let reach = [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)]
        .iter()
        .map(|(x, y)| ((x - centre.x).powi(2) + (y - centre.y).powi(2)).sqrt())
        .fold(0.0_f64, f64::max);
    if reach <= 0.0 || stops.is_empty() {
        return Paint::Color(stops.first().map_or(Rgba::BLACK, |stop| stop.color));
    }
    const STEPS: usize = 32;
    let mut sampled = Vec::with_capacity(STEPS + 1);
    for step in 0..=STEPS {
        let distance = step as f64 / STEPS as f64;
        sampled.push(GradientStop {
            offset: distance,
            color: stop_color(stops, distance * distance),
        });
    }
    Paint::RadialGradient(RadialGradient {
        start_center: centre,
        start_radius: 0.0,
        end_center: centre,
        end_radius: reach,
        stops: sampled,
        extend: ofdbox_folio_ir::GradientExtend::Pad,
        eccentricity: 0.0,
        angle: 0.0,
    })
}

/// The colour of a stop list at `offset`, linearly interpolated between stops.
fn stop_color(stops: &[GradientStop], offset: f64) -> Rgba {
    let Some(first) = stops.first() else {
        return Rgba::BLACK;
    };
    if offset <= first.offset {
        return first.color;
    }
    for pair in stops.windows(2) {
        let (from, to) = (&pair[0], &pair[1]);
        if offset <= to.offset {
            let span = to.offset - from.offset;
            let t = if span <= 0.0 {
                1.0
            } else {
                (offset - from.offset) / span
            };
            let mix = |a: u8, b: u8| {
                (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8
            };
            return Rgba::new(
                mix(from.color.r, to.color.r),
                mix(from.color.g, to.color.g),
                mix(from.color.b, to.color.b),
                mix(from.color.a, to.color.a),
            );
        }
    }
    stops[stops.len() - 1].color
}

/// The line a gradient of the given angle runs along inside a box.
///
/// DrawingML measures the angle clockwise from the positive x axis and stretches
/// the gradient over the box, so the line is the box's projection onto that
/// direction.
fn gradient_line(extent: Size, angle: f64) -> (Point, Point) {
    let (sin, cos) = angle.sin_cos();
    let centre = Point::new(extent.width / 2.0, extent.height / 2.0);
    let half = (extent.width * cos.abs() + extent.height * sin.abs()) / 2.0;
    (
        Point::new(centre.x - cos * half, centre.y - sin * half),
        Point::new(centre.x + cos * half, centre.y + sin * half),
    )
}

/// A parsed `p:spPr`.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShapeProperties {
    /// Placement and rotation.
    pub xfrm: Xfrm,
    /// Outline.
    pub geometry: Option<GeometryKind>,
    /// Fill.
    pub fill: Option<FillSpec>,
    /// Stroke, already resolved.
    pub stroke: Option<StrokePaint>,
    /// Outer shadow of the shape, if any.
    pub shadow: Option<Shadow>,
}

impl ShapeProperties {
    /// Convert into the three pieces of a composed shape.
    pub fn build(&self) -> (ofdbox_folio_ir::Geometry, Option<Paint>, Option<StrokePaint>, bool) {
        let (geometry, approximated) = self
            .geometry
            .clone()
            .unwrap_or(GeometryKind::Rect)
            .build(self.xfrm.extent);
        let fill = self.fill.as_ref().map(|fill| fill.build(self.xfrm.extent));
        (geometry, fill, self.stroke.clone(), approximated)
    }
}

/// Parse a `p:spPr` subtree; the caller has consumed its start tag.
pub(crate) fn parse_sp_pr(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<ShapeProperties, PptxError> {
    let mut properties = ShapeProperties::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                handle_property(reader, ctx, &element, &mut properties, true)?;
            }
            quick_xml::events::Event::Empty(element) => {
                handle_property(reader, ctx, &element, &mut properties, false)?;
            }
            quick_xml::events::Event::End(_) => return Ok(properties),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:spPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn handle_property(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    properties: &mut ShapeProperties,
    has_children: bool,
) -> Result<(), PptxError> {
    let name = element.local_name().as_ref().to_owned();
    match name.as_str() {
        "xfrm" => {
            properties.xfrm = parse_xfrm(reader, element, has_children)?;
        }
        "prstGeom" => {
            properties.geometry = Some(parse_prst_geom(reader, ctx, element, has_children)?);
        }
        "custGeom" => {
            ctx.skipped_custom_geometry += 1;
            if has_children {
                skip_element(reader, element)?;
            }
        }
        "solidFill" | "gradFill" | "noFill" | "grpFill" | "pattFill" | "blipFill" => {
            properties.fill = parse_fill(reader, ctx, element, has_children)?;
        }
        "ln" => {
            properties.stroke = parse_line(reader, ctx, element, has_children)?;
        }
        "effectLst" => {
            if let Some(shadow) = parse_effect_list(reader, ctx, has_children)? {
                properties.shadow = Some(shadow);
            }
        }
        _ => {
            if has_children {
                skip_element(reader, element)?;
            }
        }
    }
    Ok(())
}

/// Parse any fill element; the caller has consumed its start tag.
pub(crate) fn parse_fill(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<FillSpec>, PptxError> {
    match element.local_name().as_ref() {
        "solidFill" => Ok(
            parse_solid_fill(reader, ctx, element, has_children)?.map(FillSpec::Solid),
        ),
        "gradFill" => parse_gradient_fill(reader, ctx, element, has_children),
        "noFill" | "grpFill" => {
            if has_children {
                skip_element(reader, element)?;
            }
            Ok(None)
        }
        other => {
            ctx.warn(
                DiagnosticCode::Paint,
                format!("a:{other} is not supported yet; the area is left unfilled"),
            );
            if has_children {
                skip_element(reader, element)?;
            }
            Ok(None)
        }
    }
}

/// Parse an `a:effectLst` subtree; the caller has consumed its start tag.
///
/// Only an outer shadow is drawn; the other effects are counted and reported once
/// per part. The shadow's offset and blur are in millimetres.
pub(crate) fn parse_effect_list(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    has_children: bool,
) -> Result<Option<Shadow>, PptxError> {
    let mut shadow = None;
    if !has_children {
        return Ok(None);
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "outerShdw" => {
                    shadow = parse_outer_shadow(reader, ctx, &child, true)?;
                }
                _ => {
                    ctx.unsupported_effects += 1;
                    skip_element(reader, &child)?;
                }
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "outerShdw" => {
                    shadow = parse_outer_shadow(reader, ctx, &child, false)?;
                }
                _ => ctx.unsupported_effects += 1,
            },
            quick_xml::events::Event::End(_) => return Ok(shadow),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:effectLst has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Parse an `a:outerShdw` element: `blurRad` and `dist` are EMU, `dir` is in
/// 1/60000 degree and the colour child carries the shadow's colour and alpha.
fn parse_outer_shadow(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<Shadow>, PptxError> {
    let blur = attr_f64(element, "blurRad").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    let dist = attr_f64(element, "dist").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    let angle = attr_f64(element, "dir").unwrap_or(0.0).to_radians() / 60_000.0;
    let mut color = Rgba::new(0, 0, 0, 102);
    if has_children {
        loop {
            match reader.read_event().map_err(xml_error)? {
                quick_xml::events::Event::Start(child) => {
                    if let Some(parsed) = parse_color(reader, ctx, &child, true)? {
                        color = parsed;
                    } else {
                        skip_element(reader, &child)?;
                    }
                }
                quick_xml::events::Event::Empty(child) => {
                    if let Some(parsed) = parse_color(reader, ctx, &child, false)? {
                        color = parsed;
                    }
                }
                quick_xml::events::Event::End(_) => break,
                quick_xml::events::Event::Eof => {
                    return Err(PptxError::Structure("a:outerShdw has no end tag".to_owned()));
                }
                _ => {}
            }
        }
    }
    Ok(Some(Shadow {
        color,
        offset: (dist * angle.cos(), dist * angle.sin()),
        blur,
    }))
}

/// Parse a `p:bg` subtree; the caller has consumed its start tag.
///
/// A background is a fill over the page (`p:bgPr`), a reference into the
/// theme's fill styles (`p:bgRef`), or a picture; the geometry is resolved here
/// because a gradient and a picture both need the page extent.
pub(crate) fn parse_background(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve_image: ImageLookup<'_>,
    page_size: Size,
) -> Result<Option<PageBackground>, PptxError> {
    let mut background = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "bgPr" => {
                    background =
                        parse_background_properties(reader, ctx, resolve_image, page_size)?;
                }
                "bgRef" => {
                    background = parse_background_ref(reader, &element, true, ctx, page_size)?;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "bgRef" {
                    background = parse_background_ref(reader, &element, false, ctx, page_size)?;
                }
            }
            quick_xml::events::Event::End(_) => return Ok(background),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:bg has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_background_properties(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve_image: ImageLookup<'_>,
    page_size: Size,
) -> Result<Option<PageBackground>, PptxError> {
    let mut background = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "solidFill" | "gradFill" | "noFill" => {
                    let fill = parse_fill(reader, ctx, &element, true)?;
                    background = fill.map(|fill| PageBackground::Paint(fill.build(page_size)));
                }
                "blipFill" => {
                    background = parse_background_picture(
                        reader,
                        ctx,
                        true,
                        resolve_image,
                        page_size,
                    )?;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => match element.local_name().as_ref() {
                "solidFill" | "gradFill" | "noFill" => {
                    let fill = parse_fill(reader, ctx, &element, false)?;
                    background = fill.map(|fill| PageBackground::Paint(fill.build(page_size)));
                }
                _ => {}
            },
            quick_xml::events::Event::End(_) => return Ok(background),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:bgPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// A `p:bgPr/a:blipFill`: the picture is stretched over the whole page.
fn parse_background_picture(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    has_children: bool,
    resolve_image: ImageLookup<'_>,
    page_size: Size,
) -> Result<Option<PageBackground>, PptxError> {
    let mut embed: Option<String> = None;
    let mut crop = crate::slide::Crop::default();
    let mut alpha = 1.0_f32;
    let mut effects: Vec<ofdbox_folio_ir::ImageEffect> = Vec::new();
    if has_children {
        crate::slide::parse_blip_fill(reader, ctx, &mut embed, &mut crop, &mut alpha, &mut effects)?;
    }
    let Some(embed) = embed else {
        ctx.warn(
            DiagnosticCode::Image,
            "a picture background has no embedded image reference; it was skipped",
        );
        return Ok(None);
    };
    let asset = match resolve_image(crate::slide::PartRequest::Image {
        rel_id: &embed,
        effects: &effects,
    }) {
        Ok(crate::slide::Part::Image(crate::slide::ImageSource::Raster(asset))) => asset,
        Ok(crate::slide::Part::Image(crate::slide::ImageSource::Metafile(_))) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a vector metafile background picture is not drawn yet",
            );
            return Ok(None);
        }
        Ok(crate::slide::Part::Chart(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture background's relationship names a chart; it was skipped",
            );
            return Ok(None);
        }
        Ok(crate::slide::Part::DiagramDrawing(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture background's relationship names a diagram; it was skipped",
            );
            return Ok(None);
        }
        Err(message) => {
            ctx.warn(DiagnosticCode::Image, message);
            return Ok(None);
        }
    };
    let xfrm = Xfrm {
        offset: Point::new(0.0, 0.0),
        extent: page_size,
        ..Xfrm::default()
    };
    Ok(Some(PageBackground::Picture(Box::new(
        crate::slide::composed_picture(asset, crop.clamped(), alpha, xfrm, None),
    ))))
}

/// Parse the two colours of an `a:duotone` effect: the first is the colour at
/// luminance zero, the second the colour at luminance one. The element may be
/// empty, in which case it names no colours and the caller reports it.
pub(crate) fn parse_duotone_effect(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    has_children: bool,
) -> Result<Option<(Rgba, Rgba)>, PptxError> {
    let mut colors: Vec<Rgba> = Vec::new();
    if has_children {
        loop {
            match reader.read_event().map_err(xml_error)? {
                quick_xml::events::Event::Start(child) => {
                    if let Some(color) = parse_color(reader, ctx, &child, true)? {
                        colors.push(color);
                    } else {
                        skip_element(reader, &child)?;
                    }
                }
                quick_xml::events::Event::Empty(child) => {
                    if let Some(color) = parse_color(reader, ctx, &child, false)? {
                        colors.push(color);
                    }
                }
                quick_xml::events::Event::End(_) => break,
                quick_xml::events::Event::Eof => {
                    return Err(PptxError::Structure("a:duotone has no end tag".to_owned()));
                }
                _ => {}
            }
        }
    }
    Ok(colors.as_slice().first().zip(colors.get(1)).map(|(dark, light)| (*dark, *light)))
}

/// A `p:bgRef`: the index names a fill in the theme's format scheme, and the
/// child colour is substituted for the style's `phClr`.
fn parse_background_ref(
    reader: &mut XmlReader<'_>,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
    ctx: &mut ParseCtx,
    page_size: Size,
) -> Result<Option<PageBackground>, PptxError> {
    let index = attr_u64(element, "idx").unwrap_or(0);
    let mut colour = None;
    if has_children {
        loop {
            match reader.read_event().map_err(xml_error)? {
                quick_xml::events::Event::Start(child) => {
                    if is_colour_element(&child) {
                        colour = parse_color(reader, ctx, &child, true)?;
                    } else {
                        skip_element(reader, &child)?;
                    }
                }
                quick_xml::events::Event::Empty(child) => {
                    if is_colour_element(&child) {
                        colour = parse_color(reader, ctx, &child, false)?;
                    }
                }
                quick_xml::events::Event::End(_) => break,
                quick_xml::events::Event::Eof => {
                    return Err(PptxError::Structure("p:bgRef has no end tag".to_owned()));
                }
                _ => {}
            }
        }
    }
    let raw = ctx
        .theme
        .clone()
        .and_then(|theme| theme.fill_style(index).map(str::to_owned));
    let Some(raw) = raw else {
        ctx.warn(
            DiagnosticCode::Paint,
            "a background references a theme fill style that the theme does not define",
        );
        return Ok(None);
    };
    let previous = ctx.placeholder_colour;
    ctx.placeholder_colour = colour;
    let mut fragment = XmlReader::from_str(raw.as_str());
    let parsed = match fragment.read_event().map_err(xml_error)? {
        quick_xml::events::Event::Start(fill) => parse_fill(&mut fragment, ctx, &fill, true)?,
        quick_xml::events::Event::Empty(fill) => parse_fill(&mut fragment, ctx, &fill, false)?,
        _ => None,
    };
    ctx.placeholder_colour = previous;
    Ok(parsed.map(|fill| PageBackground::Paint(fill.build(page_size))))
}

/// Whether an element is one of the DrawingML colour choices.
fn is_colour_element(element: &quick_xml::events::BytesStart<'_>) -> bool {
    matches!(
        element.local_name().as_ref(),
        "srgbClr" | "scrgbClr" | "hslClr" | "sysClr" | "prstClr" | "schemeClr"
    )
}

pub(crate) fn parse_xfrm(
    reader: &mut XmlReader<'_>,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Xfrm, PptxError> {
    let mut xfrm = Xfrm::default();
    if let Some(rotation) = attr_f64(element, "rot") {
        xfrm.rotation = rotation / 60_000.0 * std::f64::consts::PI / 180.0;
    }
    xfrm.flip_h = attr(element, "flipH").as_deref() == Some("1")
        || attr(element, "flipH").as_deref() == Some("true");
    xfrm.flip_v = attr(element, "flipV").as_deref() == Some("1")
        || attr(element, "flipV").as_deref() == Some("true");
    if !has_children {
        return Ok(xfrm);
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) | quick_xml::events::Event::Empty(child) => {
                match child.local_name().as_ref() {
                    "off" => {
                        xfrm.offset = Point::new(
                            attr_u64(&child, "x").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                            attr_u64(&child, "y").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                        );
                    }
                    "ext" => {
                        xfrm.extent = Size::new(
                            attr_u64(&child, "cx").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                            attr_u64(&child, "cy").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                        );
                    }
                    "chOff" => {
                        xfrm.child_offset = Some(Point::new(
                            attr_u64(&child, "x").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                            attr_u64(&child, "y").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                        ));
                    }
                    "chExt" => {
                        xfrm.child_extent = Some(Size::new(
                            attr_u64(&child, "cx").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                            attr_u64(&child, "cy").map_or(0.0, |value| {
                                emu_to_mm(i64::try_from(value).unwrap_or(0))
                            }),
                        ));
                    }
                    _ => {}
                }
            }
            quick_xml::events::Event::End(_) => return Ok(xfrm),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:xfrm has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_prst_geom(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<GeometryKind, PptxError> {
    let preset = attr(element, "prst").unwrap_or_default();
    let mut guides: crate::preset::Adjust = Vec::new();
    if has_children {
        // The adjustment list is the only nested child, so a depth counter is
        // enough to know which end tag closes the geometry itself.
        let mut depth = 0_usize;
        loop {
            match reader.read_event().map_err(xml_error)? {
                quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                    "avLst" => depth += 1,
                    "gd" => {
                        if let Some(guide) = guide_value(&child) {
                            guides.push(guide);
                        }
                        skip_element(reader, &child)?;
                    }
                    _ => skip_element(reader, &child)?,
                },
                quick_xml::events::Event::Empty(child) => {
                    if child.local_name().as_ref() == "gd"
                        && let Some(guide) = guide_value(&child)
                    {
                        guides.push(guide);
                    }
                }
                quick_xml::events::Event::End(_) => {
                    if depth == 0 {
                        break;
                    }
                    depth -= 1;
                }
                quick_xml::events::Event::Eof => {
                    return Err(PptxError::Structure("a:prstGeom has no end tag".to_owned()));
                }
                _ => {}
            }
        }
    }
    Ok(match preset.as_str() {
        "rect" => GeometryKind::Rect,
        "roundRect" => GeometryKind::RoundRect {
            // DrawingML's default corner fraction for roundRect.
            adjust: guides
                .iter()
                .find(|(name, _)| name == "adj")
                .map(|(_, value)| *value / 100_000.0)
                .unwrap_or(16_667.0 / 100_000.0),
        },
        "ellipse" => GeometryKind::Ellipse,
        "line" | "straightConnector1" => GeometryKind::Line,
        // A SmartArt ring arrow has no simple outline here; painting its
        // bounding rectangle over the diagram would hide the layout, so the
        // shape is skipped instead.
        "circularArrow" => {
            ctx.skipped_presets.insert(preset);
            GeometryKind::Unsupported("circularArrow".to_owned())
        }
        other if crate::preset::is_supported(other) => GeometryKind::Preset {
            name: other.to_owned(),
            adjust: guides,
        },
        other => {
            ctx.unsupported_presets.insert(other.to_owned());
            GeometryKind::Unsupported(other.to_owned())
        }
    })
}

/// Text defaults a shape's `p:style` declares for its text.
#[derive(Clone, Debug, Default)]
pub(crate) struct StyleText {
    /// Theme face named by the `a:fontRef` index (`major` / `minor`).
    pub family: Option<String>,
    /// Colour of the `a:fontRef`.
    pub color: Option<Rgba>,
}

/// Read a `p:style` element; only its `a:fontRef` text defaults are used.
///
/// A shape that does not sit in a placeholder takes its default text face and
/// colour from here (SmartArt's stored drawings rely on it), above the master's
/// `otherStyle` and below the shape's own `a:lstStyle` and run properties.
pub(crate) fn parse_style_text(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<StyleText, PptxError> {
    let mut style = StyleText::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "fontRef" => {
                    let index = attr(&element, "idx").unwrap_or_default();
                    style.family = font_reference(ctx, &index);
                    loop {
                        match reader.read_event().map_err(xml_error)? {
                            quick_xml::events::Event::Start(child) => {
                                if let Some(color) = parse_color(reader, ctx, &child, true)? {
                                    style.color = Some(color);
                                } else {
                                    skip_element(reader, &child)?;
                                }
                            }
                            quick_xml::events::Event::Empty(child) => {
                                if let Some(color) = parse_color(reader, ctx, &child, false)? {
                                    style.color = Some(color);
                                }
                            }
                            quick_xml::events::Event::End(_) => break,
                            quick_xml::events::Event::Eof => {
                                return Err(PptxError::Structure(
                                    "a:fontRef has no end tag".to_owned(),
                                ));
                            }
                            _ => {}
                        }
                    }
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "fontRef" {
                    let index = attr(&element, "idx").unwrap_or_default();
                    style.family = font_reference(ctx, &index);
                }
            }
            quick_xml::events::Event::End(_) => return Ok(style),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:style has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// The theme Latin face a `fontRef idx` selects.
fn font_reference(ctx: &ParseCtx, index: &str) -> Option<String> {
    let reference = match index {
        "major" => "+mj-lt",
        "minor" => "+mn-lt",
        _ => return None,
    };
    ctx.theme.as_ref()?.font(reference)
}

/// Read one `a:gd` guide, keeping its raw hundred-thousandths value.
fn guide_value(element: &quick_xml::events::BytesStart<'_>) -> Option<(String, f64)> {
    let name = attr(element, "name")?;
    let formula = attr(element, "fmla")?;
    let value = formula
        .trim()
        .strip_prefix("val ")
        .and_then(|value| value.trim().parse::<f64>().ok())?;
    Some((name, value))
}

pub(crate) fn parse_solid_fill(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    _element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<Rgba>, PptxError> {
    if !has_children {
        return Ok(None);
    }
    let color = loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => {
                break parse_color(reader, ctx, &child, true)?;
            }
            quick_xml::events::Event::Empty(child) => {
                break parse_color(reader, ctx, &child, false)?;
            }
            quick_xml::events::Event::End(_) => return Ok(None),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:solidFill has no end tag".to_owned()));
            }
            _ => {}
        }
    };
    // Consume the rest of the fill element.
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:solidFill has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    Ok(color)
}

fn parse_gradient_fill(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<FillSpec>, PptxError> {
    if !has_children {
        return Ok(None);
    }
    let _ = element;
    let mut stops: Vec<GradientStop> = Vec::new();
    let mut angle = 0.0;
    let mut radial: Option<(f64, f64)> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "gsLst" => parse_gs_list(reader, ctx, &mut stops)?,
                "lin" => {
                    angle = attr_f64(&child, "ang").unwrap_or(0.0) / 60_000.0
                        * std::f64::consts::PI
                        / 180.0;
                    skip_element(reader, &child)?;
                }
                "path" => {
                    radial = Some((0.5, 0.5));
                    if attr(&child, "path").as_deref().is_some_and(|kind| kind != "circle") {
                        ctx.warn(
                            DiagnosticCode::Approximation,
                            "a rectangular or shape gradient path is drawn as a circular one",
                        );
                    }
                    parse_gradient_path(reader, &mut radial)?;
                }
                _ => skip_element(reader, &child)?,
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "lin" => {
                    angle = attr_f64(&child, "ang").unwrap_or(0.0) / 60_000.0
                        * std::f64::consts::PI
                        / 180.0;
                }
                "path" => radial = Some((0.5, 0.5)),
                _ => {}
            },
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:gradFill has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    if stops.is_empty() {
        return Ok(None);
    }
    Ok(Some(FillSpec::Gradient {
        stops,
        angle,
        radial,
    }))
}

/// Read the `a:path` children of a path gradient: only `a:fillToRect` moves the
/// focus away from the centre of the box.
fn parse_gradient_path(
    reader: &mut XmlReader<'_>,
    radial: &mut Option<(f64, f64)>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => {
                if child.local_name().as_ref() == "fillToRect" {
                    *radial = Some(focus_of_fill_to_rect(&child));
                }
                skip_element(reader, &child)?;
            }
            quick_xml::events::Event::Empty(child) => {
                if child.local_name().as_ref() == "fillToRect" {
                    *radial = Some(focus_of_fill_to_rect(&child));
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:path gradient has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

/// The focus a `a:fillToRect` names: the centre of the inset rectangle, in
/// fractions of the box.
fn focus_of_fill_to_rect(element: &quick_xml::events::BytesStart<'_>) -> (f64, f64) {
    let inset = |name: &str| attr_f64(element, name).unwrap_or(0.0) / 100_000.0;
    let (left, top, right, bottom) = (inset("l"), inset("t"), inset("r"), inset("b"));
    ((left + (1.0 - right)) * 0.5, (top + (1.0 - bottom)) * 0.5)
}

/// Read an `a:gsLst` subtree; the caller has consumed its start tag.
fn parse_gs_list(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    stops: &mut Vec<GradientStop>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => {
                if child.local_name().as_ref() == "gs" {
                    let position = attr_f64(&child, "pos").unwrap_or(0.0) / 100_000.0;
                    if let Some(color) = parse_first_color(reader, ctx)? {
                        stops.push(GradientStop {
                            offset: position.clamp(0.0, 1.0),
                            color,
                        });
                    }
                } else {
                    skip_element(reader, &child)?;
                }
            }
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:gsLst has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Read the first colour inside the current element, then consume to its end.
pub(crate) fn parse_first_color(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<Option<Rgba>, PptxError> {
    let color = loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => {
                break parse_color(reader, ctx, &child, true)?;
            }
            quick_xml::events::Event::Empty(child) => {
                break parse_color(reader, ctx, &child, false)?;
            }
            quick_xml::events::Event::End(_) => break None,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:gs has no end tag".to_owned()));
            }
            _ => {}
        }
    };
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:gs has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    Ok(color)
}

/// Resolve a scheme colour name such as `accent1` through the part's colour map
/// and the deck's theme.
pub(crate) fn scheme_color(ctx: &ParseCtx, name: &str) -> Option<Rgba> {
    let theme = ctx.theme.as_ref()?;
    let slot = ctx
        .color_map
        .slot(name)
        .or_else(|| crate::theme::ThemeSlot::from_name(name))?;
    theme.color(slot)
}

/// Parse one DrawingML colour element, including its alpha transform.
fn parse_color(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<Rgba>, PptxError> {
    let mut color = color_from_attributes(ctx, element);
    if !has_children {
        return Ok(color);
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) | quick_xml::events::Event::Empty(child) => {
                let name = child.local_name().as_ref().to_owned();
                if let Some(color) = color.as_mut() {
                    match name.as_str() {
                        "alpha" | "alphaMod" | "alphaOff" | "lumMod" | "lumOff" | "satMod"
                        | "satOff" | "hueMod" | "hueOff" | "tint" | "shade" => {
                            if let Some(value) = attr_u64(&child, "val")
                                .and_then(|value| i64::try_from(value).ok())
                            {
                                *color = apply_color_transform(*color, &name, value);
                            }
                        }
                        "inv" | "gray" => {
                            *color = apply_color_transform(*color, &name, 100_000);
                        }
                        _ => {}
                    }
                }
            }
            quick_xml::events::Event::End(_) => return Ok(color),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("colour element has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn color_from_attributes(
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
) -> Option<Rgba> {
    match element.local_name().as_ref() {
        "srgbClr" => attr(element, "val").and_then(|value| hex_color(&value)),
        "sysClr" => attr(element, "lastClr").and_then(|value| hex_color(&value)),
        "prstClr" => attr(element, "val").and_then(|value| preset_color(&value)),
        "schemeClr" => {
            let name = attr(element, "val").unwrap_or_default();
            if name == "phClr" {
                // A theme fill style leaves its main colour open; the `p:bgRef`
                // that references it supplies the value.
                return ctx.placeholder_colour;
            }
            // `schemeClr` may name a colour-map slot (`tx1`) or a theme slot
            // directly (`dk1`); only the former goes through the colour map.
            let resolved = scheme_color(ctx, &name);
            if resolved.is_none() {
                ctx.theme_colours += 1;
            }
            resolved
        }
        _ => None,
    }
}

/// Parse `RRGGBB`.
pub(crate) fn hex_color(value: &str) -> Option<Rgba> {
    let value = value.trim();
    if value.len() != 6 {
        return None;
    }
    let red = u8::from_str_radix(&value[0..2], 16).ok()?;
    let green = u8::from_str_radix(&value[2..4], 16).ok()?;
    let blue = u8::from_str_radix(&value[4..6], 16).ok()?;
    Some(Rgba::from_rgb(red, green, blue))
}

/// The handful of preset colours that appear outside themes.
pub(crate) fn preset_color(name: &str) -> Option<Rgba> {
    Some(match name {
        "black" => Rgba::from_rgb(0, 0, 0),
        "white" => Rgba::from_rgb(255, 255, 255),
        "red" => Rgba::from_rgb(255, 0, 0),
        "green" => Rgba::from_rgb(0, 128, 0),
        "blue" => Rgba::from_rgb(0, 0, 255),
        "yellow" => Rgba::from_rgb(255, 255, 0),
        "gray" | "grey" => Rgba::from_rgb(128, 128, 128),
        _ => return None,
    })
}

pub(crate) fn parse_line(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<StrokePaint>, PptxError> {
    let width = attr_u64(element, "w").map_or(0.0, |value| {
        emu_to_mm(i64::try_from(value).unwrap_or(0))
    });
    if width <= 0.0 {
        // A line of zero width paints nothing.
        if has_children {
            skip_element(reader, element)?;
        }
        return Ok(None);
    }
    let mut paint: Option<Paint> = None;
    let mut no_fill = false;
    let mut dash: Option<String> = None;
    let mut cap = ofdbox_folio_ir::LineCap::Butt;
    let mut join = ofdbox_folio_ir::LineJoin::Miter;
    if let Some(value) = attr(element, "cap") {
        cap = match value.as_str() {
            "rnd" => ofdbox_folio_ir::LineCap::Round,
            "sq" => ofdbox_folio_ir::LineCap::Square,
            _ => ofdbox_folio_ir::LineCap::Butt,
        };
    }
    if !has_children {
        return Ok(None);
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "solidFill" => {
                    let color = parse_solid_fill(reader, ctx, &child, true)?;
                    paint = color.map(Paint::Color);
                }
                "noFill" => {
                    no_fill = true;
                    skip_element(reader, &child)?;
                }
                "prstDash" => {
                    dash = attr(&child, "val");
                    skip_element(reader, &child)?;
                }
                "round" => {
                    join = ofdbox_folio_ir::LineJoin::Round;
                    skip_element(reader, &child)?;
                }
                "bevel" => {
                    join = ofdbox_folio_ir::LineJoin::Bevel;
                    skip_element(reader, &child)?;
                }
                "miter" => {
                    join = ofdbox_folio_ir::LineJoin::Miter;
                    skip_element(reader, &child)?;
                }
                _ => skip_element(reader, &child)?,
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "noFill" => no_fill = true,
                "prstDash" => dash = attr(&child, "val"),
                "round" => join = ofdbox_folio_ir::LineJoin::Round,
                "bevel" => join = ofdbox_folio_ir::LineJoin::Bevel,
                _ => {}
            },
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:ln has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    if no_fill {
        return Ok(None);
    }
    let paint = paint.unwrap_or(Paint::Color(Rgba::BLACK));
    Ok(Some(StrokePaint {
        paint,
        style: StrokeStyle {
            width,
            cap,
            join,
            dash: dash_pattern(dash.as_deref(), width),
            dash_offset: 0.0,
            miter_limit: 4.0,
        },
    }))
}

/// DrawingML dash presets are multiples of the line width.
fn dash_pattern(preset: Option<&str>, width: f64) -> Vec<f64> {
    let multipliers: &[f64] = match preset {
        Some("solid") | None => &[],
        Some("dot") | Some("sysDot") => &[1.0, 3.0],
        Some("dash") => &[4.0, 3.0],
        Some("lgDash") => &[8.0, 3.0],
        Some("dashDot") => &[4.0, 3.0, 1.0, 3.0],
        Some("lgDashDot") => &[8.0, 3.0, 1.0, 3.0],
        Some("lgDashDotDot") => &[8.0, 3.0, 1.0, 3.0, 1.0, 3.0],
        Some("sysDash") => &[3.0, 1.0],
        Some("sysDashDot") => &[3.0, 1.0, 1.0, 1.0],
        Some("sysDashDotDot") => &[3.0, 1.0, 1.0, 1.0, 1.0, 1.0],
        _ => &[],
    };
    multipliers.iter().map(|value| value * width).collect()
}

/// Parse a `p:grpSpPr` subtree and return the group transform.
pub(crate) fn parse_group_properties(reader: &mut XmlReader<'_>) -> Result<Xfrm, PptxError> {
    let mut xfrm = Xfrm::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if element.local_name().as_ref() == "xfrm" {
                    xfrm = parse_xfrm(reader, &element, true)?;
                } else {
                    skip_element(reader, &element)?;
                }
            }
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "xfrm" {
                    xfrm = parse_xfrm(reader, &element, false)?;
                }
            }
            quick_xml::events::Event::End(_) => return Ok(xfrm),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:grpSpPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Convert millimetres to EMU; kept for symmetry in tests.
#[cfg(test)]
fn _unused_mm_to_emu(mm: f64) -> i64 {
    crate::presentation::mm_to_emu(mm)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::xml::XmlReader;

    fn parse(fragment: &str) -> (ShapeProperties, ParseCtx) {
        let mut reader = XmlReader::from_str(fragment);
        // Consume the spPr start tag.
        reader.read_event().expect("start");
        let mut ctx = ParseCtx::default();
        let properties = parse_sp_pr(&mut reader, &mut ctx).expect("parse");
        (properties, ctx)
    }

    #[test]
    fn reads_offset_extent_and_fill() {
        let (properties, ctx) = parse(
            r#"<p:spPr><a:xfrm><a:off x="914400" y="457200"/><a:ext cx="1828800" cy="914400"/></a:xfrm>
               <a:prstGeom prst="rect"/><a:solidFill><a:srgbClr val="FF8800"/></a:solidFill></p:spPr>"#,
        );
        assert!((properties.xfrm.offset.x - 25.4).abs() < 1e-9);
        assert!((properties.xfrm.offset.y - 12.7).abs() < 1e-9);
        assert!((properties.xfrm.extent.width - 50.8).abs() < 1e-9);
        assert!((properties.xfrm.extent.height - 25.4).abs() < 1e-9);
        assert_eq!(
            properties.fill,
            Some(FillSpec::Solid(Rgba::from_rgb(0xFF, 0x88, 0x00)))
        );
        assert!(properties.stroke.is_none());
        assert!(ctx.diagnostics.is_empty());
    }

    #[test]
    fn reads_rotation_and_flips() {
        let (properties, _) = parse(
            r#"<p:spPr><a:xfrm rot="5400000" flipH="1"><a:off x="0" y="0"/><a:ext cx="1828800" cy="914400"/></a:xfrm></p:spPr>"#,
        );
        assert!((properties.xfrm.rotation - std::f64::consts::FRAC_PI_2).abs() < 1e-9);
        assert!(properties.xfrm.flip_h);
        assert!(!properties.xfrm.flip_v);
    }

    #[test]
    fn rotation_happens_about_the_shape_centre() {
        let mut xfrm = Xfrm {
            offset: Point::new(0.0, 0.0),
            extent: Size::new(100.0, 50.0),
            ..Xfrm::default()
        };
        xfrm.rotation = std::f64::consts::FRAC_PI_2;
        let corner = xfrm.matrix().transform_point(Point::new(0.0, 0.0));
        assert!((corner.x - 75.0).abs() < 1e-9, "x = {}", corner.x);
        assert!((corner.y + 25.0).abs() < 1e-9, "y = {}", corner.y);
    }

    #[test]
    fn a_flipped_shape_mirrors_its_outline_but_not_its_text() {
        let xfrm = Xfrm {
            offset: Point::new(10.0, 20.0),
            extent: Size::new(100.0, 50.0),
            flip_h: true,
            ..Xfrm::default()
        };
        let outline = xfrm.matrix().transform_point(Point::new(0.0, 0.0));
        assert!((outline.x - 110.0).abs() < 1e-9, "x = {}", outline.x);
        assert!((outline.y - 20.0).abs() < 1e-9, "y = {}", outline.y);
        let text = xfrm.text_matrix().transform_point(Point::new(0.0, 0.0));
        assert!((text.x - 10.0).abs() < 1e-9, "x = {}", text.x);
        assert!((text.y - 20.0).abs() < 1e-9, "y = {}", text.y);
    }

    #[test]
    fn group_matrix_maps_the_child_space_onto_the_group_box() {
        let mut xfrm = Xfrm {
            offset: Point::new(10.0, 20.0),
            extent: Size::new(200.0, 100.0),
            ..Xfrm::default()
        };
        xfrm.child_offset = Some(Point::new(0.0, 0.0));
        xfrm.child_extent = Some(Size::new(100.0, 50.0));
        let matrix = xfrm.group_matrix();
        let origin = matrix.transform_point(Point::new(0.0, 0.0));
        assert!((origin.x - 10.0).abs() < 1e-9);
        assert!((origin.y - 20.0).abs() < 1e-9);
        let corner = matrix.transform_point(Point::new(100.0, 50.0));
        assert!((corner.x - 210.0).abs() < 1e-9);
        assert!((corner.y - 120.0).abs() < 1e-9);
    }

    #[test]
    fn unknown_presets_fall_back_to_a_rectangle() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="914400"/></a:xfrm><a:prstGeom prst="moon"/></p:spPr>"#,
        );
        let (geometry, _, _, approximated) = properties.build();
        assert!(approximated);
        assert!(matches!(geometry, ofdbox_folio_ir::Geometry::Rect(_)));
        ctx.finish();
        assert_eq!(ctx.diagnostics.len(), 1);
        assert!(ctx.diagnostics[0].message.contains("moon"));
    }

    #[test]
    fn a_known_preset_becomes_a_path() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="914400"/></a:xfrm>
               <a:prstGeom prst="star5"><a:avLst><a:gd name="adj" fmla="val 25000"/></a:avLst></a:prstGeom></p:spPr>"#,
        );
        let (geometry, _, _, approximated) = properties.build();
        assert!(!approximated);
        let ofdbox_folio_ir::Geometry::Path(path) = geometry else {
            panic!("expected a path");
        };
        // Five tips and five valleys.
        let corners = path
            .segments()
            .iter()
            .filter(|segment| matches!(segment, ofdbox_folio_ir::PathSegment::LineTo(_)))
            .count();
        assert_eq!(corners, 9);
        ctx.finish();
        assert!(ctx.diagnostics.is_empty(), "{:?}", ctx.diagnostics);
    }

    #[test]
    fn round_rect_reads_its_adjustment() {
        let (properties, _) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="457200"/></a:xfrm>
               <a:prstGeom prst="roundRect"><a:avLst><a:gd name="adj" fmla="val 50000"/></a:avLst></a:prstGeom></p:spPr>"#,
        );
        let (geometry, _, _, approximated) = properties.build();
        assert!(!approximated);
        match geometry {
            ofdbox_folio_ir::Geometry::RoundRect { radius, .. } => {
                // Half the shorter side, times the 0.5 adjustment fraction.
                assert!((radius - 6.35).abs() < 1e-6, "radius = {radius}");
            }
            other => panic!("expected a round rect, got {other:?}"),
        }
    }

    #[test]
    fn gradient_stops_and_angle_are_read() {
        let (properties, _) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="1828800" cy="914400"/></a:xfrm>
               <a:gradFill><a:gsLst>
                 <a:gs pos="0"><a:srgbClr val="000000"/></a:gs>
                 <a:gs pos="100000"><a:srgbClr val="FFFFFF"/></a:gs>
               </a:gsLst><a:lin ang="5400000"/></a:gradFill></p:spPr>"#,
        );
        match properties.fill {
            Some(FillSpec::Gradient { stops, angle, .. }) => {
                assert_eq!(stops.len(), 2);
                assert!((angle - std::f64::consts::FRAC_PI_2).abs() < 1e-9);
                assert_eq!(stops[1].color, Rgba::WHITE);
            }
            other => panic!("expected a gradient, got {other:?}"),
        }
    }

    #[test]
    fn a_path_gradient_measures_its_ramp_by_squared_distance() {
        let (properties, _) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="1828800" cy="914400"/></a:xfrm>
               <a:gradFill><a:gsLst>
                 <a:gs pos="0"><a:srgbClr val="000000"/></a:gs>
                 <a:gs pos="100000"><a:srgbClr val="FFFFFF"/></a:gs>
               </a:gsLst><a:path path="circle"><a:fillToRect l="50000" t="50000" r="50000" b="50000"/></a:path></a:gradFill></p:spPr>"#,
        );
        let fill = properties.fill.expect("fill");
        let ofdbox_folio_ir::Paint::RadialGradient(radial) = fill.build(Size::new(50.8, 25.4)) else {
            panic!("expected a radial gradient");
        };
        // The focus is the centre, so the farthest corner is
        // sqrt(25.4² + 12.7²) mm away.
        let reach = (25.4_f64.powi(2) + 12.7_f64.powi(2)).sqrt();
        assert!((radial.end_radius - reach).abs() < 1e-9);
        assert_eq!(radial.eccentricity, 0.0);
        assert_eq!(radial.stops[0].color, Rgba::BLACK);
        assert_eq!(radial.stops[radial.stops.len() - 1].color, Rgba::WHITE);
        // Halfway out, the ramp is a quarter of the way to white.
        let half = radial
            .stops
            .iter()
            .find(|stop| (stop.offset - 0.5).abs() < 1e-9)
            .expect("a stop at half the radius");
        assert!((i32::from(half.color.r) - 64).abs() <= 1, "{half:?}");
    }

    #[test]
    fn alpha_modifies_the_colour() {
        let (properties, _) = parse(
            r#"<p:spPr><a:solidFill><a:srgbClr val="FF0000"><a:alpha val="50000"/></a:srgbClr></a:solidFill></p:spPr>"#,
        );
        match properties.fill {
            Some(FillSpec::Solid(color)) => assert_eq!(color.a, 128),
            other => panic!("expected a solid colour, got {other:?}"),
        }
    }

    #[test]
    fn theme_colours_are_counted_not_invented() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></p:spPr>"#,
        );
        assert!(properties.fill.is_none());
        assert_eq!(ctx.theme_colours, 1);
        ctx.finish();
        assert_eq!(ctx.diagnostics.len(), 1);
    }

    #[test]
    fn line_width_and_dash_are_read() {
        let (properties, _) = parse(
            r#"<p:spPr><a:prstGeom prst="line"/><a:ln w="25400"><a:solidFill><a:srgbClr val="000000"/></a:solidFill><a:prstDash val="dash"/></a:ln></p:spPr>"#,
        );
        let stroke = properties.stroke.expect("stroke");
        assert!((stroke.style.width - 25.4 / 36.0).abs() < 1e-9);
        assert_eq!(stroke.style.dash.len(), 2);
        assert!((stroke.style.dash[0] - 4.0 * stroke.style.width).abs() < 1e-9);
    }

    #[test]
    fn a_zero_width_line_is_not_drawn() {
        let (properties, _) = parse(r#"<p:spPr><a:ln w="0"/></p:spPr>"#);
        assert!(properties.stroke.is_none());
    }

    #[test]
    fn a_line_filled_with_no_colour_is_not_drawn() {
        // PowerPoint writes an empty `a:noFill` for a shape without an outline,
        // and the shape must not fall back to a black line.
        let (properties, _) = parse(
            r#"<p:spPr><a:ln w="9525" algn="ctr"><a:noFill/><a:miter lim="800000"/><a:headEnd/><a:tailEnd/></a:ln></p:spPr>"#,
        );
        assert!(properties.stroke.is_none());
    }

    #[test]
    fn an_outer_shadow_is_read_from_the_effect_list() {
        let (properties, ctx) = parse(
            r#"<p:spPr><a:effectLst><a:outerShdw blurRad="38100" dist="38100" dir="2700000">
                 <a:srgbClr val="000000"><a:alpha val="50000"/></a:srgbClr>
               </a:outerShdw></a:effectLst></p:spPr>"#,
        );
        let shadow = properties.shadow.expect("shadow");
        // 38100 EMU is 3 pt: a 1.0583 mm blur and offset along 45 degrees.
        assert!((shadow.blur - 1.0583333).abs() < 1e-6);
        assert!((shadow.offset.0 - 0.748358).abs() < 1e-5);
        assert!((shadow.offset.1 - 0.748358).abs() < 1e-5);
        assert_eq!(shadow.color, Rgba::new(0, 0, 0, 128));
        assert_eq!(ctx.unsupported_effects, 0);
    }

    #[test]
    fn other_effects_are_counted_and_reported() {
        let (_properties, mut ctx) = parse(
            r#"<p:spPr><a:effectLst><a:glow rad="12700"/><a:softEdge rad="12700"/></a:effectLst></p:spPr>"#,
        );
        assert_eq!(ctx.unsupported_effects, 2);
        ctx.finish();
        assert!(
            ctx.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("not drawn yet"))
        );
    }
}
