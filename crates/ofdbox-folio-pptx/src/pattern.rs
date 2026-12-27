//! DrawingML preset pattern fills approximated by tiled vector geometry.
//!
//! DrawingML patterns name an 8×8 or similar motif rather than carrying a bitmap.
//! The reader keeps the preset name and its two colours; this module expands the
//! motif into small local-space shapes so the renderer draws the pattern instead
//! of a blended solid. Most motifs are exact in structure; dense percentage and
//! confetti presets are represented by their nominal density.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Clip, ComposedGroup, ComposedItem, ComposedShape, FillRule, Geometry, LineCap, LineJoin,
    Matrix, Paint, Path, Point, Rect, Rgba, Size, StrokePaint, StrokeStyle,
};

/// Maximum number of generated shapes for one pattern fill.
const MAX_MARKS: usize = 20_000;

/// Named DrawingML pattern presets expanded by this module.
const PRESETS: &[&str] = &[
    "horz",
    "vert",
    "ltHorz",
    "ltVert",
    "dkHorz",
    "dkVert",
    "narHorz",
    "narVert",
    "dashHorz",
    "dashVert",
    "cross",
    "dnDiag",
    "upDiag",
    "ltDnDiag",
    "ltUpDiag",
    "dkDnDiag",
    "dkUpDiag",
    "wdDnDiag",
    "wdUpDiag",
    "dashDnDiag",
    "dashUpDiag",
    "diagCross",
    "smCheck",
    "lgCheck",
    "smGrid",
    "lgGrid",
    "dotGrid",
    "smConfetti",
    "lgConfetti",
    "horizBrick",
    "diagBrick",
    "solidDmnd",
    "openDmnd",
    "dotDmnd",
    "plaid",
    "sphere",
    "weave",
    "divot",
    "shingle",
    "wave",
    "trellis",
    "zigZag",
];

/// A preset pattern fill before it is expanded into geometry.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct PatternSpec {
    /// DrawingML `a:pattFill/@prst` name.
    pub preset: String,
    /// Foreground (pattern mark) colour.
    pub foreground: Rgba,
    /// Background colour beneath the pattern marks.
    pub background: Rgba,
}

impl PatternSpec {
    /// Density-weighted solid approximation used when tiling is unavailable.
    pub fn blend(&self) -> Rgba {
        let density = self
            .preset
            .strip_prefix("pct")
            .and_then(|value| value.parse::<f64>().ok())
            .map_or(0.5, |value| (value / 100.0).clamp(0.0, 1.0));
        let blend = |foreground: u8, background: u8| {
            (f64::from(foreground) * density + f64::from(background) * (1.0 - density)) as u8
        };
        Rgba::new(
            blend(self.foreground.r, self.background.r),
            blend(self.foreground.g, self.background.g),
            blend(self.foreground.b, self.background.b),
            blend(self.foreground.a, self.background.a),
        )
    }
}

/// Whether a DrawingML preset pattern is expanded into tiled geometry.
pub(crate) fn supported(preset: &str) -> bool {
    preset
        .strip_prefix("pct")
        .and_then(|value| value.parse::<f64>().ok())
        .is_some()
        || PRESETS.contains(&preset)
}

/// Expand a pattern into a clipped group in the shape's local space.
pub(crate) fn compose_group(
    spec: &PatternSpec,
    extent: Size,
    geometry: &Geometry,
    transform: Matrix,
) -> Option<ComposedItem> {
    let marks = pattern_marks(spec, extent)?;
    Some(ComposedItem::Group(ComposedGroup {
        transform,
        clip: Some(Arc::new(Clip {
            path: Arc::new(geometry.to_path()),
            rule: FillRule::NonZero,
        })),
        opacity: 1.0,
        children: marks,
    }))
}

