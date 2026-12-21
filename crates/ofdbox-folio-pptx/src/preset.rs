//! Preset geometries as paths.
//!
//! DrawingML gives a preset a normalized space: the shape box runs from `0` to
//! `w` and `0` to `h`, and a guide (`adj`, `adj1`, ...) is in hundred-thousandths
//! of the shorter side unless the preset says otherwise. This module turns the
//! presets decks actually use into paths in shape-local millimetres, so a chevron
//! stays a chevron instead of collapsing into its bounding box.
//!
//! Presets listed here use compact hand-written outlines. Presets absent from
//! this list are evaluated from the ECMA-376 definition data through
//! [`crate::preset_geometry`]; only names absent from both are reported and
//! drawn as their box.

use std::f64::consts::{FRAC_PI_2, TAU};

use ofdbox_folio_ir::{Path, Point};

/// Guide values keyed by name, in hundred-thousandths as the file writes them.
pub(crate) type Adjust = Vec<(String, f64)>;

/// The presets this module draws.
const SUPPORTED: &[&str] = &[
    "triangle",
    "rtTriangle",
    "diamond",
    "parallelogram",
    "trapezoid",
    "hexagon",
    "pentagon",
    "heptagon",
    "octagon",
    "chevron",
    "rightArrow",
    "leftArrow",
    "upArrow",
    "downArrow",
    "leftRightArrow",
    "upDownArrow",
    "star4",
    "star5",
    "star6",
    "plus",
    "minus",
    "donut",
    "flowChartProcess",
    "flowChartDecision",
    "flowChartTerminator",
    "flowChartData",
];

/// Whether a preset is drawn by [`build`].
pub(crate) fn is_supported(preset: &str) -> bool {
    SUPPORTED.contains(&preset) || crate::preset_geometry::is_defined(preset)
}

