//! Native EMF+ record playback.
//!
//! EMF+ records are embedded in `EMR_COMMENT` records of a dual EMF. They
//! describe the drawing in GDI+ terms (objects, world transforms, paths and
//! primitives) instead of replaying GDI state. This module interprets that
//! stream directly into the same composed IR the GDI fallback uses.

use std::collections::HashMap;
use std::sync::Arc;

use ofdbox_folio_ir::{
    Clip, FillRule, ImageAsset, ImageFormat, LineCap, LineJoin, Matrix, Paint, Path, PathBuilder,
    PathSegment, Point, Rect, Rgba, StrokePaint, StrokeStyle,
};

use crate::{Canvas, TextAlignX, TextAlignY, TextLine, f32_at, i16_at, i32_at, u32_at};

const MAGIC: [u8; 4] = [0x02, 0x10, 0xC0, 0xDB];

fn is_magic(data: &[u8], offset: usize) -> bool {
    offset + 4 <= data.len() && data[offset..offset + 4] == MAGIC
}

fn argb(value: u32) -> Rgba {
    Rgba::new(
        ((value >> 16) & 0xFF) as u8,
        ((value >> 8) & 0xFF) as u8,
        (value & 0xFF) as u8,
        ((value >> 24) & 0xFF) as u8,
    )
}

/// A parsed range of EMF+ records embedded in an EMF comment.
pub(crate) struct EmfPlus {
    mm_per_px: (f64, f64),
    frame: (f64, f64),
    page_extent: (f64, f64),
    page_scale: f64,
    page_unit: u8,
    world: Matrix,
    saved: Vec<Saved>,
    clips: Vec<Arc<Clip>>,
    /// A disjunctive clip expression made of intersection terms; `Some`
    /// means each draw is replayed once per term with that term clipped.
    clip_terms: Option<Vec<ClipTerm>>,
    objects: HashMap<u8, Object>,
    pending: HashMap<u8, PendingObject>,
}

type ClipTerm = Vec<Arc<Clip>>;

fn dedupe_clip_term(term: ClipTerm) -> ClipTerm {
    let mut unique: ClipTerm = Vec::with_capacity(term.len());
    for clip in term {
        if !unique.iter().any(|existing| existing == &clip) {
            unique.push(clip);
        }
    }
    unique
}

struct Saved {
    world: Matrix,
    clips: Vec<Arc<Clip>>,
    clip_terms: Option<Vec<ClipTerm>>,
    page_scale: f64,
    page_unit: u8,
}

struct PendingObject {
    kind: u8,
    total: usize,
    data: Vec<u8>,
}

enum Object {
    Brush(Option<BrushStyle>),
    Pen(PlusPen),
    Path(Path),
    Font(PlusFont),
    /// `None` is an invalid or unsupported region object.
    Region(Option<PlusRegion>),
    /// A compressed bitmap image; `None` is an image encoding that is not
    /// reproduced yet (for example an embedded metafile).
    Image(Option<PlusImage>),
    StringFormat(PlusFormat),
}

#[derive(Clone)]
struct PlusFormat {
    flags: u32,
    alignment: u32,
    line_alignment: u32,
    leading_margin: f64,
    trailing_margin: f64,
    tracking: f64,
    trimming: u32,
    tab_stops: Vec<f64>,
}

impl Default for PlusFormat {
    fn default() -> Self {
        Self {
            flags: 0,
            alignment: 0,
            line_alignment: 0,
            leading_margin: 0.0,
            trailing_margin: 0.0,
            tracking: 1.0,
            trimming: 0,
            tab_stops: Vec::new(),
        }
    }
}

enum PlusImageData {
    Bitmap {
        format: ImageFormat,
        encoded: Arc<[u8]>,
        width: u32,
        height: u32,
    },
    Metafile {
        data: Arc<[u8]>,
        mm_per_px: (f64, f64),
        frame: (f64, f64),
    },
}

enum BrushStyle {
    Solid(Rgba),
    Hatch {
        style: u32,
        foreground: Rgba,
        background: Rgba,
    },
    Texture(PlusTexture),
}

struct PlusTexture {
    image: PlusImage,
    wrap: u32,
    transform: Matrix,
    do_not_transform: bool,
}

struct PlusImage {
    data: PlusImageData,
}

#[derive(Clone)]
struct PlusFont {
    face: String,
    em: f64,
    style: i32,
}

#[derive(Clone)]
struct CustomCap {
    fill: Option<Path>,
    outline: Option<Path>,
    width_scale: f64,
}

struct PlusPen {
    color: Rgba,
    width: f64,
    end_cap: u32,
    custom_start_cap: Option<CustomCap>,
    custom_end_cap: Option<CustomCap>,
    join: u32,
    miter_limit: f64,
    line_style: u32,
    dash_offset: f64,
    dash: Vec<f64>,
}

#[derive(Clone)]
enum PlusRegion {
    Empty,
    Infinite,
    Rect(Rect),
    Path(Path),
    And(Box<PlusRegion>, Box<PlusRegion>),
    Or(Box<PlusRegion>, Box<PlusRegion>),
    Xor(Box<PlusRegion>, Box<PlusRegion>),
    Exclude(Box<PlusRegion>, Box<PlusRegion>),
    Complement(Box<PlusRegion>, Box<PlusRegion>),
}

#[derive(Default)]
struct State {
    /// Whether the following EMF records should be played back as GDI.
    gdi: bool,
}

impl EmfPlus {
    pub(crate) fn new(mm_per_px: (f64, f64), frame: (f64, f64), page_extent: (f64, f64)) -> Self {
        Self {
            mm_per_px,
            frame,
            page_extent,
            page_scale: 1.0,
            page_unit: 2,
            world: Matrix::IDENTITY,
            saved: Vec::new(),
            clips: Vec::new(),
            clip_terms: None,
            objects: HashMap::new(),
            pending: HashMap::new(),
        }
    }