fn pattern_marks(spec: &PatternSpec, extent: Size) -> Option<Vec<ComposedItem>> {
    let width = extent.width.max(0.0);
    let height = extent.height.max(0.0);
    let foreground = spec.foreground.clone();
    let preset = spec.preset.as_str();
    if let Some(value) = preset
        .strip_prefix("pct")
        .and_then(|value| value.parse::<f64>().ok())
    {
        let density = (value / 100.0).clamp(0.0, 1.0);
        let step = 4.0;
        return dots(width, height, step, step * density.sqrt(), foreground);
    }
    let simple = |marks: Option<Vec<ComposedItem>>| marks;
    match preset {
        "horz" => simple(horizontal(width, height, 4.0, 0.75, &[], &foreground)),
        "vert" => simple(vertical(width, height, 4.0, 0.75, &[], &foreground)),
        "ltHorz" => simple(horizontal(width, height, 4.0, 0.35, &[], &foreground)),
        "ltVert" => simple(vertical(width, height, 4.0, 0.35, &[], &foreground)),
        "dkHorz" => simple(horizontal(width, height, 4.0, 1.5, &[], &foreground)),
        "dkVert" => simple(vertical(width, height, 4.0, 1.5, &[], &foreground)),
        "narHorz" => simple(horizontal(width, height, 2.0, 0.5, &[], &foreground)),
        "narVert" => simple(vertical(width, height, 2.0, 0.5, &[], &foreground)),
        "dashHorz" => simple(horizontal(
            width,
            height,
            4.0,
            0.75,
            &[2.0, 2.0],
            &foreground,
        )),
        "dashVert" => simple(vertical(width, height, 4.0, 0.75, &[2.0, 2.0], &foreground)),
        "cross" => two_grids(
            horizontal(width, height, 4.0, 0.75, &[], &foreground),
            vertical(width, height, 4.0, 0.75, &[], &foreground),
        ),
        "dnDiag" => simple(diagonal(width, height, 1.0, 4.0, 0.75, &[], &foreground)),
        "upDiag" => simple(diagonal(width, height, -1.0, 4.0, 0.75, &[], &foreground)),
        "ltDnDiag" => simple(diagonal(width, height, 1.0, 4.0, 0.35, &[], &foreground)),
        "ltUpDiag" => simple(diagonal(width, height, -1.0, 4.0, 0.35, &[], &foreground)),
        "dkDnDiag" => simple(diagonal(width, height, 1.0, 4.0, 1.5, &[], &foreground)),
        "dkUpDiag" => simple(diagonal(width, height, -1.0, 4.0, 1.5, &[], &foreground)),
        "wdDnDiag" => simple(diagonal(width, height, 1.0, 8.0, 1.0, &[], &foreground)),
        "wdUpDiag" => simple(diagonal(width, height, -1.0, 8.0, 1.0, &[], &foreground)),
        "dashDnDiag" => simple(diagonal(
            width,
            height,
            1.0,
            4.0,
            0.75,
            &[2.0, 2.0],
            &foreground,
        )),
        "dashUpDiag" => simple(diagonal(
            width,
            height,
            -1.0,
            4.0,
            0.75,
            &[2.0, 2.0],
            &foreground,
        )),
        "diagCross" => two_grids(
            diagonal(width, height, 1.0, 4.0, 0.75, &[], &foreground),
            diagonal(width, height, -1.0, 4.0, 0.75, &[], &foreground),
        ),
        "smCheck" => checker(width, height, 2.0, &foreground),
        "lgCheck" => checker(width, height, 4.0, &foreground),
        "smGrid" => two_grids(
            horizontal(width, height, 2.0, 0.35, &[], &foreground),
            vertical(width, height, 2.0, 0.35, &[], &foreground),
        ),
        "lgGrid" => two_grids(
            horizontal(width, height, 8.0, 1.0, &[], &foreground),
            vertical(width, height, 8.0, 1.0, &[], &foreground),
        ),
        "dotGrid" => dots(width, height, 4.0, 0.7, foreground),
        "smConfetti" => dots(width, height, 4.0, 0.8, foreground),
        "lgConfetti" => dots(width, height, 6.0, 1.5, foreground),
        "horizBrick" => bricks(width, height, 6.0, 3.0, 0.75, &foreground),
        "diagBrick" => bricks(width, height, 5.0, 4.0, 1.0, &foreground),
        "solidDmnd" => diamonds(width, height, 5.0, 1.4, true, 0.0, &foreground),
        "openDmnd" => diamonds(width, height, 5.0, 1.4, false, 0.5, &foreground),
        "dotDmnd" => diamonds(width, height, 4.0, 0.8, true, 0.0, &foreground),
        "plaid" => two_grids(
            horizontal(width, height, 4.0, 0.5, &[], &foreground),
            vertical(width, height, 4.0, 0.5, &[], &foreground),
        )
        .and_then(|mut marks| {
            let mut thick = horizontal(width, height, 8.0, 1.2, &[], &foreground)?;
            thick.extend(vertical(width, height, 8.0, 1.2, &[], &foreground)?);
            marks.extend(thick);
            Some(marks)
        }),
        "sphere" => dots(width, height, 5.0, 2.2, foreground),
        "weave" => two_grids(
            diagonal(width, height, 1.0, 4.0, 0.5, &[], &foreground),
            diagonal(width, height, -1.0, 4.0, 0.5, &[], &foreground),
        ),
        "divot" => dots(width, height, 4.0, 1.0, foreground),
        "shingle" => bricks(width, height, 4.0, 2.5, 0.6, &foreground),
        "wave" => horizontal(width, height, 3.0, 0.5, &[2.0, 1.5], &foreground),
        "trellis" => two_grids(
            diagonal(width, height, 1.0, 3.0, 0.5, &[], &foreground),
            diagonal(width, height, -1.0, 3.0, 0.5, &[], &foreground),
        ),
        "zigZag" => zigzag(width, height, 4.0, 2.0, 1.5, &foreground),
        _ => None,
    }
}

