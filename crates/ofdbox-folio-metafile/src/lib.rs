//! Reads EMF and WMF metafiles into composed IR pictures.
//!
//! Windows applications embed metafiles (Enhanced Metafiles, `EMF`, and the
//! older Windows Metafiles, `WMF`) in documents as pictures that stay sharp at
//! any size. This crate interprets their drawing records and produces the same
//! composed items a presentation's own shapes become: paths with a fill and an
//! outline, raster bitmaps taken from the metafile's DIB records, and single
//! lines of text.
//!
//! Everything is expressed in the metafile's own millimetre space with the
//! origin at the top left of its frame, so a caller places the result like any
//! other picture:
//!
//! ```ignore
//! let picture = ofdbox_folio_metafile::read(bytes, &mut |image| store.add_image(image))?;
//! // picture.width by picture.height is the natural size in millimetres.
//! ```
//!
//! Text records become flow boxes carrying the face, size and colour the
//! metafile selected, because shaping and glyph placement belong to the layout
//! engine; GDI's exact cell metrics are approximated by the engine's own font
//! metrics.
//!
//! Each picture also reports native EMF+ coverage: whether the whole stream
//! fell back to legacy records, which legacy record types were drawn after
//! `GetDC`, and which EMF+ records were skipped. The fallback interpreter is
//! pure Rust and does not call the platform GDI.

mod dib;
mod emf;
mod emfplus;
mod wmf;

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use ofdbox_folio_ir::{
    Align, AssetId, Autofit, Block, BoxWrap, Clip, ComposedGroup, ComposedImage, ComposedItem,
    ComposedShape, FillRule, FlowBox, FontFamily, Geometry, ImageAsset, Inline, Insets, LineCap,
    LineJoin, Matrix, Paint, ParaStyle, Paragraph, Path, Point, Rect, Rgba, Size, StrokePaint,
    StrokeStyle, TabAlign, TabLeader, TabStop, TextRun, TextStyle, Twips, VerticalAlign,
    WritingMode,
};

/// A metafile picture: its natural size and its drawing, in paint order.
#[derive(Clone, Debug)]
pub struct Picture {
    /// Natural width in millimetres (the metafile's frame).
    pub width: f64,
    /// Natural height in millimetres.
    pub height: f64,
    /// Drawing in millimetres from the frame's top-left corner.
    pub items: Vec<ComposedItem>,
    /// Drawing records the reader did not reproduce.
    pub skipped: usize,
    /// Details about native EMF+ coverage and legacy fallback use.
    pub diagnostics: PictureDiagnostics,
}

/// Coverage details for one metafile picture.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PictureDiagnostics {
    /// An EMF+ stream was present but could not be played natively, so the
    /// whole picture was drawn from its legacy records.
    pub emf_plus_fallback: bool,
    /// Legacy GDI records drawn after an EMF+ `GetDC` record.
    pub legacy_fallback_records: usize,
    /// Legacy GDI record types drawn after EMF+ `GetDC`, with their counts.
    pub legacy_fallback_kinds: BTreeMap<u32, usize>,
    /// EMF+ record types that were present but not reproduced, with counts.
    pub emf_plus_skipped_records: BTreeMap<u16, usize>,
    /// Text records that used glyph indices instead of Unicode characters.
    pub glyph_index_text: usize,
}

/// Why a metafile could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The bytes are neither an EMF nor a WMF.
    Format,
    /// The file is malformed.
    Structure(String),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Format => write!(formatter, "not an EMF or WMF metafile"),
            Self::Structure(message) => write!(formatter, "malformed metafile: {message}"),
        }
    }
}

impl std::error::Error for Error {}

/// Whether the bytes start like an EMF or a WMF.
pub fn is_metafile(data: &[u8]) -> bool {
    emf::looks(data) || wmf::looks(data)
}

/// Caller-provided reverse cmap for text records that carry glyph indices
/// instead of Unicode characters. Metafile parsing does not embed a font
/// engine; callers that have a font can supply one through [`read_with_glyphs`].
pub trait GlyphTextSource {
    /// Map one glyph index for the given face and style to text.
    fn glyph_text(&mut self, face: &str, bold: bool, italic: bool, glyph: u16) -> Option<String>;
}