/// Build a preset's outline in shape-local millimetres.
pub(crate) fn build(preset: &str, width: f64, height: f64, guides: &Adjust) -> Option<Path> {
    let shape = Shape {
        width: width.max(0.0),
        height: height.max(0.0),
        guides,
    };
    let path = match preset {
        "triangle" => shape.polygon(&[(0.5, 0.0), (1.0, 1.0), (0.0, 1.0)]),
        "rtTriangle" => shape.polygon(&[(0.0, 0.0), (0.0, 1.0), (1.0, 1.0)]),
        "diamond" | "flowChartDecision" => {
            shape.polygon(&[(0.5, 0.0), (1.0, 0.5), (0.5, 1.0), (0.0, 0.5)])
        }
        "flowChartProcess" => shape.polygon(&[(0.0, 0.0), (1.0, 0.0), (1.0, 1.0), (0.0, 1.0)]),
        "parallelogram" => shape.parallelogram(shape.shorter() * shape.adjust("adj", 25_000.0)),
        "flowChartData" => {
            // The classic data shape leans by half its height.
            shape.parallelogram((shape.height / 2.0).min(shape.width / 2.0))
        }
        "trapezoid" => {
            let dx = (shape.shorter() * shape.adjust("adj", 25_000.0)).min(shape.width / 2.0);
            shape.absolute_polygon(&[
                (dx, 0.0),
                (shape.width - dx, 0.0),
                (shape.width, shape.height),
                (0.0, shape.height),
            ])
        }
        "hexagon" => {
            let dx = (shape.shorter() * shape.adjust("adj", 25_000.0)).min(shape.width / 2.0);
            let middle = shape.height / 2.0;
            shape.absolute_polygon(&[
                (dx, 0.0),
                (shape.width - dx, 0.0),
                (shape.width, middle),
                (shape.width - dx, shape.height),
                (dx, shape.height),
                (0.0, middle),
            ])
        }
        "pentagon" => shape.regular(5),
        "heptagon" => shape.regular(7),
        "octagon" => shape.regular(8),
        "chevron" => {
            let dx = (shape.shorter() * shape.adjust("adj", 50_000.0)).min(shape.width);
            let middle = shape.height / 2.0;
            shape.absolute_polygon(&[
                (0.0, 0.0),
                (shape.width - dx, 0.0),
                (shape.width, middle),
                (shape.width - dx, shape.height),
                (0.0, shape.height),
                (dx, middle),
            ])
        }
        "rightArrow" => shape.arrow(Axis::Horizontal, Direction::Forward),
        "leftArrow" => shape.arrow(Axis::Horizontal, Direction::Backward),
        "upArrow" => shape.arrow(Axis::Vertical, Direction::Backward),
        "downArrow" => shape.arrow(Axis::Vertical, Direction::Forward),
        "leftRightArrow" => shape.double_arrow(Axis::Horizontal),
        "upDownArrow" => shape.double_arrow(Axis::Vertical),
        "star4" => shape.star(4, 12_500.0),
        "star5" => shape.star(5, 19_098.0),
        "star6" => shape.star(6, 28_868.0),
        "plus" => {
            let t = shape.shorter() * shape.adjust("adj", 25_000.0);
            let (w, h) = (shape.width, shape.height);
            shape.absolute_polygon(&[
                (t, 0.0),
                (w - t, 0.0),
                (w - t, t),
                (w, t),
                (w, h - t),
                (w - t, h - t),
                (w - t, h),
                (t, h),
                (t, h - t),
                (0.0, h - t),
                (0.0, t),
                (t, t),
            ])
        }
        "minus" => {
            let thickness = shape.shorter() * shape.adjust("adj", 25_000.0);
            let top = (shape.height - thickness) / 2.0;
            shape.absolute_polygon(&[
                (0.0, top),
                (shape.width, top),
                (shape.width, top + thickness),
                (0.0, top + thickness),
            ])
        }
        "donut" => {
            let thickness = shape.shorter() * shape.adjust("adj", 25_000.0);
            let mut path = Path::new();
            let (cx, cy) = (shape.width / 2.0, shape.height / 2.0);
            add_ellipse(&mut path, cx, cy, cx, cy, true);
            // The hole winds the other way, so a non-zero fill punches it out.
            add_ellipse(
                &mut path,
                cx,
                cy,
                (cx - thickness / 2.0).max(0.0),
                (cy - thickness / 2.0).max(0.0),
                false,
            );
            path
        }
        "flowChartTerminator" => shape.stadium(),
        _ => return crate::preset_geometry::build(preset, shape.width, shape.height, guides),
    };
    Some(path)
}

/// Which way an arrow points along its axis.
enum Axis {
    Horizontal,
    Vertical,
}

enum Direction {
    /// Towards the end of the axis (right or down).
    Forward,
    /// Towards the start of the axis (left or up).
    Backward,
}

struct Shape<'a> {
    width: f64,
    height: f64,
    guides: &'a Adjust,
}

