//! The WMF (Windows Metafile) record interpreter.
//!
//! WMF records are the 16-bit GDI calls: a moving position, polygons and
//! polylines with the selected pen and brush, the window/viewport mapping and
//! the palette-based bitmaps. Coordinates in the records are words; the
//! placeable header states how many metres... millimetres a unit is worth.

use std::sync::Arc;

use ofdbox_folio_ir::{FillRule, ImageAsset, ImageFormat, Matrix, Path, PathBuilder, Point, Rect};

use crate::dib;
use crate::{
    Brush, Canvas, Error, Font, Object, Pen, Picture, PictureDiagnostics, TextAlignX, TextAlignY,
    TextLine, colorref, i16_at, stroke_of, u16_at, u32_at,
};

/// Whether the bytes start like a Windows Metafile.
pub(crate) fn looks(data: &[u8]) -> bool {
    if data.len() < 18 {
        return false;
    }
    if data[0] == 0xD7 && data[1] == 0xCD && data[2] == 0xC6 && data[3] == 0x9A {
        return data.len() >= 40;
    }
    let kind = u16_at(data, 0);
    let header = u16_at(data, 2);
    let version = u16_at(data, 4);
    (kind == 1 || kind == 2) && header >= 9 && (version == 0x0100 || version == 0x0300)
}

/// The device context a record draws with.
#[derive(Clone)]
struct Dc {
    win_org: (f64, f64),
    win_ext: (f64, f64),
    has_window_extent: bool,
    vp_org: (f64, f64),
    vp_ext: (f64, f64),
    has_viewport_extent: bool,
    map_mode: u16,
    pen: Pen,
    brush: Brush,
    font: Font,
    text_color: ofdbox_folio_ir::Rgba,
    text_align: u32,
    poly_fill: i32,
}

impl Default for Dc {
    fn default() -> Self {
        Self {
            win_org: (0.0, 0.0),
            win_ext: (1.0, 1.0),
            has_window_extent: false,
            vp_org: (0.0, 0.0),
            vp_ext: (1.0, 1.0),
            has_viewport_extent: false,
            // Placeable metafiles commonly use anisotropic mapping without an
            // explicit SetMapMode; keep that as the default playback mode.
            map_mode: 8,
            pen: Pen::default(),
            brush: Brush::default(),
            font: Font::default(),
            text_color: ofdbox_folio_ir::Rgba::BLACK,
            text_align: 0,
            poly_fill: 1,
        }
    }
}

/// How a record's logical coordinates become the picture's millimetres.
struct Mapping {
    mm_per_unit: f64,
    /// The natural frame's extent in units; the default viewport extent of an
    /// anisotropic mapping.
    frame_extent: (f64, f64),
}

impl Mapping {
    fn matrix(&self, dc: &Dc) -> Matrix {
        // Fixed-unit mapping modes; metric/English/twip modes have Y up.
        let fixed = match dc.map_mode {
            2 => Some((0.1, true)),
            3 => Some((0.01, true)),
            4 => Some((0.254, true)),
            5 => Some((0.0254, true)),
            6 => Some((25.4 / 1440.0, true)),
            _ => None,
        };
        let (sx, sy, base_x, base_y) = if let Some((mm_per_unit, up)) = fixed {
            (
                1.0,
                1.0,
                mm_per_unit,
                if up { -mm_per_unit } else { mm_per_unit },
            )
        } else {
            let (sx, sy) = if dc.has_window_extent {
                let target = if dc.has_viewport_extent {
                    dc.vp_ext
                } else {
                    self.frame_extent
                };
                let raw_x = if dc.win_ext.0 != 0.0 {
                    target.0 / dc.win_ext.0
                } else {
                    1.0
                };
                let raw_y = if dc.win_ext.1 != 0.0 {
                    target.1 / dc.win_ext.1
                } else {
                    1.0
                };
                if dc.map_mode == 7 {
                    let scale = raw_x.abs().min(raw_y.abs());
                    (raw_x.signum() * scale, raw_y.signum() * scale)
                } else {
                    (raw_x, raw_y)
                }
            } else {
                (1.0, 1.0)
            };
            (sx, sy, self.mm_per_unit, self.mm_per_unit)
        };
        Matrix::translate(-dc.win_org.0, -dc.win_org.1)
            .then(Matrix::scale(sx, sy))
            .then(Matrix::translate(dc.vp_org.0, dc.vp_org.1))
            .then(Matrix::scale(base_x, base_y))
    }
}