/// Read an EMF or WMF metafile into composed items.
///
/// `register` is called for every bitmap embedded in the metafile (its DIB
/// records) and returns the asset id the produced picture should refer to.
pub fn read(
    data: &[u8],
    register: &mut dyn FnMut(ImageAsset) -> AssetId,
) -> Result<Picture, Error> {
    read_inner(data, register, None)
}

/// Like [`read`], but resolves glyph-index text (legacy `ETO_GLYPH_INDEX` and
/// EMF+ `DrawDriverString` without the Unicode option) through a caller's font
/// cmap. Records whose glyphs cannot be resolved remain counted in
/// [`PictureDiagnostics::glyph_index_text`].
pub fn read_with_glyphs<'a>(
    data: &[u8],
    register: &'a mut dyn FnMut(ImageAsset) -> AssetId,
    glyphs: &'a mut dyn GlyphTextSource,
) -> Result<Picture, Error> {
    read_inner(data, register, Some(glyphs))
}

fn read_inner<'a>(
    data: &[u8],
    register: &'a mut dyn FnMut(ImageAsset) -> AssetId,
    glyphs: Option<&'a mut dyn GlyphTextSource>,
) -> Result<Picture, Error> {
    if emf::looks(data) {
        emf::read(data, register, glyphs)
    } else if wmf::looks(data) {
        wmf::read(data, register, glyphs)
    } else {
        Err(Error::Format)
    }
}

/// How a text record's reference point sits horizontally on the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextAlignX {
    /// The reference point is the start of the line.
    Left,
    /// The reference point is the middle of the line.
    Center,
    /// The reference point is the end of the line.
    Right,
}

/// How a text record's reference point sits vertically on the line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TextAlignY {
    /// The reference point is the top of the text cell.
    Top,
    /// The reference point is the baseline.
    Baseline,
    /// The reference point is the bottom of the text cell.
    Bottom,
}

/// One text record's content.
#[derive(Clone, Debug)]
pub(crate) struct TextLine {
    /// The characters to draw.
    pub text: String,
    /// Face name from the selected font, empty when it names none.
    pub face: String,
    /// Em size in the logical units of the metafile's device context.
    pub em: f64,
    /// Text colour.
    pub color: Rgba,
    /// Bold weight.
    pub bold: bool,
    /// Italic.
    pub italic: bool,
    /// Underline.
    pub underline: bool,
    /// Strike-through.
    pub strike: bool,
    /// Horizontal alignment of the reference point.
    pub align_x: TextAlignX,
    /// Vertical alignment of the reference point.
    pub align_y: TextAlignY,
    /// Extra rotation from the font's escapement or orientation, in radians.
    pub rotation: f64,
    /// Extra character spacing, in logical units.
    pub letter_spacing: f64,
    /// Explicit tab stops, in logical units from the start of the text area.
    pub tab_stops: Vec<f64>,
    /// The reference point, in logical units.
    pub reference: Point,
}

/// A GDI pen as the metafile describes it.
#[derive(Clone, Debug)]
pub(crate) struct Pen {
    /// Line colour.
    pub color: Rgba,
    /// Width in logical units.
    pub width: f64,
    /// Raw pen style word (`PS_*` flags).
    pub style: u32,
    /// Whether the pen draws nothing.
    pub none: bool,
}

impl Default for Pen {
    fn default() -> Self {
        Self {
            color: Rgba::BLACK,
            width: 1.0,
            style: 0,
            none: false,
        }
    }
}

/// A GDI brush as the metafile describes it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Brush {
    /// Fill colour; `None` fills nothing (a hollow brush, or a pattern this
    /// reader does not paint).
    pub fill: Option<Rgba>,
}

/// A GDI font as the metafile describes it.
#[derive(Clone, Debug)]
pub(crate) struct Font {
    /// Face name (for example `Arial`).
    pub face: String,
    /// Height in logical units; negative means "character height".
    pub height: f64,
    /// Weight (`400` is regular, `700` is bold).
    pub weight: u32,
    /// Italic.
    pub italic: bool,
    /// Underline.
    pub underline: bool,
    /// Strike-through.
    pub strike: bool,
    /// Escapement in tenths of a degree.
    pub escapement: f64,
}

impl Default for Font {
    fn default() -> Self {
        Self {
            face: String::new(),
            height: -16.0,
            weight: 400,
            italic: false,
            underline: false,
            strike: false,
            escapement: 0.0,
        }
    }
}