fn two_grids(
    first: Option<Vec<ComposedItem>>,
    second: Option<Vec<ComposedItem>>,
) -> Option<Vec<ComposedItem>> {
    let mut first = first?;
    let second = second?;
    if first.len().checked_add(second.len())? > MAX_MARKS {
        return None;
    }
    first.extend(second);
    Some(first)
}

fn cells(width: f64, height: f64, step_x: f64, step_y: f64) -> Option<(usize, usize)> {
    if !width.is_finite() || !height.is_finite() || step_x <= 0.0 || step_y <= 0.0 {
        return None;
    }
    let nx = (width / step_x).ceil() as usize + 1;
    let ny = (height / step_y).ceil() as usize + 1;
    nx.checked_mul(ny)?
        .checked_add(4)
        .filter(|count| *count <= MAX_MARKS)?;
    Some((nx, ny))
}

fn dots(width: f64, height: f64, step: f64, size: f64, color: Rgba) -> Option<Vec<ComposedItem>> {
    if size <= 0.0 {
        return Some(Vec::new());
    }
    let (nx, ny) = cells(width, height, step, step)?;
    let mut marks = Vec::with_capacity(nx * ny);
    for iy in 0..ny {
        for ix in 0..nx {
            let x = ix as f64 * step + (step - size) / 2.0;
            let y = iy as f64 * step + (step - size) / 2.0;
            marks.push(rect(x, y, size, size, &color));
        }
    }
    Some(marks)
}

fn horizontal(
    width: f64,
    height: f64,
    step: f64,
    line_width: f64,
    dash: &[f64],
    color: &Rgba,
) -> Option<Vec<ComposedItem>> {
    if !height.is_finite() || step <= 0.0 {
        return None;
    }
    let count = (height / step).ceil() as usize + 2;
    if count > MAX_MARKS {
        return None;
    }
    let mut marks = Vec::with_capacity(count);
    for index in 0..count {
        let y = index as f64 * step;
        let mut path = Path::new();
        path.move_to(Point::new(0.0, y));
        path.line_to(Point::new(width, y));
        marks.push(line(path, color.clone(), line_width, dash.to_vec()));
    }
    Some(marks)
}

fn vertical(
    width: f64,
    height: f64,
    step: f64,
    line_width: f64,
    dash: &[f64],
    color: &Rgba,
) -> Option<Vec<ComposedItem>> {
    if !width.is_finite() || step <= 0.0 {
        return None;
    }
    let count = (width / step).ceil() as usize + 2;
    if count > MAX_MARKS {
        return None;
    }
    let mut marks = Vec::with_capacity(count);
    for index in 0..count {
        let x = index as f64 * step;
        let mut path = Path::new();
        path.move_to(Point::new(x, 0.0));
        path.line_to(Point::new(x, height));
        marks.push(line(path, color.clone(), line_width, dash.to_vec()));
    }
    Some(marks)
}

fn diagonal(
    width: f64,
    height: f64,
    slope: f64,
    step: f64,
    line_width: f64,
    dash: &[f64],
    color: &Rgba,
) -> Option<Vec<ComposedItem>> {
    if !width.is_finite() || !height.is_finite() || step <= 0.0 {
        return None;
    }
    let count = ((width + height) / step).ceil() as usize + 3;
    if count > MAX_MARKS {
        return None;
    }
    let mut marks = Vec::with_capacity(count);
    let start = -width - step;
    let end = height + step;
    let mut offset = start;
    while offset <= end {
        let mut path = Path::new();
        path.move_to(Point::new(0.0, offset));
        path.line_to(Point::new(width, offset + slope * width));
        marks.push(line(path, color.clone(), line_width, dash.to_vec()));
        offset += step;
    }
    Some(marks)
}

fn checker(width: f64, height: f64, step: f64, color: &Rgba) -> Option<Vec<ComposedItem>> {
    let (nx, ny) = cells(width, height, step, step)?;
    if nx.checked_mul(ny)? / 2 > MAX_MARKS {
        return None;
    }
    let mut marks = Vec::with_capacity(nx * ny / 2);
    for iy in 0..ny {
        for ix in 0..nx {
            if (ix + iy) % 2 == 0 {
                marks.push(rect(ix as f64 * step, iy as f64 * step, step, step, color));
            }
        }
    }
    Some(marks)
}