impl Shape<'_> {
    /// The shorter side, which is what most guides are relative to.
    fn shorter(&self) -> f64 {
        self.width.min(self.height)
    }

    /// A guide as a fraction of the shorter side; `default` is in
    /// hundred-thousandths.
    fn adjust(&self, name: &str, default: f64) -> f64 {
        let raw = self
            .guides
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| *value)
            .unwrap_or(default);
        (raw / 100_000.0).clamp(0.0, 1.0)
    }

    /// A polygon whose points are fractions of the box.
    fn polygon(&self, points: &[(f64, f64)]) -> Path {
        let absolute: Vec<(f64, f64)> = points
            .iter()
            .map(|(x, y)| (x * self.width, y * self.height))
            .collect();
        self.absolute_polygon(&absolute)
    }

    /// A closed polygon in millimetres.
    fn absolute_polygon(&self, points: &[(f64, f64)]) -> Path {
        let mut path = Path::new();
        for (index, (x, y)) in points.iter().enumerate() {
            let point = Point::new(*x, *y);
            if index == 0 {
                path.move_to(point);
            } else {
                path.line_to(point);
            }
        }
        path.close();
        path
    }

    /// A parallelogram leaning right by `dx` millimetres.
    fn parallelogram(&self, dx: f64) -> Path {
        let dx = dx.min(self.width / 2.0);
        self.absolute_polygon(&[
            (dx, 0.0),
            (self.width, 0.0),
            (self.width - dx, self.height),
            (0.0, self.height),
        ])
    }

    /// A regular polygon inscribed in the box, with a vertex at the top.
    fn regular(&self, sides: usize) -> Path {
        let (cx, cy) = (self.width / 2.0, self.height / 2.0);
        let mut points = Vec::with_capacity(sides);
        for index in 0..sides {
            let angle = -FRAC_PI_2 + index as f64 * TAU / sides as f64;
            points.push((cx + cx * angle.cos(), cy + cy * angle.sin()));
        }
        self.absolute_polygon(&points)
    }

    /// A star with `points` tips; `inner` is the default inner radius in
    /// hundred-thousandths of the outer one.
    fn star(&self, points: usize, inner: f64) -> Path {
        // A star's guide is relative to twice the inner radius, so a guide of
        // 19098 puts the valleys at 0.38 of the tips.
        let inner = (self.adjust("adj", inner) * 2.0).min(1.0);
        let (cx, cy) = (self.width / 2.0, self.height / 2.0);
        let count = points * 2;
        let mut vertices = Vec::with_capacity(count);
        for index in 0..count {
            let angle = -FRAC_PI_2 + index as f64 * TAU / count as f64;
            let radius = if index % 2 == 0 { 1.0 } else { inner };
            vertices.push((
                cx + cx * radius * angle.cos(),
                cy + cy * radius * angle.sin(),
            ));
        }
        self.absolute_polygon(&vertices)
    }

    /// A single-headed arrow.
    fn arrow(&self, axis: Axis, direction: Direction) -> Path {
        let (w, h) = (self.width, self.height);
        let head = self.shorter() * self.adjust("adj1", 50_000.0);
        let half = match axis {
            Axis::Horizontal => h * self.adjust("adj2", 50_000.0) / 2.0,
            Axis::Vertical => w * self.adjust("adj2", 50_000.0) / 2.0,
        };
        match (axis, direction) {
            (Axis::Horizontal, Direction::Forward) => {
                let head = head.min(w);
                self.absolute_polygon(&[
                    (0.0, h / 2.0 - half),
                    (w - head, h / 2.0 - half),
                    (w - head, 0.0),
                    (w, h / 2.0),
                    (w - head, h),
                    (w - head, h / 2.0 + half),
                    (0.0, h / 2.0 + half),
                ])
            }
            (Axis::Horizontal, Direction::Backward) => {
                let head = head.min(w);
                self.absolute_polygon(&[
                    (w, h / 2.0 - half),
                    (head, h / 2.0 - half),
                    (head, 0.0),
                    (0.0, h / 2.0),
                    (head, h),
                    (head, h / 2.0 + half),
                    (w, h / 2.0 + half),
                ])
            }
            (Axis::Vertical, Direction::Forward) => {
                let head = head.min(h);
                self.absolute_polygon(&[
                    (w / 2.0 - half, 0.0),
                    (w / 2.0 - half, h - head),
                    (0.0, h - head),
                    (w / 2.0, h),
                    (w, h - head),
                    (w / 2.0 + half, h - head),
                    (w / 2.0 + half, 0.0),
                ])
            }
            (Axis::Vertical, Direction::Backward) => {
                let head = head.min(h);
                self.absolute_polygon(&[
                    (w / 2.0 - half, h),
                    (w / 2.0 - half, head),
                    (0.0, head),
                    (w / 2.0, 0.0),
                    (w, head),
                    (w / 2.0 + half, head),
                    (w / 2.0 + half, h),
                ])
            }
        }
    }

    /// An arrow with a head at both ends.
    fn double_arrow(&self, axis: Axis) -> Path {
        let (w, h) = (self.width, self.height);
        let head = self.shorter() * self.adjust("adj1", 50_000.0);
        let half = match axis {
            Axis::Horizontal => h * self.adjust("adj2", 50_000.0) / 2.0,
            Axis::Vertical => w * self.adjust("adj2", 50_000.0) / 2.0,
        };
        match axis {
            Axis::Horizontal => {
                let head = head.min(w / 2.0);
                self.absolute_polygon(&[
                    (0.0, h / 2.0),
                    (head, 0.0),
                    (head, h / 2.0 - half),
                    (w - head, h / 2.0 - half),
                    (w - head, 0.0),
                    (w, h / 2.0),
                    (w - head, h),
                    (w - head, h / 2.0 + half),
                    (head, h / 2.0 + half),
                    (head, h),
                ])
            }
            Axis::Vertical => {
                let head = head.min(h / 2.0);
                self.absolute_polygon(&[
                    (w / 2.0, 0.0),
                    (w, head),
                    (w / 2.0 + half, head),
                    (w / 2.0 + half, h - head),
                    (w, h - head),
                    (w / 2.0, h),
                    (0.0, h - head),
                    (w / 2.0 - half, h - head),
                    (w / 2.0 - half, head),
                    (0.0, head),
                ])
            }
        }
    }

    /// A rectangle with semicircular ends, as a flowchart terminator uses.
    fn stadium(&self) -> Path {
        let radius = (self.height / 2.0).min(self.width / 2.0);
        let (w, h) = (self.width, self.height);
        let mut path = Path::new();
        path.move_to(Point::new(radius, 0.0));
        path.line_to(Point::new(w - radius, 0.0));
        // Right cap.
        path.cubic_to(
            Point::new(w - radius + KAPPA * radius, 0.0),
            Point::new(w, radius - KAPPA * radius),
            Point::new(w, radius),
        );
        path.cubic_to(
            Point::new(w, radius + KAPPA * radius),
            Point::new(w - radius + KAPPA * radius, h),
            Point::new(w - radius, h),
        );
        path.line_to(Point::new(radius, h));
        // Left cap.
        path.cubic_to(
            Point::new(radius - KAPPA * radius, h),
            Point::new(0.0, radius + KAPPA * radius),
            Point::new(0.0, radius),
        );
        path.cubic_to(
            Point::new(0.0, radius - KAPPA * radius),
            Point::new(radius - KAPPA * radius, 0.0),
            Point::new(radius, 0.0),
        );
        path.close();
        path
    }
}