    /// Whether the EMF contains an EMF+ comment, whether or not all its
    /// records are reproduced natively.
    pub(crate) fn present(data: &[u8]) -> bool {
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
            if kind == 70 && comment_payload(&data[position..position + size]).is_some() {
                return true;
            }
            position += size;
        }
        false
    }

    /// Whether the EMF+ stream should be played natively. Supported streams
    /// always play natively. A stream with `GetDC` fallback records keeps the
    /// legacy-compatible whole-stream fallback when it contains unsupported
    /// records, while a pure EMF+ stream keeps native playback and skips only
    /// the individual unsupported records.
    pub(crate) fn supported(data: &[u8]) -> bool {
        let fallback_texture = Self::has_getdc_fallback(data);
        let legacy_available = fallback_texture || Self::has_legacy_drawing(data);
        let mut found = false;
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
            if kind == 70 {
                let record = &data[position..position + size];
                if let Some(payload) = comment_payload(record) {
                    found = true;
                    if legacy_available && !Self::comment_supported(payload, fallback_texture) {
                        return false;
                    }
                }
            }
            position += size;
        }
        found
    }

    /// Whether the EMF also carries legacy drawing records that can replace
    /// an unsupported EMF+ stream. Only records the legacy interpreter can
    /// paint count; setup, comment and object records do not.
    fn has_legacy_drawing(data: &[u8]) -> bool {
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
            if matches!(
                kind,
                2..=8
                    | 42..=44
                    | 62..=64
                    | 76
                    | 77
                    | 81
                    | 83
                    | 84
                    | 85..=91
                    | 96
                    | 97
                    | 108
            ) {
                return true;
            }
            position += size;
        }
        false
    }

    /// An EMF+ stream with `GetDC` records switches to legacy GDI drawing
    /// for its fallback segments. Texture brushes in such streams stay on
    /// the legacy playback path for compatibility with PowerPoint's output.
    fn has_getdc_fallback(data: &[u8]) -> bool {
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
            if kind == 70 {
                let record = &data[position..position + size];
                if let Some(payload) = comment_payload(record) {
                    let mut inner = 0;
                    while inner + 12 <= payload.len() {
                        let record_kind = u16::from_le_bytes([payload[inner], payload[inner + 1]]);
                        let record_size = u32_at(payload, inner + 4) as usize;
                        if record_size < 12 || inner + record_size > payload.len() {
                            break;
                        }
                        if record_kind == 0x4004 {
                            return true;
                        }
                        inner += record_size;
                    }
                }
            }
            position += size;
        }
        false
    }

    fn comment_supported(payload: &[u8], fallback_texture: bool) -> bool {
        let mut position = 0;
        while position + 12 <= payload.len() {
            let kind = u16::from_le_bytes([payload[position], payload[position + 1]]);
            let flags = u16::from_le_bytes([payload[position + 2], payload[position + 3]]);
            let size = u32_at(payload, position + 4) as usize;
            let data_size = u32_at(payload, position + 8) as usize;
            if size < 12 || position + size > payload.len() || data_size > size - 12 {
                return false;
            }
            let data = &payload[position + 12..position + size];
            match kind {
                0x4001
                | 0x4002
                | 0x4003
                | 0x4004
                | 0x4009
                | 0x401D..=0x4024
                | 0x4025
                | 0x4026
                | 0x402A..=0x4036
                | 0x400A..=0x4019 => {}
                0x401A..=0x401C | 0x4037 => {}
                0x4008 => {
                    let object_type = (flags >> 8) & 0x7F;
                    if !matches!(object_type, 1..=8) {
                        return false;
                    }
                    if object_type == 1 {
                        // Solid, hatch and simple bitmap texture brushes are
                        // reproduced; transformed textures stay on legacy.
                        let brush_type = u32_at(data, 4);
                        if brush_type > 2 {
                            return false;
                        }
                        if brush_type == 2
                            && (fallback_texture || parse_texture_brush(data).is_none())
                        {
                            return false;
                        }
                    }
                }
                // Images, font objects and complex primitives are ignored
                // for this trial; GDI fallback covers text segments.
                _ => return false,
            }
            position += size;
        }
        position == payload.len()
    }

    /// Play one EMF+ comment. Returns whether subsequent GDI records should
    /// be reproduced until the next EMF+ comment.
    pub(crate) fn playback(&mut self, payload: &[u8], canvas: &mut Canvas) -> bool {
        let mut state = State::default();
        canvas.suppress = false;
        canvas.reset_clip();
        if self.clip_terms.is_none() {
            for clip in &self.clips {
                canvas.begin_clip(Arc::clone(clip));
            }
        }
        let mut position = 0;
        while position + 12 <= payload.len() {
            let kind = u16::from_le_bytes([payload[position], payload[position + 1]]);
            let flags = u16::from_le_bytes([payload[position + 2], payload[position + 3]]);
            let size = u32_at(payload, position + 4) as usize;
            let data_size = u32_at(payload, position + 8) as usize;
            if size < 12 || position + size > payload.len() || data_size > size - 12 {
                break;
            }
            let data = &payload[position + 12..position + size];
            let branches = self.clip_terms.clone();
            if let Some(terms) = branches
                && matches!(kind, 0x400A..=0x401C | 0x4037)
            {
                for term in terms {
                    canvas.reset_clip();
                    for clip in &term {
                        canvas.begin_clip(Arc::clone(clip));
                    }
                    self.record(kind, flags, data, canvas, &mut state);
                }
                canvas.reset_clip();
            } else {
                self.record(kind, flags, data, canvas, &mut state);
            }
            position += size;
        }
        state.gdi
    }

    fn transform(&self) -> Matrix {
        let (unit_x, unit_y) = match self.page_unit {
            // UnitPoint.
            3 => (25.4 / 72.0, 25.4 / 72.0),
            // UnitInch.
            4 => (25.4, 25.4),
            // UnitDocument (1/300 inch).
            5 => (25.4 / 300.0, 25.4 / 300.0),
            // UnitMillimeter.
            6 => (1.0, 1.0),
            // UnitPixel and the fallback for display/world units.
            _ => self.mm_per_px,
        };
        // EMF+ integer page coordinates land on pixel centres; the GDI stream
        // and the reference renderer put the same points half a device pixel
        // lower.
        if self.page_unit == 2 && self.page_scale == 1.0 {
            return self
                .world
                .then(Matrix::translate(-0.5, -0.5))
                .then(Matrix::scale(self.mm_per_px.0, self.mm_per_px.1))
                .then(Matrix::translate(-self.frame.0, -self.frame.1));
        }
        self.world
            .then(Matrix::scale(
                self.page_scale * unit_x,
                self.page_scale * unit_y,
            ))
            .then(Matrix::translate(
                -0.5 * self.mm_per_px.0,
                -0.5 * self.mm_per_px.1,
            ))
            .then(Matrix::translate(-self.frame.0, -self.frame.1))
    }

    fn apply_world(&mut self, matrix: Matrix, flags: u16) {
        if flags & 0x2000 != 0 {
            self.world = self.world.then(matrix);
        } else {
            self.world = matrix.then(self.world);
        }
    }

    fn clip_for_rect(&self, rect: Rect) -> Arc<Clip> {
        let transform = self.transform();
        let corners = [
            Point::new(rect.x, rect.y),
            Point::new(rect.right(), rect.y),
            Point::new(rect.right(), rect.bottom()),
            Point::new(rect.x, rect.bottom()),
        ];
        let mut builder = PathBuilder::new();
        builder.move_to(transform.transform_point(corners[0]));
        for corner in &corners[1..] {
            builder.line_to(transform.transform_point(*corner));
        }
        builder.close();
        Arc::new(Clip {
            path: Arc::new(builder.into_path()),
            rule: FillRule::NonZero,
        })
    }

    fn transformed_path(&self, path: &Path) -> Option<Path> {
        let transform = self.transform();
        let mut builder = PathBuilder::new();
        for segment in path.segments() {
            match *segment {
                PathSegment::MoveTo(point) => {
                    builder.move_to(transform.transform_point(point));
                }
                PathSegment::LineTo(point) => {
                    builder.line_to(transform.transform_point(point));
                }
                PathSegment::QuadTo(control, end) => {
                    builder.quad_to(
                        transform.transform_point(control),
                        transform.transform_point(end),
                    );
                }
                PathSegment::CubicTo(control_a, control_b, end) => {
                    builder.cubic_to(
                        transform.transform_point(control_a),
                        transform.transform_point(control_b),
                        transform.transform_point(end),
                    );
                }
                PathSegment::Close => {
                    builder.close();
                }
                _ => return None,
            }
        }
        Some(builder.into_path())
    }

    fn clip_for_path(&self, id: u32) -> Option<Arc<Clip>> {
        match self.objects.get(&(id as u8)) {
            Some(Object::Path(path)) => {
                let transformed = self.transformed_path(path)?;
                Some(Arc::new(Clip {
                    path: Arc::new(transformed),
                    rule: FillRule::NonZero,
                }))
            }
            _ => None,
        }
    }

    /// A clip that covers the page except the given path. Nested clips
    /// intersect, so this implements the Exclude combine mode without
    /// changing the fixed IR clip representation.
    fn complement_clip(&self, clip: &Clip) -> Arc<Clip> {
        let (width, height) = (self.page_extent.0.max(1.0), self.page_extent.1.max(1.0));
        let mut builder = PathBuilder::new();
        builder.move_to(Point::new(0.0, 0.0));
        builder.line_to(Point::new(width, 0.0));
        builder.line_to(Point::new(width, height));
        builder.line_to(Point::new(0.0, height));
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

    fn uncomplement_clip(&self, clip: &Clip) -> Option<Arc<Clip>> {
        if clip.rule != FillRule::EvenOdd {
            return None;
        }
        let (width, height) = (self.page_extent.0.max(1.0), self.page_extent.1.max(1.0));
        let segments = clip.path.segments();
        if segments.len() <= 5 {
            return None;
        }
        let page_rect = matches!(
            (&segments[0], &segments[1], &segments[2], &segments[3], &segments[4]),
            (
                PathSegment::MoveTo(a),
                PathSegment::LineTo(b),
                PathSegment::LineTo(c),
                PathSegment::LineTo(d),
                PathSegment::Close
            ) if a.x == 0.0
                && a.y == 0.0
                && b.x == width
                && b.y == 0.0
                && c.x == width
                && c.y == height
                && d.x == 0.0
                && d.y == height
        );
        if !page_rect {
            return None;
        }
        let mut builder = PathBuilder::new();
        for segment in &segments[5..] {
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
        let inner = builder.into_path();
        (!inner.is_empty()).then(|| {
            Arc::new(Clip {
                path: Arc::new(inner),
                rule: FillRule::NonZero,
            })
        })
    }

    fn negate_clip(&self, clip: &Clip) -> Arc<Clip> {
        self.uncomplement_clip(clip)
            .unwrap_or_else(|| self.complement_clip(clip))
    }

    fn set_clip_path(&mut self, flags: u16, canvas: &mut Canvas) {
        let Some(clip) = self.clip_for_path(u32::from(flags & 0xFF)) else {
            canvas.skip_emf_plus(0x4033);
            return;
        };
        self.apply_clip(Some(clip), (flags >> 8) & 0x0F, 0x4033, canvas);
    }

    /// Fill one path with a hatch pattern. Returns false when the style is
    /// not reproduced and the caller should fall back to a solid fill.
    fn fill_hatch_path(
        &self,
        local: Path,
        style: u32,
        foreground: Rgba,
        background: Rgba,
        transform: Matrix,
        canvas: &mut Canvas,
    ) -> bool {
        if style > 52 {
            return false;
        }
        let Some(local_bounds) = local.bounds() else {
            return true;
        };
        let Some(page_path) = self.transformed_path(&local) else {
            return false;
        };
        let corners = [
            Point::new(local_bounds.x, local_bounds.y),
            Point::new(local_bounds.right(), local_bounds.y),
            Point::new(local_bounds.right(), local_bounds.bottom()),
            Point::new(local_bounds.x, local_bounds.bottom()),
        ]
        .map(|point| transform.transform_point(point));
        let x0 = corners.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let x1 = corners
            .iter()
            .map(|p| p.x)
            .fold(f64::NEG_INFINITY, f64::max);
        let y0 = corners.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let y1 = corners
            .iter()
            .map(|p| p.y)
            .fold(f64::NEG_INFINITY, f64::max);
        if !(x1 > x0 && y1 > y0) {
            return true;
        }
        if background.a > 0 {
            canvas.path(local, transform, Some(background), None, FillRule::NonZero);
        }
        let clip = Arc::new(Clip {
            path: Arc::new(page_path),
            rule: FillRule::NonZero,
        });
        canvas.begin_clip(clip);
        let unit_x = self.mm_per_px.0.max(1e-6);
        let unit_y = self.mm_per_px.1.max(1e-6);
        if matches!(style, 49 | 50 | 52) {
            // Checkerboards and solid diamonds are filled tiles rather than
            // stroked hatch lines.
            let step = if style == 49 { 2.0 } else { 4.0 };
            let step_x = step * unit_x;
            let step_y = step * unit_y;
            let first_col = (x0 / step_x).floor() as i32 - 1;
            let last_col = (x1 / step_x).ceil() as i32 + 1;
            let first_row = (y0 / step_y).floor() as i32 - 1;
            let last_row = (y1 / step_y).ceil() as i32 + 1;
            let mut tiles = PathBuilder::new();
            for row in first_row..=last_row {
                for col in first_col..=last_col {
                    let x = f64::from(col) * step_x;
                    let y = f64::from(row) * step_y;
                    if style == 52 {
                        let cx = x + step_x / 2.0;
                        let cy = y + step_y / 2.0;
                        let half_x = step_x / 2.0;
                        let half_y = step_y / 2.0;
                        tiles.move_to(Point::new(cx, cy - half_y));
                        tiles.line_to(Point::new(cx + half_x, cy));
                        tiles.line_to(Point::new(cx, cy + half_y));
                        tiles.line_to(Point::new(cx - half_x, cy));
                        tiles.close();
                    } else if (row + col).rem_euclid(2) == 0 {
                        tiles.move_to(Point::new(x, y));
                        tiles.line_to(Point::new(x + step_x, y));
                        tiles.line_to(Point::new(x + step_x, y + step_y));
                        tiles.line_to(Point::new(x, y + step_y));
                        tiles.close();
                    }
                }
            }
            let tiles = tiles.into_path();
            if !tiles.is_empty() {
                canvas.path(
                    tiles,
                    Matrix::IDENTITY,
                    Some(foreground),
                    None,
                    FillRule::NonZero,
                );
            }
            canvas.end_clip();
            return true;
        }
        let width_factor = match style {
            20 | 21 => 2.0,
            22 | 23 => 3.0,
            52 => 2.0,
            _ => 1.0,
        };
        let width = 1.25 * unit_x * width_factor;
        let dash = match style {
            30..=33 => vec![2.0 * unit_x, 2.0 * unit_x],
            42..=44 => vec![unit_x, 3.0 * unit_x],
            _ => Vec::new(),
        };
        let mut builder = PathBuilder::new();
        let diagonal = |builder: &mut PathBuilder, spacing: f64, downward: bool| {
            let (c_min, c_max) = if downward {
                (x0 - y1, x1 - y0)
            } else {
                (x0 + y0, x1 + y1)
            };
            let start = (c_min / spacing).floor() as i32 - 1;
            let end = (c_max / spacing).ceil() as i32 + 1;
            for k in start..=end {
                let c = f64::from(k) * spacing;
                let (from, to) = if downward {
                    // x - y = c: lines slant down to the right.
                    ((y0.max(x0 - c)), (y1.min(x1 - c)))
                } else {
                    // x + y = c: lines slant up to the right.
                    ((y0.max(c - x1)), (y1.min(c - x0)))
                };
                if to > from {
                    if downward {
                        builder.move_to(Point::new(c + from, from));
                        builder.line_to(Point::new(c + to, to));
                    } else {
                        builder.move_to(Point::new(c - from, from));
                        builder.line_to(Point::new(c - to, to));
                    }
                }
            }
        };
        let horizontal = |builder: &mut PathBuilder, spacing: f64| {
            let start = (y0 / spacing).floor() as i32;
            let end = (y1 / spacing).ceil() as i32;
            for k in start..=end {
                let y = f64::from(k) * spacing;
                if y >= y0 && y <= y1 {
                    builder.move_to(Point::new(x0, y));
                    builder.line_to(Point::new(x1, y));
                }
            }
        };
        let vertical = |builder: &mut PathBuilder, spacing: f64| {
            let start = (x0 / spacing).floor() as i32;
            let end = (x1 / spacing).ceil() as i32;
            for k in start..=end {
                let x = f64::from(k) * spacing;
                if x >= x0 && x <= x1 {
                    builder.move_to(Point::new(x, y0));
                    builder.line_to(Point::new(x, y1));
                }
            }
        };
        match style {
            0 => {
                let spacing = 4.0 * unit_y;
                let start = (y0 / spacing).floor() as i32;
                let end = (y1 / spacing).ceil() as i32;
                for k in start..=end {
                    let y = f64::from(k) * spacing;
                    if y >= y0 && y <= y1 {
                        builder.move_to(Point::new(x0, y));
                        builder.line_to(Point::new(x1, y));
                    }
                }
            }
            1 => {
                let spacing = 4.0 * unit_x;
                let start = (x0 / spacing).floor() as i32;
                let end = (x1 / spacing).ceil() as i32;
                for k in start..=end {
                    let x = f64::from(k) * spacing;
                    if x >= x0 && x <= x1 {
                        builder.move_to(Point::new(x, y0));
                        builder.line_to(Point::new(x, y1));
                    }
                }
            }
            2 => diagonal(&mut builder, 4.0 * unit_x, true),
            3 => diagonal(&mut builder, 4.0 * unit_x, false),
            18 => diagonal(&mut builder, 6.0 * unit_x, true),
            19 => diagonal(&mut builder, 6.0 * unit_x, false),
            4 => {
                let spacing = 8.0 * unit_y;
                let start = (y0 / spacing).floor() as i32;
                let end = (y1 / spacing).ceil() as i32;
                for k in start..=end {
                    let y = f64::from(k) * spacing;
                    if y >= y0 && y <= y1 {
                        builder.move_to(Point::new(x0, y));
                        builder.line_to(Point::new(x1, y));
                    }
                }
                let spacing = 8.0 * unit_x;
                let start = (x0 / spacing).floor() as i32;
                let end = (x1 / spacing).ceil() as i32;
                for k in start..=end {
                    let x = f64::from(k) * spacing;
                    if x >= x0 && x <= x1 {
                        builder.move_to(Point::new(x, y0));
                        builder.line_to(Point::new(x, y1));
                    }
                }
            }
            5 => {
                diagonal(&mut builder, 4.0 * unit_x, true);
                diagonal(&mut builder, 4.0 * unit_x, false);
            }
            36 | 37 => {
                let step = 4.0 * unit_x;
                let period = 8.0 * unit_x;
                let amplitude = 2.0 * unit_y;
                let row_step = 4.0 * unit_y;
                let first_row = ((y0 - amplitude) / row_step).floor() as i32 - 1;
                let last_row = ((y1 + amplitude) / row_step).ceil() as i32 + 1;
                let first_x = ((x0 - period) / step).floor() as i32;
                let last_x = ((x1 + period) / step).ceil() as i32;
                for row in first_row..=last_row {
                    let base = f64::from(row) * row_step;
                    let mut first = true;
                    for index in first_x..=last_x {
                        let x = f64::from(index) * step;
                        let y = if style == 36 {
                            let sign = if index.rem_euclid(2) == 0 { 1.0 } else { -1.0 };
                            base + sign * amplitude
                        } else {
                            base + amplitude * (std::f64::consts::TAU * x / period).sin()
                        };
                        if first {
                            builder.move_to(Point::new(x, y));
                            first = false;
                        } else {
                            builder.line_to(Point::new(x, y));
                        }
                    }
                }
            }
            6..=17 => {
                let percent = match style {
                    6 => 5.0,
                    7 => 10.0,
                    8 => 20.0,
                    9 => 25.0,
                    10 => 30.0,
                    11 => 40.0,
                    12 => 50.0,
                    13 => 60.0,
                    14 => 70.0,
                    15 => 75.0,
                    16 => 80.0,
                    _ => 90.0,
                };
                horizontal(&mut builder, 100.0 / percent * unit_y);
            }
            20 => diagonal(&mut builder, 2.666_666_666_666_667 * unit_x, true),
            21 => diagonal(&mut builder, 2.666_666_666_666_667 * unit_x, false),
            22 => diagonal(&mut builder, 4.0 * unit_x, true),
            23 => diagonal(&mut builder, 4.0 * unit_x, false),
            24 | 28 => vertical(&mut builder, 2.0 * unit_x),
            25 | 29 => horizontal(&mut builder, 2.0 * unit_y),
            26 => vertical(&mut builder, unit_x),
            27 => horizontal(&mut builder, unit_y),
            30 => diagonal(&mut builder, 4.0 * unit_x, true),
            31 => diagonal(&mut builder, 4.0 * unit_x, false),
            32 => horizontal(&mut builder, 4.0 * unit_y),
            33 => vertical(&mut builder, 4.0 * unit_x),
            34 | 35 => {
                let step = if style == 34 { 4.0 } else { 8.0 };
                let length = if style == 34 { 2.0 } else { 4.0 };
                let rows = ((y0 / (step * unit_y)).floor() as i32)
                    ..=((y1 / (step * unit_y)).ceil() as i32);
                let columns = ((x0 / (step * unit_x)).floor() as i32)
                    ..=((x1 / (step * unit_x)).ceil() as i32);
                for row in rows {
                    let y = f64::from(row) * step * unit_y;
                    let shift = if row.rem_euclid(2) == 0 {
                        0.0
                    } else {
                        step * unit_x / 2.0
                    };
                    for column in columns.clone() {
                        let x = f64::from(column) * step * unit_x + shift;
                        builder.move_to(Point::new(x, y));
                        builder.line_to(Point::new(x + length * unit_x, y));
                    }
                }
            }
            38 => {
                horizontal(&mut builder, 4.0 * unit_y);
                vertical(&mut builder, 8.0 * unit_x);
            }
            39 => {
                horizontal(&mut builder, 4.0 * unit_y);
                vertical(&mut builder, 8.0 * unit_x);
            }
            40 => {
                horizontal(&mut builder, 4.0 * unit_y);
                vertical(&mut builder, 4.0 * unit_x);
            }
            41 => {
                horizontal(&mut builder, 8.0 * unit_y);
                vertical(&mut builder, 8.0 * unit_x);
            }
            42 => horizontal(&mut builder, 4.0 * unit_y),
            43 => {
                horizontal(&mut builder, 4.0 * unit_y);
                vertical(&mut builder, 4.0 * unit_x);
            }
            44 => {
                diagonal(&mut builder, 4.0 * unit_x, true);
                diagonal(&mut builder, 4.0 * unit_x, false);
            }
            45 => {
                horizontal(&mut builder, 4.0 * unit_y);
                diagonal(&mut builder, 8.0 * unit_x, true);
            }
            46 => {
                diagonal(&mut builder, 4.0 * unit_x, true);
                diagonal(&mut builder, 4.0 * unit_x, false);
            }
            47 => {
                horizontal(&mut builder, 6.0 * unit_y);
                vertical(&mut builder, 6.0 * unit_x);
            }
            48 => {
                horizontal(&mut builder, 2.0 * unit_y);
                vertical(&mut builder, 2.0 * unit_x);
            }
            49 | 50 => {
                let step = if style == 49 { 2.0 } else { 4.0 };
                let rows = ((y0 / (step * unit_y)).floor() as i32)
                    ..=((y1 / (step * unit_y)).ceil() as i32);
                let columns = ((x0 / (step * unit_x)).floor() as i32)
                    ..=((x1 / (step * unit_x)).ceil() as i32);
                for row in rows {
                    let y = f64::from(row) * step * unit_y;
                    for column in columns.clone() {
                        if (row + column).rem_euclid(2) != 0 {
                            continue;
                        }
                        let x = f64::from(column) * step * unit_x;
                        builder.move_to(Point::new(x, y));
                        builder.line_to(Point::new(x + step * unit_x, y));
                    }
                }
            }
            51 | 52 => {
                diagonal(&mut builder, 4.0 * unit_x, true);
                diagonal(&mut builder, 4.0 * unit_x, false);
            }
            _ => unreachable!(),
        }
        let path = builder.into_path();
        if !path.is_empty() {
            let stroke = StrokePaint {
                paint: Paint::Color(foreground),
                style: StrokeStyle {
                    width,
                    dash,
                    ..StrokeStyle::default()
                },
            };
            canvas.path(
                path,
                Matrix::IDENTITY,
                None,
                Some(stroke),
                FillRule::NonZero,
            );
        }
        canvas.end_clip();
        true
    }

    fn clip_region_terms(&self) -> Vec<ClipTerm> {
        if let Some(terms) = &self.clip_terms {
            return terms.clone();
        }
        if self.clips.is_empty() {
            vec![Vec::new()]
        } else {
            vec![self.clips.clone()]
        }
    }

    fn canonical_clip_terms(terms: Vec<ClipTerm>) -> Option<Vec<ClipTerm>> {
        // An empty conjunction is the whole page; it absorbs every other
        // disjunct in a union.
        if terms.iter().any(ClipTerm::is_empty) {
            return Some(vec![Vec::new()]);
        }
        (terms.len() <= 256).then_some(terms)
    }

    /// Split a union into pairwise disjoint terms so translucent paint is
    /// composited once per covered pixel. Returns `None` when the complement
    /// expansion would exceed the term budget.
    fn disjoint_clip_terms(&self, terms: &[ClipTerm]) -> Option<Vec<ClipTerm>> {
        let mut output: Vec<ClipTerm> = Vec::new();
        for term in terms {
            let term = dedupe_clip_term(term.clone());
            if output.contains(&term) {
                continue;
            }
            let mut pieces = vec![term];
            for previous in &output {
                let not_previous = self.clip_terms_complement(std::slice::from_ref(previous))?;
                let mut next: Vec<ClipTerm> = Vec::new();
                for piece in pieces {
                    for candidate in
                        self.clip_terms_intersect(std::slice::from_ref(&piece), &not_previous)?
                    {
                        let candidate = dedupe_clip_term(candidate);
                        if !output.contains(&candidate) && !next.contains(&candidate) {
                            next.push(candidate);
                        }
                        if next.len() > 256 {
                            return None;
                        }
                    }
                }
                pieces = next;
                if pieces.is_empty() {
                    break;
                }
            }
            output.extend(pieces);
            if output.len() > 256 {
                return None;
            }
        }
        Self::canonical_clip_terms(output)
    }

    /// The terms for `new \ current`, where `current` is a disjunction of
    /// conjunctions. `new` is intersected with the complement of each
    /// existing conjunction and distributed over the complements of its
    /// clips.
    fn clip_difference_terms(
        &self,
        current: &[ClipTerm],
        clip: &Arc<Clip>,
    ) -> Option<Vec<ClipTerm>> {
        if current.is_empty() {
            return Some(vec![vec![clip.clone()]]);
        }
        if current.len() == 1 && current[0].is_empty() {
            return Some(Vec::new());
        }
        let mut result: Vec<ClipTerm> = vec![vec![clip.clone()]];
        for term in current {
            let mut next = Vec::new();
            for base in &result {
                for existing in term {
                    if next.len() >= 256 {
                        return None;
                    }
                    let mut combined = base.clone();
                    combined.push(self.negate_clip(existing));
                    next.push(combined);
                }
            }
            result = next;
        }
        Some(result)
    }

    fn install_clip_terms(&mut self, terms: Vec<ClipTerm>, canvas: &mut Canvas) {
        let terms = if terms.len() > 1 {
            self.disjoint_clip_terms(&terms).unwrap_or(terms)
        } else {
            terms
        };
        if terms.len() == 1 {
            self.clips = terms.into_iter().next().unwrap_or_default();
            self.clip_terms = None;
        } else {
            self.clips.clear();
            self.clip_terms = Some(terms);
        }
        self.reopen_emf_clips(canvas);
    }

    fn reopen_emf_clips(&mut self, canvas: &mut Canvas) {
        canvas.reset_clip();
        if self.clip_terms.is_none() {
            for clip in &self.clips {
                canvas.begin_clip(Arc::clone(clip));
            }
        }
    }

    fn clip_terms_intersect(&self, left: &[ClipTerm], right: &[ClipTerm]) -> Option<Vec<ClipTerm>> {
        if left.is_empty() || right.is_empty() {
            return Some(Vec::new());
        }
        let mut result = Vec::new();
        for first in left {
            for second in right {
                let mut term = first.clone();
                term.extend(second.iter().cloned());
                result.push(term);
                if result.len() > 256 {
                    return Self::canonical_clip_terms(result);
                }
            }
        }
        Self::canonical_clip_terms(result)
    }

    fn clip_terms_complement(&self, terms: &[ClipTerm]) -> Option<Vec<ClipTerm>> {
        if terms.is_empty() {
            return Some(vec![Vec::new()]);
        }
        let mut result = vec![Vec::new()];
        for term in terms {
            if term.is_empty() {
                return Some(Vec::new());
            }
            let complement: Vec<ClipTerm> = term
                .iter()
                .map(|clip| vec![self.negate_clip(clip)])
                .collect();
            result = self.clip_terms_intersect(&result, &complement)?;
        }
        Self::canonical_clip_terms(result)
    }

    fn region_clip_terms(&self, region: &PlusRegion) -> Option<Vec<ClipTerm>> {
        let terms = region_terms(region, false);
        let mut result = Vec::with_capacity(terms.len());
        for term in terms {
            let mut clips = Vec::with_capacity(term.len());
            for (path, positive) in term {
                let transformed = self.transformed_path(&path)?;
                let clip = Arc::new(Clip {
                    path: Arc::new(transformed),
                    rule: FillRule::NonZero,
                });
                clips.push(if positive {
                    clip
                } else {
                    self.complement_clip(&clip)
                });
            }
            result.push(clips);
        }
        Self::canonical_clip_terms(result)
    }

    fn apply_region_clip(
        &mut self,
        region: &PlusRegion,
        mode: u16,
        kind: u16,
        canvas: &mut Canvas,
    ) {
        let Some(new_terms) = self.region_clip_terms(region) else {
            canvas.skip_emf_plus(kind);
            return;
        };
        let current = self.clip_region_terms();
        let combined = (|| -> Option<Vec<ClipTerm>> {
            match mode {
                0 => Some(new_terms),
                1 => self.clip_terms_intersect(&current, &new_terms),
                2 => {
                    let mut terms = current;
                    terms.extend(new_terms);
                    Self::canonical_clip_terms(terms)
                }
                3 => {
                    let not_new = self.clip_terms_complement(&new_terms)?;
                    let not_current = self.clip_terms_complement(&current)?;
                    let existing_minus_new = self.clip_terms_intersect(&current, &not_new)?;
                    let new_minus_existing = self.clip_terms_intersect(&new_terms, &not_current)?;
                    let mut terms = existing_minus_new;
                    terms.extend(new_minus_existing);
                    Self::canonical_clip_terms(terms)
                }
                4 => {
                    let not_new = self.clip_terms_complement(&new_terms)?;
                    self.clip_terms_intersect(&current, &not_new)
                }
                5 => {
                    let not_current = self.clip_terms_complement(&current)?;
                    self.clip_terms_intersect(&new_terms, &not_current)
                }
                _ => None,
            }
        })();
        let Some(combined) = combined else {
            canvas.skip_emf_plus(kind);
            return;
        };
        self.install_clip_terms(combined, canvas);
    }

    fn apply_clip(&mut self, clip: Option<Arc<Clip>>, mode: u16, kind: u16, canvas: &mut Canvas) {
        let Some(clip) = clip else {
            if mode == 0 {
                self.clips.clear();
                self.clip_terms = None;
                canvas.reset_clip();
            }
            return;
        };
        if self.clip_terms.is_none() && matches!(mode, 0 | 1 | 4) {
            match mode {
                0 => {
                    self.clips.clear();
                    canvas.reset_clip();
                    self.clips.push(Arc::clone(&clip));
                    canvas.begin_clip(clip);
                }
                1 => {
                    self.clips.push(Arc::clone(&clip));
                    canvas.begin_clip(clip);
                }
                4 => {
                    let clip = self.negate_clip(&clip);
                    self.clips.push(Arc::clone(&clip));
                    canvas.begin_clip(clip);
                }
                _ => {}
            }
            return;
        }
        let current = self.clip_region_terms();
        let terms = match mode {
            0 => vec![vec![clip]],
            1 => current
                .into_iter()
                .map(|mut term| {
                    term.push(clip.clone());
                    term
                })
                .collect(),
            2 => {
                let mut terms = current;
                terms.push(vec![clip]);
                terms
            }
            3 => {
                let complement = self.negate_clip(&clip);
                let mut terms: Vec<ClipTerm> = current
                    .iter()
                    .map(|term| {
                        let mut term = term.clone();
                        term.push(complement.clone());
                        term
                    })
                    .collect();
                let Some(difference) = self.clip_difference_terms(&current, &clip) else {
                    canvas.skip_emf_plus(kind);
                    return;
                };
                terms.extend(difference);
                terms
            }
            4 => {
                let complement = self.negate_clip(&clip);
                current
                    .into_iter()
                    .map(|mut term| {
                        term.push(complement.clone());
                        term
                    })
                    .collect()
            }
            5 => {
                let Some(terms) = self.clip_difference_terms(&current, &clip) else {
                    canvas.skip_emf_plus(kind);
                    return;
                };
                terms
            }
            _ => {
                canvas.skip_emf_plus(kind);
                return;
            }
        };
        let Some(terms) = Self::canonical_clip_terms(terms) else {
            canvas.skip_emf_plus(kind);
            return;
        };
        self.install_clip_terms(terms, canvas);
    }

    fn brush(&self, value: u32) -> Option<Rgba> {
        match self.objects.get(&(value as u8)) {
            Some(Object::Brush(Some(BrushStyle::Solid(color)))) => Some(color.clone()),
            Some(Object::Brush(Some(BrushStyle::Hatch { foreground, .. }))) => {
                Some(foreground.clone())
            }
            _ => None,
        }
    }

    fn texture(&self, value: u32) -> Option<&PlusTexture> {
        match self.objects.get(&(value as u8)) {
            Some(Object::Brush(Some(BrushStyle::Texture(texture)))) => Some(texture),
            _ => None,
        }
    }

    fn fill_path_style(
        &self,
        local: Path,
        fill: Option<Rgba>,
        hatch: Option<(u32, Rgba, Rgba)>,
        texture: Option<&PlusTexture>,
        rule: FillRule,
        canvas: &mut Canvas,
    ) {
        let transform = self.transform();
        if let Some(texture) = texture
            && self.fill_texture_path(local.clone(), texture, rule, transform, canvas)
        {
            return;
        }
        if let Some((style, foreground, background)) = hatch
            && self.fill_hatch_path(
                local.clone(),
                style,
                foreground,
                background,
                transform,
                canvas,
            )
        {
            return;
        }
        if let Some(fill) = fill {
            canvas.path(local, transform, Some(fill), None, rule);
        }
    }

    /// Fill one path by tiling a bitmap or embedded-metafile texture.
    fn fill_texture_path(
        &self,
        local: Path,
        texture: &PlusTexture,
        rule: FillRule,
        transform: Matrix,
        canvas: &mut Canvas,
    ) -> bool {
        let (tile_width, tile_height) = match &texture.image.data {
            PlusImageData::Bitmap { width, height, .. } => (f64::from(*width), f64::from(*height)),
            PlusImageData::Metafile { frame, .. } => *frame,
        };
        if tile_width <= 0.0 || tile_height <= 0.0 {
            return false;
        }
        let Some(bounds) = local.bounds() else {
            return true;
        };
        let Some(page_path) = self.transformed_path(&local) else {
            return false;
        };
        let brush = if texture.do_not_transform {
            Matrix::IDENTITY
        } else {
            texture.transform
        };
        let Some(inverse) = brush.invert() else {
            return false;
        };
        let pattern_bounds = inverse.transform_rect(bounds);
        let mut placements: Vec<(Rect, Matrix)> = Vec::new();
        if texture.wrap == 4 {
            // Clamp is approximated by drawing the texture once in its own
            // coordinate space; edge extension is not synthesized per pixel.
            placements.push((
                Rect::new(0.0, 0.0, tile_width, tile_height),
                Matrix::translate(0.0, 0.0).then(brush).then(transform),
            ));
        } else {
            let start_x = (pattern_bounds.x / tile_width).floor();
            let end_x = (pattern_bounds.right() / tile_width).ceil();
            let start_y = (pattern_bounds.y / tile_height).floor();
            let end_y = (pattern_bounds.bottom() / tile_height).ceil();
            let columns = (end_x - start_x).max(0.0) as usize;
            let rows = (end_y - start_y).max(0.0) as usize;
            if columns.saturating_mul(rows) > 4096 {
                return false;
            }
            for row in 0..rows {
                for column in 0..columns {
                    let tile_x = (start_x + column as f64) * tile_width;
                    let tile_y = (start_y + row as f64) * tile_height;
                    let column_index = start_x.floor() as i64 + column as i64;
                    let row_index = start_y.floor() as i64 + row as i64;
                    let flip_x =
                        (texture.wrap == 1 || texture.wrap == 3) && column_index.rem_euclid(2) != 0;
                    let flip_y =
                        (texture.wrap == 2 || texture.wrap == 3) && row_index.rem_euclid(2) != 0;
                    let (sx, origin_x) = if flip_x {
                        (-1.0, tile_x + tile_width)
                    } else {
                        (1.0, tile_x)
                    };
                    let (sy, origin_y) = if flip_y {
                        (-1.0, tile_y + tile_height)
                    } else {
                        (1.0, tile_y)
                    };
                    let tile = Matrix::new(sx, 0.0, 0.0, sy, origin_x, origin_y);
                    placements.push((
                        Rect::new(0.0, 0.0, tile_width, tile_height),
                        tile.then(brush).then(transform),
                    ));
                }
            }
        }
        let page_clip = Arc::new(Clip {
            path: Arc::new(page_path),
            rule,
        });
        match &texture.image.data {
            PlusImageData::Bitmap {
                format,
                encoded,
                width,
                height,
            } => {
                canvas.begin_clip(page_clip);
                let asset = ImageAsset::new(*format, Arc::clone(encoded), *width, *height);
                canvas.image_tiles(asset, placements);
                canvas.end_clip();
            }
            PlusImageData::Metafile { data, .. } => {
                for (_rect, placement) in placements {
                    if !canvas.nested_metafile(data, placement, Arc::clone(&page_clip)) {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn hatch(&self, value: u32) -> Option<(u32, Rgba, Rgba)> {
        match self.objects.get(&(value as u8)) {
            Some(Object::Brush(Some(BrushStyle::Hatch {
                style,
                foreground,
                background,
            }))) => Some((*style, foreground.clone(), background.clone())),
            _ => None,
        }
    }

    fn custom_caps(&self, id: u32) -> Option<(Option<CustomCap>, Option<CustomCap>, Rgba, f64)> {
        let Object::Pen(pen) = self.objects.get(&(id as u8))? else {
            return None;
        };
        if pen.custom_start_cap.is_none() && pen.custom_end_cap.is_none() {
            return None;
        }
        Some((
            pen.custom_start_cap.clone(),
            pen.custom_end_cap.clone(),
            pen.color.clone(),
            pen.width,
        ))
    }

    fn draw_pen_caps(&self, path: &Path, pen_id: u32, canvas: &mut Canvas) {
        if let Some((start_cap, end_cap, color, width)) = self.custom_caps(pen_id) {
            self.draw_custom_caps(
                path,
                start_cap.as_ref(),
                end_cap.as_ref(),
                color.clone(),
                width,
                canvas,
            );
        }
    }

    fn draw_custom_caps(
        &self,
        path: &Path,
        start_cap: Option<&CustomCap>,
        end_cap: Option<&CustomCap>,
        color: Rgba,
        pen_width: f64,
        canvas: &mut Canvas,
    ) {
        if start_cap.is_none() && end_cap.is_none() {
            return;
        }
        struct Contour {
            start: Point,
            start_direction: Option<Point>,
            end: Point,
            end_direction: Option<Point>,
            closed: bool,
        }
        let mut contours: Vec<Contour> = Vec::new();
        let mut current: Option<Contour> = None;
        for segment in path.segments() {
            match segment {
                PathSegment::MoveTo(point) => {
                    if let Some(contour) = current.take() {
                        contours.push(contour);
                    }
                    current = Some(Contour {
                        start: *point,
                        start_direction: None,
                        end: *point,
                        end_direction: None,
                        closed: false,
                    });
                }
                PathSegment::LineTo(point) => {
                    if let Some(contour) = &mut current {
                        contour.start_direction.get_or_insert(Point::new(
                            point.x - contour.start.x,
                            point.y - contour.start.y,
                        ));
                        contour.end_direction =
                            Some(Point::new(point.x - contour.end.x, point.y - contour.end.y));
                        contour.end = *point;
                    }
                }
                PathSegment::QuadTo(control, point) => {
                    if let Some(contour) = &mut current {
                        contour.start_direction.get_or_insert(Point::new(
                            control.x - contour.start.x,
                            control.y - contour.start.y,
                        ));
                        contour.end_direction =
                            Some(Point::new(point.x - control.x, point.y - control.y));
                        contour.end = *point;
                    }
                }
                PathSegment::CubicTo(first, second, point) => {
                    if let Some(contour) = &mut current {
                        contour.start_direction.get_or_insert(Point::new(
                            first.x - contour.start.x,
                            first.y - contour.start.y,
                        ));
                        contour.end_direction =
                            Some(Point::new(point.x - second.x, point.y - second.y));
                        contour.end = *point;
                    }
                }
                PathSegment::Close => {
                    if let Some(mut contour) = current.take() {
                        contour.closed = true;
                        contours.push(contour);
                    }
                }
                _ => {}
            }
        }
        if let Some(contour) = current.take() {
            contours.push(contour);
        }
        let transform = self.transform();
        for contour in contours.into_iter().filter(|contour| !contour.closed) {
            for (cap, tip, direction) in [
                (
                    start_cap,
                    contour.start,
                    contour
                        .start_direction
                        .map(|dir| Point::new(-dir.x, -dir.y)),
                ),
                (end_cap, contour.end, contour.end_direction),
            ] {
                let Some(cap) = cap else {
                    continue;
                };
                let Some(direction) = direction else {
                    continue;
                };
                let length = direction.x.hypot(direction.y);
                let scale = pen_width * cap.width_scale;
                if length <= 1e-9 || !scale.is_finite() || scale <= 0.0 {
                    continue;
                }
                let (dx, dy) = (direction.x / length, direction.y / length);
                let (nx, ny) = (-dy, dx);
                let map = |point: Point| {
                    Point::new(
                        tip.x + (point.x * nx + point.y * dx) * scale,
                        tip.y + (point.x * ny + point.y * dy) * scale,
                    )
                };
                let build = |source: &Path| {
                    let mut builder = PathBuilder::new();
                    for segment in source.segments() {
                        match segment {
                            PathSegment::MoveTo(point) => {
                                builder.move_to(map(*point));
                            }
                            PathSegment::LineTo(point) => {
                                builder.line_to(map(*point));
                            }
                            PathSegment::QuadTo(control, point) => {
                                builder.quad_to(map(*control), map(*point));
                            }
                            PathSegment::CubicTo(first, second, point) => {
                                builder.cubic_to(map(*first), map(*second), map(*point));
                            }
                            PathSegment::Close => {
                                builder.close();
                            }
                            _ => {}
                        }
                    }
                    builder.into_path()
                };
                if let Some(fill) = &cap.fill {
                    let cap_path = build(fill);
                    if !cap_path.is_empty() {
                        canvas.path(
                            cap_path,
                            transform,
                            Some(color.clone()),
                            None,
                            FillRule::NonZero,
                        );
                    }
                }
                if let Some(outline) = &cap.outline {
                    let cap_path = build(outline);
                    if !cap_path.is_empty() {
                        canvas.path(
                            cap_path,
                            transform,
                            None,
                            Some(StrokePaint {
                                paint: Paint::Color(color.clone()),
                                style: StrokeStyle {
                                    width: pen_width.max(0.02),
                                    ..StrokeStyle::default()
                                },
                            }),
                            FillRule::NonZero,
                        );
                    }
                }
            }
        }
    }

    fn pen(&self, id: u32) -> Option<StrokePaint> {
        let Object::Pen(pen) = self.objects.get(&(id as u8))? else {
            return None;
        };
        let width = (if pen.width > 0.0 { pen.width } else { 1.0 }).max(0.02);
        let multipliers: &[f64] = match pen.line_style {
            1 => &[3.0, 1.0],
            2 => &[1.0, 1.0],
            3 => &[3.0, 1.0, 1.0, 1.0],
            4 => &[3.0, 1.0, 1.0, 1.0, 1.0, 1.0],
            _ => &[],
        };
        let dash = if pen.line_style == 5 && !pen.dash.is_empty() {
            pen.dash.iter().map(|value| value * width).collect()
        } else {
            multipliers.iter().map(|value| value * width).collect()
        };
        let cap = match pen.end_cap {
            0 => LineCap::Butt,
            1 => LineCap::Square,
            2 => LineCap::Round,
            _ => LineCap::Round,
        };
        let join = match pen.join {
            0 => LineJoin::Miter,
            1 => LineJoin::Bevel,
            2 => LineJoin::Round,
            3 => LineJoin::Miter,
            _ => LineJoin::Round,
        };
        Some(StrokePaint {
            paint: Paint::Color(pen.color.clone()),
            style: StrokeStyle {
                width,
                cap,
                join,
                dash,
                dash_offset: pen.dash_offset * width,
                miter_limit: pen.miter_limit,
            },
        })
    }

    fn path(&self, id: u32) -> Option<&Path> {
        match self.objects.get(&(id as u8)) {
            Some(Object::Path(path)) => Some(path),
            _ => None,
        }
    }

    fn draw_image_points(&mut self, flags: u16, data: &[u8], canvas: &mut Canvas) {
        let image = match self.objects.get(&((flags & 0xFF) as u8)) {
            Some(Object::Image(Some(image))) => image,
            _ => {
                canvas.skip_emf_plus(0x401B);
                return;
            }
        };
        if data.len() < 28 {
            canvas.skip_emf_plus(0x401B);
            return;
        }
        let Some((src, _)) = rect_at(data, 8, false) else {
            canvas.skip_emf_plus(0x401B);
            return;
        };
        let count = u32_at(data, 24) as usize;
        if count < 3 {
            canvas.skip_emf_plus(0x401B);
            return;
        }
        let compressed = flags & 0x4000 != 0;
        let relative = flags & 0x0800 != 0;
        let mut points = Vec::with_capacity(3);
        let mut previous = Point::new(0.0, 0.0);
        for index in 0..3 {
            let at = 28 + index * if relative || compressed { 4 } else { 8 };
            if at + 4 > data.len() {
                canvas.skip_emf_plus(0x401B);
                return;
            }
            let (mut x, mut y) = if relative || compressed {
                (f64::from(i16_at(data, at)), f64::from(i16_at(data, at + 2)))
            } else {
                if at + 8 > data.len() {
                    canvas.skip_emf_plus(0x401B);
                    return;
                }
                (f64::from(f32_at(data, at)), f64::from(f32_at(data, at + 4)))
            };
            if relative {
                x += previous.x;
                y += previous.y;
            }
            previous = Point::new(x, y);
            points.push(previous);
        }
        let transform = self.transform();
        let q = points
            .iter()
            .map(|point| transform.transform_point(*point))
            .collect::<Vec<_>>();
        self.draw_image_quad(image, src, [q[0], q[1], q[2]], 0x401B, canvas);
    }

    /// Draw an image scaled into the parallelogram described by its
    /// top-left, top-right and bottom-left page-space corners.
    fn draw_image_quad(
        &self,
        image: &PlusImage,
        src: Rect,
        q: [Point; 3],
        kind: u16,
        canvas: &mut Canvas,
    ) {
        match &image.data {
            PlusImageData::Bitmap {
                format,
                encoded,
                width,
                height,
            } => {
                let pixel_width = f64::from(*width);
                let pixel_height = f64::from(*height);
                let use_src_size =
                    src.width.abs() > f64::EPSILON && src.height.abs() > f64::EPSILON;
                let sw = if use_src_size { src.width } else { pixel_width };
                let sh = if use_src_size {
                    src.height
                } else {
                    pixel_height
                };
                if sw.abs() <= f64::EPSILON || sh.abs() <= f64::EPSILON {
                    canvas.skip_emf_plus(kind);
                    return;
                }
                let (sx, sy) = if use_src_size {
                    (src.x, src.y)
                } else {
                    (0.0, 0.0)
                };
                let cropped = use_src_size
                    && (sx != 0.0 || sy != 0.0 || sw != pixel_width || sh != pixel_height);
                let (qx, qy) = (q[1].x - q[0].x, q[1].y - q[0].y);
                let (rx, ry) = (q[2].x - q[0].x, q[2].y - q[0].y);
                let (a, b) = (qx / sw, qy / sw);
                let (c, d) = (rx / sh, ry / sh);
                let (e, f) = (q[0].x - a * sx - c * sy, q[0].y - b * sx - d * sy);
                let mapping = Matrix::new(a, b, c, d, e, f);
                let asset = ImageAsset::new(*format, Arc::clone(encoded), *width, *height);
                let clip = if cropped {
                    let (cx, cy) = (q[1].x + q[2].x - q[0].x, q[1].y + q[2].y - q[0].y);
                    let mut builder = PathBuilder::new();
                    builder.move_to(q[0]);
                    builder.line_to(q[1]);
                    builder.line_to(Point::new(cx, cy));
                    builder.line_to(q[2]);
                    builder.close();
                    Some(Arc::new(Clip {
                        path: Arc::new(builder.into_path()),
                        rule: FillRule::NonZero,
                    }))
                } else {
                    None
                };
                if let Some(clip) = &clip {
                    canvas.begin_clip(Arc::clone(clip));
                }
                canvas.image(
                    asset,
                    Rect::new(0.0, 0.0, pixel_width, pixel_height),
                    mapping,
                );
                if clip.is_some() {
                    canvas.end_clip();
                }
            }
            PlusImageData::Metafile {
                data, mm_per_px, ..
            } => {
                // Source rectangles of metafile images are in reference-device
                // pixels; convert the crop to the nested picture's millimetres.
                let (sx, sy) = (src.x * mm_per_px.0, src.y * mm_per_px.1);
                let (sw, sh) = (
                    src.width.abs() * mm_per_px.0,
                    src.height.abs() * mm_per_px.1,
                );
                if sw <= f64::EPSILON || sh <= f64::EPSILON {
                    canvas.skip_emf_plus(kind);
                    return;
                }
                let (qx, qy) = (q[1].x - q[0].x, q[1].y - q[0].y);
                let (rx, ry) = (q[2].x - q[0].x, q[2].y - q[0].y);
                let (a, b) = (qx / sw, qy / sw);
                let (c, d) = (rx / sh, ry / sh);
                let (e, f) = (q[0].x - a * sx - c * sy, q[0].y - b * sx - d * sy);
                let mapping = Matrix::new(a, b, c, d, e, f);
                let (cx, cy) = (q[1].x + q[2].x - q[0].x, q[1].y + q[2].y - q[0].y);
                let mut builder = PathBuilder::new();
                builder.move_to(q[0]);
                builder.line_to(q[1]);
                builder.line_to(Point::new(cx, cy));
                builder.line_to(q[2]);
                builder.close();
                let clip = Arc::new(Clip {
                    path: Arc::new(builder.into_path()),
                    rule: FillRule::NonZero,
                });
                if !canvas.nested_metafile(data, mapping, clip) {
                    canvas.skip_emf_plus(kind);
                }
            }
        }
    }

    fn draw_image(&mut self, flags: u16, data: &[u8], canvas: &mut Canvas) {
        let image = match self.objects.get(&((flags & 0xFF) as u8)) {
            Some(Object::Image(Some(image))) => image,
            _ => {
                canvas.skip_emf_plus(0x401A);
                return;
            }
        };
        if data.len() < 32 {
            canvas.skip_emf_plus(0x401A);
            return;
        }
        let Some((src, _)) = rect_at(data, 8, false) else {
            canvas.skip_emf_plus(0x401A);
            return;
        };
        let compressed = flags & 0x4000 != 0;
        let Some((rect, _)) = rect_at(data, 24, compressed) else {
            canvas.skip_emf_plus(0x401A);
            return;
        };
        let transform = self.transform();
        let q = [
            transform.transform_point(Point::new(rect.x, rect.y)),
            transform.transform_point(Point::new(rect.right(), rect.y)),
            transform.transform_point(Point::new(rect.x, rect.bottom())),
        ];
        self.draw_image_quad(image, src, q, 0x401A, canvas);
    }

    fn record(
        &mut self,
        kind: u16,
        flags: u16,
        data: &[u8],
        canvas: &mut Canvas,
        state: &mut State,
    ) {
        let color = |value: u32| Some(argb(value));
        match kind {
            0x4001 | 0x4002 | 0x4003 | 0x4009 | 0x401D..=0x4024 => {}
            0x401A => self.draw_image(flags, data, canvas),
            0x401B => self.draw_image_points(flags, data, canvas),
            0x401C => self.draw_string(flags, data, canvas),
            0x4037 => canvas.skip_emf_plus(kind),
            0x4033 => self.set_clip_path(flags, canvas),
            0x4004 => {
                // GDI fallback records draw text and other content that does
                // not use the EMF+ clip state; close the clip groups so their
                // output is not dropped by a stale chart clip.
                state.gdi = true;
                canvas.reset_clip();
            }
            0x4025 => {
                // Save: the record payload names the stack slot; save points
                // are nested in the samples, so a stack reproduces it.
                self.saved.push(Saved {
                    world: self.world,
                    clips: self.clips.clone(),
                    clip_terms: self.clip_terms.clone(),
                    page_scale: self.page_scale,
                    page_unit: self.page_unit,
                });
            }
            0x4026 => {
                if let Some(saved) = self.saved.pop() {
                    self.world = saved.world;
                    self.clips = saved.clips;
                    self.clip_terms = saved.clip_terms;
                    self.page_scale = saved.page_scale;
                    self.page_unit = saved.page_unit;
                    self.reopen_emf_clips(canvas);
                }
            }
            0x4031 => {
                self.clips.clear();
                self.clip_terms = None;
                canvas.reset_clip();
            }
            0x4032 => {
                // SetClipRect: rectangle in the current world coordinates.
                if let Some((rect, _)) = rect_at(data, 0, false) {
                    let clip = self.clip_for_rect(rect);
                    self.apply_clip(Some(clip), (flags >> 8) & 0x0F, 0x4032, canvas);
                }
            }
            0x4034 => {
                // SetClipRegion: rectangle and boolean region trees are
                // supported; the infinite/unknown region still resets on
                // Replace and is a no-op for the other combine modes.
                let object = flags & 0xFF;
                let mode = (flags >> 8) & 0x0F;
                let region = match self.objects.get(&(object as u8)) {
                    Some(Object::Region(Some(region))) => Some(region.clone()),
                    _ => None,
                };
                match region {
                    Some(PlusRegion::Rect(rect)) => {
                        let clip = self.clip_for_rect(rect);
                        self.apply_clip(Some(clip), mode, 0x4034, canvas);
                    }
                    Some(region) => {
                        self.apply_region_clip(&region, mode, 0x4034, canvas);
                    }
                    None => {
                        if mode == 0 {
                            self.clips.clear();
                            self.clip_terms = None;
                            canvas.reset_clip();
                        }
                    }
                }
            }
            0x402A => {
                if data.len() >= 24 {
                    self.world = matrix_at(data);
                }
            }
            0x402B => self.world = Matrix::IDENTITY,
            0x402C => {
                if data.len() >= 24 {
                    self.world = self.world.then(matrix_at(data));
                }
            }
            0x402D => {
                if data.len() >= 8 {
                    let dx = f64::from(f32_at(data, 0));
                    let dy = f64::from(f32_at(data, 4));
                    if dx.is_finite() && dy.is_finite() {
                        self.apply_world(Matrix::translate(dx, dy), flags);
                    }
                }
            }
            0x402E => {
                if data.len() >= 8 {
                    let sx = f64::from(f32_at(data, 0));
                    let sy = f64::from(f32_at(data, 4));
                    if sx.is_finite() && sy.is_finite() {
                        self.apply_world(Matrix::scale(sx, sy), flags);
                    }
                }
            }
            0x402F => {
                if data.len() >= 4 {
                    let angle = f64::from(f32_at(data, 0));
                    if angle.is_finite() {
                        self.apply_world(Matrix::rotate(angle.to_radians()), flags);
                    }
                }
            }
            0x4030 => {
                if data.len() >= 4 {
                    self.page_unit = (flags & 0xFF) as u8;
                    let scale = f64::from(f32_at(data, 0));
                    self.page_scale = if scale.is_finite() && scale > 0.0 {
                        scale
                    } else {
                        1.0
                    };
                }
            }
            0x4035 => {
                if data.len() >= 8 {
                    let dx = f64::from(f32_at(data, 0));
                    let dy = f64::from(f32_at(data, 4));
                    let origin = self.transform().transform_point(Point::new(0.0, 0.0));
                    let moved = self.transform().transform_point(Point::new(dx, dy));
                    let (shift_x, shift_y) = (moved.x - origin.x, moved.y - origin.y);
                    let shifted = if let Some(terms) = &mut self.clip_terms {
                        terms.iter_mut().all(|term| {
                            term.iter_mut().all(|clip| {
                                shift_path(&clip.path, shift_x, shift_y).is_some_and(|path| {
                                    *clip = Arc::new(Clip {
                                        path: Arc::new(path),
                                        rule: clip.rule,
                                    });
                                    true
                                })
                            })
                        })
                    } else {
                        self.clips.iter_mut().all(|clip| {
                            shift_path(&clip.path, shift_x, shift_y).is_some_and(|path| {
                                *clip = Arc::new(Clip {
                                    path: Arc::new(path),
                                    rule: clip.rule,
                                });
                                true
                            })
                        })
                    };
                    if dx.is_finite() && dy.is_finite() && shifted {
                        self.reopen_emf_clips(canvas);
                    } else {
                        canvas.skip_emf_plus(0x4035);
                    }
                } else {
                    canvas.skip_emf_plus(0x4035);
                }
            }
            0x4008 => self.object(flags, data),
            0x4036 => self.driver_string(flags, data, canvas),
            0x400A => {
                // FillRects
                let inline = flags & 0x8000 != 0;
                let brush = if inline {
                    data.first().map(|_| argb(u32_at(data, 0)))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                let count = u32_at(data, 4) as usize;
                let compressed = flags & 0x4000 != 0;
                let mut offset = 8;
                for _ in 0..count.min(4096) {
                    let Some((rect, next)) = rect_at(data, offset, compressed) else {
                        break;
                    };
                    offset = next;
                    self.fill_path_style(
                        rect_path(rect),
                        brush.clone(),
                        hatch.clone(),
                        texture,
                        FillRule::NonZero,
                        canvas,
                    );
                }
            }
            0x400B => {
                // DrawRects: the pen id is in the flags' low byte.
                let pen = self.pen(u32::from(flags & 0xFF));
                let count = u32_at(data, 0) as usize;
                let compressed = flags & 0x4000 != 0;
                let mut offset = 4;
                let transform = self.transform();
                for _ in 0..count.min(4096) {
                    let Some((rect, next)) = rect_at(data, offset, compressed) else {
                        break;
                    };
                    offset = next;
                    if let Some(stroke) = pen.clone() {
                        let path = rect_path(rect);
                        canvas.path(path, transform, None, Some(stroke), FillRule::NonZero);
                    }
                }
            }
            0x400C => {
                // FillPolygon
                let inline = flags & 0x8000 != 0;
                let brush = if inline {
                    Some(argb(u32_at(data, 0)))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                let count = u32_at(data, 4) as usize;
                let points = points_at_flags(data, 8, count.min(1_000_000), u32::from(flags))
                    .map(|(points, _)| points)
                    .unwrap_or_default();
                let path = polygon_path(&points, true);
                self.fill_path_style(path, brush, hatch, texture, FillRule::NonZero, canvas);
            }
            0x400D => {
                // DrawLines
                let pen_id = u32::from(flags & 0xFF);
                let pen = self.pen(pen_id);
                let count = u32_at(data, 0) as usize;
                let points = points_at_flags(data, 4, count.min(1_000_000), u32::from(flags))
                    .map(|(points, _)| points)
                    .unwrap_or_default();
                if let Some(stroke) = pen {
                    let path = polyline_path(&points);
                    canvas.path(
                        path.clone(),
                        self.transform(),
                        None,
                        Some(stroke),
                        FillRule::NonZero,
                    );
                    self.draw_pen_caps(&path, pen_id, canvas);
                }
            }
            0x400E => {
                // FillEllipse
                let inline = flags & 0x8000 != 0;
                let brush = if inline {
                    Some(argb(u32_at(data, 0)))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                let compressed = flags & 0x4000 != 0;
                if let Some((rect, _)) = rect_at(data, 4, compressed) {
                    let path = ellipse_path(rect);
                    self.fill_path_style(path, brush, hatch, texture, FillRule::NonZero, canvas);
                }
            }
            0x400F => {
                // DrawEllipse: pen id in flags low byte, then a rectangle.
                let pen = self.pen(u32::from(flags & 0xFF));
                let compressed = flags & 0x4000 != 0;
                if let Some((rect, _)) = rect_at(data, 0, compressed)
                    && let Some(stroke) = pen
                {
                    let path = ellipse_path(rect);
                    canvas.path(
                        path,
                        self.transform(),
                        None,
                        Some(stroke),
                        FillRule::NonZero,
                    );
                }
            }
            0x4010 => {
                // FillPie
                let inline = flags & 0x8000 != 0;
                let brush = if inline {
                    Some(argb(u32_at(data, 0)))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                let compressed = flags & 0x4000 != 0;
                if let Some((rect, _)) = rect_at(data, 12, compressed) {
                    let start = f64::from(f32_at(data, 4));
                    let sweep = f64::from(f32_at(data, 8));
                    let path = pie_arc_path(rect, start, sweep, true);
                    self.fill_path_style(path, brush, hatch, texture, FillRule::NonZero, canvas);
                }
            }
            0x4011 | 0x4012 => {
                // DrawPie / DrawArc
                let pen_id = u32::from(flags & 0xFF);
                let pen = self.pen(pen_id);
                let compressed = flags & 0x4000 != 0;
                if let Some((rect, _)) = rect_at(data, 8, compressed)
                    && let Some(stroke) = pen
                {
                    let start = f64::from(f32_at(data, 0));
                    let sweep = f64::from(f32_at(data, 4));
                    let path = pie_arc_path(rect, start, sweep, kind == 0x4011);
                    canvas.path(
                        path.clone(),
                        self.transform(),
                        None,
                        Some(stroke),
                        FillRule::NonZero,
                    );
                    if kind == 0x4012 {
                        self.draw_pen_caps(&path, pen_id, canvas);
                    }
                }
            }
            0x4016 => {
                // FillClosedCurve
                let inline = flags & 0x8000 != 0;
                let brush = if inline {
                    Some(argb(u32_at(data, 0)))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                let tension = f64::from(f32_at(data, 4));
                let count = u32_at(data, 8) as usize;
                if count >= 3 {
                    let points = points_at_flags(data, 12, count, u32::from(flags))
                        .map(|(points, _)| points)
                        .unwrap_or_default();
                    let path = closed_curve_path(&points, tension);
                    let rule = if flags & 0x2000 != 0 {
                        FillRule::NonZero
                    } else {
                        FillRule::EvenOdd
                    };
                    self.fill_path_style(path, brush, hatch, texture, rule, canvas);
                }
            }
            0x4017 => {
                // DrawClosedCurve
                let pen = self.pen(u32::from(flags & 0xFF));
                if let Some(stroke) = pen {
                    let tension = f64::from(f32_at(data, 0));
                    let count = u32_at(data, 4) as usize;
                    if count >= 3 {
                        let points = points_at_flags(data, 8, count, u32::from(flags))
                            .map(|(points, _)| points)
                            .unwrap_or_default();
                        let path = closed_curve_path(&points, tension);
                        canvas.path(
                            path,
                            self.transform(),
                            None,
                            Some(stroke),
                            FillRule::NonZero,
                        );
                    }
                }
            }
            0x4018 => {
                // DrawCurve
                let pen_id = u32::from(flags & 0xFF);
                let pen = self.pen(pen_id);
                if let Some(stroke) = pen {
                    let tension = f64::from(f32_at(data, 0));
                    let offset = u32_at(data, 4) as usize;
                    let segments = u32_at(data, 8) as usize;
                    let count = u32_at(data, 12) as usize;
                    let points = points_at_flags(data, 16, count, u32::from(flags))
                        .map(|(points, _)| points)
                        .unwrap_or_default();
                    let path = open_curve_path(&points, offset, segments, tension);
                    if !path.is_empty() {
                        canvas.path(
                            path.clone(),
                            self.transform(),
                            None,
                            Some(stroke),
                            FillRule::NonZero,
                        );
                        self.draw_pen_caps(&path, pen_id, canvas);
                    }
                }
            }
            0x4019 => {
                // DrawBeziers
                let pen_id = u32::from(flags & 0xFF);
                let pen = self.pen(pen_id);
                if let Some(stroke) = pen {
                    let count = u32_at(data, 0) as usize;
                    if count >= 4 {
                        let points = points_at_flags(data, 4, count, u32::from(flags))
                            .map(|(points, _)| points)
                            .unwrap_or_default();
                        let path = bezier_path(&points);
                        if !path.is_empty() {
                            canvas.path(
                                path.clone(),
                                self.transform(),
                                None,
                                Some(stroke),
                                FillRule::NonZero,
                            );
                            self.draw_pen_caps(&path, pen_id, canvas);
                        }
                    }
                }
            }
            0x4013 => {
                // FillRegion: the region object id is in flags; BrushId or
                // inline ARGB colour is in the data.
                let region_id = (flags & 0xFF) as u8;
                let inline = flags & 0x8000 != 0;
                let brush = if inline {
                    Some(argb(u32_at(data, 0)))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                if let Some(Object::Region(Some(region))) = self.objects.get(&region_id) {
                    let raw_terms = region_terms(region, false);
                    if raw_terms.len() == 1 && raw_terms[0].len() == 1 && raw_terms[0][0].1 {
                        self.fill_path_style(
                            raw_terms[0][0].0.clone(),
                            brush,
                            hatch,
                            texture,
                            FillRule::NonZero,
                            canvas,
                        );
                    } else {
                        let Some(terms) = self.region_clip_terms(region) else {
                            canvas.skip_emf_plus(0x4013);
                            return;
                        };
                        let terms = if terms.len() > 1 {
                            self.disjoint_clip_terms(&terms).unwrap_or(terms)
                        } else {
                            terms
                        };
                        let (width, height) =
                            (self.page_extent.0.max(1.0), self.page_extent.1.max(1.0));
                        let page = rect_path(Rect::new(0.0, 0.0, width, height));
                        for term in &terms {
                            for clip in term {
                                canvas.begin_clip(Arc::clone(clip));
                            }
                            self.fill_path_style(
                                page.clone(),
                                brush.clone(),
                                hatch.clone(),
                                texture,
                                FillRule::NonZero,
                                canvas,
                            );
                            for _ in term {
                                canvas.end_clip();
                            }
                        }
                    }
                } else {
                    canvas.skip_emf_plus(0x4013);
                }
            }
            0x4014 => {
                // FillPath: path id in flags low byte; brush id or ARGB color
                // in the data.
                let path_id = flags & 0xFF;
                let inline = flags & 0x8000 != 0;
                let fill = if inline {
                    color(u32_at(data, 0))
                } else {
                    self.brush(u32_at(data, 0))
                };
                let hatch = if inline {
                    None
                } else {
                    self.hatch(u32_at(data, 0))
                };
                let texture = if inline {
                    None
                } else {
                    self.texture(u32_at(data, 0))
                };
                if let Some(path) = self.path(u32::from(path_id)) {
                    let path = path.clone();
                    self.fill_path_style(path, fill, hatch, texture, FillRule::NonZero, canvas);
                }
            }
            0x4015 => {
                // DrawPath: path id in flags low byte, pen id in the data.
                let path_id = flags & 0xFF;
                let pen_id = u32_at(data, 0);
                let pen = self.pen(pen_id);
                if let Some(stroke) = pen
                    && let Some(path) = self.path(u32::from(path_id))
                {
                    canvas.path(
                        path.clone(),
                        self.transform(),
                        None,
                        Some(stroke),
                        FillRule::NonZero,
                    );
                    self.draw_pen_caps(path, pen_id, canvas);
                }
            }
            _ => canvas.skip_emf_plus(kind),
        }
    }

    fn driver_string(&mut self, flags: u16, data: &[u8], canvas: &mut Canvas) {
        if data.len() < 16 {
            return;
        }
        let brush_id = u32_at(data, 0);
        let options = u32_at(data, 4);
        let matrix_present = u32_at(data, 8);
        let count = u32_at(data, 12) as usize;
        let glyph_mode = options & 1 == 0;
        if glyph_mode
            && (!matches!(self.objects.get(&(flags as u8)), Some(Object::Font(_)))
                || data.len() < 16 + count.saturating_mul(2))
        {
            canvas.skip_glyph_index_text();
            canvas.skip_emf_plus(0x4036);
            return;
        }
        let Some(position_bytes) = count.checked_mul(2) else {
            return;
        };
        let Some(positions_at) = 16usize.checked_add(position_bytes) else {
            return;
        };
        let Some(position_len) = count.checked_mul(8) else {
            return;
        };
        let Some(matrix_offset) = positions_at.checked_add(position_len) else {
            return;
        };
        if matrix_offset > data.len() {
            return;
        }
        let font = match self.objects.get(&(flags as u8)) {
            Some(Object::Font(font)) => font,
            _ => {
                if glyph_mode {
                    canvas.skip_glyph_index_text();
                    canvas.skip_emf_plus(0x4036);
                }
                return;
            }
        };
        let color = if flags & 0x8000 != 0 {
            Some(argb(brush_id))
        } else {
            self.brush(brush_id)
        };
        let Some(color) = color else {
            return;
        };
        let glyph_texts = if glyph_mode {
            let mut values = Vec::with_capacity(count.min(100_000));
            for index in 0..count.min(100_000) {
                let Some(bytes) = data.get(16 + index * 2..18 + index * 2) else {
                    break;
                };
                let glyph = u16::from_le_bytes([bytes[0], bytes[1]]);
                match canvas.resolve_glyph(
                    &font.face,
                    font.style & 1 != 0,
                    font.style & 2 != 0,
                    glyph,
                ) {
                    Some(value) => values.push(value),
                    None => {
                        canvas.skip_glyph_index_text();
                        canvas.skip_emf_plus(0x4036);
                        return;
                    }
                }
            }
            values
        } else {
            Vec::new()
        };
        let matrix = if matrix_present == 1 && matrix_offset + 24 <= data.len() {
            Some(matrix_at(&data[matrix_offset..matrix_offset + 24]))
        } else {
            None
        };
        let matrix_scale = matrix
            .map(|matrix| (matrix.a * matrix.d - matrix.b * matrix.c).abs().sqrt())
            .filter(|scale| scale.is_finite() && *scale > 0.0)
            .unwrap_or(1.0);
        let em = font.em * matrix_scale;
        if !(em.is_finite() && em > 0.0) {
            return;
        }
        let mapping = self.transform();
        for index in 0..count.min(100_000) {
            let Some(code) = data
                .get(16 + index * 2..18 + index * 2)
                .map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]]))
            else {
                break;
            };
            let text = if glyph_mode {
                let Some(value) = glyph_texts.get(index) else {
                    break;
                };
                if value.is_empty()
                    || value
                        .chars()
                        .all(|character| character.is_whitespace() || character.is_control())
                {
                    continue;
                }
                value.clone()
            } else {
                let Some(character) = char::from_u32(u32::from(code)) else {
                    continue;
                };
                if character.is_whitespace() || character.is_control() {
                    continue;
                }
                character.to_string()
            };
            let at = positions_at + index * 8;
            if at + 8 > data.len() {
                break;
            }
            let mut reference =
                Point::new(f64::from(f32_at(data, at)), f64::from(f32_at(data, at + 4)));
            if let Some(matrix) = matrix {
                reference = matrix.transform_point(reference);
            }
            let line = TextLine {
                text,
                face: font.face.clone(),
                em,
                color: color.clone(),
                bold: font.style & 1 != 0,
                italic: font.style & 2 != 0,
                underline: font.style & 4 != 0,
                strike: font.style & 8 != 0,
                align_x: TextAlignX::Left,
                align_y: TextAlignY::Baseline,
                rotation: 0.0,
                letter_spacing: 0.0,
                tab_stops: Vec::new(),
                reference,
            };
            canvas.text(&line, mapping);
        }
    }

    fn draw_string(&mut self, flags: u16, data: &[u8], canvas: &mut Canvas) {
        if data.len() < 28 {
            canvas.skip_emf_plus(0x401C);
            return;
        }
        let Some(Object::Font(font)) = self.objects.get(&((flags & 0xFF) as u8)) else {
            canvas.skip_emf_plus(0x401C);
            return;
        };
        let font = font.clone();
        let brush_id = u32_at(data, 0);
        let format_id = u32_at(data, 4);
        let length = u32_at(data, 8) as usize;
        let Some(text_end) = length
            .checked_mul(2)
            .and_then(|bytes| 28usize.checked_add(bytes))
        else {
            canvas.skip_emf_plus(0x401C);
            return;
        };
        if text_end > data.len() {
            canvas.skip_emf_plus(0x401C);
            return;
        }
        let Some((mut rect, _)) = rect_at(data, 12, false) else {
            canvas.skip_emf_plus(0x401C);
            return;
        };
        let units: Vec<u16> = data[28..text_end]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .collect();
        let text = String::from_utf16_lossy(&units)
            .trim_end_matches('\0')
            .to_owned();
        if text.is_empty() {
            return;
        }
        let color = if flags & 0x8000 != 0 {
            Some(argb(brush_id))
        } else {
            self.brush(brush_id)
        };
        let Some(color) = color else {
            canvas.skip_emf_plus(0x401C);
            return;
        };
        let format = if format_id == u32::MAX {
            PlusFormat::default()
        } else {
            match self.objects.get(&(format_id as u8)) {
                Some(Object::StringFormat(format)) => format.clone(),
                _ => PlusFormat::default(),
            }
        };
        let em = font.em;
        if !(em.is_finite() && em > 0.0) {
            canvas.skip_emf_plus(0x401C);
            return;
        }
        let align_x = match format.alignment {
            1 => TextAlignX::Center,
            2 => TextAlignX::Right,
            _ => TextAlignX::Left,
        };
        let align_y = match format.line_alignment {
            1 => TextAlignY::Baseline,
            2 => TextAlignY::Bottom,
            _ => TextAlignY::Top,
        };
        let vertical = format.flags & 0x2 != 0;
        let rtl = format.flags & 0x1 != 0;
        let align_x = if rtl {
            match align_x {
                TextAlignX::Left => TextAlignX::Right,
                TextAlignX::Right => TextAlignX::Left,
                TextAlignX::Center => TextAlignX::Center,
            }
        } else {
            align_x
        };
        let original_rect = rect;
        let leading = if format.leading_margin.is_finite() {
            format.leading_margin.max(0.0)
        } else {
            0.0
        };
        let trailing = if format.trailing_margin.is_finite() {
            format.trailing_margin.max(0.0)
        } else {
            0.0
        };
        rect.x += leading;
        rect.width = (rect.width - leading - trailing).max(0.0);
        let wrap = format.flags & 0x1000 == 0 && rect.width > 0.0 && rect.height > 0.0;
        let fit_width = if vertical { rect.height } else { rect.width };
        let text: String = if rtl {
            text.chars().rev().collect()
        } else {
            text
        };
        let text = if wrap {
            text
        } else {
            trim_draw_string_text(&text, fit_width, em, format.tracking, format.trimming)
        };
        if text.is_empty() {
            return;
        }
        let clip = format.flags & 0x4004 == 0;
        let (layout_rect, rotation) = if vertical {
            (
                Rect::new(
                    rect.x + rect.width,
                    rect.y,
                    rect.height.max(0.0),
                    rect.width.max(0.0),
                ),
                std::f64::consts::FRAC_PI_2,
            )
        } else {
            (rect, 0.0)
        };
        let line = TextLine {
            text,
            face: font.face,
            em,
            color,
            bold: font.style & 1 != 0,
            italic: font.style & 2 != 0,
            underline: font.style & 4 != 0,
            strike: font.style & 8 != 0,
            align_x,
            align_y,
            rotation,
            letter_spacing: em * 0.5 * (format.tracking - 1.0),
            tab_stops: format.tab_stops,
            reference: Point::new(layout_rect.x, layout_rect.y),
        };
        let transform = self.transform();
        if clip {
            canvas.begin_clip(self.clip_for_rect(original_rect));
            canvas.text_box(&line, layout_rect, wrap, transform);
            canvas.end_clip();
        } else {
            canvas.text_box(&line, layout_rect, wrap, transform);
        }
    }

    fn object(&mut self, flags: u16, data: &[u8]) {
        let id = (flags & 0xFF) as u8;
        let kind = ((flags >> 8) & 0x7F) as u8;
        if flags & 0x8000 != 0 {
            // Continued object chunks each carry the total object size before
            // their piece of the object data.
            if data.len() < 4 {
                return;
            }
            let total = u32_at(data, 0) as usize;
            let pending = self.pending.entry(id).or_insert_with(|| PendingObject {
                kind,
                total,
                data: Vec::with_capacity(total),
            });
            pending.total = total;
            pending.data.extend_from_slice(&data[4..]);
            if pending.data.len() < pending.total {
                return;
            }
            if let Some(done) = self.pending.remove(&id) {
                self.store_object(done.kind, id, &done.data);
            }
            return;
        }
        self.store_object(kind, id, data);
    }

    fn store_object(&mut self, kind: u8, id: u8, data: &[u8]) {
        let object = match kind {
            1 => {
                // Brush
                let brush_type = u32_at(data, 4);
                match brush_type {
                    0 => Object::Brush(Some(BrushStyle::Solid(argb(u32_at(data, 8))))),
                    1 => Object::Brush(Some(BrushStyle::Hatch {
                        style: u32_at(data, 8),
                        foreground: argb(u32_at(data, 12)),
                        background: argb(u32_at(data, 16)),
                    })),
                    2 => match parse_texture_brush(data) {
                        Some(texture) => Object::Brush(Some(BrushStyle::Texture(texture))),
                        None => Object::Brush(None),
                    },
                    _ => Object::Brush(None),
                }
            }
            2 => {
                // Pen: PenData followed by an embedded brush object.
                Object::Pen(parse_plus_pen(data))
            }
            3 => match parse_path(data) {
                Some(path) => Object::Path(path),
                None => Object::Region(None),
            },
            4 => Object::Region(parse_region(data)),
            5 => Object::Image(parse_plus_image(data)),
            7 => Object::StringFormat(parse_string_format(data)),
            6 => {
                let count = u32_at(data, 20) as usize;
                let bytes = count
                    .checked_mul(2)
                    .and_then(|length| data.get(24..24 + length))
                    .unwrap_or(&[]);
                let units: Vec<u16> = bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_le_bytes(*pair))
                    .collect();
                Object::Font(PlusFont {
                    face: String::from_utf16_lossy(&units),
                    em: f64::from(f32_at(data, 4)),
                    style: i32::from_le_bytes([
                        data.get(12).copied().unwrap_or(0),
                        data.get(13).copied().unwrap_or(0),
                        data.get(14).copied().unwrap_or(0),
                        data.get(15).copied().unwrap_or(0),
                    ]),
                })
            }
            _ => Object::Region(None),
        };
        self.objects.insert(id, object);
    }
}

fn parse_region(data: &[u8]) -> Option<PlusRegion> {
    if data.len() < 12 {
        return None;
    }
    parse_region_node(data, 8, 0).map(|(node, _)| node)
}

fn parse_region_node(
    data: &[u8],
    mut position: usize,
    depth: usize,
) -> Option<(PlusRegion, usize)> {
    if depth >= 64 || position + 4 > data.len() {
        return None;
    }
    let kind = u32_at(data, position);
    position += 4;
    match kind {
        1..=5 => {
            let (left, next) = parse_region_node(data, position, depth + 1)?;
            let (right, end) = parse_region_node(data, next, depth + 1)?;
            let node = match kind {
                1 => PlusRegion::And(Box::new(left), Box::new(right)),
                2 => PlusRegion::Or(Box::new(left), Box::new(right)),
                3 => PlusRegion::Xor(Box::new(left), Box::new(right)),
                4 => PlusRegion::Exclude(Box::new(left), Box::new(right)),
                _ => PlusRegion::Complement(Box::new(left), Box::new(right)),
            };
            Some((node, end))
        }
        0x1000_0000 => {
            if position + 16 > data.len() {
                return None;
            }
            Some((
                PlusRegion::Rect(Rect::new(
                    f64::from(f32_at(data, position)),
                    f64::from(f32_at(data, position + 4)),
                    f64::from(f32_at(data, position + 8)),
                    f64::from(f32_at(data, position + 12)),
                )),
                position + 16,
            ))
        }
        0x1000_0001 => {
            if position + 4 > data.len() {
                return None;
            }
            let length = u32_at(data, position) as usize;
            position += 4;
            let end = position.checked_add(length)?;
            if end > data.len() {
                return None;
            }
            let path = parse_path(&data[position..end])?;
            Some((PlusRegion::Path(path), end))
        }
        0x1000_0002 => Some((PlusRegion::Empty, position)),
        0x1000_0003 => Some((PlusRegion::Infinite, position)),
        _ => None,
    }
}

type RegionTerm = Vec<(Path, bool)>;

fn region_or(mut left: Vec<RegionTerm>, right: Vec<RegionTerm>) -> Vec<RegionTerm> {
    left.extend(right);
    left.truncate(512);
    left
}

fn region_and(left: Vec<RegionTerm>, right: Vec<RegionTerm>) -> Vec<RegionTerm> {
    let mut result = Vec::new();
    for first in &left {
        for second in &right {
            let mut term = first.clone();
            term.extend(second.iter().cloned());
            result.push(term);
            if result.len() >= 512 {
                return result;
            }
        }
    }
    result
}

fn region_terms(region: &PlusRegion, negate: bool) -> Vec<RegionTerm> {
    match region {
        PlusRegion::Empty => {
            if negate {
                vec![Vec::new()]
            } else {
                Vec::new()
            }
        }
        PlusRegion::Infinite => {
            if negate {
                Vec::new()
            } else {
                vec![Vec::new()]
            }
        }
        PlusRegion::Rect(rect) => {
            if negate {
                vec![vec![(rect_path(*rect), false)]]
            } else {
                vec![vec![(rect_path(*rect), true)]]
            }
        }
        PlusRegion::Path(path) => {
            if negate {
                vec![vec![(path.clone(), false)]]
            } else {
                vec![vec![(path.clone(), true)]]
            }
        }
        PlusRegion::And(left, right) => {
            if negate {
                region_or(region_terms(left, true), region_terms(right, true))
            } else {
                region_and(region_terms(left, false), region_terms(right, false))
            }
        }
        PlusRegion::Or(left, right) => {
            if negate {
                region_and(region_terms(left, true), region_terms(right, true))
            } else {
                region_or(region_terms(left, false), region_terms(right, false))
            }
        }
        PlusRegion::Xor(left, right) => {
            if negate {
                region_or(
                    region_and(region_terms(left, false), region_terms(right, false)),
                    region_and(region_terms(left, true), region_terms(right, true)),
                )
            } else {
                region_or(
                    region_and(region_terms(left, false), region_terms(right, true)),
                    region_and(region_terms(left, true), region_terms(right, false)),
                )
            }
        }
        PlusRegion::Exclude(left, right) => {
            if negate {
                region_or(region_terms(left, true), region_terms(right, false))
            } else {
                region_and(region_terms(left, false), region_terms(right, true))
            }
        }
        PlusRegion::Complement(left, right) => {
            if negate {
                region_or(region_terms(right, true), region_terms(left, false))
            } else {
                region_and(region_terms(right, false), region_terms(left, true))
            }
        }
    }
}

fn shift_path(path: &Path, dx: f64, dy: f64) -> Option<Path> {
    let shift = |point: Point| Point::new(point.x + dx, point.y + dy);
    let mut builder = PathBuilder::new();
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(point) => {
                builder.move_to(shift(point));
            }
            PathSegment::LineTo(point) => {
                builder.line_to(shift(point));
            }
            PathSegment::QuadTo(control, end) => {
                builder.quad_to(shift(control), shift(end));
            }
            PathSegment::CubicTo(control_a, control_b, end) => {
                builder.cubic_to(shift(control_a), shift(control_b), shift(end));
            }
            PathSegment::Close => {
                builder.close();
            }
            _ => return None,
        }
    }
    Some(builder.into_path())
}

fn trim_draw_string_text(text: &str, width: f64, em: f64, tracking: f64, trimming: u32) -> String {
    if trimming == 0 || !(width.is_finite() && width > 0.0) || !(em.is_finite() && em > 0.0) {
        return text.to_owned();
    }
    let advance = (em * 0.55 * tracking.max(0.1)).max(0.01);
    let max_chars = (width / advance).floor().max(0.0) as usize;
    let characters: Vec<char> = text.chars().collect();
    if characters.len() <= max_chars {
        return text.to_owned();
    }
    let ellipsis = 3usize;
    let (keep, suffix) = match trimming {
        3 | 4 => (max_chars.saturating_sub(ellipsis), true),
        5 => (max_chars.saturating_sub(ellipsis), false),
        1 | 2 => (max_chars, false),
        _ => return text.to_owned(),
    };
    let mut result: String = match trimming {
        2 | 4 => {
            let prefix: String = characters[..keep].iter().collect();
            let trimmed = prefix.trim_end();
            if trimmed.is_empty() {
                prefix
            } else if let Some(index) = trimmed.rfind(' ') {
                if index == 0 {
                    trimmed.to_owned()
                } else {
                    trimmed[..index].trim_end().to_owned()
                }
            } else {
                trimmed.to_owned()
            }
        }
        5 => {
            let split = keep / 3;
            let suffix_len = keep.saturating_sub(split);
            let mut value: String = characters[..split].iter().collect();
            value.push_str("...");
            value.extend(characters[characters.len().saturating_sub(suffix_len)..].iter());
            value
        }
        _ => characters[..keep].iter().collect(),
    };
    if suffix {
        result.push_str("...");
    }
    if result.chars().count() > max_chars {
        result = result.chars().take(max_chars).collect();
    }
    result
}

fn parse_string_format(data: &[u8]) -> PlusFormat {
    let mut format = PlusFormat {
        flags: u32_at(data, 4),
        alignment: u32_at(data, 12),
        line_alignment: u32_at(data, 16),
        ..PlusFormat::default()
    };
    if data.len() < 60 {
        return format;
    }
    format.leading_margin = f64::from(f32_at(data, 36)).max(0.0);
    format.trailing_margin = f64::from(f32_at(data, 40)).max(0.0);
    let tracking = f64::from(f32_at(data, 44));
    if tracking.is_finite() && tracking > 0.0 {
        format.tracking = tracking;
    }
    format.trimming = u32_at(data, 48);
    let tab_count = i32_at(data, 52).max(0) as usize;
    let mut offset = 60usize;
    for _ in 0..tab_count.min(4096) {
        if offset + 4 > data.len() {
            break;
        }
        let stop = f64::from(f32_at(data, offset));
        if stop.is_finite() && stop >= 0.0 {
            format.tab_stops.push(stop);
        }
        offset += 4;
    }
    format
}

fn parse_texture_brush(data: &[u8]) -> Option<PlusTexture> {
    if data.len() < 16 || u32_at(data, 4) != 2 {
        return None;
    }
    let flags = u32_at(data, 8);
    let wrap = u32_at(data, 12);
    if wrap > 4 {
        return None;
    }
    let mut offset = 16usize;
    let transform = if flags & 0x2 != 0 {
        if data.len() < offset + 24 {
            return None;
        }
        let matrix = Matrix::new(
            f64::from(f32_at(data, offset)),
            f64::from(f32_at(data, offset + 4)),
            f64::from(f32_at(data, offset + 8)),
            f64::from(f32_at(data, offset + 12)),
            f64::from(f32_at(data, offset + 16)),
            f64::from(f32_at(data, offset + 20)),
        );
        offset += 24;
        matrix
    } else {
        Matrix::IDENTITY
    };
    let image = parse_plus_image(data.get(offset..)?)?;
    Some(PlusTexture {
        image,
        wrap,
        transform,
        do_not_transform: flags & 0x100 != 0,
    })
}

fn parse_plus_image(data: &[u8]) -> Option<PlusImage> {
    if data.len() < 12 {
        return None;
    }
    match u32_at(data, 4) {
        // EmfPlusBitmap: compressed PNG, JPEG, GIF or BMP bytes after its header.
        1 => {
            if data.len() < 28 {
                return None;
            }
            let bitmap = &data[8..];
            if u32_at(bitmap, 16) != 1 {
                return None;
            }
            let encoded = &bitmap[20..];
            let (format, width, height) = encoded_image_info(encoded)?;
            Some(PlusImage {
                data: PlusImageData::Bitmap {
                    format,
                    encoded: Arc::from(encoded),
                    width,
                    height,
                },
            })
        }
        // EmfPlusMetafile: type, byte size, then an embedded metafile.
        2 => {
            let metafile = &data[8..];
            let size = u32_at(metafile, 4) as usize;
            let bytes = metafile.get(8..8usize.checked_add(size)?)?;
            if !crate::emf::looks(bytes) {
                return None;
            }
            Some(PlusImage {
                data: PlusImageData::Metafile {
                    data: Arc::from(bytes),
                    mm_per_px: embedded_mm_per_px(bytes)?,
                    frame: embedded_metafile_frame(bytes)?,
                },
            })
        }
        _ => None,
    }
}

/// Millimetres per reference-device pixel of an embedded EMF.
/// Millimetres per reference-device pixel of an embedded EMF.
fn embedded_metafile_frame(data: &[u8]) -> Option<(f64, f64)> {
    if data.len() < 88 || data[..4] != [1, 0, 0, 0] || &data[40..44] != b" EMF" {
        return None;
    }
    let width = f64::from(i32_at(data, 32) - i32_at(data, 24)) * 0.01;
    let height = f64::from(i32_at(data, 36) - i32_at(data, 28)) * 0.01;
    (width > 0.0 && height > 0.0).then_some((width, height))
}

fn embedded_mm_per_px(data: &[u8]) -> Option<(f64, f64)> {
    if data.len() < 88 || data[..4] != [1, 0, 0, 0] || &data[40..44] != b" EMF" {
        return None;
    }
    let frame = (
        f64::from(i32_at(data, 32) - i32_at(data, 24)) * 0.01,
        f64::from(i32_at(data, 36) - i32_at(data, 28)) * 0.01,
    );
    let bounds = (
        f64::from(i32_at(data, 8)),
        f64::from(i32_at(data, 12)),
        f64::from(i32_at(data, 16)),
        f64::from(i32_at(data, 20)),
    );
    let device = (f64::from(i32_at(data, 72)), f64::from(i32_at(data, 76)));
    let millimetres = (f64::from(i32_at(data, 80)), f64::from(i32_at(data, 84)));
    let x = if device.0 > 0.0 && millimetres.0 > 0.0 {
        millimetres.0 / device.0
    } else if bounds.2 > bounds.0 {
        frame.0 / (bounds.2 - bounds.0)
    } else {
        1.0
    };
    let y = if device.1 > 0.0 && millimetres.1 > 0.0 {
        millimetres.1 / device.1
    } else if bounds.3 > bounds.1 {
        frame.1 / (bounds.3 - bounds.1)
    } else {
        1.0
    };
    Some((x, y))
}

fn encoded_image_info(data: &[u8]) -> Option<(ImageFormat, u32, u32)> {
    if data.len() >= 24 && data[..8] == [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A] {
        let width = u32::from_be_bytes(data[16..20].try_into().ok()?);
        let height = u32::from_be_bytes(data[20..24].try_into().ok()?);
        return Some((ImageFormat::Png, width, height));
    }
    if data.len() >= 2 && data[..2] == [0xFF, 0xD8] {
        let mut at = 2;
        while at + 4 <= data.len() {
            if data[at] != 0xFF {
                at += 1;
                continue;
            }
            let marker = data[at + 1];
            if marker == 0xFF {
                at += 1;
                continue;
            }
            let length = usize::from(u16::from_be_bytes([data[at + 2], data[at + 3]]));
            if length < 2 {
                return None;
            }
            if matches!(
                marker,
                0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF
            ) && at + 9 <= data.len()
            {
                let height = u32::from(u16::from_be_bytes([data[at + 5], data[at + 6]]));
                let width = u32::from(u16::from_be_bytes([data[at + 7], data[at + 8]]));
                return Some((ImageFormat::Jpeg, width, height));
            }
            at = at.checked_add(2 + length)?;
        }
        return None;
    }
    if data.len() >= 10 && (&data[..4] == b"GIF8") {
        let width = u32::from(u16::from_le_bytes([data[6], data[7]]));
        let height = u32::from(u16::from_le_bytes([data[8], data[9]]));
        return Some((ImageFormat::Gif, width, height));
    }
    if data.len() >= 26 && &data[..2] == b"BM" {
        let width = i32::from_le_bytes(data[18..22].try_into().ok()?);
        let height = i32::from_le_bytes(data[22..26].try_into().ok()?).abs();
        if width > 0 {
            return Some((ImageFormat::Bmp, width as u32, height as u32));
        }
    }
    None
}

pub(crate) fn comment_payload(record: &[u8]) -> Option<&[u8]> {
    if record.len() < 16 {
        return None;
    }
    let data_size = u32_at(record, 8) as usize;
    if data_size < 8 || 12 + data_size > record.len() {
        return None;
    }
    if &record[12..16] != b"EMF+" {
        return None;
    }
    Some(&record[16..12 + data_size])
}

fn matrix_at(data: &[u8]) -> Matrix {
    Matrix::new(
        f64::from(f32_at(data, 0)),
        f64::from(f32_at(data, 4)),
        f64::from(f32_at(data, 8)),
        f64::from(f32_at(data, 12)),
        f64::from(f32_at(data, 16)),
        f64::from(f32_at(data, 20)),
    )
}

fn parse_plus_pen(data: &[u8]) -> PlusPen {
    let color = embedded_brush_color(data).unwrap_or(Rgba::BLACK);
    let width = f64::from(f32_at(data, 16));
    let flags = u32_at(data, 8);
    let mut position = 20;
    if flags & 0x1 != 0 {
        position += 24;
    }
    let start_cap = if flags & 0x2 != 0 {
        let value = u32_at(data, position);
        position += 4;
        value
    } else {
        0
    };
    let end_cap = if flags & 0x4 != 0 {
        let value = u32_at(data, position);
        position += 4;
        value
    } else {
        start_cap
    };
    let join = if flags & 0x8 != 0 {
        let value = u32_at(data, position);
        position += 4;
        value
    } else {
        0
    };
    let miter_limit = if flags & 0x10 != 0 {
        let value = f64::from(f32_at(data, position));
        position += 4;
        if value.is_finite() && value > 0.0 {
            value
        } else {
            10.0
        }
    } else {
        10.0
    };
    let line_style = if flags & 0x20 != 0 {
        let value = u32_at(data, position);
        position += 4;
        value
    } else {
        0
    };
    if flags & 0x40 != 0 {
        position += 4;
    }
    let dash_offset = if flags & 0x80 != 0 {
        let value = f64::from(f32_at(data, position));
        position += 4;
        if value.is_finite() { value } else { 0.0 }
    } else {
        0.0
    };
    let mut dash = Vec::new();
    if flags & 0x100 != 0 {
        let count = u32_at(data, position) as usize;
        position += 4;
        let available = data.len().saturating_sub(position) / 4;
        for index in 0..count.min(available).min(4096) {
            let value = f64::from(f32_at(data, position + index * 4));
            if value.is_finite() && value >= 0.0 {
                dash.push(value);
            }
        }
        position = position.saturating_add(count.saturating_mul(4));
    }
    if flags & 0x200 != 0 {
        position = position.saturating_add(4);
    }
    if flags & 0x400 != 0 {
        let count = u32_at(data, position) as usize;
        position = position.saturating_add(4 + count.saturating_mul(4));
    }
    let mut custom_start_cap = None;
    let mut custom_end_cap = None;
    if flags & 0x800 != 0 {
        let size = u32_at(data, position) as usize;
        let start = position.saturating_add(4);
        let end = start.saturating_add(size).min(data.len());
        position = end;
        custom_start_cap = if start <= end {
            parse_custom_cap(&data[start..end])
        } else {
            None
        };
    }
    if flags & 0x1000 != 0 {
        let size = u32_at(data, position) as usize;
        let start = position.saturating_add(4);
        let end = start.saturating_add(size).min(data.len());
        custom_end_cap = if start <= end {
            parse_custom_cap(&data[start..end])
        } else {
            None
        };
    }
    PlusPen {
        color,
        width,
        end_cap,
        custom_start_cap,
        custom_end_cap,
        join,
        miter_limit,
        line_style,
        dash_offset,
        dash,
    }
}

fn parse_custom_cap(data: &[u8]) -> Option<CustomCap> {
    if data.len() < 60 {
        return None;
    }
    if u32_at(data, 4) == 1 {
        let width = f64::from(f32_at(data, 8));
        let height = f64::from(f32_at(data, 12));
        let middle_inset = f64::from(f32_at(data, 16));
        let fill_state = u32_at(data, 20) != 0;
        let width_scale = f64::from(f32_at(data, 40));
        if !(width.is_finite()
            && height.is_finite()
            && width > 0.0
            && height > 0.0
            && width_scale.is_finite()
            && width_scale > 0.0)
        {
            return None;
        }
        let half = width * 0.5;
        let notch = (height - middle_inset.clamp(0.0, height)).max(0.0);
        let mut builder = PathBuilder::new();
        builder.move_to(Point::new(0.0, 0.0));
        builder.line_to(Point::new(-half, -height));
        if notch > 0.0 {
            builder.line_to(Point::new(0.0, -notch));
        }
        builder.line_to(Point::new(half, -height));
        builder.close();
        let path = builder.into_path();
        return Some(CustomCap {
            fill: fill_state.then_some(path.clone()),
            outline: (!fill_state).then_some(path),
            width_scale,
        });
    }
    if u32_at(data, 4) != 0 {
        return None;
    }
    let flags = u32_at(data, 8);
    let width_scale = f64::from(f32_at(data, 36));
    if !width_scale.is_finite() || width_scale <= 0.0 {
        return None;
    }
    let mut position = 56usize;
    let mut fill = None;
    let mut outline = None;
    if flags & 1 != 0 {
        let size = u32_at(data, position) as usize;
        position = position.saturating_add(4);
        let end = position.saturating_add(size).min(data.len());
        fill = parse_path(&data[position..end]);
        position = end;
    }
    if flags & 2 != 0 && position + 4 <= data.len() {
        let size = u32_at(data, position) as usize;
        position = position.saturating_add(4);
        let end = position.saturating_add(size).min(data.len());
        outline = parse_path(&data[position..end]);
    }
    if fill.is_none() && outline.is_none() {
        return None;
    }
    Some(CustomCap {
        fill,
        outline,
        width_scale,
    })
}

fn embedded_brush_color(data: &[u8]) -> Option<Rgba> {
    // The EmfPlusPen embeds an EmfPlusBrush after its optional data.
    let mut offset = data.len().saturating_sub(4);
    while offset > 0 {
        offset -= 1;
        if is_magic(data, offset) && offset + 12 <= data.len() {
            let brush_type = u32_at(data, offset + 4);
            return match brush_type {
                0 if offset + 12 <= data.len() => Some(argb(u32_at(data, offset + 8))),
                1 if offset + 16 <= data.len() => Some(argb(u32_at(data, offset + 12))),
                _ => None,
            };
        }
    }
    None
}

fn rect_at(data: &[u8], offset: usize, compressed: bool) -> Option<(ofdbox_folio_ir::Rect, usize)> {
    if compressed {
        if offset + 8 > data.len() {
            return None;
        }
        let x = f64::from(i16_at(data, offset));
        let y = f64::from(i16_at(data, offset + 2));
        let w = f64::from(i16_at(data, offset + 4));
        let h = f64::from(i16_at(data, offset + 6));
        Some((ofdbox_folio_ir::Rect::new(x, y, w, h), offset + 8))
    } else {
        if offset + 16 > data.len() {
            return None;
        }
        let x = f64::from(f32_at(data, offset));
        let y = f64::from(f32_at(data, offset + 4));
        let w = f64::from(f32_at(data, offset + 8));
        let h = f64::from(f32_at(data, offset + 12));
        Some((ofdbox_folio_ir::Rect::new(x, y, w, h), offset + 16))
    }
}

/// Decode one EmfPlusPointR coordinate (MS-EMFPLUS 2.2.2.21/2.2.2.22).
/// A clear top bit selects the one-byte 7-bit form, a set top bit selects the
/// two-byte 15-bit form; bit 6 is the sign bit in both forms.
fn decode_coordinate(data: &[u8], cursor: usize) -> Option<(i32, usize)> {
    let lead = *data.get(cursor)?;
    let narrow = lead & 0x80 == 0;
    let negative = lead & 0x40 != 0;
    let (raw, next) = if narrow {
        (i32::from(lead & 0x7F), cursor + 1)
    } else {
        let tail = *data.get(cursor + 1)?;
        (i32::from(lead & 0x7F) * 256 + i32::from(tail), cursor + 2)
    };
    let value = if negative {
        raw - if narrow { 0x80 } else { 0x8000 }
    } else {
        raw
    };
    Some((value, next))
}

fn points_at_flags(
    data: &[u8],
    offset: usize,
    count: usize,
    flags: u32,
) -> Option<(Vec<Point>, usize)> {
    if flags & 0x0800 != 0 {
        let mut points = Vec::with_capacity(count.min(4096));
        let mut cursor = offset;
        let (mut x, mut y) = (0_i64, 0_i64);
        for _ in 0..count {
            let (dx, next) = decode_coordinate(data, cursor)?;
            let (dy, end) = decode_coordinate(data, next)?;
            cursor = end;
            x += i64::from(dx);
            y += i64::from(dy);
            points.push(Point::new(x as f64, y as f64));
        }
        return Some((points, cursor));
    }
    let step = if flags & 0x4000 != 0 { 4 } else { 8 };
    let end = offset.checked_add(count.checked_mul(step)?)?;
    if end > data.len() {
        return None;
    }
    Some((points_at(data, offset, count, flags & 0x4000 != 0), end))
}

fn points_at(data: &[u8], offset: usize, count: usize, compressed: bool) -> Vec<Point> {
    let mut points = Vec::with_capacity(count.min(4096));
    let step = if compressed { 4 } else { 8 };
    for index in 0..count {
        let Some(at) = index
            .checked_mul(step)
            .and_then(|start| offset.checked_add(start))
        else {
            break;
        };
        if at.checked_add(step).is_none_or(|end| end > data.len()) {
            break;
        }
        let point = if compressed {
            Point::new(f64::from(i16_at(data, at)), f64::from(i16_at(data, at + 2)))
        } else {
            Point::new(f64::from(f32_at(data, at)), f64::from(f32_at(data, at + 4)))
        };
        points.push(point);
    }
    points
}

fn rect_path(rect: ofdbox_folio_ir::Rect) -> Path {
    let mut builder = PathBuilder::new();
    builder
        .move_to(Point::new(rect.x, rect.y))
        .line_to(Point::new(rect.right(), rect.y))
        .line_to(Point::new(rect.right(), rect.bottom()))
        .line_to(Point::new(rect.x, rect.bottom()))
        .close();
    builder.into_path()
}

fn polygon_path(points: &[Point], close: bool) -> Path {
    let mut builder = PathBuilder::new();
    if let Some(first) = points.first() {
        builder.move_to(*first);
        for point in &points[1..] {
            builder.line_to(*point);
        }
        if close {
            builder.close();
        }
    }
    builder.into_path()
}

fn polyline_path(points: &[Point]) -> Path {
    polygon_path(points, false)
}

fn ellipse_path(rect: ofdbox_folio_ir::Rect) -> Path {
    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;
    let k = 0.552_284_75;
    let mut builder = PathBuilder::new();
    builder.move_to(Point::new(cx + rx, cy));
    builder.cubic_to(
        Point::new(cx + rx, cy + ry * k),
        Point::new(cx + rx * k, cy + ry),
        Point::new(cx, cy + ry),
    );
    builder.cubic_to(
        Point::new(cx - rx * k, cy + ry),
        Point::new(cx - rx, cy + ry * k),
        Point::new(cx - rx, cy),
    );
    builder.cubic_to(
        Point::new(cx - rx, cy - ry * k),
        Point::new(cx - rx * k, cy - ry),
        Point::new(cx, cy - ry),
    );
    builder.cubic_to(
        Point::new(cx + rx * k, cy - ry),
        Point::new(cx + rx, cy - ry * k),
        Point::new(cx + rx, cy),
    );
    builder.close();
    builder.into_path()
}

fn pie_arc_path(rect: Rect, start_degrees: f64, sweep_degrees: f64, pie: bool) -> Path {
    let cx = rect.x + rect.width / 2.0;
    let cy = rect.y + rect.height / 2.0;
    let rx = rect.width / 2.0;
    let ry = rect.height / 2.0;
    let sweep = sweep_degrees.clamp(-360.0, 360.0);
    if !(cx.is_finite()
        && cy.is_finite()
        && rx.is_finite()
        && ry.is_finite()
        && start_degrees.is_finite()
        && sweep.is_finite())
    {
        return PathBuilder::new().into_path();
    }
    let start = start_degrees.to_radians();
    let sweep_radians = sweep.to_radians();
    let steps = ((sweep.abs() / 12.0).ceil() as usize).clamp(1, 64);
    let point_at = |angle: f64| Point::new(cx + rx * angle.cos(), cy + ry * angle.sin());
    let first = point_at(start);
    let mut builder = PathBuilder::new();
    if pie {
        builder.move_to(Point::new(cx, cy));
        builder.line_to(first);
    } else {
        builder.move_to(first);
    }
    for index in 1..=steps {
        let angle = start + sweep_radians * index as f64 / steps as f64;
        builder.line_to(point_at(angle));
    }
    if pie {
        builder.close();
    }
    builder.into_path()
}

fn closed_curve_path(points: &[Point], tension: f64) -> Path {
    let mut builder = PathBuilder::new();
    if points.len() < 3 {
        return builder.into_path();
    }
    builder.move_to(points[0]);
    let count = points.len();
    for index in 0..count {
        let current = points[index];
        let next = points[(index + 1) % count];
        if tension == 0.0 {
            builder.line_to(next);
            continue;
        }
        let previous = points[(index + count - 1) % count];
        let after = points[(index + 2) % count];
        let factor = tension / 6.0;
        builder.cubic_to(
            Point::new(
                current.x + (next.x - previous.x) * factor,
                current.y + (next.y - previous.y) * factor,
            ),
            Point::new(
                next.x - (after.x - current.x) * factor,
                next.y - (after.y - current.y) * factor,
            ),
            next,
        );
    }
    builder.close();
    builder.into_path()
}

fn open_curve_path(points: &[Point], offset: usize, segments: usize, tension: f64) -> Path {
    let mut builder = PathBuilder::new();
    if offset >= points.len() {
        return builder.into_path();
    }
    let available = points.len() - offset - 1;
    let segments = segments.min(available);
    builder.move_to(points[offset]);
    for index in 0..segments {
        let current = points[offset + index];
        let next = points[offset + index + 1];
        if tension == 0.0 {
            builder.line_to(next);
            continue;
        }
        let previous = if index == 0 {
            current
        } else {
            points[offset + index - 1]
        };
        let after = points.get(offset + index + 2).copied().unwrap_or(next);
        let factor = tension / 6.0;
        builder.cubic_to(
            Point::new(
                current.x + (next.x - previous.x) * factor,
                current.y + (next.y - previous.y) * factor,
            ),
            Point::new(
                next.x - (after.x - current.x) * factor,
                next.y - (after.y - current.y) * factor,
            ),
            next,
        );
    }
    builder.into_path()
}

fn bezier_path(points: &[Point]) -> Path {
    let mut builder = PathBuilder::new();
    if points.len() < 4 {
        return builder.into_path();
    }
    builder.move_to(points[0]);
    let mut index = 1;
    while index + 2 < points.len() {
        builder.cubic_to(points[index], points[index + 1], points[index + 2]);
        index += 3;
    }
    builder.into_path()
}

fn parse_path(data: &[u8]) -> Option<Path> {
    if data.len() < 12 {
        return None;
    }
    let count = u32_at(data, 4) as usize;
    let flags = u32_at(data, 8);
    let (points, points_end) = points_at_flags(data, 12, count, flags)?;
    if points_end.checked_add(count)? > data.len() {
        return None;
    }
    let types = &data[points_end..points_end + count];
    let mut builder = PathBuilder::new();
    let mut index = 0;
    while index < count {
        let kind = types[index] & 0x07;
        match kind {
            0 => {
                builder.move_to(points[index]);
                index += 1;
            }
            1 => {
                if index > 0 {
                    builder.line_to(points[index]);
                } else {
                    builder.move_to(points[index]);
                }
                index += 1;
            }
            3 => {
                if index + 2 < count {
                    if index == 0 {
                        builder.move_to(points[index]);
                    }
                    builder.cubic_to(points[index], points[index + 1], points[index + 2]);
                    index += 3;
                } else {
                    break;
                }
            }
            _ => {
                index += 1;
            }
        }
        if types[index.saturating_sub(1)] & 0x80 != 0 {
            builder.close();
        }
    }
    Some(builder.into_path())
}
