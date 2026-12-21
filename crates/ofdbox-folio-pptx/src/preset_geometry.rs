//! Generic DrawingML preset geometry playback.
//!
//! The compact hand-written shapes in `preset.rs` cover the common presets.
//! Everything else is evaluated from the ECMA-376 preset geometry definitions
//! using the standard guide formulas and path command set. The definitions are
//! data from the standard, not parser code from another project.

use std::collections::HashMap;
use std::f64::consts::PI;
use std::sync::OnceLock;

use ofdbox_folio_ir::{Path, PathBuilder, Point};
use quick_xml::Reader;
use quick_xml::events::Event;

struct Node {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Node>,
}

impl Node {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }
}

#[derive(Default)]
struct PresetDef {
    defaults: HashMap<String, f64>,
    guides: Vec<(String, String)>,
    paths: Vec<PresetPath>,
}

struct PresetPath {
    width: Option<f64>,
    height: Option<f64>,
    fill: bool,
    commands: Vec<PresetCommand>,
}

enum PresetCommand {
    MoveTo(Vec<(String, String)>),
    LineTo(Vec<(String, String)>),
    QuadTo(Vec<(String, String)>),
    CubicTo(Vec<(String, String)>),
    ArcTo {
        w_radius: String,
        h_radius: String,
        start_angle: String,
        sweep_angle: String,
    },
    Close,
}

fn parse_attrs(event: &quick_xml::events::BytesStart<'_>) -> Vec<(String, String)> {
    event
        .attributes()
        .flatten()
        .map(|attribute| {
            let key = attribute.key.local_name().as_ref().to_owned();
            let value = attribute.value.as_ref().to_owned();
            (key, value)
        })
        .collect()
}

fn parse_xml(xml: &str) -> HashMap<String, PresetDef> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<Node> = Vec::new();
    let mut root = None;
    loop {
        match reader.read_event() {
            Ok(Event::Start(event)) => {
                stack.push(Node {
                    name: event.local_name().as_ref().to_owned(),
                    attrs: parse_attrs(&event),
                    children: Vec::new(),
                });
            }
            Ok(Event::Empty(event)) => {
                let node = Node {
                    name: event.local_name().as_ref().to_owned(),
                    attrs: parse_attrs(&event),
                    children: Vec::new(),
                };
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else {
                    root = Some(node);
                }
            }
            Ok(Event::End(_)) => {
                let node = stack.pop();
                if let Some(node) = node {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(node);
                    } else {
                        root = Some(node);
                    }
                }
            }
            Ok(Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    let mut table = HashMap::new();
    let Some(root) = root else {
        return table;
    };
    for shape in &root.children {
        if shape.name == "presetShapeDefinitons" {
            continue;
        }
        let mut def = PresetDef::default();
        if let Some(defaults) = shape.child("avLst") {
            for guide in defaults.children_named("gd") {
                if let (Some(name), Some(formula)) = (guide.attr("name"), guide.attr("fmla"))
                    && let Some(value) = formula
                        .trim()
                        .strip_prefix("val ")
                        .and_then(|value| value.trim().parse::<f64>().ok())
                {
                    def.defaults.insert(name.to_owned(), value);
                }
            }
        }
        if let Some(guides) = shape.child("gdLst") {
            for guide in guides.children_named("gd") {
                if let (Some(name), Some(formula)) = (guide.attr("name"), guide.attr("fmla")) {
                    def.guides.push((name.to_owned(), formula.to_owned()));
                }
            }
        }
        if let Some(paths) = shape.child("pathLst") {
            for path in paths.children_named("path") {
                let mut parsed = PresetPath {
                    width: path.attr("w").and_then(|value| value.parse().ok()),
                    height: path.attr("h").and_then(|value| value.parse().ok()),
                    fill: path.attr("fill") != Some("none"),
                    commands: Vec::new(),
                };
                for command in &path.children {
                    match command.name.as_str() {
                        "moveTo" => parsed.commands.push(PresetCommand::MoveTo(points(command))),
                        "lnTo" => parsed.commands.push(PresetCommand::LineTo(points(command))),
                        "quadBezTo" => parsed.commands.push(PresetCommand::QuadTo(points(command))),
                        "cubicBezTo" => parsed
                            .commands
                            .push(PresetCommand::CubicTo(points(command))),
                        "arcTo" => parsed.commands.push(PresetCommand::ArcTo {
                            w_radius: command.attr("wR").unwrap_or_default().to_owned(),
                            h_radius: command.attr("hR").unwrap_or_default().to_owned(),
                            start_angle: command.attr("stAng").unwrap_or_default().to_owned(),
                            sweep_angle: command.attr("swAng").unwrap_or_default().to_owned(),
                        }),
                        "close" => parsed.commands.push(PresetCommand::Close),
                        _ => {}
                    }
                }
                if !parsed.commands.is_empty() {
                    def.paths.push(parsed);
                }
            }
        }
        if !def.paths.is_empty() {
            table.insert(shape.name.clone(), def);
        }
    }
    table
}

fn points(node: &Node) -> Vec<(String, String)> {
    node.children_named("pt")
        .map(|point| {
            (
                point.attr("x").unwrap_or("0").to_owned(),
                point.attr("y").unwrap_or("0").to_owned(),
            )
        })
        .collect()
}

fn table() -> &'static HashMap<String, PresetDef> {
    static TABLE: OnceLock<HashMap<String, PresetDef>> = OnceLock::new();
    TABLE.get_or_init(|| parse_xml(include_str!("../resources/presetShapeDefinitions.xml")))
}

