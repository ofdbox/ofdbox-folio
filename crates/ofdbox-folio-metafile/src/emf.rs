//! The EMF (Enhanced Metafile) record interpreter.
//!
//! The records are read in order while a device context is kept: pens, brushes
//! and fonts in an object table, the world transform, the window and viewport
//! mapping, the text settings and (inside `BeginPath`/`EndPath`) the path being
//! built. Every point is mapped from the record's logical coordinates to the
//! picture's millimetres through that context.

use std::collections::BTreeMap;
use std::sync::Arc;

use ofdbox_folio_ir::{
    FillRule, ImageAsset, ImageFormat, Matrix, Path, PathBuilder, PathSegment, Point, Rect,
};

use crate::dib;
use crate::emfplus::{EmfPlus, comment_payload};
use crate::{
    Brush, Canvas, Clip, Error, Font, Object, Pen, Picture, PictureDiagnostics, TextAlignX,
    TextAlignY, TextLine, colorref, f32_at, i16_at, i32_at, pen_width_scale, stroke_of, u16_at,
    u32_at,
};

/// The signature EMFs carry at offset 40.
pub(crate) fn looks(data: &[u8]) -> bool {
    data.len() >= 88 && data[0..4] == [1, 0, 0, 0] && &data[40..44] == b" EMF"
}

/// The device context a record draws with.
#[derive(Clone)]
struct Dc {
    world: Matrix,
    win_org: (f64, f64),
    win_ext: (f64, f64),
    vp_org: (f64, f64),
    vp_ext: (f64, f64),
    map_mode: u32,
    pen: Pen,
    brush: Brush,
    font: Font,
    text_color: ofdbox_folio_ir::Rgba,
    text_align: u32,
    bk_color: ofdbox_folio_ir::Rgba,
    poly_fill: i32,
    miter_limit: f64,
    clips: Vec<Arc<Clip>>,
}

impl Default for Dc {
    fn default() -> Self {
        Self {
            world: Matrix::IDENTITY,
            win_org: (0.0, 0.0),
            win_ext: (1.0, 1.0),
            vp_org: (0.0, 0.0),
            vp_ext: (1.0, 1.0),
            map_mode: 1,
            pen: Pen::default(),
            brush: Brush::default(),
            font: Font::default(),
            text_color: ofdbox_folio_ir::Rgba::BLACK,
            text_align: 0,
            bk_color: ofdbox_folio_ir::Rgba::WHITE,
            poly_fill: 1,
            miter_limit: 10.0,
            clips: Vec::new(),
        }
    }
}

/// How a record's logical coordinates become the picture's millimetres.
struct Mapping {
    mm_per_px: (f64, f64),
    frame: (f64, f64),
    page: (f64, f64),
}

impl Mapping {
    /// The transform from the DC's logical space to millimetres, including the
    /// world transform, the window/viewport mapping and the frame offset.
    fn matrix(&self, dc: &Dc) -> Matrix {
        let scale = if dc.map_mode == 7 || dc.map_mode == 8 {
            let sx = if dc.win_ext.0 != 0.0 {
                dc.vp_ext.0 / dc.win_ext.0
            } else {
                1.0
            };
            let sy = if dc.win_ext.1 != 0.0 {
                dc.vp_ext.1 / dc.win_ext.1
            } else {
                1.0
            };
            Matrix::scale(sx, sy)
        } else {
            Matrix::IDENTITY
        };
        let viewport = Matrix::translate(-dc.win_org.0, -dc.win_org.1)
            .then(scale)
            .then(Matrix::translate(dc.vp_org.0, dc.vp_org.1));
        dc.world
            .then(viewport)
            .then(Matrix::scale(self.mm_per_px.0, self.mm_per_px.1))
            .then(Matrix::translate(-self.frame.0, -self.frame.1))
    }
}

struct Emf<'r> {
    canvas: Canvas<'r>,
    mapping: Mapping,
    plus: Option<EmfPlus>,
    gdi_active: bool,
    /// Legacy records reproduced after an EMF+ `GetDC`, by record type.
    legacy_fallback: BTreeMap<u32, usize>,
    dc: Dc,
    saved: Vec<Dc>,
    objects: Vec<Option<Object>>,
    in_path: bool,
    path: PathBuilder,
    in_subpath: bool,
    current: Point,
}

