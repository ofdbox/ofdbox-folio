//! Math layout for OFDBox Folio.
//!
//! The document-level LaTeX reader, Markdown reader and authoring APIs store a
//! formula source in [`ofdbox_folio_ir::MathRun`]. This crate turns that source
//! into vector elements in millimeters using the RaTeX parser and layout
//! engine. It does not render pages or encode PDF/PNG; it produces Fixed IR
//! paths that the normal layout and writer pipeline can consume.
//!
//! Built-in glyph coverage comes from the KaTeX fonts embedded by
//! `ratex-katex-fonts` and is rendered as outlines, so output does not depend
//! on an installed TeX distribution. Characters outside those fonts, including
//! CJK fallback glyphs, are skipped in this first integration.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Element, FillRule, Matrix, Paint, Path, PathElement, Point, Rgba, StrokePaint, StrokeStyle,
    Twips,
};
use ratex_font::FontId;
use ratex_types::color::Color;
use ratex_types::display_item::DisplayItem;
use ratex_types::math_style::MathStyle;
use ratex_types::path_command::PathCommand;
use ttf_parser::OutlineBuilder;

/// Error raised while parsing or laying out a math formula.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MathError {
    /// The formula is not valid LaTeX math.
    #[error("invalid math source: {0}")]
    Parse(String),
    /// The parsed formula exceeded layout limits or could not be laid out.
    #[error("math layout failed: {0}")]
    Layout(String),
    /// The requested font size is not usable.
    #[error("invalid math font size: {0}")]
    InvalidFontSize(f64),
}

/// A laid-out formula in millimeters.
///
/// `width` is the horizontal advance, `height` is the distance above the
/// baseline and `depth` is the distance below it. `elements` are positioned
/// relative to the top-left corner of that box.
#[derive(Clone, Debug, PartialEq)]
pub struct MathBox {
    /// Horizontal advance, millimeters.
    pub width: f64,
    /// Height above the baseline, millimeters.
    pub height: f64,
    /// Depth below the baseline, millimeters.
    pub depth: f64,
    /// Vector drawing elements relative to the formula's top-left corner.
    pub elements: Vec<Element>,
}

impl MathBox {
    /// Horizontal advance in twips.
    pub fn width_twips(&self) -> Twips {
        Twips::from_mm(self.width)
    }

    /// Height above the baseline in twips.
    pub fn height_twips(&self) -> Twips {
        Twips::from_mm(self.height)
    }

    /// Depth below the baseline in twips.
    pub fn depth_twips(&self) -> Twips {
        Twips::from_mm(self.depth)
    }
}

/// Parse and lay out a LaTeX math fragment.
///
/// `font_size` is the base em size in millimeters. `color` is the default
/// formula color; explicit color commands in the source still apply.
pub fn layout_math(
    source: &str,
    display: bool,
    font_size: f64,
    color: Rgba,
) -> Result<MathBox, MathError> {
    if !font_size.is_finite() || font_size <= 0.0 {
        return Err(MathError::InvalidFontSize(font_size));
    }
    let nodes = ratex_parser::parse(source).map_err(|error| MathError::Parse(error.to_string()))?;
    let style = if display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let options = ratex_layout::LayoutOptions {
        style,
        color: to_ratex_color(color),
        ..Default::default()
    };
    let tree = ratex_layout::layout(&nodes, &options);
    ratex_layout::validate_layout(&tree).map_err(MathError::Layout)?;
    let display_list = ratex_layout::to_display_list(&tree);
    let converter = Converter { em: font_size };
    let elements = display_list
        .items
        .iter()
        .filter_map(|item| converter.item(item))
        .collect();
    Ok(MathBox {
        width: display_list.width * font_size,
        height: display_list.height * font_size,
        depth: display_list.depth * font_size,
        elements,
    })
}

struct Converter {
    em: f64,
}

impl Converter {
    fn item(&self, item: &DisplayItem) -> Option<Element> {
        match item {
            DisplayItem::GlyphPath {
                x,
                y,
                scale,
                font,
                char_code,
                color,
            } => self.glyph(*x, *y, *scale, font, *char_code, *color),
            DisplayItem::Line {
                x,
                y,
                width,
                thickness,
                color,
                dashed,
            } => self.line(*x, *y, *width, *thickness, *color, *dashed),
            DisplayItem::Rect {
                x,
                y,
                width,
                height,
                color,
            } => self.rect(*x, *y, *width, *height, *color),
            DisplayItem::Path {
                x,
                y,
                commands,
                fill,
                color,
            } => self.path(*x, *y, commands, *fill, *color),
        }
    }