/// An object a metafile created and can select again.
#[derive(Clone, Debug)]
pub(crate) enum Object {
    /// A pen.
    Pen(Pen),
    /// A brush.
    Brush(Brush),
    /// A font.
    Font(Font),
}

/// The pen's outline paint, or `None` when the pen draws nothing.
/// Width multiplier for a legacy EMF pen. Cosmetic pens keep their fixed unit;
/// geometric pens (PS_GEOMETRIC, bit 16 of the pen style) follow the logical
/// transform scale. The per-width rule is intentionally uniform; the sample
/// corpus gives no evidence for a separate width threshold.
pub(crate) fn pen_width_scale(pen: &Pen, transform_scale: f64) -> f64 {
    if pen.style & 0x1_0000 != 0 {
        transform_scale
    } else {
        1.0
    }
}

pub(crate) fn stroke_of(pen: &Pen, scale: f64, miter_limit: f64) -> Option<StrokePaint> {
    let style = pen.style & 0xF;
    if pen.none || style == 5 {
        return None;
    }
    let width_logical = if pen.width > 0.0 { pen.width } else { 1.0 };
    let width = (width_logical * scale).max(0.02);
    let geometric = pen.style & 0x1_0000 != 0;
    let cap = if geometric {
        if pen.style & 0x100 != 0 {
            LineCap::Square
        } else if pen.style & 0x200 != 0 {
            LineCap::Butt
        } else {
            LineCap::Round
        }
    } else {
        LineCap::Butt
    };
    let join = if geometric {
        if pen.style & 0x1000 != 0 {
            LineJoin::Bevel
        } else if pen.style & 0x2000 != 0 {
            LineJoin::Miter
        } else {
            LineJoin::Round
        }
    } else {
        LineJoin::Miter
    };
    // The dash patterns are multiples of the pen width, as Windows defines them.
    let multipliers: &[f64] = match style {
        1 => &[4.0, 3.0],
        2 => &[1.0, 3.0],
        3 => &[4.0, 3.0, 1.0, 3.0],
        4 => &[4.0, 3.0, 1.0, 3.0, 1.0, 3.0],
        _ => &[],
    };
    let dash = multipliers.iter().map(|value| value * width).collect();
    Some(StrokePaint {
        paint: Paint::Color(pen.color.clone()),
        style: StrokeStyle {
            width,
            cap,
            join,
            dash,
            dash_offset: 0.0,
            miter_limit: miter_limit.max(1.0),
        },
    })
}

/// A colour from a GDI `COLORREF` (`0x00BBGGRR`).
pub(crate) fn colorref(value: u32) -> Rgba {
    Rgba::new(
        (value & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        ((value >> 16) & 0xFF) as u8,
        255,
    )
}

/// Little-endian readers that answer zero for bytes outside the record.
pub(crate) fn u16_at(data: &[u8], offset: usize) -> u16 {
    data.get(offset..offset + 2)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u16::from_le_bytes)
}

/// An `i16` field.
pub(crate) fn i16_at(data: &[u8], offset: usize) -> i16 {
    u16_at(data, offset) as i16
}

/// A `u32` field.
pub(crate) fn u32_at(data: &[u8], offset: usize) -> u32 {
    data.get(offset..offset + 4)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u32::from_le_bytes)
}

/// An `i32` field.
pub(crate) fn i32_at(data: &[u8], offset: usize) -> i32 {
    u32_at(data, offset) as i32
}

/// An `f32` field.
pub(crate) fn f32_at(data: &[u8], offset: usize) -> f32 {
    f32::from_bits(u32_at(data, offset))
}

/// The drawing surface an interpreter fills with items.
pub(crate) struct Canvas<'a> {
    /// The items produced so far.
    pub items: Vec<ComposedItem>,
    /// Drawing records that were not reproduced.
    pub skipped: usize,
    /// EMF+ records skipped by native playback, by record type.
    pub(crate) emf_plus_skipped: BTreeMap<u16, usize>,
    /// Text records skipped because they used glyph indices.
    pub(crate) glyph_index_text: usize,
    /// While set, playback state is updated without emitting drawing items.
    pub(crate) suppress: bool,
    /// Open clipping groups collecting the items that follow.
    clips: Vec<ComposedGroup>,
    register: &'a mut dyn FnMut(ImageAsset) -> AssetId,
    glyphs: Option<&'a mut dyn GlyphTextSource>,
}

