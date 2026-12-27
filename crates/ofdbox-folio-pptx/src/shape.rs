//! Shape properties: transform, geometry, fill and line.
//!
//! Everything here works on one `p:sp`'s `p:spPr` subtree and converts EMU to
//! millimetres on the way out, so the rest of the adapter never sees a DrawingML
//! unit.
//!
//! Approximations, all recorded through [`ParseCtx`] instead of being dropped
//! silently:
//!
//! - a preset geometry missing from both the hand-written outlines and the
//!   ECMA-376 definition table falls back to its bounding rectangle;
//! - line gradients are ignored and pattern fills are expanded into tiled vector
//!   geometry, falling back to a blended solid colour when a preset is unknown;
//! - outer shadows are read, and inner shadows, glows, reflections and soft
//!   edges are approximated as extra composed layers; other effect entries
//!   are counted and reported.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use ofdbox_folio_ir::{
    Diagnostic, DiagnosticCode, GradientStop, LinearGradient, Matrix, Paint, Path, Point,
    RadialGradient, Rgba, Shadow, Size, StrokePaint, StrokeStyle,
};

use crate::PptxError;
use crate::pattern::PatternSpec;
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
    /// Number of runs whose outline is not a solid colour.
    pub text_outline_runs: usize,
    /// Number of runs with a text effect list.
    pub text_effect_runs: usize,
    /// Number of run-level hyperlinks whose click action was not made.
    pub skipped_run_links: usize,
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
    /// Reflection declared by the last `a:rPr` or `a:defRPr` parsed.
    pub text_reflection: Option<Reflection>,
    /// Reflection the text body being parsed carries.
    pub body_text_reflection: Option<Reflection>,
    /// Number of text runs whose reflection differs from the body's.
    pub conflicting_text_reflections: usize,
    /// Number of effect entries that are not drawn yet.
    pub unsupported_effects: usize,
    /// The presentation's own default text style (`p:defaultTextStyle`), laid
    /// over the master's `otherStyle` for shapes that are not placeholders.
    pub default_text_style: Option<crate::text::TemplateText>,
}

impl ParseCtx {
    /// Record a warning.
    pub fn warn(&mut self, code: DiagnosticCode, message: impl Into<String>) {
        self.diagnostics.push(Diagnostic::warning(code, message));
    }