/// Read an EMF metafile.
pub(crate) fn read<'a>(
    data: &[u8],
    register: &'a mut dyn FnMut(ImageAsset) -> ofdbox_folio_ir::AssetId,
    glyphs: Option<&'a mut dyn crate::GlyphTextSource>,
) -> Result<Picture, Error> {
    if data.len() < 88 {
        return Err(Error::Structure("the EMF header is truncated".to_owned()));
    }
    let frame = (
        f64::from(i32_at(data, 24)) * 0.01,
        f64::from(i32_at(data, 28)) * 0.01,
        f64::from(i32_at(data, 32)) * 0.01,
        f64::from(i32_at(data, 36)) * 0.01,
    );
    let bounds = (
        f64::from(i32_at(data, 8)),
        f64::from(i32_at(data, 12)),
        f64::from(i32_at(data, 16)),
        f64::from(i32_at(data, 20)),
    );
    let device = (f64::from(i32_at(data, 72)), f64::from(i32_at(data, 76)));
    let millimetres = (f64::from(i32_at(data, 80)), f64::from(i32_at(data, 84)));
    let width = (frame.2 - frame.0).max(0.0);
    let height = (frame.3 - frame.1).max(0.0);
    // Millimetres per reference-device pixel, from the header's device size;
    // the bounds and frame stand in when the device is not given.
    let mm_per_px = (
        if device.0 > 0.0 && millimetres.0 > 0.0 {
            millimetres.0 / device.0
        } else if bounds.2 > bounds.0 {
            width / (bounds.2 - bounds.0)
        } else {
            1.0
        },
        if device.1 > 0.0 && millimetres.1 > 0.0 {
            millimetres.1 / device.1
        } else if bounds.3 > bounds.1 {
            height / (bounds.3 - bounds.1)
        } else {
            1.0
        },
    );
    let emf_plus_present = EmfPlus::present(data);
    let plus = if EmfPlus::supported(data) {
        Some(EmfPlus::new(mm_per_px, (frame.0, frame.1), (width, height)))
    } else {
        None
    };
    let gdi_active = plus.is_none();
    let mut emf = Emf {
        canvas: Canvas::with_glyphs(register, glyphs),
        mapping: Mapping {
            mm_per_px,
            frame: (frame.0, frame.1),
            page: (width, height),
        },
        plus,
        gdi_active,
        legacy_fallback: BTreeMap::new(),
        dc: Dc::default(),
        saved: Vec::new(),
        objects: Vec::new(),
        in_path: false,
        path: PathBuilder::new(),
        in_subpath: false,
        current: Point::new(0.0, 0.0),
    };
    emf.run(data);
    // Close clip groups left open by the last EMF+ comment so their children
    // become top-level picture items instead of staying in the canvas stack.
    emf.canvas.reset_clip();
    let legacy_fallback_records = emf.legacy_fallback.values().sum();
    Ok(Picture {
        width,
        height,
        items: emf.canvas.items,
        skipped: emf.canvas.skipped,
        diagnostics: PictureDiagnostics {
            emf_plus_fallback: emf_plus_present && emf.plus.is_none(),
            legacy_fallback_records,
            legacy_fallback_kinds: emf.legacy_fallback,
            emf_plus_skipped_records: emf.canvas.emf_plus_skipped,
            glyph_index_text: emf.canvas.glyph_index_text,
        },
    })
}