impl<'a> Canvas<'a> {
    /// Start a picture whose bitmaps are registered through `register`.
    pub fn new(register: &'a mut dyn FnMut(ImageAsset) -> AssetId) -> Self {
        Self {
            items: Vec::new(),
            skipped: 0,
            emf_plus_skipped: BTreeMap::new(),
            glyph_index_text: 0,
            suppress: false,
            clips: Vec::new(),
            register,
            glyphs: None,
        }
    }

    /// Start a picture with a caller-provided reverse cmap.
    pub(crate) fn with_glyphs(
        register: &'a mut dyn FnMut(ImageAsset) -> AssetId,
        glyphs: Option<&'a mut dyn GlyphTextSource>,
    ) -> Self {
        let mut canvas = Self::new(register);
        canvas.glyphs = glyphs;
        canvas
    }

    /// Resolve one glyph index through the caller's font source, if any.
    pub(crate) fn resolve_glyph(
        &mut self,
        face: &str,
        bold: bool,
        italic: bool,
        glyph: u16,
    ) -> Option<String> {
        match self.glyphs.as_mut() {
            Some(source) => (**source).glyph_text(face, bold, italic, glyph),
            None => None,
        }
    }

    fn push_item(&mut self, item: ComposedItem) {
        if self.suppress {
            return;
        }
        if let Some(group) = self.clips.last_mut() {
            group.children.push(item);
        } else {
            self.items.push(item);
        }
    }

    /// Start a clipping group for the items emitted from now on.
    pub(crate) fn begin_clip(&mut self, clip: Arc<Clip>) {
        if self.suppress {
            return;
        }
        self.clips.push(ComposedGroup {
            transform: Matrix::IDENTITY,
            clip: Some(clip),
            opacity: 1.0,
            children: Vec::new(),
        });
    }

    /// Close the innermost clipping group.
    pub(crate) fn end_clip(&mut self) {
        if let Some(group) = self.clips.pop() {
            let item = ComposedItem::Group(group);
            if let Some(parent) = self.clips.last_mut() {
                parent.children.push(item);
            } else {
                self.items.push(item);
            }
        }
    }

    /// Close every open clipping group.
    pub(crate) fn reset_clip(&mut self) {
        while !self.clips.is_empty() {
            self.end_clip();
        }
    }

    /// Count one drawing record that was not reproduced.
    pub fn skip(&mut self) {
        if !self.suppress {
            self.skipped += 1;
        }
    }

    /// Count one EMF+ record that was present but not reproduced.
    pub(crate) fn skip_emf_plus(&mut self, kind: u16) {
        if !self.suppress {
            self.skipped += 1;
            *self.emf_plus_skipped.entry(kind).or_default() += 1;
        }
    }

    /// Count one glyph-index text record that was not reproduced.
    pub(crate) fn skip_glyph_index_text(&mut self) {
        if !self.suppress {
            self.glyph_index_text += 1;
        }
    }

    /// A filled and/or stroked path; `transform` maps the path's own space to
    /// the picture's millimetres.
    pub fn path(
        &mut self,
        path: Path,
        transform: Matrix,
        fill: Option<Rgba>,
        stroke: Option<StrokePaint>,
        rule: FillRule,
    ) {
        if self.suppress || path.is_empty() || (fill.is_none() && stroke.is_none()) {
            return;
        }
        self.push_item(ComposedItem::Shape(Box::new(ComposedShape {
            geometry: Geometry::Path(Arc::new(path)),
            transform,
            fill: fill.map(Paint::Color),
            stroke,
            rule,
            text: None,
            link: None,
            shadow: None,
            text_shadow: None,
            text_reflection: None,
        })));
    }

    /// Draw a nested metafile picture under `transform`, clipped to `clip`.
    ///
    /// Image objects in EMF+ streams can embed a complete EMF metafile,
    /// usually a small vector drawing such as a chart ornament or logo. This
    /// recurses through the same pure-Rust reader and registers nested bitmaps
    /// through the outer canvas callback.
    pub(crate) fn nested_metafile(
        &mut self,
        data: &[u8],
        transform: Matrix,
        clip: Arc<Clip>,
    ) -> bool {
        if self.suppress {
            return true;
        }
        let picture = match crate::read(data, self.register) {
            Ok(picture) => picture,
            Err(_) => return false,
        };
        if !picture.items.is_empty() {
            self.push_item(ComposedItem::Group(ComposedGroup {
                transform,
                clip: Some(clip),
                children: picture.items,
                ..ComposedGroup::default()
            }));
        }
        true
    }