/// Quarter-circle magic number for a cubic Bézier.
const KAPPA: f64 = 0.552_284_749_830_793_6;

/// Append an ellipse as four cubic Béziers; `clockwise` sets the winding, so a
/// hole can be punched with a counter-clockwise outline.
fn add_ellipse(path: &mut Path, cx: f64, cy: f64, rx: f64, ry: f64, clockwise: bool) {
    if rx <= 0.0 || ry <= 0.0 {
        return;
    }
    let (kx, ky) = (KAPPA * rx, KAPPA * ry);
    let (top, bottom) = (Point::new(cx, cy - ry), Point::new(cx, cy + ry));
    let (left, right) = (Point::new(cx - rx, cy), Point::new(cx + rx, cy));
    path.move_to(top);
    if clockwise {
        path.cubic_to(
            Point::new(cx + kx, cy - ry),
            Point::new(cx + rx, cy - ky),
            right,
        );
        path.cubic_to(
            Point::new(cx + rx, cy + ky),
            Point::new(cx + kx, cy + ry),
            bottom,
        );
        path.cubic_to(
            Point::new(cx - kx, cy + ry),
            Point::new(cx - rx, cy + ky),
            left,
        );
        path.cubic_to(
            Point::new(cx - rx, cy - ky),
            Point::new(cx - kx, cy - ry),
            top,
        );
    } else {
        path.cubic_to(
            Point::new(cx - kx, cy - ry),
            Point::new(cx - rx, cy - ky),
            left,
        );
        path.cubic_to(
            Point::new(cx - rx, cy + ky),
            Point::new(cx - kx, cy + ry),
            bottom,
        );
        path.cubic_to(
            Point::new(cx + kx, cy + ry),
            Point::new(cx + rx, cy + ky),
            right,
        );
        path.cubic_to(
            Point::new(cx + rx, cy - ky),
            Point::new(cx + kx, cy - ry),
            top,
        );
    }
    path.close();
}