struct Wmf<'r> {
    canvas: Canvas<'r>,
    mapping: Mapping,
    dc: Dc,
    saved: Vec<Dc>,
    objects: Vec<Option<Object>>,
    current: Point,
}

/// Read a WMF metafile.
pub(crate) fn read<'a>(
    data: &[u8],
    register: &'a mut dyn FnMut(ImageAsset) -> ofdbox_folio_ir::AssetId,
    glyphs: Option<&'a mut dyn crate::GlyphTextSource>,
) -> Result<Picture, Error> {
    if data.len() < 22 {
        return Err(Error::Structure("the WMF header is truncated".to_owned()));
    }
    // The placeable header holds the bounding box and the units per inch; a
    // plain WMF starts directly with the 18-byte file header.
    let placeable = data[0] == 0xD7 && data[1] == 0xCD;
    let (header_at, bbox, inch) = if placeable {
        (
            22_usize,
            (
                f64::from(i16_at(data, 6)),
                f64::from(i16_at(data, 8)),
                f64::from(i16_at(data, 10)),
                f64::from(i16_at(data, 12)),
            ),
            f64::from(u16_at(data, 14)),
        )
    } else {
        ((0_usize), (0.0, 0.0, 0.0, 0.0), 1440.0)
    };
    let header_words = f64::from(u16_at(data, header_at + 2));
    let records_at = header_at + (header_words.max(3.0) as usize) * 2;
    if data.len() < records_at {
        return Err(Error::Structure("the WMF header is truncated".to_owned()));
    }
    let units_per_inch = if inch > 0.0 { inch } else { 1440.0 };
    let mm_per_unit = 25.4 / units_per_inch;
    let (width, height) = if placeable {
        (
            ((bbox.2 - bbox.0) * mm_per_unit).max(0.0),
            ((bbox.3 - bbox.1) * mm_per_unit).max(0.0),
        )
    } else {
        (0.0, 0.0)
    };
    let mut wmf = Wmf {
        canvas: Canvas::with_glyphs(register, glyphs),
        mapping: Mapping {
            mm_per_unit,
            frame_extent: (bbox.2 - bbox.0, bbox.3 - bbox.1),
        },
        dc: Dc::default(),
        saved: Vec::new(),
        objects: Vec::new(),
        current: Point::new(0.0, 0.0),
    };
    wmf.run(data, records_at);
    Ok(Picture {
        width,
        height,
        items: wmf.canvas.items,
        skipped: wmf.canvas.skipped,
        diagnostics: PictureDiagnostics::default(),
    })
}