    /// A bitmap drawn into `rect` (in the metafile's logical units) under
    /// `transform`.
    pub fn image(&mut self, asset: ImageAsset, rect: Rect, transform: Matrix) {
        if self.suppress {
            return;
        }
        let id = (self.register)(asset);
        self.push_item(ComposedItem::Image(ComposedImage {
            asset: id,
            rect,
            transform,
            alpha: 1.0,
            link: None,
            shadow: None,
        }));
    }

    /// Draw one image asset at several rectangles/transforms without
    /// registering the same encoded image repeatedly.
    pub(crate) fn image_tiles(&mut self, asset: ImageAsset, placements: Vec<(Rect, Matrix)>) {
        if self.suppress || placements.is_empty() {
            return;
        }
        let id = (self.register)(asset);
        for (rect, transform) in placements {
            self.push_item(ComposedItem::Image(ComposedImage {
                asset: id,
                rect,
                transform,
                alpha: 1.0,
                link: None,
                shadow: None,
            }));
        }
    }

    /// A single line of text. `mapping` carries the metafile's logical space to
    /// millimetres, so the reference point and the rotation come from it.
    pub fn text(&mut self, line: &TextLine, mapping: Matrix) {
        if self.suppress {
            return;
        }
        let text = line.text.trim_end_matches('\0');
        if text.is_empty() {
            return;
        }
        let reference = mapping.transform_point(line.reference);
        let determinant = mapping.a * mapping.d - mapping.b * mapping.c;
        let scale = determinant.abs().sqrt();
        if !(scale.is_finite() && scale > 0.0)
            || !reference.x.is_finite()
            || !reference.y.is_finite()
        {
            return;
        }
        let em = if line.em > 0.0 { line.em } else { -line.em };
        let em_mm = em * scale;
        if !(em_mm.is_finite() && em_mm > 0.0) {
            return;
        }
        let rotation = if mapping.a == 0.0 && mapping.b == 0.0 {
            0.0
        } else {
            mapping.b.atan2(mapping.a)
        } + line.rotation;
        // The box is wide enough for any single line; its placement and the
        // paragraph's alignment put the reference point where GDI put it.
        let width = em_mm * (text.chars().count() as f64 * 1.4 + 8.0) + 40.0;
        let height = em_mm * 1.8;
        let (left, align) = match line.align_x {
            TextAlignX::Left => (0.0, Align::Left),
            TextAlignX::Center => (-width / 2.0, Align::Center),
            TextAlignX::Right => (-width, Align::Right),
        };
        // The layout engine's first baseline sits at about four fifths of the em
        // size below the top of the line.
        let top = match line.align_y {
            TextAlignY::Top => 0.0,
            TextAlignY::Baseline => -em_mm * 0.8,
            TextAlignY::Bottom => -em_mm,
        };
        let style = TextStyle {
            family: FontFamily::new(if line.face.is_empty() {
                "Arial".to_owned()
            } else {
                line.face.clone()
            }),
            size: Twips::from_mm(em_mm),
            bold: line.bold,
            italic: line.italic,
            underline: line.underline,
            strike: line.strike,
            color: line.color.clone(),
            ..TextStyle::default()
        };
        let paragraph = Paragraph {
            style: ParaStyle {
                align,
                ..ParaStyle::default()
            },
            runs: vec![Inline::Text(TextRun::new(text, style))],
            heading_level: None,
            anchor: None,
            mark: None,
            numbering: None,
        };
        let mut flow = FlowBox::new(Size::new(width, height), vec![Block::Paragraph(paragraph)]);
        flow.insets = Insets {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        };
        flow.wrap = BoxWrap::NoWrap;
        flow.autofit = Autofit::None;
        flow.writing_mode = WritingMode::Horizontal;
        flow.columns = 1;
        flow.anchor = VerticalAlign::Top;
        // The reference point anchors the line; the box offset is applied in the
        // line's own (rotated) frame, then the whole line is placed.
        let transform = Matrix::translate(left, top)
            .then(Matrix::rotate(rotation))
            .then(Matrix::translate(reference.x, reference.y));
        self.push_item(ComposedItem::Shape(Box::new(ComposedShape {
            geometry: Geometry::Rect(Rect::new(0.0, 0.0, width, height)),
            transform,
            fill: None,
            stroke: None,
            rule: FillRule::NonZero,
            text: Some(flow),
            link: None,
            shadow: None,
            text_shadow: None,
            text_reflection: None,
        })));
    }