#[cfg(test)]
mod tests {
    use super::{Adjust, SUPPORTED, build, is_supported};
    use ofdbox_folio_ir::PathSegment;

    fn bounds(preset: &str) -> Option<(f64, f64, f64, f64)> {
        let path = build(preset, 100.0, 60.0, &Adjust::new())?;
        let bounds = path.bounds()?;
        Some((bounds.x, bounds.y, bounds.width, bounds.height))
    }

    #[test]
    fn every_listed_preset_builds_inside_its_box() {
        for preset in SUPPORTED {
            assert!(
                is_supported(preset),
                "{preset} should be listed as supported"
            );
            let path = build(preset, 100.0, 60.0, &Adjust::new())
                .unwrap_or_else(|| panic!("{preset} should build"));
            assert!(!path.is_empty(), "{preset} should not be empty");
            let bounds = path.bounds().expect("bounds");
            // A donut and a minus are inset, so only the outer box is checked.
            assert!(
                bounds.x >= -0.01 && bounds.y >= -0.01,
                "{preset} starts outside its box: {bounds:?}"
            );
            assert!(
                bounds.x + bounds.width <= 100.01 && bounds.y + bounds.height <= 60.01,
                "{preset} ends outside its box: {bounds:?}"
            );
        }
    }

    #[test]
    fn an_unknown_preset_has_no_outline() {
        assert!(!is_supported("notARealPreset"));
        assert!(build("notARealPreset", 100.0, 60.0, &Adjust::new()).is_none());
    }

    #[test]
    fn a_triangle_fills_the_box() {
        let (x, y, width, height) = bounds("triangle").expect("triangle");
        assert_eq!((x, y), (0.0, 0.0));
        assert_eq!((width, height), (100.0, 60.0));
    }

    #[test]
    fn a_star_alternates_between_its_tips() {
        let path = build("star5", 100.0, 100.0, &Adjust::new()).expect("star5");
        let corners = path
            .segments()
            .iter()
            .filter(|segment| matches!(segment, PathSegment::LineTo(_)))
            .count();
        // Ten vertices, the first of which is a move.
        assert_eq!(corners, 9);
    }

    #[test]
    fn a_donut_has_an_inner_and_an_outer_outline() {
        let path = build("donut", 100.0, 100.0, &Adjust::new()).expect("donut");
        let subpaths = path
            .segments()
            .iter()
            .filter(|segment| matches!(segment, PathSegment::MoveTo(_)))
            .count();
        assert_eq!(subpaths, 2);
        // The inner outline starts at the top of a circle inset by half the ring:
        // a quarter of the shorter side of 100 is 25 wide, so 12.5 of it is inset.
        let inner = path
            .segments()
            .iter()
            .filter_map(|segment| match segment {
                PathSegment::MoveTo(point) => Some((point.x, point.y)),
                _ => None,
            })
            .nth(1)
            .expect("inner outline");
        assert!((inner.0 - 50.0).abs() < 0.01, "{inner:?}");
        assert!((inner.1 - 12.5).abs() < 0.01, "{inner:?}");
    }

    #[test]
    fn an_arrow_head_follows_its_adjustment() {
        let guides: Adjust = vec![("adj1".to_owned(), 25_000.0)];
        let path = build("rightArrow", 100.0, 100.0, &guides).expect("rightArrow");
        // The tip sits on the middle of the right edge.
        let tip = path
            .segments()
            .iter()
            .filter_map(|segment| match segment {
                PathSegment::LineTo(point) => Some((point.x, point.y)),
                _ => None,
            })
            .find(|(x, _)| (*x - 100.0).abs() < 0.01)
            .expect("tip");
        assert!((tip.1 - 50.0).abs() < 0.01, "{tip:?}");
    }
}