impl Wmf<'_> {
    fn run(&mut self, data: &[u8], records_at: usize) {
        let mut position = records_at;
        while position + 6 <= data.len() {
            let words = u32_at(data, position) as usize;
            let function = u16_at(data, position + 4);
            if words < 3 {
                break;
            }
            let size = words * 2;
            if position + size > data.len() {
                break;
            }
            if function == 0 {
                break;
            }
            self.record(function, &data[position + 6..position + size]);
            position += size;
        }
    }

    fn transform(&self) -> Matrix {
        self.mapping.matrix(&self.dc)
    }

    fn scale(&self) -> f64 {
        let matrix = self.transform();
        (matrix.a * matrix.d - matrix.b * matrix.c).abs().sqrt()
    }

    fn wmf_text(&mut self, text: String, x: f64, y: f64) {
        if text.is_empty() {
            return;
        }
        let font = &self.dc.font;
        let em = if font.height < 0.0 {
            -font.height
        } else if font.height > 0.0 {
            font.height * 0.75
        } else {
            12.0
        };
        let align = self.dc.text_align;
        let align_x = match align & 0x6 {
            0x2 => TextAlignX::Right,
            0x6 => TextAlignX::Center,
            _ => TextAlignX::Left,
        };
        let align_y = match align & 0x18 {
            0x8 => TextAlignY::Bottom,
            0x18 => TextAlignY::Baseline,
            _ => TextAlignY::Top,
        };
        let line = TextLine {
            text,
            face: font.face.clone(),
            em,
            color: self.dc.text_color.clone(),
            bold: font.weight > 500,
            italic: font.italic,
            underline: font.underline,
            strike: font.strike,
            align_x,
            align_y,
            rotation: -(font.escapement * 0.1).to_radians(),
            letter_spacing: 0.0,
            tab_stops: Vec::new(),
            reference: Point::new(x, y),
        };
        self.canvas.text(&line, self.transform());
    }

    fn emit(&mut self, path: Path, fill: bool, stroke: bool) {
        if path.is_empty() {
            return;
        }
        let transform = self.transform();
        let fill_color = if fill {
            self.dc.brush.fill.clone()
        } else {
            None
        };
        let stroke_paint = if stroke {
            stroke_of(&self.dc.pen, self.scale(), 10.0)
        } else {
            None
        };
        let rule = if self.dc.poly_fill == 1 {
            FillRule::EvenOdd
        } else {
            FillRule::NonZero
        };
        self.canvas
            .path(path, transform, fill_color, stroke_paint, rule);
    }

    fn polygon(&mut self, points: &[Point]) {
        if points.len() < 2 {
            return;
        }
        let mut path = PathBuilder::new();
        path.move_to(points[0]);
        for point in &points[1..] {
            path.line_to(*point);
        }
        path.close();
        self.emit(path.into_path(), true, true);
    }

    fn polyline(&mut self, points: &[Point]) {
        if points.len() < 2 {
            return;
        }
        let mut path = PathBuilder::new();
        path.move_to(points[0]);
        for point in &points[1..] {
            path.line_to(*point);
        }
        self.emit(path.into_path(), false, true);
    }

    fn record(&mut self, function: u16, params: &[u8]) {
        match function {
            0x0103 => {
                // All fixed-unit modes plus the two extent-driven modes are
                // reproduced; unknown enum values stay explicit skips.
                let mode = u16_at(params, 0);
                if (1..=8).contains(&mode) {
                    self.dc.map_mode = mode;
                } else {
                    self.canvas.skip();
                }
            }
            0x020B => {
                // SetWindowOrg: Y then X
                self.dc.win_org = (f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
            }
            0x020C => {
                // SetWindowExt: Y then X
                self.dc.win_ext = (f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
                self.dc.has_window_extent = true;
            }
            0x020D => {
                self.dc.vp_org = (f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
            }
            0x020E => {
                self.dc.vp_ext = (f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
                self.dc.has_viewport_extent = true;
            }
            0x020F => {
                self.dc.win_org.0 += f64::from(i16_at(params, 2));
                self.dc.win_org.1 += f64::from(i16_at(params, 0));
            }
            0x0211 => {
                self.dc.vp_org.0 += f64::from(i16_at(params, 2));
                self.dc.vp_org.1 += f64::from(i16_at(params, 0));
            }
            0x0410 => {
                let (y_den, y_num, x_den, x_num) = (
                    f64::from(i16_at(params, 0)),
                    f64::from(i16_at(params, 2)),
                    f64::from(i16_at(params, 4)),
                    f64::from(i16_at(params, 6)),
                );
                if x_den != 0.0 && y_den != 0.0 {
                    self.dc.win_ext.0 *= x_num / x_den;
                    self.dc.win_ext.1 *= y_num / y_den;
                }
            }
            0x0411 => {
                let (y_den, y_num, x_den, x_num) = (
                    f64::from(i16_at(params, 0)),
                    f64::from(i16_at(params, 2)),
                    f64::from(i16_at(params, 4)),
                    f64::from(i16_at(params, 6)),
                );
                if x_den != 0.0 && y_den != 0.0 {
                    self.dc.vp_ext.0 *= x_num / x_den;
                    self.dc.vp_ext.1 *= y_num / y_den;
                    self.dc.has_viewport_extent = true;
                }
            }
            0x0106 => self.dc.poly_fill = i32::from(i16_at(params, 0)),
            0x012E => self.dc.text_align = u32::from(u16_at(params, 0)),
            0x0209 => self.dc.text_color = colorref(u32_at(params, 0)),
            0x001E => self.saved.push(self.dc.clone()),
            0x0127 => {
                let level = i16_at(params, 0);
                let count = if level < 0 {
                    (-level) as usize
                } else {
                    self.saved.len().saturating_sub(level as usize)
                };
                for _ in 0..count {
                    if let Some(dc) = self.saved.pop() {
                        self.dc = dc;
                    }
                }
            }
            0x012D => {
                let index = u16_at(params, 0) as usize;
                match self.objects.get(index).and_then(Option::as_ref).cloned() {
                    Some(Object::Pen(pen)) => self.dc.pen = pen,
                    Some(Object::Brush(brush)) => self.dc.brush = brush,
                    Some(Object::Font(font)) => self.dc.font = font,
                    None => {}
                }
            }
            0x01F0 => {
                let index = u16_at(params, 0) as usize;
                if let Some(slot) = self.objects.get_mut(index) {
                    *slot = None;
                }
            }
            0x02FA => {
                // CreatePenIndirect: Style, Width, Height (unused), Colour
                let style = u32::from(u16_at(params, 0));
                let width = f64::from(i16_at(params, 2));
                let color = colorref(u32_at(params, 6));
                let none = style & 0xF == 5;
                self.put(Object::Pen(Pen {
                    color,
                    width,
                    style,
                    none,
                }));
            }
            0x02FC => {
                // CreateBrushIndirect: Style, Colour, Hatch
                let style = u16_at(params, 0);
                let color = colorref(u32_at(params, 2));
                let brush = match style {
                    0 => Brush { fill: Some(color) },
                    1 => Brush { fill: None },
                    _ => Brush { fill: None },
                };
                self.put(Object::Brush(brush));
            }
            0x02F8 => {
                // CreateFontIndirect: LOGFONT
                let height = f64::from(i16_at(params, 0));
                let escapement = f64::from(i16_at(params, 4));
                let weight = u32::from(u16_at(params, 8));
                let italic = params.get(10).copied().unwrap_or(0) != 0;
                let underline = params.get(11).copied().unwrap_or(0) != 0;
                let strike = params.get(12).copied().unwrap_or(0) != 0;
                let mut face = String::new();
                for index in 0..32 {
                    let byte = params.get(18 + index).copied().unwrap_or(0);
                    if byte == 0 {
                        break;
                    }
                    face.push(char::from(byte));
                }
                self.put(Object::Font(Font {
                    face: face.trim().to_owned(),
                    height,
                    weight,
                    italic,
                    underline,
                    strike,
                    escapement,
                }));
            }
            0x02FB | 0x01F9 | 0x0142 => self.put(Object::Brush(Brush { fill: None })),
            0x0521 => {
                // TextOut: length, string bytes (word-padded), YStart, XStart.
                let length = i16_at(params, 0);
                if length > 0 {
                    let count = length as usize;
                    let end = 2 + count;
                    if end + 4 <= params.len() {
                        let text: String = params[2..end]
                            .iter()
                            .map(|byte| char::from(*byte))
                            .collect();
                        let padded = 2 + ((count + 1) & !1);
                        self.wmf_text(
                            text,
                            f64::from(i16_at(params, padded + 2)),
                            f64::from(i16_at(params, padded)),
                        );
                    } else {
                        self.canvas.skip();
                    }
                }
            }
            0x0A32 => {
                // ExtTextOut: Y, X, byte length, options, optional rectangle,
                // string bytes, optional Dx array.
                let length = i16_at(params, 4).max(0) as usize;
                let options = u16_at(params, 6);
                let mut offset = 8;
                if options & 0x6 != 0 {
                    offset += 8;
                }
                let end = offset + length;
                if end > params.len() {
                    self.canvas.skip();
                } else if options & 0x10 != 0 {
                    let mut text = String::new();
                    for pair in params[offset..end].as_chunks::<2>().0 {
                        let glyph = u16::from_le_bytes([pair[0], pair[1]]);
                        match self.canvas.resolve_glyph(
                            &self.dc.font.face,
                            self.dc.font.weight > 500,
                            self.dc.font.italic,
                            glyph,
                        ) {
                            Some(value) => text.push_str(&value),
                            None => {
                                self.canvas.skip_glyph_index_text();
                                self.canvas.skip();
                                return;
                            }
                        }
                    }
                    self.wmf_text(
                        text,
                        f64::from(i16_at(params, 2)),
                        f64::from(i16_at(params, 0)),
                    );
                } else {
                    let text: String = params[offset..end]
                        .iter()
                        .map(|byte| char::from(*byte))
                        .collect();
                    self.wmf_text(
                        text,
                        f64::from(i16_at(params, 2)),
                        f64::from(i16_at(params, 0)),
                    );
                }
            }
            0x0817 | 0x081A | 0x0830 => {
                // Arc, Pie and Chord: start/end points then bottom/right/top/left.
                if params.len() < 16 {
                    self.canvas.skip();
                } else {
                    let rect = wmf_rect(&params[8..]);
                    let start =
                        Point::new(f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
                    let end =
                        Point::new(f64::from(i16_at(params, 6)), f64::from(i16_at(params, 4)));
                    let path = wmf_arc_path(rect, start, end, function);
                    if !path.is_empty() {
                        self.emit(path, function != 0x0817, true);
                    }
                }
            }
            0x0324 => {
                // Polygon: count then points
                let count = usize::from(u16_at(params, 0));
                let points = Self::points(params, 2, count);
                self.polygon(&points);
            }
            0x0325 => {
                let count = usize::from(u16_at(params, 0));
                let points = Self::points(params, 2, count);
                self.polyline(&points);
            }
            0x0538 => {
                // PolyPolygon: count of polygons, counts, points
                let count = usize::from(u16_at(params, 0));
                let mut offset = 2 + count * 2;
                for index in 0..count {
                    let points_count = usize::from(u16_at(params, 2 + index * 2));
                    let points = Self::points(params, offset, points_count);
                    offset += points_count * 4;
                    self.polygon(&points);
                }
            }
            0x041B => {
                // Rectangle: Bottom, Right, Top, Left
                let rect = wmf_rect(params);
                let path = rect_path(rect);
                self.emit(path, true, true);
            }
            0x0418 => {
                // Ellipse: Bottom, Right, Top, Left
                let rect = wmf_rect(params);
                let path = ellipse_path(rect);
                self.emit(path, true, true);
            }
            0x0419 => {
                // RoundRect: Height, Width, Bottom, Right, Top, Left
                let radius = f64::from(i16_at(params, 0)).min(f64::from(i16_at(params, 2))) / 2.0;
                let rect = Rect::new(
                    f64::from(i16_at(params, 10)),
                    f64::from(i16_at(params, 8)),
                    (f64::from(i16_at(params, 6)) - f64::from(i16_at(params, 10))).abs(),
                    (f64::from(i16_at(params, 4)) - f64::from(i16_at(params, 8))).abs(),
                );
                let path = round_rect_path(rect, radius);
                self.emit(path, true, true);
            }
            0x0214 => {
                // MoveTo: Y then X
                self.current =
                    Point::new(f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
            }
            0x0213 => {
                // LineTo: Y then X
                let point = Point::new(f64::from(i16_at(params, 2)), f64::from(i16_at(params, 0)));
                let mut path = PathBuilder::new();
                path.move_to(self.current);
                path.line_to(point);
                let built = path.into_path();
                self.emit(built, false, true);
                self.current = point;
            }
            0x0F43 | 0x0B41 => self.bitmap(function, params),
            // Setting record modes, the background colour and GDI escapes carry
            // nothing this reader needs to draw with.
            0x0102 | 0x0104 | 0x0105 | 0x0107 | 0x0201 | 0x0210 | 0x0626 => {}
            _ => self.canvas.skip(),
        }
    }

    fn put(&mut self, object: Object) {
        if self.objects.len() >= 0x4000 {
            return;
        }
        if let Some(slot) = self.objects.iter_mut().find(|slot| slot.is_none()) {
            *slot = Some(object);
        } else {
            self.objects.push(Some(object));
        }
    }

    /// The points of a polygon record: x then y, each a word.
    fn points(params: &[u8], start: usize, count: usize) -> Vec<Point> {
        let count = count.min(params.len().saturating_sub(start) / 4);
        (0..count)
            .map(|index| {
                let offset = start + index * 4;
                Point::new(
                    f64::from(i16_at(params, offset)),
                    f64::from(i16_at(params, offset + 2)),
                )
            })
            .collect()
    }

    /// `StretchDib` (ROP then a DIB) and `DibStretchBlt` (the same without the
    /// colour usage).
    fn bitmap(&mut self, function: u16, params: &[u8]) {
        let (src_height, src_width, y_src, x_src, dest_height, dest_width, y_dest, x_dest, dib_at) =
            if function == 0x0F43 {
                (
                    i16_at(params, 6),
                    i16_at(params, 8),
                    i16_at(params, 10),
                    i16_at(params, 12),
                    i16_at(params, 14),
                    i16_at(params, 16),
                    i16_at(params, 18),
                    i16_at(params, 20),
                    22,
                )
            } else {
                (
                    i16_at(params, 4),
                    i16_at(params, 6),
                    i16_at(params, 8),
                    i16_at(params, 10),
                    i16_at(params, 12),
                    i16_at(params, 14),
                    i16_at(params, 16),
                    i16_at(params, 18),
                    20,
                )
            };
        let _ = (src_height, src_width, y_src, x_src);
        if dest_width <= 0 || dest_height <= 0 || dib_at >= params.len() {
            self.canvas.skip();
            return;
        }
        let Some(info) = dib::info_len(&params[dib_at..]) else {
            self.canvas.skip();
            return;
        };
        let header = &params[dib_at..dib_at + info];
        let bits = &params[dib_at + info..];
        let Some((file, pixel_width, pixel_height)) = dib::to_bmp(header, bits) else {
            self.canvas.skip();
            return;
        };
        let asset = ImageAsset::new(ImageFormat::Bmp, Arc::from(file), pixel_width, pixel_height);
        let transform =
            Matrix::translate(f64::from(x_dest), f64::from(y_dest)).then(self.transform());
        self.canvas.image(
            asset,
            Rect::new(0.0, 0.0, f64::from(dest_width), f64::from(dest_height)),
            transform,
        );
    }
}

/// The rectangle of a WMF `Rectangle`/`Ellipse` record (Bottom, Right, Top, Left).
/// An ellipse arc for META_ARC, META_PIE and META_CHORD. The start and end
/// points select radial angles; the arc runs from start to end.
fn wmf_arc_path(rect: Rect, start: Point, end: Point, function: u16) -> Path {
    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;
    if rx <= 1e-9 || ry <= 1e-9 {
        return Path::new();
    }
    let angle = |point: Point| ((point.y - cy) / ry).atan2((point.x - cx) / rx);
    let start_angle = angle(start);
    let mut end_angle = angle(end);
    if end_angle <= start_angle {
        end_angle += std::f64::consts::TAU;
    }
    let point_at = |angle: f64| Point::new(cx + rx * angle.cos(), cy + ry * angle.sin());
    let mut builder = PathBuilder::new();
    builder.move_to(point_at(start_angle));
    for step in 1..=32 {
        let angle = start_angle + (end_angle - start_angle) * f64::from(step) / 32.0;
        builder.line_to(point_at(angle));
    }
    if function == 0x081A {
        builder.line_to(Point::new(cx, cy));
        builder.close();
    } else if function == 0x0830 {
        builder.line_to(point_at(end_angle));
        builder.close();
    }
    builder.into_path()
}

fn wmf_rect(params: &[u8]) -> Rect {
    let bottom = f64::from(i16_at(params, 0));
    let right = f64::from(i16_at(params, 2));
    let top = f64::from(i16_at(params, 4));
    let left = f64::from(i16_at(params, 6));
    Rect::new(
        left.min(right),
        top.min(bottom),
        (right - left).abs(),
        (bottom - top).abs(),
    )
}

fn rect_path(rect: Rect) -> Path {
    let mut path = PathBuilder::new();
    path.move_to(Point::new(rect.x, rect.y));
    path.line_to(Point::new(rect.x + rect.width, rect.y));
    path.line_to(Point::new(rect.x + rect.width, rect.y + rect.height));
    path.line_to(Point::new(rect.x, rect.y + rect.height));
    path.close();
    path.into_path()
}

/// An ellipse inscribed in `rect`, as four cubic Bézier curves.
fn ellipse_path(rect: Rect) -> Path {
    const KAPPA: f64 = 0.552_284_749_830_793_4;
    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;
    let kx = rx * KAPPA;
    let ky = ry * KAPPA;
    let mut path = PathBuilder::new();
    path.move_to(Point::new(cx + rx, cy));
    path.cubic_to(
        Point::new(cx + rx, cy + ky),
        Point::new(cx + kx, cy + ry),
        Point::new(cx, cy + ry),
    );
    path.cubic_to(
        Point::new(cx - kx, cy + ry),
        Point::new(cx - rx, cy + ky),
        Point::new(cx - rx, cy),
    );
    path.cubic_to(
        Point::new(cx - rx, cy - ky),
        Point::new(cx - kx, cy - ry),
        Point::new(cx, cy - ry),
    );
    path.cubic_to(
        Point::new(cx + kx, cy - ry),
        Point::new(cx + rx, cy - ky),
        Point::new(cx + rx, cy),
    );
    path.close();
    path.into_path()
}

fn round_rect_path(rect: Rect, radius: f64) -> Path {
    let radius = radius.max(0.0).min(rect.width / 2.0).min(rect.height / 2.0);
    if radius <= 0.0 {
        return rect_path(rect);
    }
    const KAPPA: f64 = 0.552_284_749_830_793_4;
    let k = radius * KAPPA;
    let (left, top, right, bottom) = (rect.x, rect.y, rect.x + rect.width, rect.y + rect.height);
    let mut path = PathBuilder::new();
    path.move_to(Point::new(left + radius, top));
    path.line_to(Point::new(right - radius, top));
    path.cubic_to(
        Point::new(right - radius + k, top),
        Point::new(right, top + radius - k),
        Point::new(right, top + radius),
    );
    path.line_to(Point::new(right, bottom - radius));
    path.cubic_to(
        Point::new(right, bottom - radius + k),
        Point::new(right - radius + k, bottom),
        Point::new(right - radius, bottom),
    );
    path.line_to(Point::new(left + radius, bottom));
    path.cubic_to(
        Point::new(left + radius - k, bottom),
        Point::new(left, bottom - radius + k),
        Point::new(left, bottom - radius),
    );
    path.line_to(Point::new(left, top + radius));
    path.cubic_to(
        Point::new(left, top + radius - k),
        Point::new(left + radius - k, top),
        Point::new(left + radius, top),
    );
    path.close();
    path.into_path()
}