    fn glyph(
        &self,
        x: f64,
        y: f64,
        scale: f64,
        font: &str,
        char_code: u32,
        color: Color,
    ) -> Option<Element> {
        let font_id = FontId::parse(font)?;
        // The bundled crates cover the KaTeX faces used for math. CJK and
        // system-fallback faces need an external font provider and are left
        // for a later integration.
        if matches!(
            font_id,
            FontId::CjkRegular | FontId::CjkFallback | FontId::EmojiFallback
        ) {
            return None;
        }
        let filename = format!("KaTeX_{}.ttf", font_id.as_str());
        let bytes = ratex_katex_fonts::ttf_bytes(&filename)?;
        let face = ttf_parser::Face::parse(&bytes, 0).ok()?;
        let units_per_em = f64::from(face.units_per_em());
        if !units_per_em.is_finite() || units_per_em <= 0.0 {
            return None;
        }
        let character = char::from_u32(char_code)?;
        let mapped = ratex_font::katex_ttf_glyph_char(font_id, u32::from(character));
        let glyph_id = face.glyph_index(mapped)?;
        let mut builder = GlyphPathBuilder {
            path: Path::new(),
            scale: self.em * scale / units_per_em,
            origin_x: x * self.em,
            origin_y: y * self.em,
        };
        face.outline_glyph(glyph_id, &mut builder)?;
        if builder.path.is_empty() {
            return None;
        }
        Some(path_element(builder.path, true, color))
    }

    fn line(
        &self,
        x: f64,
        y: f64,
        width: f64,
        thickness: f64,
        color: Color,
        dashed: bool,
    ) -> Option<Element> {
        let thickness = thickness.max(0.0) * self.em;
        let x = x * self.em;
        let y = y * self.em;
        let width = width * self.em;
        if width <= 0.0 || thickness <= 0.0 {
            return None;
        }
        if dashed {
            let mut path = Path::new();
            path.move_to(Point::new(x, y));
            path.line_to(Point::new(x + width, y));
            let element = PathElement {
                path: Arc::new(path),
                transform: Matrix::IDENTITY,
                fill: None,
                stroke: Some(StrokePaint {
                    paint: Paint::Color(from_ratex_color(color)),
                    style: StrokeStyle {
                        width: thickness,
                        dash: vec![thickness * 3.0, thickness * 3.0],
                        ..Default::default()
                    },
                }),
                rule: FillRule::NonZero,
            };
            return Some(Element::Path(element));
        }
        let mut path = Path::new();
        path.move_to(Point::new(x, y - thickness / 2.0));
        path.line_to(Point::new(x + width, y - thickness / 2.0));
        path.line_to(Point::new(x + width, y + thickness / 2.0));
        path.line_to(Point::new(x, y + thickness / 2.0));
        path.close();
        Some(path_element(path, true, color))
    }

    fn rect(&self, x: f64, y: f64, width: f64, height: f64, color: Color) -> Option<Element> {
        if width <= 0.0 || height <= 0.0 {
            return None;
        }
        let mut path = Path::new();
        path.move_to(Point::new(x * self.em, y * self.em));
        path.line_to(Point::new((x + width) * self.em, y * self.em));
        path.line_to(Point::new((x + width) * self.em, (y + height) * self.em));
        path.line_to(Point::new(x * self.em, (y + height) * self.em));
        path.close();
        Some(path_element(path, true, color))
    }

    fn path(
        &self,
        x: f64,
        y: f64,
        commands: &[PathCommand],
        fill: bool,
        color: Color,
    ) -> Option<Element> {
        let ox = x * self.em;
        let oy = y * self.em;
        let mut path = Path::new();
        for command in commands {
            match command {
                PathCommand::MoveTo { x, y } => {
                    path.move_to(Point::new(ox + x * self.em, oy + y * self.em));
                }
                PathCommand::LineTo { x, y } => {
                    path.line_to(Point::new(ox + x * self.em, oy + y * self.em));
                }
                PathCommand::CubicTo {
                    x1,
                    y1,
                    x2,
                    y2,
                    x,
                    y,
                } => {
                    path.cubic_to(
                        Point::new(ox + x1 * self.em, oy + y1 * self.em),
                        Point::new(ox + x2 * self.em, oy + y2 * self.em),
                        Point::new(ox + x * self.em, oy + y * self.em),
                    );
                }
                PathCommand::QuadTo { x1, y1, x, y } => {
                    path.quadratic_to(
                        Point::new(ox + x1 * self.em, oy + y1 * self.em),
                        Point::new(ox + x * self.em, oy + y * self.em),
                    );
                }
                PathCommand::Close => path.close(),
            }
        }
        if path.is_empty() {
            return None;
        }
        if fill {
            Some(path_element(path, true, color))
        } else {
            Some(Element::Path(PathElement {
                path: Arc::new(path),
                transform: Matrix::IDENTITY,
                fill: None,
                stroke: Some(StrokePaint {
                    paint: Paint::Color(from_ratex_color(color)),
                    style: StrokeStyle {
                        width: self.em * 0.04,
                        ..Default::default()
                    },
                }),
                rule: FillRule::NonZero,
            }))
        }
    }
}