    /// Turn the accumulated counters into one diagnostic per category.
    pub fn finish(&mut self) {
        if self.unsupported_effects > 0 {
            self.warn(
                DiagnosticCode::Unsupported,
                format!(
                    "{} effect entr{} cannot be drawn yet",
                    self.unsupported_effects,
                    if self.unsupported_effects == 1 {
                        "y"
                    } else {
                        "ies"
                    }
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
            let names: Vec<&str> = self.skipped_presets.iter().map(String::as_str).collect();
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
        let decorations = self.highlighted_runs + self.text_outline_runs + self.text_effect_runs;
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
                    "{} run-level hyperlink(s) keep their colour and underline but are not clickable",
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
        let (Some(child_offset), Some(child_extent)) = (self.child_offset, self.child_extent)
        else {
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

/// One path of a custom geometry, in the path's own coordinate space.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct CustomPath {
    width: f64,
    height: f64,
    fill: bool,
    stroke: bool,
    commands: Vec<CustomCommand>,
}

/// One DrawingML custom-geometry path command.
#[derive(Clone, Copy, Debug, PartialEq)]
enum CustomCommand {
    MoveTo(f64, f64),
    LineTo(f64, f64),
    CubicTo(f64, f64, f64, f64, f64, f64),
    QuadTo(f64, f64, f64, f64),
    Close,
}

impl CustomPath {
    /// Append this path's commands to `builder`, scaled into `extent`.
    fn append_to(&self, builder: &mut ofdbox_folio_ir::PathBuilder, extent: Size) {
        let sx = if self.width > 0.0 {
            extent.width / self.width
        } else {
            1.0
        };
        let sy = if self.height > 0.0 {
            extent.height / self.height
        } else {
            1.0
        };
        for command in &self.commands {
            match *command {
                CustomCommand::MoveTo(x, y) => {
                    builder.move_to(Point::new(x * sx, y * sy));
                }
                CustomCommand::LineTo(x, y) => {
                    builder.line_to(Point::new(x * sx, y * sy));
                }
                CustomCommand::CubicTo(x1, y1, x2, y2, x, y) => {
                    builder.cubic_to(
                        Point::new(x1 * sx, y1 * sy),
                        Point::new(x2 * sx, y2 * sy),
                        Point::new(x * sx, y * sy),
                    );
                }
                CustomCommand::QuadTo(cx, cy, x, y) => {
                    builder.quad_to(Point::new(cx * sx, cy * sy), Point::new(x * sx, y * sy));
                }
                CustomCommand::Close => {
                    builder.close();
                }
            }
        }
    }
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
    /// Custom geometry paths (`a:custGeom`); each path can opt out of the
    /// shape's fill or outline.
    Custom(Vec<CustomPath>),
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
                (
                    ofdbox_folio_ir::Geometry::Path(std::sync::Arc::new(path)),
                    false,
                )
            }
            Self::Unsupported(_) => (ofdbox_folio_ir::Geometry::Rect(rect), true),
            Self::Custom(paths) => {
                let mut builder = ofdbox_folio_ir::PathBuilder::new();
                for path in paths {
                    path.append_to(&mut builder, extent);
                }
                let path = builder.into_path();
                if path.is_empty() {
                    (ofdbox_folio_ir::Geometry::Rect(rect), true)
                } else {
                    (ofdbox_folio_ir::Geometry::Path(Arc::new(path)), false)
                }
            }
            Self::Preset { name, adjust } => {
                match crate::preset::build(name, width, height, adjust) {
                    Some(path) => (
                        ofdbox_folio_ir::Geometry::Path(std::sync::Arc::new(path)),
                        false,
                    ),
                    None => (ofdbox_folio_ir::Geometry::Rect(rect), true),
                }
            }
        }
    }
}

/// The fill of a shape before it is resolved against its extent.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum FillSpec {
    /// A solid colour.
    Solid(Rgba),
    /// A preset pattern fill with foreground and background colours.
    Pattern(PatternSpec),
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
            Self::Solid(color) => Paint::Color(color.clone()),
            Self::Pattern(pattern) => Paint::Color(pattern.blend()),
            Self::Gradient {
                stops,
                angle,
                radial,
            } => {
                if stops.len() < 2 {
                    return Paint::Color(
                        stops.first().map_or(Rgba::BLACK, |stop| stop.color.clone()),
                    );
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
                    extend_start: true,
                    extend_end: true,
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
fn radial_gradient(stops: &[GradientStop], extent: Size, focus_x: f64, focus_y: f64) -> Paint {
    let width = extent.width.max(0.0);
    let height = extent.height.max(0.0);
    let centre = Point::new(focus_x * width, focus_y * height);
    let reach = [(0.0, 0.0), (width, 0.0), (0.0, height), (width, height)]
        .iter()
        .map(|(x, y)| ((x - centre.x).powi(2) + (y - centre.y).powi(2)).sqrt())
        .fold(0.0_f64, f64::max);
    if reach <= 0.0 || stops.is_empty() {
        return Paint::Color(stops.first().map_or(Rgba::BLACK, |stop| stop.color.clone()));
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
        extend_start: true,
        extend_end: true,
        eccentricity: 0.0,
        angle: 0.0,
        shading: None,
    })
}

/// The colour of a stop list at `offset`, linearly interpolated between stops.
fn stop_color(stops: &[GradientStop], offset: f64) -> Rgba {
    let Some(first) = stops.first() else {
        return Rgba::BLACK;
    };
    if offset <= first.offset {
        return first.color.clone();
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
            let mix =
                |a: u8, b: u8| (f64::from(a) + (f64::from(b) - f64::from(a)) * t).round() as u8;
            return Rgba::new(
                mix(from.color.r, to.color.r),
                mix(from.color.g, to.color.g),
                mix(from.color.b, to.color.b),
                mix(from.color.a, to.color.a),
            );
        }
    }
    stops[stops.len() - 1].color.clone()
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

/// A line-end decoration parsed from `a:headEnd` or `a:tailEnd`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct LineEnd {
    pub kind: LineEndKind,
    /// Arrow width as a multiple of the line width.
    pub width: f64,
    /// Arrow length as a multiple of the line width.
    pub length: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineEndKind {
    Arrow,
    Triangle,
    Stealth,
    Diamond,
    Oval,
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
    /// Start-of-line decoration.
    pub head_end: Option<LineEnd>,
    /// End-of-line decoration.
    pub tail_end: Option<LineEnd>,
    /// Outer shadow of the shape, if any.
    pub shadow: Option<Shadow>,
    /// Decorative effects parsed from the same `a:effectLst`.
    pub effects: ShapeEffects,
}

/// One decorative effect list entry, approximated by the composed-shape
/// builder without changing the core IR shape model.
#[derive(Clone, Debug, Default)]
pub(crate) struct ShapeEffects {
    /// Outer glow.
    pub glow: Option<Glow>,
    /// Inner shadow (uses the same colour/offset/blur fields as an outer one).
    pub inner_shadow: Option<Shadow>,
    /// Reflection below the shape.
    pub reflection: Option<Reflection>,
    /// Soft-edge radius in millimetres.
    pub soft_edge: Option<f64>,
}

/// An `a:glow` entry.
#[derive(Clone, Debug)]
pub(crate) struct Glow {
    /// Glow colour, alpha included.
    pub color: Rgba,
    /// Glow radius in millimetres.
    pub radius: f64,
}

/// An `a:reflection` entry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Reflection {
    /// Opacity of the reflected copy.
    pub opacity: f64,
    /// Gap below the shape in millimetres.
    pub distance: f64,
}

struct ParsedEffects {
    shadow: Option<Shadow>,
    glow: Option<Glow>,
    inner_shadow: Option<Shadow>,
    reflection: Option<Reflection>,
    soft_edge: Option<f64>,
}

impl ShapeProperties {
    /// Return the preset pattern fill, when the shape declares one.
    pub fn pattern(&self) -> Option<&PatternSpec> {
        match &self.fill {
            Some(FillSpec::Pattern(pattern)) => Some(pattern),
            _ => None,
        }
    }

    /// Convert into the three pieces of a composed shape.
    pub fn build(
        &self,
    ) -> (
        ofdbox_folio_ir::Geometry,
        Option<Paint>,
        Option<StrokePaint>,
        bool,
    ) {
        let fill = self.fill.as_ref().map(|fill| fill.build(self.xfrm.extent));
        let stroke = self.stroke.clone();
        let (geometry, approximated) = match &self.geometry {
            Some(GeometryKind::Custom(paths)) => {
                match custom_geometry_path(
                    paths,
                    self.xfrm.extent,
                    fill.is_some(),
                    stroke.is_some(),
                ) {
                    Some(path) => (ofdbox_folio_ir::Geometry::Path(Arc::new(path)), false),
                    None => GeometryKind::Rect.build(self.xfrm.extent),
                }
            }
            Some(geometry) => geometry.clone().build(self.xfrm.extent),
            None => GeometryKind::Rect.build(self.xfrm.extent),
        };
        (geometry, fill, stroke, approximated)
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
            properties.geometry = Some(parse_cust_geom(reader, element, has_children)?);
        }
        "solidFill" | "gradFill" | "noFill" | "grpFill" | "pattFill" | "blipFill" => {
            properties.fill = parse_fill(reader, ctx, element, has_children)?;
        }
        "ln" => {
            let line = parse_line_properties(reader, ctx, element, has_children)?;
            properties.stroke = line.stroke;
            properties.head_end = line.head_end;
            properties.tail_end = line.tail_end;
        }
        "effectLst" => {
            let effects = parse_shape_effects(reader, ctx, has_children)?;
            let has_shadow = effects.shadow.is_some();
            properties.shadow = effects.shadow;
            properties.effects.glow = effects.glow;
            properties.effects.inner_shadow = effects.inner_shadow;
            properties.effects.reflection = effects.reflection;
            properties.effects.soft_edge = if has_shadow { None } else { effects.soft_edge };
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
        "solidFill" => {
            Ok(parse_solid_fill(reader, ctx, element, has_children)?.map(FillSpec::Solid))
        }
        "gradFill" => parse_gradient_fill(reader, ctx, element, has_children),
        "pattFill" => parse_pattern_fill(reader, ctx, element, has_children),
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

/// Parse an `a:effectLst` subtree including the decoration effects
/// approximated by the composed-shape builder. Unsupported entries are still
/// counted for diagnostics.
fn parse_shape_effects(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    has_children: bool,
) -> Result<ParsedEffects, PptxError> {
    let mut effects = ParsedEffects {
        shadow: None,
        glow: None,
        inner_shadow: None,
        reflection: None,
        soft_edge: None,
    };
    if !has_children {
        return Ok(effects);
    }
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "outerShdw" => {
                    effects.shadow = parse_outer_shadow(reader, ctx, &child, true)?;
                }
                "innerShdw" => {
                    effects.inner_shadow = parse_inner_shadow(reader, ctx, &child, true)?;
                }
                "glow" => {
                    effects.glow = parse_glow(reader, ctx, &child, true)?;
                }
                "reflection" => {
                    effects.reflection = parse_reflection(reader, ctx, &child, true)?;
                }
                "softEdge" => {
                    effects.soft_edge = parse_soft_edge(reader, ctx, &child, true)?;
                }
                _ => {
                    ctx.unsupported_effects += 1;
                    skip_element(reader, &child)?;
                }
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "outerShdw" => {
                    effects.shadow = parse_outer_shadow(reader, ctx, &child, false)?;
                }
                "innerShdw" => {
                    effects.inner_shadow = parse_inner_shadow(reader, ctx, &child, false)?;
                }
                "glow" => {
                    effects.glow = parse_glow(reader, ctx, &child, false)?;
                }
                "reflection" => {
                    effects.reflection = parse_reflection(reader, ctx, &child, false)?;
                }
                "softEdge" => {
                    effects.soft_edge = parse_soft_edge(reader, ctx, &child, false)?;
                }
                _ => ctx.unsupported_effects += 1,
            },
            quick_xml::events::Event::End(_) => return Ok(effects),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:effectLst has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

/// Parse an `a:innerShdw` element using the same geometry attributes as
/// `a:outerShdw`.
fn parse_inner_shadow(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<Shadow>, PptxError> {
    let blur = attr_f64(element, "blurRad").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    let dist = attr_f64(element, "dist").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    let angle = attr_f64(element, "dir").unwrap_or(0.0).to_radians() / 60_000.0;
    let color = parse_effect_color(reader, ctx, has_children, Rgba::new(0, 0, 0, 102))?;
    Ok(Some(Shadow {
        color,
        offset: (dist * angle.cos(), dist * angle.sin()),
        blur,
    }))
}

/// Parse an `a:glow` element.
fn parse_glow(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<Glow>, PptxError> {
    let radius = attr_f64(element, "rad").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    let color = parse_effect_color(reader, ctx, has_children, Rgba::new(255, 255, 255, 255))?;
    Ok((radius > 0.0).then_some(Glow { color, radius }))
}

/// Parse an `a:reflection` element; the reflection is approximated as a
/// vertically flipped, semi-transparent copy below the shape.
fn parse_reflection(
    reader: &mut XmlReader<'_>,
    _ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<Reflection>, PptxError> {
    if has_children {
        skip_element(reader, element)?;
    }
    let opacity = attr_f64(element, "stA").map_or(0.5, |value| (value / 100_000.0).clamp(0.0, 1.0));
    let distance = attr_f64(element, "dist").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    Ok((opacity > 0.0).then_some(Reflection { opacity, distance }))
}

/// Parse an `a:softEdge` element.
fn parse_soft_edge(
    reader: &mut XmlReader<'_>,
    _ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<f64>, PptxError> {
    if has_children {
        skip_element(reader, element)?;
    }
    let radius = attr_f64(element, "rad").map_or(0.0, |value| emu_to_mm(value as i64).max(0.0));
    Ok((radius > 0.0).then_some(radius))
}

/// Read the colour child of a glow or inner shadow.
fn parse_effect_color(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    has_children: bool,
    default: Rgba,
) -> Result<Rgba, PptxError> {
    let mut color = default;
    if !has_children {
        return Ok(color);
    }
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
                return Err(PptxError::Structure(
                    "an effect colour has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
    Ok(color)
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
                "glow" => {
                    if let Some(glow) = parse_glow(reader, ctx, &child, true)? {
                        shadow = Some(Shadow {
                            color: glow.color,
                            offset: (0.0, 0.0),
                            blur: glow.radius,
                        });
                    }
                }
                "reflection" => {
                    ctx.text_reflection = parse_reflection(reader, ctx, &child, true)?;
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
                "glow" => {
                    if let Some(glow) = parse_glow(reader, ctx, &child, false)? {
                        shadow = Some(Shadow {
                            color: glow.color,
                            offset: (0.0, 0.0),
                            blur: glow.radius,
                        });
                    }
                }
                "reflection" => {
                    ctx.text_reflection = parse_reflection(reader, ctx, &child, false)?;
                }
                _ => ctx.unsupported_effects += 1,
            },
            quick_xml::events::Event::End(_) => return Ok(shadow),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:effectLst has no end tag".to_owned(),
                ));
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
                    return Err(PptxError::Structure(
                        "a:outerShdw has no end tag".to_owned(),
                    ));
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
                    background =
                        parse_background_picture(reader, ctx, true, resolve_image, page_size)?;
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
        crate::slide::parse_blip_fill(
            reader,
            ctx,
            &mut embed,
            &mut crop,
            &mut alpha,
            &mut effects,
        )?;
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
        Ok(crate::slide::Part::ChartUserShapes(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture background's relationship names chart user shapes; it was skipped",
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
        Ok(crate::slide::Part::OlePreview(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture background's relationship names an OLE preview; it was skipped",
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
    Ok(colors
        .first()
        .zip(colors.get(1))
        .map(|(dark, light)| (dark.clone(), light.clone())))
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
    let previous = ctx.placeholder_colour.clone();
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
                        // Offsets may be negative (pictures pushed past the
                        // slide edge, group child origins).
                        xfrm.offset = Point::new(
                            attr_f64(&child, "x").map_or(0.0, |value| emu_to_mm(value as i64)),
                            attr_f64(&child, "y").map_or(0.0, |value| emu_to_mm(value as i64)),
                        );
                    }
                    "ext" => {
                        xfrm.extent = Size::new(
                            attr_u64(&child, "cx")
                                .map_or(0.0, |value| emu_to_mm(i64::try_from(value).unwrap_or(0))),
                            attr_u64(&child, "cy")
                                .map_or(0.0, |value| emu_to_mm(i64::try_from(value).unwrap_or(0))),
                        );
                    }
                    "chOff" => {
                        xfrm.child_offset = Some(Point::new(
                            attr_f64(&child, "x").map_or(0.0, |value| emu_to_mm(value as i64)),
                            attr_f64(&child, "y").map_or(0.0, |value| emu_to_mm(value as i64)),
                        ));
                    }
                    "chExt" => {
                        xfrm.child_extent = Some(Size::new(
                            attr_u64(&child, "cx")
                                .map_or(0.0, |value| emu_to_mm(i64::try_from(value).unwrap_or(0))),
                            attr_u64(&child, "cy")
                                .map_or(0.0, |value| emu_to_mm(i64::try_from(value).unwrap_or(0))),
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

/// Build the geometry of a custom shape from its paths that take part in the
/// fill and/or outline.
fn custom_geometry_path(
    paths: &[CustomPath],
    extent: Size,
    want_fill: bool,
    want_stroke: bool,
) -> Option<Path> {
    let keep = |path: &CustomPath| match (want_fill, want_stroke) {
        (true, false) => path.fill,
        (false, true) => path.stroke,
        (true, true) => path.fill || path.stroke,
        (false, false) => true,
    };
    let mut selected: Vec<&CustomPath> = paths.iter().filter(|path| keep(path)).collect();
    if selected.is_empty() {
        selected = paths.iter().collect();
    }
    let mut builder = ofdbox_folio_ir::PathBuilder::new();
    for path in selected {
        path.append_to(&mut builder, extent);
    }
    let path = builder.into_path();
    (!path.is_empty()).then_some(path)
}

/// Read an `a:custGeom` subtree into its paths.
fn parse_cust_geom(
    reader: &mut XmlReader<'_>,
    _element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<GeometryKind, PptxError> {
    let mut guides: HashMap<String, String> = HashMap::new();
    let mut paths = Vec::new();
    if has_children {
        loop {
            match reader.read_event().map_err(xml_error)? {
                quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                    "gdLst" => parse_guide_list(reader, &mut guides)?,
                    "pathLst" => parse_custom_paths(reader, &guides, &mut paths)?,
                    _ => skip_element(reader, &child)?,
                },
                quick_xml::events::Event::End(_) => break,
                quick_xml::events::Event::Eof => {
                    return Err(PptxError::Structure("a:custGeom has no end tag".to_owned()));
                }
                _ => {}
            }
        }
    }
    Ok(GeometryKind::Custom(paths))
}

fn parse_guide_list(
    reader: &mut XmlReader<'_>,
    guides: &mut HashMap<String, String>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => {
                if child.local_name().as_ref() == "gd" {
                    record_guide(&child, guides);
                    skip_element(reader, &child)?;
                } else {
                    skip_element(reader, &child)?;
                }
            }
            quick_xml::events::Event::Empty(child) => {
                if child.local_name().as_ref() == "gd" {
                    record_guide(&child, guides);
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:gdLst has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn record_guide(element: &quick_xml::events::BytesStart<'_>, guides: &mut HashMap<String, String>) {
    if let (Some(name), Some(formula)) = (attr(element, "name"), attr(element, "fmla")) {
        guides.insert(name, formula);
    }
}

fn parse_custom_paths(
    reader: &mut XmlReader<'_>,
    guides: &HashMap<String, String>,
    paths: &mut Vec<CustomPath>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => {
                if child.local_name().as_ref() == "path" {
                    let width = attr(&child, "w")
                        .and_then(|value| value.trim().parse::<f64>().ok())
                        .filter(|value| *value > 0.0)
                        .unwrap_or(1.0);
                    let height = attr(&child, "h")
                        .and_then(|value| value.trim().parse::<f64>().ok())
                        .filter(|value| *value > 0.0)
                        .unwrap_or(1.0);
                    let fill = attr(&child, "fill").as_deref() != Some("none");
                    let stroke = !matches!(attr(&child, "stroke").as_deref(), Some("0" | "false"));
                    let mut commands = Vec::new();
                    parse_path_commands(reader, guides, width, height, &mut commands)?;
                    paths.push(CustomPath {
                        width,
                        height,
                        fill,
                        stroke,
                        commands,
                    });
                } else {
                    skip_element(reader, &child)?;
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:pathLst has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_path_commands(
    reader: &mut XmlReader<'_>,
    guides: &HashMap<String, String>,
    width: f64,
    height: f64,
    commands: &mut Vec<CustomCommand>,
) -> Result<(), PptxError> {
    let resolve = |element: &quick_xml::events::BytesStart<'_>, name: &str| -> f64 {
        attr(element, name)
            .map(|token| custom_guide_value(&token, guides, width, height, 0))
            .unwrap_or(0.0)
    };
    let mut current = (0.0_f64, 0.0_f64);
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(command) => {
                let name = command.local_name().as_ref().to_owned();
                match name.as_str() {
                    "moveTo" | "lnTo" | "cubicBezTo" | "quadBezTo" | "arcTo" => {
                        let (wr, hr, st_ang, sw_ang) = if name == "arcTo" {
                            (
                                resolve(&command, "wR"),
                                resolve(&command, "hR"),
                                resolve(&command, "stAng") / 60_000.0,
                                resolve(&command, "swAng") / 60_000.0,
                            )
                        } else {
                            (0.0, 0.0, 0.0, 0.0)
                        };
                        let mut points: Vec<(f64, f64)> = Vec::new();
                        loop {
                            match reader.read_event().map_err(xml_error)? {
                                quick_xml::events::Event::Start(point) => {
                                    if point.local_name().as_ref() == "pt" {
                                        points.push((resolve(&point, "x"), resolve(&point, "y")));
                                    }
                                    skip_element(reader, &point)?;
                                }
                                quick_xml::events::Event::Empty(point) => {
                                    if point.local_name().as_ref() == "pt" {
                                        points.push((resolve(&point, "x"), resolve(&point, "y")));
                                    }
                                }
                                quick_xml::events::Event::End(_) => break,
                                quick_xml::events::Event::Eof => {
                                    return Err(PptxError::Structure(
                                        "a:custGeom command has no end tag".to_owned(),
                                    ));
                                }
                                _ => {}
                            }
                        }
                        match name.as_str() {
                            "moveTo" => {
                                if let Some(&(x, y)) = points.first() {
                                    commands.push(CustomCommand::MoveTo(x, y));
                                    current = (x, y);
                                }
                            }
                            "lnTo" => {
                                if let Some(&(x, y)) = points.first() {
                                    commands.push(CustomCommand::LineTo(x, y));
                                    current = (x, y);
                                }
                            }
                            "cubicBezTo" => {
                                if points.len() >= 3 {
                                    let p0 = points[points.len() - 3];
                                    let p1 = points[points.len() - 2];
                                    let p2 = points[points.len() - 1];
                                    commands.push(CustomCommand::CubicTo(
                                        p0.0, p0.1, p1.0, p1.1, p2.0, p2.1,
                                    ));
                                    current = p2;
                                }
                            }
                            "quadBezTo" => {
                                if points.len() >= 2 {
                                    let p0 = points[points.len() - 2];
                                    let p1 = points[points.len() - 1];
                                    commands.push(CustomCommand::QuadTo(p0.0, p0.1, p1.0, p1.1));
                                    current = p1;
                                }
                            }
                            "arcTo" => {
                                let start = st_ang.to_radians();
                                let sweep = sw_ang.to_radians();
                                let centre =
                                    (current.0 - wr * start.cos(), current.1 - hr * start.sin());
                                let steps = ((sweep.abs() / std::f64::consts::FRAC_PI_2).ceil()
                                    as usize)
                                    .clamp(1, 16);
                                let delta = sweep / steps as f64;
                                let mut angle = start;
                                for _ in 0..steps {
                                    let next = angle + delta;
                                    let p0 =
                                        (centre.0 + wr * angle.cos(), centre.1 + hr * angle.sin());
                                    let p1 =
                                        (centre.0 + wr * next.cos(), centre.1 + hr * next.sin());
                                    let alpha = 4.0 / 3.0 * ((next - angle) / 4.0).tan();
                                    let c1 = (
                                        p0.0 - alpha * wr * angle.sin(),
                                        p0.1 + alpha * hr * angle.cos(),
                                    );
                                    let c2 = (
                                        p1.0 + alpha * wr * next.sin(),
                                        p1.1 - alpha * hr * next.cos(),
                                    );
                                    commands.push(CustomCommand::CubicTo(
                                        c1.0, c1.1, c2.0, c2.1, p1.0, p1.1,
                                    ));
                                    current = p1;
                                    angle = next;
                                }
                            }
                            _ => {}
                        }
                    }
                    "close" => {
                        skip_element(reader, &command)?;
                        commands.push(CustomCommand::Close);
                    }
                    _ => skip_element(reader, &command)?,
                }
            }
            quick_xml::events::Event::Empty(command) => {
                if command.local_name().as_ref() == "close" {
                    commands.push(CustomCommand::Close);
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:path has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Evaluate a custom-geometry coordinate: a number, a built-in guide or a
/// guide from `a:gdLst`.
fn custom_guide_value(
    token: &str,
    guides: &HashMap<String, String>,
    width: f64,
    height: f64,
    depth: u32,
) -> f64 {
    if let Ok(value) = token.trim().parse::<f64>() {
        return value;
    }
    if depth > 16 {
        return 0.0;
    }
    match token {
        "w" => return width,
        "h" => return height,
        "l" | "t" => return 0.0,
        "r" => return width,
        "b" => return height,
        "hc" => return width / 2.0,
        "vc" => return height / 2.0,
        "ss" => return width.min(height),
        "ls" => return width.max(height),
        _ => {}
    }
    let Some(formula) = guides.get(token) else {
        return 0.0;
    };
    let mut parts = formula.split_whitespace();
    let Some(operator) = parts.next() else {
        return 0.0;
    };
    let args: Vec<f64> = parts
        .map(|part| custom_guide_value(part, guides, width, height, depth + 1))
        .collect();
    match operator {
        "*/" if args.len() >= 3 && args[2] != 0.0 => args[0] * args[1] / args[2],
        "+-" if args.len() >= 3 => args[0] + args[1] - args[2],
        "+/" if args.len() >= 3 && args[2] != 0.0 => (args[0] + args[1]) / args[2],
        "val" => args.first().copied().unwrap_or(0.0),
        "abs" => args.first().copied().unwrap_or(0.0).abs(),
        "max" => args.iter().copied().fold(f64::NEG_INFINITY, f64::max),
        "min" => args.iter().copied().fold(f64::INFINITY, f64::min),
        "pin" if args.len() >= 3 => args[1].clamp(args[0], args[2]),
        "sqrt" => args.first().copied().unwrap_or(0.0).max(0.0).sqrt(),
        "mod" => args.iter().map(|value| value * value).sum::<f64>().sqrt(),
        "sin" => args.first().copied().unwrap_or(0.0).to_radians().sin(),
        "cos" => args.first().copied().unwrap_or(0.0).to_radians().cos(),
        "tan" => args.first().copied().unwrap_or(0.0).to_radians().tan(),
        _ => 0.0,
    }
}

/// Read a preset geometry element.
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
        // Presets not implemented above are evaluated from the ECMA-376
        // definition data in preset_geometry.rs.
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
                return Err(PptxError::Structure(
                    "a:solidFill has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    };
    // Consume the rest of the fill element.
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a:solidFill has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
    Ok(color)
}

/// Read the colour child of an `fgClr`/`bgClr` wrapper and consume the rest of
/// that wrapper.
fn parse_color_container(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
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
                return Err(PptxError::Structure(
                    "a colour wrapper has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    };
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => skip_element(reader, &child)?,
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a colour wrapper has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
    Ok(color)
}

/// Parse an `a:pattFill` element. The pattern itself is approximated by the
/// alpha-weighted blend of its foreground and background colours.
fn parse_pattern_fill(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<FillSpec>, PptxError> {
    if !has_children {
        return Ok(None);
    }
    let preset = attr(element, "prst").unwrap_or_else(|| "pct50".to_owned());
    let mut foreground = Rgba::BLACK;
    let mut background = Rgba::WHITE;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(child) => match child.local_name().as_ref() {
                "fgClr" => {
                    if let Some(color) = parse_color_container(reader, ctx, true)? {
                        foreground = color;
                    }
                }
                "bgClr" => {
                    if let Some(color) = parse_color_container(reader, ctx, true)? {
                        background = color;
                    }
                }
                _ => skip_element(reader, &child)?,
            },
            quick_xml::events::Event::Empty(child) => match child.local_name().as_ref() {
                "fgClr" => {
                    if let Some(color) = parse_color_container(reader, ctx, false)? {
                        foreground = color;
                    }
                }
                "bgClr" => {
                    if let Some(color) = parse_color_container(reader, ctx, false)? {
                        background = color;
                    }
                }
                _ => {}
            },
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:pattFill has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    let pattern = PatternSpec {
        preset: preset.clone(),
        foreground: foreground.clone(),
        background: background.clone(),
    };
    if crate::pattern::supported(&preset) {
        ctx.warn(
            DiagnosticCode::Approximation,
            format!("pattern fill {preset} is drawn as tiled geometry"),
        );
        return Ok(Some(FillSpec::Pattern(pattern)));
    }
    // Use the preset density when it is a percentage, otherwise a half blend.
    let density = preset
        .strip_prefix("pct")
        .and_then(|value| value.parse::<f64>().ok())
        .map_or(0.5, |value| (value / 100.0).clamp(0.0, 1.0));
    let blend = |fg: u8, bg: u8| (f64::from(fg) * density + f64::from(bg) * (1.0 - density)) as u8;
    ctx.warn(
        DiagnosticCode::Approximation,
        format!("pattern fill {preset} is drawn as a blended solid"),
    );
    Ok(Some(FillSpec::Solid(Rgba::new(
        blend(foreground.r, background.r),
        blend(foreground.g, background.g),
        blend(foreground.b, background.b),
        blend(foreground.a, background.a),
    ))))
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
                    if attr(&child, "path")
                        .as_deref()
                        .is_some_and(|kind| kind != "circle")
                    {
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
                            if let Some(value) =
                                attr_u64(&child, "val").and_then(|value| i64::try_from(value).ok())
                            {
                                *color = apply_color_transform(color.clone(), &name, value);
                            }
                        }
                        "inv" | "gray" => {
                            *color = apply_color_transform(color.clone(), &name, 100_000);
                        }
                        _ => {}
                    }
                }
            }
            quick_xml::events::Event::End(_) => return Ok(color),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "colour element has no end tag".to_owned(),
                ));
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
                return ctx.placeholder_colour.clone();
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

struct LineProperties {
    stroke: Option<StrokePaint>,
    head_end: Option<LineEnd>,
    tail_end: Option<LineEnd>,
}

fn parse_line_end(element: &quick_xml::events::BytesStart<'_>) -> Option<LineEnd> {
    let kind = match attr(element, "type").as_deref() {
        Some("arrow") => LineEndKind::Arrow,
        Some("triangle") => LineEndKind::Triangle,
        Some("stealth") => LineEndKind::Stealth,
        Some("diamond") => LineEndKind::Diamond,
        Some("oval") => LineEndKind::Oval,
        _ => return None,
    };
    let factor = |name: &str| match attr(element, name).as_deref() {
        Some("sm") => 6.0,
        Some("lg") => 15.0,
        _ => 9.0,
    };
    Some(LineEnd {
        kind,
        width: factor("w"),
        length: factor("len"),
    })
}

pub(crate) fn parse_line(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<Option<StrokePaint>, PptxError> {
    Ok(parse_line_properties(reader, ctx, element, has_children)?.stroke)
}

fn parse_line_properties(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    element: &quick_xml::events::BytesStart<'_>,
    has_children: bool,
) -> Result<LineProperties, PptxError> {
    let empty = LineProperties {
        stroke: None,
        head_end: None,
        tail_end: None,
    };
    // DrawingML's default outline width is 0.75 pt (9525 EMU) when a:ln omits w.
    let default_width = emu_to_mm(9525);
    let width = attr_u64(element, "w").map_or(default_width, |value| {
        emu_to_mm(i64::try_from(value).unwrap_or(0))
    });
    if width <= 0.0 {
        // A line of zero width paints nothing.
        if has_children {
            skip_element(reader, element)?;
        }
        return Ok(empty);
    }
    let mut paint: Option<Paint> = None;
    let mut no_fill = false;
    let mut dash: Option<String> = None;
    let mut cap = ofdbox_folio_ir::LineCap::Butt;
    let mut join = ofdbox_folio_ir::LineJoin::Miter;
    let mut head_end = None;
    let mut tail_end = None;
    if let Some(value) = attr(element, "cap") {
        cap = match value.as_str() {
            "rnd" => ofdbox_folio_ir::LineCap::Round,
            "sq" => ofdbox_folio_ir::LineCap::Square,
            _ => ofdbox_folio_ir::LineCap::Butt,
        };
    }
    if !has_children {
        return Ok(empty);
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
                "headEnd" => {
                    head_end = parse_line_end(&child);
                    skip_element(reader, &child)?;
                }
                "tailEnd" => {
                    tail_end = parse_line_end(&child);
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
                "headEnd" => head_end = parse_line_end(&child),
                "tailEnd" => tail_end = parse_line_end(&child),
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
        return Ok(LineProperties {
            stroke: None,
            head_end: None,
            tail_end: None,
        });
    }
    let paint = paint.unwrap_or(Paint::Color(Rgba::BLACK));
    let stroke = StrokePaint {
        paint,
        style: StrokeStyle {
            width,
            cap,
            join,
            dash: dash_pattern(dash.as_deref(), width),
            dash_offset: 0.0,
            miter_limit: 4.0,
        },
    };
    Ok(LineProperties {
        stroke: Some(stroke),
        head_end,
        tail_end,
    })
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
    fn custom_geometry_reads_guides_and_path_roles() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="914400"/></a:xfrm>
               <a:custGeom><a:avLst/><a:gdLst><a:gd name="half" fmla="*/ w 1 2"/></a:gdLst>
                 <a:pathLst>
                   <a:path w="100" h="100" fill="none">
                     <a:moveTo><a:pt x="0" y="0"/></a:moveTo>
                     <a:lnTo><a:pt x="w" y="half"/></a:lnTo>
                   </a:path>
                   <a:path w="100" h="100" stroke="0">
                     <a:moveTo><a:pt x="0" y="0"/></a:moveTo>
                     <a:lnTo><a:pt x="50" y="100"/></a:lnTo>
                     <a:close/>
                   </a:path>
                 </a:pathLst></a:custGeom>
               <a:noFill/><a:ln w="12700"><a:solidFill><a:srgbClr val="002060"/></a:solidFill></a:ln>
               </p:spPr>"#,
        );
        let (geometry, fill, stroke, approximated) = properties.build();
        assert!(!approximated);
        assert!(fill.is_none());
        assert!(stroke.is_some());
        let ofdbox_folio_ir::Geometry::Path(path) = geometry else {
            panic!("expected a path");
        };
        // Only the stroke-enabled first path is outlined.
        let points: Vec<_> = path
            .segments()
            .iter()
            .filter_map(|segment| match segment {
                ofdbox_folio_ir::PathSegment::LineTo(point) => Some(*point),
                _ => None,
            })
            .collect();
        assert_eq!(points.len(), 1);
        assert!((points[0].x - 25.4).abs() < 1e-6, "x = {}", points[0].x);
        assert!((points[0].y - 12.7).abs() < 1e-6, "y = {}", points[0].y);

        let (properties, _) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="914400"/></a:xfrm>
               <a:custGeom><a:avLst/><a:gdLst/><a:pathLst>
                 <a:path w="100" h="100" fill="none">
                   <a:moveTo><a:pt x="0" y="0"/></a:moveTo>
                   <a:lnTo><a:pt x="100" y="0"/></a:lnTo>
                 </a:path>
                 <a:path w="100" h="100" stroke="0">
                   <a:moveTo><a:pt x="0" y="0"/></a:moveTo>
                   <a:lnTo><a:pt x="0" y="100"/></a:lnTo>
                 </a:path>
               </a:pathLst></a:custGeom><a:solidFill><a:srgbClr val="FF0000"/></a:solidFill></p:spPr>"#,
        );
        let (geometry, fill, stroke, _) = properties.build();
        assert!(fill.is_some());
        assert!(stroke.is_none());
        let ofdbox_folio_ir::Geometry::Path(path) = geometry else {
            panic!("expected a path");
        };
        let points: Vec<_> = path
            .segments()
            .iter()
            .filter_map(|segment| match segment {
                ofdbox_folio_ir::PathSegment::LineTo(point) => Some(*point),
                _ => None,
            })
            .collect();
        assert_eq!(points.len(), 1);
        assert!((points[0].y - 25.4).abs() < 1e-6, "y = {}", points[0].y);
        ctx.finish();
        assert!(ctx.diagnostics.is_empty(), "{:?}", ctx.diagnostics);
    }

    #[test]
    fn a_generic_preset_becomes_a_path() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="457200"/></a:xfrm>
               <a:prstGeom prst="moon"/></p:spPr>"#,
        );
        let (geometry, _, _, approximated) = properties.build();
        assert!(!approximated);
        match geometry {
            ofdbox_folio_ir::Geometry::Path(path) => assert!(!path.is_empty()),
            other => panic!("expected a path, got {other:?}"),
        }
        ctx.finish();
        assert!(ctx.diagnostics.is_empty(), "{:?}", ctx.diagnostics);
    }

    #[test]
    fn unknown_presets_fall_back_to_a_rectangle() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:xfrm><a:ext cx="914400" cy="914400"/></a:xfrm><a:prstGeom prst="notARealPreset"/></p:spPr>"#,
        );
        let (geometry, _, _, approximated) = properties.build();
        assert!(approximated);
        assert!(matches!(geometry, ofdbox_folio_ir::Geometry::Rect(_)));
        ctx.finish();
        assert_eq!(ctx.diagnostics.len(), 1);
        assert!(ctx.diagnostics[0].message.contains("notARealPreset"));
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
        let ofdbox_folio_ir::Paint::RadialGradient(radial) = fill.build(Size::new(50.8, 25.4))
        else {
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
        let (properties, mut ctx) =
            parse(r#"<p:spPr><a:solidFill><a:schemeClr val="accent1"/></a:solidFill></p:spPr>"#);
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
    fn an_omitted_line_width_uses_the_default_075_pt() {
        let (properties, _) = parse(
            r#"<p:spPr><a:ln><a:solidFill><a:srgbClr val="C00000"/></a:solidFill></a:ln></p:spPr>"#,
        );
        let stroke = properties.stroke.expect("stroke");
        assert!((stroke.style.width - 0.75 * 25.4 / 72.0).abs() < 1e-9);
    }

    #[test]
    fn line_end_markers_parse_type_and_size() {
        let (properties, _) = parse(
            r#"<p:spPr><a:ln w="9525"><a:headEnd type="triangle" w="sm" len="lg"/><a:tailEnd type="arrow"/></a:ln></p:spPr>"#,
        );
        let head = properties.head_end.expect("head marker");
        assert_eq!(head.kind, LineEndKind::Triangle);
        assert_eq!(head.width, 6.0);
        assert_eq!(head.length, 15.0);
        let tail = properties.tail_end.expect("tail marker");
        assert_eq!(tail.kind, LineEndKind::Arrow);
        assert_eq!(tail.width, 9.0);
        assert_eq!(tail.length, 9.0);
    }

    #[test]
    fn line_end_none_is_ignored() {
        let (properties, _) = parse(
            r#"<p:spPr><a:ln w="9525"><a:headEnd type="none"/><a:tailEnd type="none"/></a:ln></p:spPr>"#,
        );
        assert!(properties.head_end.is_none());
        assert!(properties.tail_end.is_none());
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
    fn decoration_effects_are_parsed() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:effectLst>
                 <a:glow rad="12700"><a:srgbClr val="FF0000"/></a:glow>
                 <a:softEdge rad="25400"/>
                 <a:innerShdw blurRad="12700" dist="25400" dir="2700000">
                   <a:srgbClr val="000000"><a:alpha val="50000"/></a:srgbClr>
                 </a:innerShdw>
                 <a:reflection stA="40000" dist="12700"/>
               </a:effectLst></p:spPr>"#,
        );
        assert_eq!(ctx.unsupported_effects, 0);
        let glow = properties.effects.glow.as_ref().expect("glow");
        assert!((glow.radius - 25.4 / 72.0).abs() < 1e-6);
        assert_eq!(glow.color, Rgba::new(255, 0, 0, 255));
        assert!(
            (properties.effects.soft_edge.expect("soft edge") - 2.0 * 25.4 / 72.0).abs() < 1e-6
        );
        let inner = properties
            .effects
            .inner_shadow
            .as_ref()
            .expect("inner shadow");
        assert_eq!(inner.color, Rgba::new(0, 0, 0, 128));
        assert!(
            (inner.offset.0 - 0.498_903).abs() < 1e-4,
            "offset = {:?}",
            inner.offset
        );
        let reflection = properties.effects.reflection.as_ref().expect("reflection");
        assert!((reflection.opacity - 0.4).abs() < 1e-9);
        assert!((reflection.distance - 25.4 / 72.0).abs() < 1e-6);
        ctx.finish();
        assert!(ctx.diagnostics.is_empty(), "{:?}", ctx.diagnostics);
    }

    #[test]
    fn pattern_fill_keeps_its_preset_and_colours() {
        let (properties, mut ctx) = parse(
            r#"<p:spPr><a:pattFill prst="pct25">
                 <a:fgClr><a:srgbClr val="FF0000"/></a:fgClr>
                 <a:bgClr><a:srgbClr val="0000FF"/></a:bgClr>
               </a:pattFill></p:spPr>"#,
        );
        match properties.fill {
            Some(FillSpec::Pattern(pattern)) => {
                assert_eq!(pattern.preset, "pct25");
                assert_eq!(pattern.foreground, Rgba::new(255, 0, 0, 255));
                assert_eq!(pattern.background, Rgba::new(0, 0, 255, 255));
                assert_eq!(pattern.blend(), Rgba::new(63, 0, 191, 255));
            }
            other => panic!("expected a preset pattern fill, got {other:?}"),
        }
        ctx.finish();
        assert!(
            ctx.diagnostics
                .iter()
                .any(|diagnostic| diagnostic.message.contains("pattern fill pct25"))
        );
    }

    #[test]
    fn unknown_effects_are_still_counted() {
        let (_properties, ctx) =
            parse(r#"<p:spPr><a:effectLst><a:prstShdw dir="0"/></a:effectLst></p:spPr>"#);
        assert_eq!(ctx.unsupported_effects, 1);
    }
}