pub(crate) fn is_defined(name: &str) -> bool {
    table().contains_key(name)
}

pub(crate) fn build(name: &str, width: f64, height: f64, adjust: &[(String, f64)]) -> Option<Path> {
    let def = table().get(name)?;
    build_path(def, width, height, adjust)
}

fn build_path(def: &PresetDef, width: f64, height: f64, adjust: &[(String, f64)]) -> Option<Path> {
    let width = width.max(0.0);
    let height = height.max(0.0);
    let mut values = HashMap::new();
    values.insert("w".to_owned(), width);
    values.insert("h".to_owned(), height);
    values.insert("ss".to_owned(), width.min(height));
    values.insert("ls".to_owned(), width.max(height));
    values.insert("l".to_owned(), 0.0);
    values.insert("t".to_owned(), 0.0);
    values.insert("r".to_owned(), width);
    values.insert("b".to_owned(), height);
    values.insert("hc".to_owned(), width / 2.0);
    values.insert("vc".to_owned(), height / 2.0);
    for divisor in [2, 3, 4, 5, 6, 8, 10, 12, 16, 32] {
        values.insert(format!("wd{divisor}"), width / f64::from(divisor));
        values.insert(format!("hd{divisor}"), height / f64::from(divisor));
    }
    for divisor in [2, 4, 6, 8, 16, 32] {
        values.insert(
            format!("ssd{divisor}"),
            width.min(height) / f64::from(divisor),
        );
    }
    values.insert("cd2".to_owned(), 10_800_000.0);
    values.insert("cd4".to_owned(), 5_400_000.0);
    values.insert("cd8".to_owned(), 2_700_000.0);
    values.insert("3cd4".to_owned(), 16_200_000.0);
    values.insert("3cd8".to_owned(), 8_100_000.0);
    values.insert("5cd8".to_owned(), 13_500_000.0);
    values.insert("7cd8".to_owned(), 18_900_000.0);
    for (name, value) in &def.defaults {
        values.insert(name.clone(), *value);
    }
    for (name, value) in adjust {
        values.insert(name.clone(), *value);
    }
    for (name, formula) in &def.guides {
        let value = evaluate(formula, &values)?;
        values.insert(name.clone(), value);
    }

    let mut fill_paths: Vec<&PresetPath> = def.paths.iter().filter(|path| path.fill).collect();
    if fill_paths.is_empty() {
        fill_paths = def.paths.iter().collect();
    }
    let mut builder = PathBuilder::new();
    let mut current = Point::new(0.0, 0.0);
    for path in fill_paths {
        let scale_x = match path.width {
            Some(value) if value > 0.0 => width / value,
            _ => 1.0,
        };
        let scale_y = match path.height {
            Some(value) if value > 0.0 => height / value,
            _ => 1.0,
        };
        let coordinate = |expression: &str| -> Option<f64> {
            let value = resolve(expression, &values)?;
            let numeric = expression.trim().parse::<f64>().is_ok();
            Some(if numeric { value * scale_x } else { value })
        };
        let y_coordinate = |expression: &str| -> Option<f64> {
            let value = resolve(expression, &values)?;
            let numeric = expression.trim().parse::<f64>().is_ok();
            Some(if numeric { value * scale_y } else { value })
        };
        for command in &path.commands {
            match command {
                PresetCommand::MoveTo(points) => {
                    let point = command_point(&points[0], &coordinate, &y_coordinate)?;
                    builder.move_to(point);
                    current = point;
                }
                PresetCommand::LineTo(points) => {
                    let point = command_point(&points[0], &coordinate, &y_coordinate)?;
                    builder.line_to(point);
                    current = point;
                }
                PresetCommand::QuadTo(points) => {
                    let control = command_point(&points[0], &coordinate, &y_coordinate)?;
                    let end = command_point(&points[1], &coordinate, &y_coordinate)?;
                    builder.quad_to(control, end);
                    current = end;
                }
                PresetCommand::CubicTo(points) => {
                    let control_a = command_point(&points[0], &coordinate, &y_coordinate)?;
                    let control_b = command_point(&points[1], &coordinate, &y_coordinate)?;
                    let end = command_point(&points[2], &coordinate, &y_coordinate)?;
                    builder.cubic_to(control_a, control_b, end);
                    current = end;
                }
                PresetCommand::ArcTo {
                    w_radius,
                    h_radius,
                    start_angle,
                    sweep_angle,
                } => {
                    let radius_x = resolve(w_radius, &values)?;
                    let radius_y = resolve(h_radius, &values)?;
                    let radius_x = if w_radius.parse::<f64>().is_ok() {
                        radius_x * scale_x
                    } else {
                        radius_x
                    };
                    let radius_y = if h_radius.parse::<f64>().is_ok() {
                        radius_y * scale_y
                    } else {
                        radius_y
                    };
                    let start = radians(resolve(start_angle, &values)?);
                    let sweep = radians(resolve(sweep_angle, &values)?);
                    let radius_x = radius_x.abs();
                    let radius_y = radius_y.abs();
                    if radius_x <= f64::EPSILON || radius_y <= f64::EPSILON {
                        // A zero radius makes the arc a degenerate corner.
                        continue;
                    }
                    let center = Point::new(
                        current.x - radius_x * start.cos(),
                        current.y - radius_y * start.sin(),
                    );
                    let end_angle = start + sweep;
                    let end = Point::new(
                        center.x + radius_x * end_angle.cos(),
                        center.y + radius_y * end_angle.sin(),
                    );
                    builder.arc_to(radius_x, radius_y, 0.0, sweep.abs() > PI, sweep >= 0.0, end);
                    current = end;
                }
                PresetCommand::Close => {
                    builder.close();
                }
            }
        }
    }
    let path = builder.into_path();
    (!path.is_empty()).then_some(path)
}