impl Emf<'_> {
    fn run(&mut self, data: &[u8]) {
        // Records follow the header record, whose own `nSize` says where.
        let mut position = (u32_at(data, 4) as usize).clamp(88, data.len());
        while position + 8 <= data.len() {
            let kind = u32_at(data, position);
            let size = u32_at(data, position + 4) as usize;
            if size < 8 || position + size > data.len() {
                break;
            }
            if kind == 14 {
                break;
            }
            let record = &data[position..position + size];
            if kind == 70
                && self.plus.is_some()
                && let Some(payload) = comment_payload(record)
            {
                self.gdi_active = false;
                if let Some(plus) = &mut self.plus {
                    let gdi = plus.playback(payload, &mut self.canvas);
                    self.gdi_active = gdi;
                }
                self.canvas.suppress = !self.gdi_active;
                position += size;
                continue;
            }
            // Keep the GDI fallback state current while EMF+ is drawing, but
            // skip its duplicate output. After EmfPlusGetDC the GDI stream
            // draws until the next EMF+ comment.
            self.canvas.suppress = !self.gdi_active;
            if self.plus.is_some() && self.gdi_active {
                *self.legacy_fallback.entry(kind).or_default() += 1;
            }
            self.record(kind, record);
            self.canvas.suppress = false;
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

    fn rule(&self) -> FillRule {
        if self.dc.poly_fill == 1 {
            FillRule::EvenOdd
        } else {
            FillRule::NonZero
        }
    }

    /// Draw `path` with the current brush and/or pen.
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
            // Cosmetic pens (without PS_GEOMETRIC) keep their fixed pen-width
            // unit; only geometric pens follow the logical transform scale.
            let width_scale = pen_width_scale(&self.dc.pen, self.scale());
            stroke_of(&self.dc.pen, width_scale, self.dc.miter_limit)
        } else {
            None
        };
        let rule = self.rule();
        self.canvas
            .path(path, transform, fill_color, stroke_paint, rule);
    }

    /// Close the current path bracket and fill/stroke what it holds.
    fn paint_path(&mut self, fill: bool, stroke: bool) {
        let path = std::mem::replace(&mut self.path, PathBuilder::new()).into_path();
        self.in_subpath = false;
        self.emit(path, fill, stroke);
    }

    /// The points of a `Poly*` record.
    fn points(record: &[u8], start: usize, count: usize, wide: bool) -> Vec<Point> {
        let step = if wide { 8 } else { 4 };
        let count = count.min(record.len().saturating_sub(start) / step);
        (0..count)
            .map(|index| {
                let offset = start + index * step;
                if wide {
                    Point::new(
                        f64::from(i32_at(record, offset)),
                        f64::from(i32_at(record, offset + 4)),
                    )
                } else {
                    Point::new(
                        f64::from(i16_at(record, offset)),
                        f64::from(i16_at(record, offset + 2)),
                    )
                }
            })
            .collect()
    }

    /// A `Polyline`/`Polygon` record: into the open path, or drawn at once.
    fn polygon(&mut self, points: &[Point], close: bool) {
        if points.is_empty() {
            return;
        }
        if self.in_path {
            self.path.move_to(points[0]);
            for point in &points[1..] {
                self.path.line_to(*point);
            }
            if close {
                self.path.close();
            }
            self.current = *points.last().unwrap_or(&points[0]);
            self.in_subpath = !close;
            return;
        }
        let mut path = PathBuilder::new();
        path.move_to(points[0]);
        for point in &points[1..] {
            path.line_to(*point);
        }
        if close {
            path.close();
        }
        self.emit(path.into_path(), close, true);
    }

    fn polyline(&mut self, points: &[Point], continue_current: bool) {
        if points.is_empty() {
            return;
        }
        if self.in_path {
            if !continue_current {
                self.path.move_to(points[0]);
                self.in_subpath = true;
                for point in &points[1..] {
                    self.path.line_to(*point);
                }
            } else {
                for point in points {
                    self.path.line_to(*point);
                }
            }
            self.current = *points.last().unwrap_or(&points[0]);
            return;
        }
        let mut path = PathBuilder::new();
        if continue_current {
            path.move_to(self.current);
            for point in points {
                path.line_to(*point);
            }
        } else {
            path.move_to(points[0]);
            for point in &points[1..] {
                path.line_to(*point);
            }
        }
        self.emit(path.into_path(), false, true);
        self.current = *points.last().unwrap_or(&points[0]);
    }

    fn bezier(&mut self, points: &[Point], continue_current: bool) {
        if points.is_empty() {
            return;
        }
        let start = if continue_current {
            Some(self.current)
        } else {
            Some(points[0])
        };
        let Some(start) = start else { return };
        if self.in_path {
            if !continue_current {
                self.path.move_to(start);
                self.in_subpath = true;
            }
            let mut index = if continue_current { 0 } else { 1 };
            while index + 2 < points.len() {
                self.path
                    .cubic_to(points[index], points[index + 1], points[index + 2]);
                index += 3;
            }
            self.current = *points.last().unwrap_or(&start);
            return;
        }
        let mut path = PathBuilder::new();
        path.move_to(start);
        let first = if continue_current { 0 } else { 1 };
        let mut index = first;
        while index + 2 < points.len() {
            path.cubic_to(points[index], points[index + 1], points[index + 2]);
            index += 3;
        }
        self.emit(path.into_path(), false, true);
        self.current = *points.last().unwrap_or(&start);
    }

    fn record(&mut self, kind: u32, record: &[u8]) {
        match kind {
            9 => {
                self.dc.win_ext = (f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
            }
            10 => {
                self.dc.win_org = (f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
            }
            11 => {
                self.dc.vp_ext = (f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
            }
            12 => {
                self.dc.vp_org = (f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
            }
            17 => {
                self.dc.map_mode = u32_at(record, 8);
                self.dc.win_ext = (1.0, 1.0);
                self.dc.vp_ext = (1.0, 1.0);
            }
            19 => self.dc.poly_fill = i32_at(record, 8),
            22 => self.dc.text_align = u32_at(record, 8),
            24 => self.dc.text_color = colorref(u32_at(record, 8)),
            25 => self.dc.bk_color = colorref(u32_at(record, 8)),
            35 => self.dc.world = xform_at(record, 8),
            36 => {
                let xform = xform_at(record, 8);
                self.dc.world = match u32_at(record, 32) {
                    1 => Matrix::IDENTITY,
                    2 => xform.then(self.dc.world),
                    3 => self.dc.world.then(xform),
                    _ => xform,
                };
            }
            58 => self.dc.miter_limit = f64::from(f32_at(record, 8)),
            // GDICOMMENT, the palette records and the drawing mode settings
            // carry nothing this reader needs to draw with.
            13 | 16 | 18 | 20 | 21 | 23 | 26 | 48 | 49 | 50 | 51 | 52 | 57 | 65 | 66 | 70 | 98
            | 115 => {}
            67 => self.select_clip_path(u32_at(record, 8)),
            68 => {
                // AbortPath
                self.in_path = false;
                self.path = PathBuilder::new();
                self.in_subpath = false;
            }
            27 => {
                // MoveToEx
                let point = Point::new(f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
                self.current = point;
                if self.in_path {
                    self.path.move_to(point);
                    self.in_subpath = true;
                }
            }
            54 => {
                // LineTo
                let point = Point::new(f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
                if self.in_path {
                    self.path.line_to(point);
                    self.current = point;
                } else {
                    let mut path = PathBuilder::new();
                    path.move_to(self.current);
                    path.line_to(point);
                    let built = path.into_path();
                    self.emit(built, false, true);
                    self.current = point;
                }
            }
            33 => self.saved.push(self.dc.clone()),
            34 => {
                // RestoreDC: negative counts back from the top, positive is an
                // absolute index into the saved stack.
                let level = i32_at(record, 8);
                let count = if level < 0 {
                    (-level) as usize
                } else {
                    self.saved.len().saturating_sub(level as usize)
                };
                let mut restored = false;
                for _ in 0..count {
                    if let Some(dc) = self.saved.pop() {
                        self.dc = dc;
                        restored = true;
                    }
                }
                if restored {
                    self.reopen_clips();
                }
            }
            28 => {
                // OffsetClipRgn: move the current clip in logical units.
                let dx = f64::from(i32_at(record, 8));
                let dy = f64::from(i32_at(record, 12));
                let transform = self.transform();
                let origin = transform.transform_point(Point::new(0.0, 0.0));
                let moved = transform.transform_point(Point::new(dx, dy));
                let (ox, oy) = (moved.x - origin.x, moved.y - origin.y);
                for clip in &mut self.dc.clips {
                    let path = Arc::new(offset_path(&clip.path, ox, oy));
                    *clip = Arc::new(Clip {
                        path,
                        rule: clip.rule,
                    });
                }
                self.reopen_clips();
            }
            29 => {
                // ExcludeClipRect: current clip minus the rectangle.
                let rect = legacy_rect(record);
                if rect.width > 0.0 && rect.height > 0.0 {
                    let mapping = self.transform();
                    let path = mapped_rect_path(rect, mapping);
                    let clip = Arc::new(Clip {
                        path: Arc::new(path),
                        rule: FillRule::NonZero,
                    });
                    self.dc.clips.push(self.legacy_complement_clip(&clip));
                    self.reopen_clips();
                }
            }
            30 => {
                // IntersectClipRect: current clip intersected with a rectangle.
                let rect = legacy_rect(record);
                if rect.width > 0.0 && rect.height > 0.0 {
                    let mapping = self.transform();
                    let path = mapped_rect_path(rect, mapping);
                    let clip = Arc::new(Clip {
                        path: Arc::new(path),
                        rule: FillRule::NonZero,
                    });
                    self.dc.clips.push(clip);
                    self.reopen_clips();
                }
            }
            37 => self.select_object(u32_at(record, 8)),
            38 => {
                // CreatePen: ihPen, lopnStyle, lopnWidth (POINTL), lopnColor
                let handle = u32_at(record, 8);
                let style = u32_at(record, 12);
                let width = f64::from(i32_at(record, 16));
                let color = colorref(u32_at(record, 24));
                let none = style & 0xF == 5;
                self.put(
                    handle,
                    Object::Pen(Pen {
                        color,
                        width,
                        style,
                        none,
                    }),
                );
            }
            39 => {
                // CreateBrushIndirect
                let handle = u32_at(record, 8);
                let style = u32_at(record, 12);
                let color = colorref(u32_at(record, 16));
                let brush = match style {
                    0 => Brush { fill: Some(color) },
                    1 => Brush { fill: None },
                    _ => Brush { fill: None },
                };
                self.put(handle, Object::Brush(brush));
            }
            40 => {
                // DeleteObject
                let handle = u32_at(record, 8) as usize;
                if let Some(slot) = self.objects.get_mut(handle) {
                    *slot = None;
                }
            }
            42 => {
                // Ellipse
                let rect = bounds_of(record);
                let path = ellipse_path(rect);
                self.emit(path, true, true);
            }
            43 => {
                // Rectangle
                let rect = bounds_of(record);
                let path = rect_path(rect);
                self.emit(path, true, true);
            }
            44 => {
                // RoundRect
                let rect = bounds_of(record);
                let radius = f64::from(i32_at(record, 24)).min(f64::from(i32_at(record, 28)));
                let path = round_rect_path(rect, radius);
                self.emit(path, true, true);
            }
            59 => {
                // BeginPath
                self.in_path = true;
                self.path = PathBuilder::new();
                self.in_subpath = false;
            }
            60 => self.in_path = false,
            61 => {
                if self.in_path {
                    self.path.close();
                    self.in_subpath = false;
                }
            }
            62 => self.paint_path(true, false),
            63 => self.paint_path(true, true),
            64 => self.paint_path(false, true),
            82 => self.create_font(record),
            81 => self.stretch_dibits(record),
            95 => {
                // ExtCreatePen
                let handle = u32_at(record, 8);
                let style = u32_at(record, 28);
                let width = f64::from(u32_at(record, 32));
                let color = colorref(u32_at(record, 40));
                let none = style & 0xF == 5;
                self.put(
                    handle,
                    Object::Pen(Pen {
                        color,
                        width,
                        style,
                        none,
                    }),
                );
            }
            75 => self.ext_select_clip_region(record),
            76 | 77 => {
                // BitBlt / StretchBlt: writers often emit these with no source
                // bits as markers; with bits they are not read yet.
                let bits = u32_at(record, 96);
                if bits != 0 {
                    self.canvas.skip();
                }
            }
            83 => self.text_record(record, false),
            84 => self.text_record(record, true),
            96 => self.poly_text_record(record, false),
            97 => self.poly_text_record(record, true),
            108 => self.small_text_record(record),
            2 => {
                // PolyBezier (32-bit points)
                let points = Self::points(record, 28, u32_at(record, 24) as usize, true);
                self.bezier(&points, false);
            }
            3 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, true);
                self.polygon(&points, true);
            }
            4 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, true);
                self.polyline(&points, false);
            }
            5 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, true);
                self.bezier(&points, true);
            }
            6 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, true);
                self.polyline(&points, true);
            }
            7 | 8 => {
                let wide = kind == 8;
                let polygons = Self::polygons(record, wide);
                self.poly_polygons(&polygons, kind == 7);
            }
            85 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, false);
                self.bezier(&points, false);
            }
            86 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, false);
                self.polygon(&points, true);
            }
            87 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, false);
                self.polyline(&points, false);
            }
            88 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, false);
                self.bezier(&points, true);
            }
            89 => {
                let points = Self::points(record, 28, u32_at(record, 24) as usize, false);
                self.polyline(&points, true);
            }
            90 | 91 => {
                let polygons = Self::polygons(record, false);
                self.poly_polygons(&polygons, kind == 90);
            }
            93 | 94 => {
                // CreateMonobrush / CreateDibPatternBrush: a pattern fill this
                // reader does not paint (the brush fills nothing).
                let handle = u32_at(record, 8);
                self.put(handle, Object::Brush(Brush { fill: None }));
            }
            _ => self.canvas.skip(),
        }
    }

    /// The `PolyPolyline`/`PolyPolygon` records' point lists.
    fn polygons(record: &[u8], wide: bool) -> Vec<Vec<Point>> {
        let count = u32_at(record, 24) as usize;
        let total = u32_at(record, 28) as usize;
        let mut offset = 32 + count * 4;
        let mut polygons = Vec::with_capacity(count.min(1024));
        for index in 0..count.min(1024) {
            offset = offset.min(record.len());
            let points = Self::points(
                record,
                offset,
                u32_at(record, 32 + index * 4) as usize,
                wide,
            );
            let consumed = points.len() * if wide { 8 } else { 4 };
            offset += consumed;
            polygons.push(points);
            if total == 0 {
                break;
            }
        }
        polygons
    }

    fn poly_polygons(&mut self, polygons: &[Vec<Point>], line: bool) {
        for points in polygons {
            if line {
                self.polyline(points, false);
            } else {
                self.polygon(points, true);
            }
        }
    }

    fn put(&mut self, handle: u32, object: Object) {
        let index = handle as usize;
        if index >= 0x4000 {
            return;
        }
        if self.objects.len() <= index {
            self.objects.resize(index + 1, None);
        }
        self.objects[index] = Some(object);
    }

    fn select_object(&mut self, handle: u32) {
        if handle & 0x8000_0000 != 0 {
            let stock = handle & 0x7FFF_FFFF;
            let gray = |level: u8| ofdbox_folio_ir::Rgba::new(level, level, level, 255);
            match stock {
                0 => {
                    self.dc.brush = Brush {
                        fill: Some(gray(255)),
                    }
                }
                1 => {
                    self.dc.brush = Brush {
                        fill: Some(gray(192)),
                    }
                }
                2 => {
                    self.dc.brush = Brush {
                        fill: Some(gray(128)),
                    }
                }
                3 => {
                    self.dc.brush = Brush {
                        fill: Some(gray(64)),
                    }
                }
                4 => {
                    self.dc.brush = Brush {
                        fill: Some(gray(0)),
                    }
                }
                5 => self.dc.brush = Brush { fill: None },
                6 => {
                    self.dc.pen = Pen {
                        color: gray(255),
                        ..Pen::default()
                    }
                }
                7 => self.dc.pen = Pen::default(),
                8 => {
                    self.dc.pen = Pen {
                        none: true,
                        ..Pen::default()
                    }
                }
                0x0A..=0x10 => self.dc.font = Font::default(),
                _ => {}
            }
            return;
        }
        match self
            .objects
            .get(handle as usize)
            .and_then(Option::as_ref)
            .cloned()
        {
            Some(Object::Pen(pen)) => self.dc.pen = pen,
            Some(Object::Brush(brush)) => self.dc.brush = brush,
            Some(Object::Font(font)) => self.dc.font = font,
            None => {}
        }
    }

    fn create_font(&mut self, record: &[u8]) {
        let handle = u32_at(record, 8);
        let height = f64::from(i32_at(record, 12));
        let escapement = f64::from(i32_at(record, 20));
        let weight = u32_at(record, 28);
        let italic = record.get(32).copied().unwrap_or(0) != 0;
        let underline = record.get(33).copied().unwrap_or(0) != 0;
        let strike = record.get(34).copied().unwrap_or(0) != 0;
        let mut face = String::new();
        for index in 0..32 {
            let offset = 40 + index * 2;
            let unit = u16_at(record, offset);
            if unit == 0 {
                break;
            }
            face.push(char::from_u32(u32::from(unit)).unwrap_or('?'));
        }
        self.put(
            handle,
            Object::Font(Font {
                face: face.trim().to_owned(),
                height,
                weight,
                italic,
                underline,
                strike,
                escapement,
            }),
        );
    }

    fn text_record(&mut self, record: &[u8], wide: bool) {
        self.text_record_at(record, 36, wide);
    }

    fn text_record_at(&mut self, record: &[u8], base: usize, wide: bool) {
        // EmrText: reference point at +0, character count at +8, string at
        // +12, options at +16, rectangle at +20, Dx offsets at +36.
        let count = u32_at(record, base + 8) as usize;
        let string_at = u32_at(record, base + 12) as usize;
        let options = u32_at(record, base + 16);
        if count == 0 || string_at == 0 {
            self.canvas.skip();
            return;
        }
        let glyph_mode = options & 0x10 != 0;
        let text = if glyph_mode {
            let face = self.dc.font.face.clone();
            let bold = self.dc.font.weight > 500;
            let italic = self.dc.font.italic;
            let mut text = String::new();
            for index in 0..count.min(record.len()) {
                let offset = string_at + index * 2;
                let Some(bytes) = record.get(offset..offset + 2) else {
                    break;
                };
                let glyph = u16::from_le_bytes([bytes[0], bytes[1]]);
                match self.canvas.resolve_glyph(&face, bold, italic, glyph) {
                    Some(value) => text.push_str(&value),
                    None => {
                        self.canvas.skip_glyph_index_text();
                        self.canvas.skip();
                        return;
                    }
                }
            }
            text
        } else if wide {
            let mut units = Vec::with_capacity(count.min(record.len() / 2));
            for index in 0..count {
                let offset = string_at + index * 2;
                if offset + 2 > record.len() {
                    break;
                }
                units.push(u16_at(record, offset));
            }
            String::from_utf16_lossy(&units)
        } else {
            let end = (string_at + count).min(record.len());
            record
                .get(string_at..end)
                .map(|bytes| bytes.iter().map(|byte| char::from(*byte)).collect())
                .unwrap_or_default()
        };
        let reference = Point::new(
            f64::from(i32_at(record, base)),
            f64::from(i32_at(record, base + 4)),
        );
        let height = self.dc.font.height;
        let em = if height < 0.0 {
            -height
        } else if height > 0.0 {
            height * 0.75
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
        // GDI's escapement is in tenths of a degree, counterclockwise.
        let rotation = -(self.dc.font.escapement * 0.1).to_radians();
        let mapping = self.transform();
        let bounds = Rect::new(
            f64::from(i32_at(record, base + 20)),
            f64::from(i32_at(record, base + 24)),
            f64::from(i32_at(record, base + 28) - i32_at(record, base + 20)),
            f64::from(i32_at(record, base + 32) - i32_at(record, base + 24)),
        );
        let bounded = bounds.width > 0.0 && bounds.height > 0.0;
        if options & 0x2 != 0 && bounded {
            self.canvas.path(
                rect_path(bounds),
                mapping,
                Some(self.dc.bk_color.clone()),
                None,
                FillRule::NonZero,
            );
        }
        let clip = if options & 0x4 != 0 && bounded {
            Some(Arc::new(Clip {
                path: Arc::new(mapped_rect_path(bounds, mapping)),
                rule: FillRule::NonZero,
            }))
        } else {
            None
        };
        if let Some(clip) = &clip {
            self.canvas.begin_clip(Arc::clone(clip));
        }
        let dx_at = u32_at(record, base + 36) as usize;
        let mut advances = Vec::new();
        if dx_at > 0
            && count > 0
            && let Some(end) = count
                .checked_mul(4)
                .and_then(|bytes| dx_at.checked_add(bytes))
            && end <= record.len()
        {
            advances.reserve(count);
            for index in 0..count {
                advances.push(f64::from(i32_at(record, dx_at + index * 4)));
            }
        }
        let chars: Vec<char> = text.chars().collect();
        if chars.len() == count && advances.len() == count && count > 1 {
            let total: f64 = advances.iter().sum();
            if total.is_finite() {
                let (dir_x, dir_y) = (rotation.cos(), rotation.sin());
                let shift = match align_x {
                    TextAlignX::Center => total / 2.0,
                    TextAlignX::Right => total,
                    TextAlignX::Left => 0.0,
                };
                let start = Point::new(reference.x - dir_x * shift, reference.y - dir_y * shift);
                let mut advance = 0.0;
                for (character, width) in chars.iter().zip(&advances) {
                    if !character.is_whitespace() {
                        let line = TextLine {
                            text: character.to_string(),
                            face: self.dc.font.face.clone(),
                            em,
                            color: self.dc.text_color.clone(),
                            bold: self.dc.font.weight >= 600,
                            italic: self.dc.font.italic,
                            underline: self.dc.font.underline,
                            strike: self.dc.font.strike,
                            align_x: TextAlignX::Left,
                            align_y,
                            rotation,
                            letter_spacing: 0.0,
                            tab_stops: Vec::new(),
                            reference: Point::new(
                                start.x + dir_x * advance,
                                start.y + dir_y * advance,
                            ),
                        };
                        self.canvas.text(&line, mapping);
                    }
                    advance += width;
                }
                if clip.is_some() {
                    self.canvas.end_clip();
                }
                return;
            }
        }
        let line = TextLine {
            text,
            face: self.dc.font.face.clone(),
            em,
            color: self.dc.text_color.clone(),
            bold: self.dc.font.weight >= 600,
            italic: self.dc.font.italic,
            underline: self.dc.font.underline,
            strike: self.dc.font.strike,
            align_x,
            align_y,
            rotation,
            letter_spacing: 0.0,
            tab_stops: Vec::new(),
            reference,
        };
        self.canvas.text(&line, mapping);
        if clip.is_some() {
            self.canvas.end_clip();
        }
    }

    fn poly_text_record(&mut self, record: &[u8], wide: bool) {
        // Header: bounds (16), graphics mode, ex/ey scale and cStrings at +36.
        // Each EmrText is 40 bytes and its string/Dx offsets are relative to
        // the record start.
        let count = u32_at(record, 36) as usize;
        for index in 0..count.min(4096) {
            let base = 40 + index * 40;
            if base + 40 > record.len() {
                break;
            }
            self.text_record_at(record, base, wide);
        }
    }

    fn select_clip_path(&mut self, mode: u32) {
        let path = std::mem::replace(&mut self.path, PathBuilder::new()).into_path();
        if path.is_empty() {
            return;
        }
        let page_path = map_path(&path, self.transform());
        let clip = Arc::new(Clip {
            path: Arc::new(page_path),
            rule: self.rule(),
        });
        match mode {
            1 => self.dc.clips.push(clip),
            4 => self.dc.clips.push(self.legacy_complement_clip(&clip)),
            5 => {
                self.dc.clips.clear();
                self.dc.clips.push(clip);
            }
            2 if self.dc.clips.is_empty() => {}
            3 if self.dc.clips.is_empty() => {
                self.dc.clips.push(self.legacy_complement_clip(&clip));
            }
            2 | 3 => {
                // Union/XOR with an existing clip cannot be represented as a
                // stack of intersection clips.
                self.canvas.skip();
                return;
            }
            _ => return,
        }
        self.reopen_clips();
    }

    fn ext_select_clip_region(&mut self, record: &[u8]) {
        if record.len() < 16 {
            self.canvas.skip();
            return;
        }
        let data_size = u32_at(record, 8) as usize;
        let mode = u32_at(record, 12);
        if data_size == 0 {
            if mode == 5 {
                self.dc.clips.clear();
                self.reopen_clips();
            } else {
                self.canvas.skip();
            }
            return;
        }
        let Some(end) = 16usize.checked_add(data_size) else {
            self.canvas.skip();
            return;
        };
        if data_size < 32 || end > record.len() {
            self.canvas.skip();
            return;
        }
        let data = &record[16..end];
        if u32_at(data, 0) != 32 || u32_at(data, 4) != 1 {
            self.canvas.skip();
            return;
        }
        let count = u32_at(data, 8) as usize;
        let Some(rect_bytes) = count.checked_mul(16) else {
            self.canvas.skip();
            return;
        };
        let Some(rect_end) = 32usize.checked_add(rect_bytes) else {
            self.canvas.skip();
            return;
        };
        if rect_end > data_size {
            self.canvas.skip();
            return;
        }
        let mapping = self.transform();
        let mut builder = PathBuilder::new();
        for index in 0..count {
            let at = 32 + index * 16;
            let left = f64::from(i32_at(data, at));
            let top = f64::from(i32_at(data, at + 4));
            let right = f64::from(i32_at(data, at + 8));
            let bottom = f64::from(i32_at(data, at + 12));
            if right <= left || bottom <= top {
                continue;
            }
            let corners = [
                Point::new(left, top),
                Point::new(right, top),
                Point::new(right, bottom),
                Point::new(left, bottom),
            ]
            .map(|point| mapping.transform_point(point));
            builder.move_to(corners[0]);
            for corner in &corners[1..] {
                builder.line_to(*corner);
            }
            builder.close();
        }
        let path = builder.into_path();
        if path.is_empty() {
            self.canvas.skip();
            return;
        }
        let clip = Arc::new(Clip {
            path: Arc::new(path),
            rule: FillRule::NonZero,
        });
        match mode {
            1 => self.dc.clips.push(clip),
            2 if self.dc.clips.is_empty() => {}
            2 => {
                self.canvas.skip();
                return;
            }
            3 if self.dc.clips.is_empty() => {
                self.dc.clips.push(self.legacy_complement_clip(&clip));
            }
            3 => {
                self.canvas.skip();
                return;
            }
            4 => self.dc.clips.push(self.legacy_complement_clip(&clip)),
            5 => {
                self.dc.clips.clear();
                self.dc.clips.push(clip);
            }
            _ => {
                self.canvas.skip();
                return;
            }
        }
        self.reopen_clips();
    }

    fn reopen_clips(&mut self) {
        let clips = self.dc.clips.clone();
        self.canvas.reset_clip();
        for clip in clips {
            self.canvas.begin_clip(clip);
        }
    }

    fn legacy_complement_clip(&self, clip: &Clip) -> Arc<Clip> {
        let (width, height) = (self.mapping.page.0.max(1.0), self.mapping.page.1.max(1.0));
        let (origin_x, origin_y) = self.mapping.frame;
        let mut builder = PathBuilder::new();
        builder.move_to(Point::new(origin_x, origin_y));
        builder.line_to(Point::new(origin_x + width, origin_y));
        builder.line_to(Point::new(origin_x + width, origin_y + height));
        builder.line_to(Point::new(origin_x, origin_y + height));
        builder.close();
        for segment in clip.path.segments() {
            match *segment {
                PathSegment::MoveTo(point) => {
                    builder.move_to(point);
                }
                PathSegment::LineTo(point) => {
                    builder.line_to(point);
                }
                PathSegment::QuadTo(control, end) => {
                    builder.quad_to(control, end);
                }
                PathSegment::CubicTo(control_a, control_b, end) => {
                    builder.cubic_to(control_a, control_b, end);
                }
                PathSegment::Close => {
                    builder.close();
                }
                _ => {}
            }
        }
        Arc::new(Clip {
            path: Arc::new(builder.into_path()),
            rule: FillRule::EvenOdd,
        })
    }

    fn small_text_record(&mut self, record: &[u8]) {
        // EMR_SMALLTEXTOUT: x, y, cChars, fuOptions, iGraphicsMode, ex/ey scale,
        // optional Bounds and then the text bytes.
        let options = u32_at(record, 20);
        let count = u32_at(record, 16) as usize;
        let small_chars = options & 0x200 != 0;
        let has_bounds = options & 0x100 == 0;
        let text_at = if has_bounds { 52 } else { 36 };
        if count == 0 {
            self.canvas.skip();
            return;
        }
        let text = if options & 0x10 != 0 {
            let face = self.dc.font.face.clone();
            let bold = self.dc.font.weight > 500;
            let italic = self.dc.font.italic;
            let mut text = String::new();
            for index in 0..count.min(record.len()) {
                let offset = text_at + index * 2;
                let Some(bytes) = record.get(offset..offset + 2) else {
                    break;
                };
                let glyph = u16::from_le_bytes([bytes[0], bytes[1]]);
                match self.canvas.resolve_glyph(&face, bold, italic, glyph) {
                    Some(value) => text.push_str(&value),
                    None => {
                        self.canvas.skip_glyph_index_text();
                        self.canvas.skip();
                        return;
                    }
                }
            }
            text
        } else if small_chars {
            let end = (text_at + count).min(record.len());
            record
                .get(text_at..end)
                .map(|bytes| bytes.iter().map(|byte| char::from(*byte)).collect())
                .unwrap_or_default()
        } else {
            let mut units = Vec::with_capacity(count.min(record.len() / 2));
            for index in 0..count {
                let offset = text_at + index * 2;
                if offset + 2 > record.len() {
                    break;
                }
                units.push(u16_at(record, offset));
            }
            String::from_utf16_lossy(&units)
        };
        let reference = Point::new(f64::from(i32_at(record, 8)), f64::from(i32_at(record, 12)));
        let height = self.dc.font.height;
        let em = if height < 0.0 {
            -height
        } else if height > 0.0 {
            height * 0.75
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
        let mapping = self.transform();
        let bounds = Rect::new(
            f64::from(i32_at(record, 36)),
            f64::from(i32_at(record, 40)),
            f64::from(i32_at(record, 44) - i32_at(record, 36)),
            f64::from(i32_at(record, 48) - i32_at(record, 40)),
        );
        let bounded = has_bounds && bounds.width > 0.0 && bounds.height > 0.0;
        if options & 0x2 != 0 && bounded {
            self.canvas.path(
                rect_path(bounds),
                mapping,
                Some(self.dc.bk_color.clone()),
                None,
                FillRule::NonZero,
            );
        }
        let clip = if options & 0x4 != 0 && bounded {
            Some(Arc::new(Clip {
                path: Arc::new(mapped_rect_path(bounds, mapping)),
                rule: FillRule::NonZero,
            }))
        } else {
            None
        };
        if let Some(clip) = &clip {
            self.canvas.begin_clip(Arc::clone(clip));
        }
        let line = TextLine {
            text,
            face: self.dc.font.face.clone(),
            em,
            color: self.dc.text_color.clone(),
            bold: self.dc.font.weight >= 600,
            italic: self.dc.font.italic,
            underline: self.dc.font.underline,
            strike: self.dc.font.strike,
            align_x,
            align_y,
            rotation: -(self.dc.font.escapement * 0.1).to_radians(),
            letter_spacing: 0.0,
            tab_stops: Vec::new(),
            reference,
        };
        self.canvas.text(&line, mapping);
        if clip.is_some() {
            self.canvas.end_clip();
        }
    }

    fn stretch_dibits(&mut self, record: &[u8]) {
        // xDest, yDest, xSrc, ySrc, cxSrc, cySrc, offBmiSrc, cbBmiSrc,
        // offBitsSrc, cbBitsSrc, iUsageSrc, dwRop, cxDest, cyDest.
        let info = u32_at(record, 48) as usize;
        let info_size = u32_at(record, 52) as usize;
        let bits_at = u32_at(record, 56) as usize;
        let bits_size = u32_at(record, 60) as usize;
        let left = f64::from(i32_at(record, 24));
        let top = f64::from(i32_at(record, 28));
        let width = f64::from(i32_at(record, 72));
        let raw_height = i32_at(record, 76);
        // A negative destination height spans upward from the destination
        // origin in logical space; the bitmap rectangle then flips along the
        // logical y axis before the DC mapping applies.
        let height = f64::from(raw_height.unsigned_abs());
        if width <= 0.0 || height <= 0.0 || info == 0 || info + info_size > record.len() {
            self.canvas.skip();
            return;
        }
        let header = &record[info..info + info_size];
        let bits = if bits_at != 0 && bits_size != 0 && bits_at + bits_size <= record.len() {
            &record[bits_at..bits_at + bits_size]
        } else if info + info_size <= record.len() {
            &record[info + info_size..]
        } else {
            self.canvas.skip();
            return;
        };
        let Some((file, pixel_width, pixel_height)) = dib::to_bmp(header, bits) else {
            self.canvas.skip();
            return;
        };
        let asset = ImageAsset::new(ImageFormat::Bmp, Arc::from(file), pixel_width, pixel_height);
        // The destination offset belongs to the transform: a bitmap is drawn
        // from the origin of its own rectangle.
        let flip = if raw_height < 0 {
            Matrix::scale(1.0, -1.0)
        } else {
            Matrix::IDENTITY
        };
        let transform = Matrix::translate(left, top)
            .then(flip)
            .then(self.transform());
        self.canvas
            .image(asset, Rect::new(0.0, 0.0, width, height), transform);
    }
}

/// The world transform a record carries at `offset`: `x' = x*m11 + y*m21 + dx`.
fn xform_at(record: &[u8], offset: usize) -> Matrix {
    Matrix::new(
        f64::from(f32_at(record, offset)),
        f64::from(f32_at(record, offset + 4)),
        f64::from(f32_at(record, offset + 8)),
        f64::from(f32_at(record, offset + 12)),
        f64::from(f32_at(record, offset + 16)),
        f64::from(f32_at(record, offset + 20)),
    )
}

/// The bounding rectangle a shape record carries at `[8..24)`.
fn bounds_of(record: &[u8]) -> Rect {
    let left = f64::from(i32_at(record, 8));
    let top = f64::from(i32_at(record, 12));
    let right = f64::from(i32_at(record, 16));
    let bottom = f64::from(i32_at(record, 20));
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

fn legacy_rect(record: &[u8]) -> Rect {
    let left = f64::from(i32_at(record, 8));
    let top = f64::from(i32_at(record, 12));
    let right = f64::from(i32_at(record, 16));
    let bottom = f64::from(i32_at(record, 20));
    Rect::new(left, top, right - left, bottom - top)
}

fn map_path(path: &Path, mapping: Matrix) -> Path {
    let mut builder = PathBuilder::new();
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(point) => {
                builder.move_to(mapping.transform_point(point));
            }
            PathSegment::LineTo(point) => {
                builder.line_to(mapping.transform_point(point));
            }
            PathSegment::QuadTo(control, end) => {
                builder.quad_to(
                    mapping.transform_point(control),
                    mapping.transform_point(end),
                );
            }
            PathSegment::CubicTo(control_a, control_b, end) => {
                builder.cubic_to(
                    mapping.transform_point(control_a),
                    mapping.transform_point(control_b),
                    mapping.transform_point(end),
                );
            }
            PathSegment::Close => {
                builder.close();
            }
            _ => {}
        }
    }
    builder.into_path()
}