fn bricks(
    width: f64,
    height: f64,
    step_x: f64,
    step_y: f64,
    gap: f64,
    color: &Rgba,
) -> Option<Vec<ComposedItem>> {
    let (nx, ny) = cells(width, height, step_x, step_y)?;
    let mut marks = Vec::with_capacity(nx * ny);
    for iy in 0..ny {
        let y = iy as f64 * step_y;
        let offset = if iy % 2 == 0 { 0.0 } else { step_x / 2.0 };
        for ix in 0..nx {
            let x = ix as f64 * step_x - offset;
            marks.push(rect(
                x + gap / 2.0,
                y + gap / 2.0,
                step_x - gap,
                step_y - gap,
                color,
            ));
        }
    }
    Some(marks)
}

fn diamonds(
    width: f64,
    height: f64,
    step: f64,
    half: f64,
    filled: bool,
    stroke_width: f64,
    color: &Rgba,
) -> Option<Vec<ComposedItem>> {
    let (nx, ny) = cells(width, height, step, step)?;
    let mut marks = Vec::with_capacity(nx * ny);
    for iy in 0..ny {
        for ix in 0..nx {
            let cx = ix as f64 * step + step / 2.0;
            let cy = iy as f64 * step + step / 2.0;
            let mut path = Path::new();
            path.move_to(Point::new(cx, cy - half));
            path.line_to(Point::new(cx + half, cy));
            path.line_to(Point::new(cx, cy + half));
            path.line_to(Point::new(cx - half, cy));
            path.close();
            if filled {
                marks.push(filled_path(path, color.clone()));
            } else {
                marks.push(line(path, color.clone(), stroke_width, Vec::new()));
            }
        }
    }
    Some(marks)
}

fn zigzag(
    width: f64,
    height: f64,
    row_step: f64,
    segment: f64,
    amplitude: f64,
    color: &Rgba,
) -> Option<Vec<ComposedItem>> {
    if !height.is_finite() || row_step <= 0.0 || segment <= 0.0 {
        return None;
    }
    let rows = (height / row_step).ceil() as usize + 2;
    if rows > MAX_MARKS {
        return None;
    }
    let mut marks = Vec::with_capacity(rows);
    for row in 0..rows {
        let base = row as f64 * row_step;
        let mut path = Path::new();
        let mut x = 0.0;
        let mut up = true;
        path.move_to(Point::new(x, base));
        while x <= width {
            x += segment;
            path.line_to(Point::new(
                x,
                base + if up { amplitude } else { -amplitude },
            ));
            up = !up;
        }
        marks.push(line(path, color.clone(), 0.5, Vec::new()));
    }
    Some(marks)
}

fn line(path: Path, color: Rgba, width: f64, dash: Vec<f64>) -> ComposedItem {
    mark(
        Geometry::Path(Arc::new(path)),
        None,
        Some(StrokePaint {
            paint: Paint::Color(color),
            style: StrokeStyle {
                width,
                cap: LineCap::Butt,
                join: LineJoin::Miter,
                dash,
                ..StrokeStyle::default()
            },
        }),
    )
}

fn filled_path(path: Path, color: Rgba) -> ComposedItem {
    mark(
        Geometry::Path(Arc::new(path)),
        Some(Paint::Color(color)),
        None,
    )
}

fn rect(x: f64, y: f64, width: f64, height: f64, color: &Rgba) -> ComposedItem {
    mark(
        Geometry::Rect(Rect::new(x, y, width, height)),
        Some(Paint::Color(color.clone())),
        None,
    )
}

fn mark(geometry: Geometry, fill: Option<Paint>, stroke: Option<StrokePaint>) -> ComposedItem {
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry,
        transform: Matrix::IDENTITY,
        fill,
        stroke,
        rule: FillRule::NonZero,
        text: None,
        link: None,
        shadow: None,
        text_shadow: None,
        text_reflection: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_supported_preset_produces_marks() {
        let extent = Size::new(20.0, 12.0);
        let geometry = Geometry::Rect(Rect::new(0.0, 0.0, 20.0, 12.0));
        for preset in ["pct5", "pct25", "pct50", "pct90"]
            .into_iter()
            .chain(PRESETS.iter().copied())
        {
            let spec = PatternSpec {
                preset: preset.to_owned(),
                foreground: Rgba::new(255, 0, 0, 255),
                background: Rgba::new(0, 0, 255, 255),
            };
            let marks = pattern_marks(&spec, extent).expect(preset);
            assert!(!marks.is_empty(), "{preset}");
            assert!(
                compose_group(&spec, extent, &geometry, Matrix::IDENTITY).is_some(),
                "{preset}"
            );
        }
    }
}