fn command_point(
    point: &(String, String),
    coordinate: &impl Fn(&str) -> Option<f64>,
    y_coordinate: &impl Fn(&str) -> Option<f64>,
) -> Option<Point> {
    Some(Point::new(coordinate(&point.0)?, y_coordinate(&point.1)?))
}

fn resolve(expression: &str, values: &HashMap<String, f64>) -> Option<f64> {
    let expression = expression.trim();
    if let Ok(value) = expression.parse::<f64>() {
        return Some(value);
    }
    values.get(expression).copied()
}

fn radians(angle: f64) -> f64 {
    angle * PI / (180.0 * 60_000.0)
}

fn evaluate(formula: &str, values: &HashMap<String, f64>) -> Option<f64> {
    let parts: Vec<&str> = formula.split_whitespace().collect();
    let operator = *parts.first()?;
    let operand = |index: usize| -> Option<f64> { resolve(parts.get(index)?, values) };
    match operator {
        "val" => operand(1),
        "*/" => Some(operand(1)? * operand(2)? / nonzero(operand(3)?)?),
        "+-" => Some(operand(1)? + operand(2)? - operand(3)?),
        "+/" => Some((operand(1)? + operand(2)?) / nonzero(operand(3)?)?),
        "?:" => Some(if operand(1)? > 0.0 {
            operand(2)?
        } else {
            operand(3)?
        }),
        "abs" => Some(operand(1)?.abs()),
        "at2" => {
            let angle = operand(2)?.atan2(operand(1)?) * 180.0 / PI * 60_000.0;
            Some(angle)
        }
        "cat2" => {
            let x = operand(1)?;
            let y = operand(2)?;
            let z = operand(3)?;
            Some(x * (z.atan2(y)).cos())
        }
        "cos" => Some(operand(1)? * radians(operand(2)?).cos()),
        "max" => Some(operand(1)?.max(operand(2)?)),
        "min" => Some(operand(1)?.min(operand(2)?)),
        "mod" => {
            let x = operand(1)?;
            let y = operand(2)?;
            let z = operand(3)?;
            Some((x * x + y * y + z * z).sqrt())
        }
        "pin" => {
            let value = operand(1)?;
            let low = operand(2)?;
            let high = operand(3)?;
            Some(value.clamp(low.min(high), low.max(high)))
        }
        "sat2" => {
            let x = operand(1)?;
            let y = operand(2)?;
            let z = operand(3)?;
            Some(x * (z.atan2(y)).sin())
        }
        "sin" => Some(operand(1)? * radians(operand(2)?).sin()),
        "sqrt" => Some(operand(1)?.max(0.0).sqrt()),
        "tan" => Some(operand(1)? * radians(operand(2)?).tan()),
        _ => None,
    }
}

fn nonzero(value: f64) -> Option<f64> {
    (value.abs() > f64::EPSILON).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::{build, is_defined, table};

    #[test]
    fn every_preset_definition_builds() {
        assert!(is_defined("corner"));
        assert!(is_defined("halfFrame"));
        assert!(is_defined("circularArrow"));
        assert!(is_defined("moon"));
        for name in table().keys() {
            let path = build(name, 100.0, 60.0, &[]).unwrap_or_else(|| panic!("{name} builds"));
            assert!(!path.is_empty(), "{name} should draw a path");
        }
    }

    #[test]
    fn target_presets_build_non_empty_paths() {
        for name in ["corner", "halfFrame", "circularArrow"] {
            let path = build(name, 100.0, 60.0, &[]).expect("target preset");
            assert!(!path.is_empty(), "{name} should draw");
        }
    }
}