fn offset_path(path: &Path, dx: f64, dy: f64) -> Path {
    let mut builder = PathBuilder::new();
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(point) => {
                builder.move_to(Point::new(point.x + dx, point.y + dy));
            }
            PathSegment::LineTo(point) => {
                builder.line_to(Point::new(point.x + dx, point.y + dy));
            }
            PathSegment::QuadTo(control, end) => {
                builder.quad_to(
                    Point::new(control.x + dx, control.y + dy),
                    Point::new(end.x + dx, end.y + dy),
                );
            }
            PathSegment::CubicTo(control_a, control_b, end) => {
                builder.cubic_to(
                    Point::new(control_a.x + dx, control_a.y + dy),
                    Point::new(control_b.x + dx, control_b.y + dy),
                    Point::new(end.x + dx, end.y + dy),
                );
            }
            PathSegment::Close => {
                builder.close();
            }
            _ => {}
        }
    }
    builder.into_path()
}

fn mapped_rect_path(rect: Rect, mapping: Matrix) -> Path {
    let corners = [
        Point::new(rect.x, rect.y),
        Point::new(rect.x + rect.width, rect.y),
        Point::new(rect.x + rect.width, rect.y + rect.height),
        Point::new(rect.x, rect.y + rect.height),
    ]
    .map(|point| mapping.transform_point(point));
    let mut path = PathBuilder::new();
    path.move_to(corners[0]);
    for corner in &corners[1..] {
        path.line_to(*corner);
    }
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

/// A rectangle with rounded corners, as a path of lines and quarter arcs.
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