fn path_element(path: Path, fill: bool, color: Color) -> Element {
    Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: fill.then(|| Paint::Color(from_ratex_color(color))),
        stroke: None,
        rule: FillRule::NonZero,
    })
}

fn to_ratex_color(color: Rgba) -> Color {
    Color {
        r: f32::from(color.r) / 255.0,
        g: f32::from(color.g) / 255.0,
        b: f32::from(color.b) / 255.0,
        a: f32::from(color.a) / 255.0,
    }
}

fn from_ratex_color(color: Color) -> Rgba {
    let channel = |value: f32| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    Rgba::new(
        channel(color.r),
        channel(color.g),
        channel(color.b),
        channel(color.a),
    )
}

struct GlyphPathBuilder {
    path: Path,
    scale: f64,
    origin_x: f64,
    origin_y: f64,
}

impl GlyphPathBuilder {
    fn point(&self, x: f32, y: f32) -> Point {
        Point::new(
            self.origin_x + f64::from(x) * self.scale,
            self.origin_y - f64::from(y) * self.scale,
        )
    }
}

impl OutlineBuilder for GlyphPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.point(x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.point(x, y));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path.quadratic_to(self.point(x1, y1), self.point(x, y));
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path
            .cubic_to(self.point(x1, y1), self.point(x2, y2), self.point(x, y));
    }

    fn close(&mut self) {
        self.path.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lays_out_fractions_as_vector_paths() {
        let math = layout_math(
            r"\frac{1}{2}",
            false,
            Twips::from_pt(11.0).to_mm(),
            Rgba::BLACK,
        )
        .expect("fraction");
        assert!(math.width > 0.0);
        assert!(math.height > 0.0);
        assert!(math.depth >= 0.0);
        assert!(!math.elements.is_empty());
        assert!(
            math.elements
                .iter()
                .all(|element| matches!(element, Element::Path(_)))
        );
    }

    #[test]
    fn subscripts_report_depth() {
        let math = layout_math("x_i", false, Twips::from_pt(11.0).to_mm(), Rgba::BLACK)
            .expect("subscript");
        assert!(math.depth > 0.0);
    }

    #[test]
    fn display_style_grows_limits() {
        let inline = layout_math(
            r"\sum_{i=1}^n i",
            false,
            Twips::from_pt(11.0).to_mm(),
            Rgba::BLACK,
        )
        .expect("inline sum");
        let display = layout_math(
            r"\sum_{i=1}^n i",
            true,
            Twips::from_pt(11.0).to_mm(),
            Rgba::BLACK,
        )
        .expect("display sum");
        assert!(display.height > inline.height);
    }

    #[test]
    fn lays_out_align_environments() {
        let math = layout_math(
            r"\begin{align*}a &= b \\ c &= d\end{align*}",
            true,
            Twips::from_pt(11.0).to_mm(),
            Rgba::BLACK,
        )
        .expect("align");
        assert!(math.width > 0.0);
        assert!(math.height > 0.0);
        assert!(!math.elements.is_empty());
    }

    #[test]
    fn rejects_invalid_source_and_sizes() {
        assert!(matches!(
            layout_math(r"\frac{", false, 4.0, Rgba::BLACK),
            Err(MathError::Parse(_)) | Err(MathError::Layout(_))
        ));
        assert!(matches!(
            layout_math("x", false, 0.0, Rgba::BLACK),
            Err(MathError::InvalidFontSize(_))
        ));
    }

    #[test]
    fn explicit_color_is_preserved() {
        let math = layout_math(
            r"\color{red}{x}",
            false,
            Twips::from_pt(11.0).to_mm(),
            Rgba::BLACK,
        )
        .expect("colored formula");
        let has_red = math.elements.iter().any(|element| match element {
            Element::Path(path) => matches!(
                path.fill.as_ref(),
                Some(Paint::Color(color)) if color.r > 200 && color.g < 40 && color.b < 40
            ),
            _ => false,
        });
        assert!(has_red);
    }
}