    /// Draw text inside a layout rectangle. Unlike [`Self::text`], the flow
    /// box has the layout rectangle's size so the layout engine can wrap,
    /// align and vertically anchor the text.
    pub(crate) fn text_box(&mut self, line: &TextLine, layout: Rect, wrap: bool, mapping: Matrix) {
        if self.suppress {
            return;
        }
        let text = line.text.trim_end_matches('\0');
        if text.is_empty() {
            return;
        }
        let reference = mapping.transform_point(Point::new(layout.x, layout.y));
        let determinant = mapping.a * mapping.d - mapping.b * mapping.c;
        let scale = determinant.abs().sqrt();
        if !(scale.is_finite() && scale > 0.0)
            || !reference.x.is_finite()
            || !reference.y.is_finite()
        {
            return;
        }
        let em = if line.em > 0.0 { line.em } else { -line.em };
        let em_mm = em * scale;
        if !(em_mm.is_finite() && em_mm > 0.0) {
            return;
        }
        let rotation = if mapping.a == 0.0 && mapping.b == 0.0 {
            0.0
        } else {
            mapping.b.atan2(mapping.a)
        } + line.rotation;
        let width = layout.width.abs() * scale;
        let height = layout.height.abs() * scale;
        let align = match line.align_x {
            TextAlignX::Left => Align::Left,
            TextAlignX::Center => Align::Center,
            TextAlignX::Right => Align::Right,
        };
        let anchor = match line.align_y {
            TextAlignY::Top => VerticalAlign::Top,
            TextAlignY::Baseline => VerticalAlign::Center,
            TextAlignY::Bottom => VerticalAlign::Bottom,
        };
        let style = TextStyle {
            family: FontFamily::new(if line.face.is_empty() {
                "Arial".to_owned()
            } else {
                line.face.clone()
            }),
            size: Twips::from_mm(em_mm),
            bold: line.bold,
            italic: line.italic,
            underline: line.underline,
            strike: line.strike,
            color: line.color.clone(),
            letter_spacing: Twips::from_mm(line.letter_spacing * scale),
            ..TextStyle::default()
        };
        let mut blocks = Vec::new();
        for paragraph_text in text.split('\n') {
            let paragraph_text = paragraph_text.trim_end_matches('\r');
            if paragraph_text.is_empty() {
                continue;
            }
            blocks.push(Block::Paragraph(Paragraph {
                style: ParaStyle {
                    align,
                    tabs: line
                        .tab_stops
                        .iter()
                        .map(|stop| {
                            TabStop::new(
                                Twips::from_mm(stop * scale),
                                TabAlign::Left,
                                TabLeader::None,
                            )
                        })
                        .collect(),
                    ..ParaStyle::default()
                },
                runs: vec![Inline::Text(TextRun::new(
                    paragraph_text.to_owned(),
                    style.clone(),
                ))],
                heading_level: None,
                anchor: None,
                mark: None,
                numbering: None,
            }));
        }
        if blocks.is_empty() {
            return;
        }
        let mut flow = FlowBox::new(Size::new(width, height), blocks);
        flow.insets = Insets {
            left: 0.0,
            top: 0.0,
            right: 0.0,
            bottom: 0.0,
        };
        flow.wrap = if wrap { BoxWrap::Wrap } else { BoxWrap::NoWrap };
        flow.autofit = Autofit::None;
        flow.writing_mode = WritingMode::Horizontal;
        flow.columns = 1;
        flow.anchor = anchor;
        let transform = Matrix::rotate(rotation).then(Matrix::translate(reference.x, reference.y));
        self.push_item(ComposedItem::Shape(Box::new(ComposedShape {
            geometry: Geometry::Rect(Rect::new(0.0, 0.0, width, height)),
            transform,
            fill: None,
            stroke: None,
            rule: FillRule::NonZero,
            text: Some(flow),
            link: None,
            shadow: None,
            text_shadow: None,
            text_reflection: None,
        })));
    }
}
