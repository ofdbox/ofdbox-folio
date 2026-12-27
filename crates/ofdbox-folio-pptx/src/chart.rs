//! `c:chart` parts as composed shapes.
//!
//! A chart is laid out in its frame's own millimetres. The plot rectangle is
//! derived from the equivalent of PowerPoint's automatic layout — a fixed gap
//! around the frame, bands for the title, the axis labels, the axis titles and
//! the legend — and the parts become ordinary paths (bars, plot frames, grid
//! lines, axis lines, pie slices) and flow boxes (labels, legend entries,
//! titles, data labels).
//!
//! Approximations, recorded through [`ParseCtx`]:
//!
//! - 3-D variants (`bar3DChart`, `line3DChart`, `pie3DChart`,
//!   `area3DChart`, `bubble3DChart` and `surface3DChart`) are drawn flat;
//! - a doughnut chart is drawn as a pie;
//! - stock charts are drawn as series lines with high-low ranges, surface
//!   charts as a colour grid, and pie-of-pie charts as two side pies;
//! - scatter, bubble and line series with markers draw the marker shapes from
//!   their series properties, but marker fill pictures (`a:blipFill`) fall
//!   back to the series colour, smooth curves are drawn straight and dashed
//!   or dotted line patterns are drawn solid;

use std::sync::Arc;

use ofdbox_folio_ir::{
    Align, Autofit, Block, BoxWrap, ComposedItem, ComposedShape, FillRule, FlowBox, FontFamily,
    Geometry, Inline, Insets, LineCap, LineJoin, Matrix, Paint, ParaStyle, Paragraph, Path,
    PathBuilder, Point, Rect, Rgba, Size, StrokePaint, StrokeStyle, TextRun, TextStyle, Twips,
    VerticalAlign, WritingMode,
};
use quick_xml::events::Event;

use crate::PptxError;
use crate::shape::ParseCtx;
use crate::theme::apply_color_transform;
use crate::xml::{XmlReader, xml_error};

/// The Office default accent colours, used when the theme lacks one.
const DEFAULT_ACCENTS: [Rgba; 6] = [
    Rgba::new(0x4F, 0x81, 0xBD, 255),
    Rgba::new(0xC0, 0x50, 0x4D, 255),
    Rgba::new(0x9B, 0xBB, 0x59, 255),
    Rgba::new(0x80, 0x64, 0xA2, 255),
    Rgba::new(0x4B, 0xAC, 0xC6, 255),
    Rgba::new(0xF7, 0x96, 0x46, 255),
];

/// Read a chart part's XML and lay it out in a frame of `extent` millimetres.
///
/// Returns `None` when the part holds no plot this reader can draw; the caller
/// counts the frame as skipped. Unsupported plot kinds and approximated
/// features are recorded on `ctx`.
pub(crate) fn read(
    xml: &str,
    extent: Size,
    ctx: &mut ParseCtx,
) -> Result<Option<Vec<ComposedItem>>, PptxError> {
    let root = parse_tree(xml)?;
    let Some(chart) = extract_chart(&root, ctx) else {
        return Ok(None);
    };
    Ok(Some(render(&chart, extent, ctx)))
}

// --------------------------------------------------------------------------
// The element tree
// --------------------------------------------------------------------------

/// A parsed chart element: structure enough to read the model without a second
/// streaming state machine over the hierarchy.
struct Element {
    name: String,
    attrs: Vec<(String, String)>,
    children: Vec<Element>,
    text: String,
}

impl Element {
    fn new(start: &quick_xml::events::BytesStart<'_>) -> Self {
        let name = start.local_name().as_ref().to_owned();
        let mut attrs = Vec::new();
        for attribute in start.attributes().flatten() {
            let key = attribute.key.local_name().as_ref().to_owned();
            if let Ok(value) = attribute.normalized_value(quick_xml::XmlVersion::Explicit1_0) {
                attrs.push((key, value.into_owned()));
            }
        }
        Self {
            name,
            attrs,
            children: Vec::new(),
            text: String::new(),
        }
    }

    fn attr(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// The `val` attribute, which most chart leaves use for their value.
    fn val(&self) -> Option<&str> {
        self.attr("val")
    }

    /// Whether `val` is `1` or `true`.
    fn flag(&self) -> bool {
        matches!(self.val().map(str::trim), Some("1" | "true"))
    }

    fn number(&self) -> Option<f64> {
        self.val()?.trim().parse().ok()
    }

    fn child(&self, name: &str) -> Option<&Self> {
        self.children.iter().find(|child| child.name == name)
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Self> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }

    fn has(&self, name: &str) -> bool {
        self.child(name).is_some()
    }
}

/// Parse the chart XML into an element tree.
fn parse_tree(xml: &str) -> Result<Element, PptxError> {
    let mut reader = XmlReader::from_str(xml);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            Event::Start(start) => stack.push(Element::new(&start)),
            Event::Empty(start) => {
                let node = Element::new(&start);
                match stack.last_mut() {
                    Some(parent) => parent.children.push(node),
                    None => root = Some(node),
                }
            }
            Event::End(_) => {
                if let Some(node) = stack.pop() {
                    match stack.last_mut() {
                        Some(parent) => parent.children.push(node),
                        None => root = Some(node),
                    }
                }
            }
            Event::Text(text) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(&text);
                }
            }
            Event::CData(data) => {
                if let Some(node) = stack.last_mut() {
                    node.text.push_str(data.as_ref());
                }
            }
            Event::GeneralRef(reference) => {
                if let Some(node) = stack.last_mut()
                    && let Some(character) = crate::xml::resolve_reference(&reference)
                {
                    node.text.push(character);
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    root.ok_or_else(|| PptxError::Structure("the chart part has no root element".to_owned()))
}

// --------------------------------------------------------------------------
// Colours, text properties and numbers
// --------------------------------------------------------------------------

fn hex_colour(value: &str) -> Option<Rgba> {
    let value = value.trim();
    let digits = value.strip_prefix('#').unwrap_or(value);
    if digits.len() != 6 {
        return None;
    }
    let channel = |range: std::ops::Range<usize>| u8::from_str_radix(digits.get(range)?, 16).ok();
    Some(Rgba::new(
        channel(0..2)?,
        channel(2..4)?,
        channel(4..6)?,
        255,
    ))
}

/// Resolve a DrawingML colour element (a node named `srgbClr`, `schemeClr`, …)
/// with its transform children.
fn colour_node(node: &Element, ctx: &ParseCtx) -> Option<Rgba> {
    let mut colour = match node.name.as_str() {
        "srgbClr" => hex_colour(node.attr("val")?)?,
        "sysClr" => hex_colour(node.attr("lastClr")?)?,
        "schemeClr" => {
            let name = node.attr("val")?;
            if name == "phClr" {
                ctx.placeholder_colour.clone()?
            } else {
                crate::shape::scheme_color(ctx, name)?
            }
        }
        _ => return None,
    };
    for child in &node.children {
        let Some(value) = child
            .val()
            .and_then(|value| value.trim().parse::<i64>().ok())
        else {
            continue;
        };
        colour = apply_color_transform(colour, &child.name, value);
    }
    Some(colour)
}

/// The solid fill inside a `spPr`-like element.
fn fill_from(container: &Element, ctx: &ParseCtx) -> Option<Rgba> {
    let fill = container.child("solidFill")?;
    fill.children
        .iter()
        .find_map(|child| colour_node(child, ctx))
}

/// The outline inside a `spPr`-like element: `Some(None)` when the element
/// explicitly draws no line, `Some(Some(..))` for a drawn line and `None` when
/// the element says nothing about its outline.
fn line_from(container: &Element, ctx: &ParseCtx) -> Option<Option<(Rgba, f64)>> {
    let line = container.child("ln")?;
    if line.has("noFill") {
        return Some(None);
    }
    let colour = fill_from(line, ctx).unwrap_or(Rgba::BLACK);
    let width = line
        .attr("w")
        .and_then(|value| value.trim().parse::<f64>().ok())
        .map(|emu| emu / 36_000.0)
        .unwrap_or_else(|| points_to_mm(0.75));
    Some(Some((colour, width)))
}

fn points_to_mm(points: f64) -> f64 {
    points * 25.4 / 72.0
}

/// Text properties a run or a default run names.
#[derive(Clone, Default)]
struct TextProperties {
    size: Option<f64>,
    colour: Option<Rgba>,
    bold: bool,
    italic: bool,
    family: Option<String>,
}

impl TextProperties {
    /// Fields `other` sets replace this one's.
    fn merge(&mut self, other: &Self) {
        if other.size.is_some() {
            self.size = other.size;
        }
        if other.colour.is_some() {
            self.colour = other.colour.clone();
        }
        if other.bold {
            self.bold = true;
        }
        if other.italic {
            self.italic = true;
        }
        if other.family.is_some() {
            self.family = other.family.clone();
        }
    }
}

/// Read an `a:rPr` or `a:defRPr` element.
fn run_properties(node: &Element, ctx: &ParseCtx) -> TextProperties {
    TextProperties {
        size: node
            .attr("sz")
            .and_then(|value| value.trim().parse::<f64>().ok())
            .map(|value| value / 100.0),
        colour: fill_from(node, ctx),
        bold: matches!(node.attr("b"), Some("1" | "true")),
        italic: matches!(node.attr("i"), Some("1" | "true")),
        family: node
            .child("latin")
            .and_then(|latin| latin.attr("typeface"))
            .map(str::to_owned),
    }
}

/// Read the default run properties a `c:txPr` carries.
fn tx_properties(node: &Element, ctx: &ParseCtx) -> TextProperties {
    if let Some(paragraph) = node.child("p") {
        if let Some(default) = paragraph
            .child("pPr")
            .and_then(|properties| properties.child("defRPr"))
        {
            return run_properties(default, ctx);
        }
        if let Some(end) = paragraph.child("endParaRPr") {
            return run_properties(end, ctx);
        }
    }
    TextProperties::default()
}

/// A paragraph of chart text: its runs and the paragraph's default run
/// properties.
#[derive(Clone, Default)]
struct TextRuns {
    /// `(text, properties that run declares)`; missing fields fall back to the
    /// paragraph default and then to the chart's text.
    runs: Vec<(String, TextProperties)>,
    default: TextProperties,
}

impl TextRuns {
    fn plain(text: impl Into<String>) -> Self {
        Self {
            runs: vec![(text.into(), TextProperties::default())],
            default: TextProperties::default(),
        }
    }

    fn is_empty(&self) -> bool {
        self.runs.iter().all(|(text, _)| text.trim().is_empty())
    }

    /// The runs with the paragraph default merged into each.
    fn resolved(&self, base: &TextBase) -> Vec<(String, RunStyle)> {
        self.runs
            .iter()
            .map(|(text, props)| {
                let mut merged = self.default.clone();
                merged.merge(props);
                (text.clone(), base.style(&merged))
            })
            .collect()
    }
}

/// Read a `c:title` element's text: rich runs, or the cached string of a
/// `c:strRef`.
fn title_text(title: &Element, ctx: &ParseCtx) -> Option<TextRuns> {
    let tx = title.child("tx")?;
    if let Some(rich) = tx.child("rich") {
        let mut runs = Vec::new();
        let mut default = TextProperties::default();
        if let Some(paragraph) = rich.child("p")
            && let Some(def) = paragraph
                .child("pPr")
                .and_then(|properties| properties.child("defRPr"))
        {
            default = run_properties(def, ctx);
        }
        for paragraph in rich.all("p") {
            let paragraph_default = paragraph
                .child("pPr")
                .and_then(|properties| properties.child("defRPr"))
                .map(|def| run_properties(def, ctx))
                .unwrap_or_default();
            for run in paragraph.all("r") {
                let Some(text) = run.child("t").map(|node| node.text.clone()) else {
                    continue;
                };
                if text.is_empty() {
                    continue;
                }
                let mut properties = paragraph_default.clone();
                if let Some(properties_node) = run.child("rPr") {
                    properties.merge(&run_properties(properties_node, ctx));
                }
                runs.push((text, properties));
            }
        }
        if runs.is_empty() {
            return None;
        }
        Some(TextRuns { runs, default })
    } else if let Some(reference) = tx.child("strRef") {
        let text = reference
            .child("strCache")
            .and_then(|cache| cache.all("pt").next())
            .and_then(|point| point.child("v"))
            .map(|value| value.text.trim().to_owned())?;
        if text.is_empty() {
            None
        } else {
            Some(TextRuns::plain(text))
        }
    } else {
        None
    }
}

/// The points of a `c:strCache`, `c:strLit`, `c:numCache` or `c:numLit`,
/// indexed by each point's `idx`.
fn cached_points(node: &Element) -> Vec<Option<String>> {
    let mut points: Vec<Option<String>> = Vec::new();
    for point in node.all("pt") {
        let index: usize = point
            .attr("idx")
            .and_then(|value| value.trim().parse().ok())
            .unwrap_or(points.len());
        if points.len() <= index {
            points.resize(index + 1, None);
        }
        points[index] = point.child("v").map(|value| value.text.trim().to_owned());
    }
    points
}

/// A data source's values.
enum Source {
    Text(Vec<Option<String>>),
    Numbers(Vec<Option<f64>>, Option<String>),
}

/// Read a `c:cat`, `c:val` or `c:yVal` element.
fn data_source(node: &Element) -> Option<Source> {
    if let Some(reference) = node
        .children
        .iter()
        .find(|child| matches!(child.name.as_str(), "strRef" | "strLit"))
    {
        let cache = reference
            .children
            .iter()
            .find(|child| child.name.ends_with("Cache") || child.name.ends_with("Lit"))?;
        return Some(Source::Text(cached_points(cache)));
    }
    if let Some(reference) = node
        .children
        .iter()
        .find(|child| matches!(child.name.as_str(), "numRef" | "numLit"))
    {
        let cache = reference
            .children
            .iter()
            .find(|child| child.name.ends_with("Cache") || child.name.ends_with("Lit"))?;
        let format = cache
            .child("formatCode")
            .map(|code| code.text.trim().to_owned());
        let values = cached_points(cache)
            .into_iter()
            .map(|point| point.and_then(|value| value.parse::<f64>().ok()))
            .collect();
        return Some(Source::Numbers(values, format));
    }
    if let Some(reference) = node.child("multiLvlStrRef") {
        let cache = reference.child("multiLvlStrCache")?;
        // The first level holds the labels closest to the axis.
        let level = cache.all("lvl").next()?;
        let mut points = cached_points(level);
        for point in &mut points {
            if point.is_none() {
                *point = Some(String::new());
            }
        }
        return Some(Source::Text(points));
    }
    None
}

/// Format a number the way a chart's number format code asks.
fn format_number(value: f64, code: Option<&str>) -> String {
    let cleaned = clean_format(code.unwrap_or(""));
    let code = cleaned.trim();
    let percent = code.contains('%');
    let value = if percent { value * 100.0 } else { value };
    if code.is_empty() || code.eq_ignore_ascii_case("General") {
        let mut text = if (value - value.round()).abs() < 1e-9 {
            format!("{}", value.round() as i64)
        } else {
            format!("{value:.10}")
        };
        if text.contains('.') {
            while text.ends_with('0') {
                text.pop();
            }
            if text.ends_with('.') {
                text.pop();
            }
        }
        return if percent { format!("{text}%") } else { text };
    }
    let digits = code
        .split('.')
        .nth(1)
        .map(|tail| {
            tail.chars()
                .take_while(|character| matches!(character, '0' | '#' | ' '))
                .count()
        })
        .unwrap_or(0);
    let body = if code.contains(',') {
        format_grouped(value, digits)
    } else {
        format!("{value:.digits$}")
    };
    if percent { format!("{body}%") } else { body }
}

fn format_grouped(value: f64, digits: usize) -> String {
    let text = format!("{value:.digits$}");
    let (sign, rest) = match text.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", text.as_str()),
    };
    let (whole, fraction) = match rest.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (rest, None),
    };
    let mut grouped = String::new();
    for (index, character) in whole.chars().enumerate() {
        if index > 0 && (whole.len() - index) % 3 == 0 {
            grouped.push(',');
        }
        grouped.push(character);
    }
    match fraction {
        Some(fraction) => format!("{sign}{grouped}.{fraction}"),
        None => format!("{sign}{grouped}"),
    }
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];
const MONTH_NAMES: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Convert a date serial (1900 system) to `(year, month, day)`.
fn serial_to_date(serial: f64) -> (i32, u32, u32) {
    const EPOCH_OFFSET: i64 = 25_569;
    let days = serial.floor() as i64;
    // Serials below 60 skip the non-existent 29 February 1900.
    let mut z = days - EPOCH_OFFSET;
    if days < 60 {
        z += 1;
    }
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year as i32, month as u32, day as u32)
}

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let year = i64::from(year) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month = i64::from(month);
    let day_of_year =
        (153 * (if month > 2 { month - 3 } else { month + 9 }) + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// The date serial (1900 system) of a civil date after 1900-03-01.
fn serial_from_ymd(year: i32, month: u32, day: u32) -> f64 {
    (days_from_civil(year, month, day) + 25_569) as f64
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

/// Advance a date serial by whole months, keeping the day of the month when
/// possible.
fn add_months(serial: f64, months: i64) -> f64 {
    let (year, month, day) = serial_to_date(serial);
    let index = i64::from(year) * 12 + i64::from(month) - 1 + months;
    let next_year = index.div_euclid(12) as i32;
    let next_month = index.rem_euclid(12) as u32 + 1;
    let next_day = day.min(days_in_month(next_year, next_month));
    serial_from_ymd(next_year, next_month, next_day)
}

/// Format a date serial with a date format code such as `m/d/yyyy` or
/// `mmm-yy`; codes with time parts fall back to the raw serial.
fn format_date(value: f64, code: &str) -> String {
    let cleaned = clean_format(code);
    let code = cleaned.trim();
    if code.is_empty() {
        return format_number(value, Some("General"));
    }
    if code
        .chars()
        .any(|character| matches!(character, 'h' | 'H' | 's' | 'S' | 'A' | 'P'))
    {
        return format_number(value, Some("General"));
    }
    let (year, month, day) = serial_to_date(value);
    let mut out = String::new();
    let characters: Vec<char> = code.chars().collect();
    let mut index = 0;
    while index < characters.len() {
        let character = characters[index];
        let lower = character.to_ascii_lowercase();
        if matches!(lower, 'y' | 'm' | 'd' | 'q') {
            let mut length = 0;
            while index + length < characters.len()
                && characters[index + length].to_ascii_lowercase() == lower
            {
                length += 1;
            }
            let month_index = (month as usize).saturating_sub(1).min(11);
            match lower {
                'y' => {
                    if length >= 4 {
                        out.push_str(&format!("{year:04}"));
                    } else if length == 2 {
                        out.push_str(&format!("{:02}", year % 100));
                    } else {
                        out.push_str(&format!("{year}"));
                    }
                }
                'm' => match length {
                    1 => out.push_str(&format!("{month}")),
                    2 => out.push_str(&format!("{month:02}")),
                    3 => out.push_str(MONTHS[month_index]),
                    _ => out.push_str(MONTH_NAMES[month_index]),
                },
                'd' => {
                    if length >= 2 {
                        out.push_str(&format!("{day:02}"));
                    } else {
                        out.push_str(&format!("{day}"));
                    }
                }
                _ => out.push_str(&format!("Q{}", (month - 1) / 3 + 1)),
            }
            index += length;
        } else {
            out.push(character);
            index += 1;
        }
    }
    out
}

// --------------------------------------------------------------------------
// The chart model
// --------------------------------------------------------------------------

/// How a series is arranged: side by side, stacked, or stacked to 100 %.
/// A line chart calls the side-by-side case "standard".
#[derive(Clone, Copy, PartialEq)]
enum Grouping {
    Standard,
    Stacked,
    PercentStacked,
}

#[derive(Clone, Copy, PartialEq)]
enum RadarStyle {
    Standard,
    Markers,
    Filled,
}

#[derive(Clone, PartialEq)]
enum PlotKind {
    Bar {
        horizontal: bool,
        grouping: Grouping,
    },
    Line {
        grouping: Grouping,
    },
    Area {
        grouping: Grouping,
    },
    Stock,
    Scatter {
        /// Whether the series are joined by lines (`c:scatterStyle` names a
        /// line style beside the markers).
        lines: bool,
    },
    Bubble,
    Radar {
        style: RadarStyle,
    },
    Surface,
    Pie,
    OfPie,
}

impl PlotKind {
    fn grouping(&self) -> Option<Grouping> {
        match self {
            Self::Bar { grouping, .. } | Self::Line { grouping } | Self::Area { grouping } => {
                Some(*grouping)
            }
            Self::Stock
            | Self::Scatter { .. }
            | Self::Bubble
            | Self::Radar { .. }
            | Self::Surface
            | Self::Pie
            | Self::OfPie => None,
        }
    }

    fn is_pie(&self) -> bool {
        matches!(self, Self::Pie | Self::OfPie)
    }

    fn is_numeric_x(&self) -> bool {
        matches!(self, Self::Scatter { .. } | Self::Bubble)
    }

    fn is_radial(&self) -> bool {
        matches!(self, Self::Radar { .. })
    }
}

/// A chart marker symbol.
#[derive(Clone, Copy, PartialEq)]
enum MarkerSymbol {
    Square,
    Diamond,
    Triangle,
    Circle,
    Plus,
    Star,
    Cross,
    Dot,
    Dash,
    Auto,
    None,
}

/// A series marker: shape, size in millimetres and its fill and outline.
#[derive(Clone)]
struct MarkerSpec {
    symbol: MarkerSymbol,
    size: f64,
    fill: Option<Rgba>,
    line: Option<(Rgba, f64)>,
}

/// Read a `c:marker` element.
fn parse_marker(node: &Element, ctx: &ParseCtx) -> MarkerSpec {
    let symbol = match node
        .child("symbol")
        .and_then(|symbol| symbol.val())
        .unwrap_or("auto")
    {
        "square" => MarkerSymbol::Square,
        "diamond" => MarkerSymbol::Diamond,
        "triangle" => MarkerSymbol::Triangle,
        "circle" => MarkerSymbol::Circle,
        "plus" => MarkerSymbol::Plus,
        "star" => MarkerSymbol::Star,
        "x" => MarkerSymbol::Cross,
        "dot" => MarkerSymbol::Dot,
        "dash" => MarkerSymbol::Dash,
        "none" => MarkerSymbol::None,
        _ => MarkerSymbol::Auto,
    };
    let size = node
        .child("size")
        .and_then(|size| size.number())
        .filter(|size| *size > 0.0)
        .unwrap_or(5.0);
    let (fill, line) = match node.child("spPr") {
        Some(sp) => (fill_from(sp, ctx), line_from(sp, ctx).flatten()),
        None => (None, None),
    };
    MarkerSpec {
        symbol,
        size: points_to_mm(size),
        fill,
        line,
    }
}

#[derive(Clone, Copy, PartialEq)]
enum LegendPosition {
    Bottom,
    Top,
    Left,
    Right,
}

#[derive(Clone)]
struct LegendSpec {
    position: LegendPosition,
    props: TextProperties,
}

/// What a data label shows.
#[derive(Clone, Default)]
struct LabelSpec {
    value: bool,
    percent: bool,
    category: bool,
    series: bool,
    format: Option<String>,
    props: TextProperties,
    hidden: bool,
}

impl LabelSpec {
    fn shown(&self) -> bool {
        !self.hidden && (self.value || self.percent || self.category || self.series)
    }
}

#[derive(Clone, Default)]
struct AxisSpec {
    visible: bool,
    gridlines: bool,
    grid_colour: Option<Rgba>,
    min: Option<f64>,
    max: Option<f64>,
    unit: Option<f64>,
    format: Option<String>,
    title: Option<TextRuns>,
    props: TextProperties,
    /// Outline of the axis line; `None` when the axis element carries none and
    /// is hidden.
    line: Option<Option<(Rgba, f64)>>,
    reversed: bool,
    date: bool,
    /// The axis title's manual layout: `(x, y)` fractions of the chart area.
    title_layout: Option<(f64, f64)>,
    /// The unit of `majorUnit` on a date axis (`days`, `months` or `years`).
    major_time_unit: Option<String>,
    /// Tick label rotation in degrees, from the axis `txPr`'s `bodyPr@rot`.
    label_rotation: f64,
    /// Whether the axis is a value axis rather than a category axis.
    value: bool,
}

impl AxisSpec {
    /// The outline to draw: hidden axes and `a:noFill` outlines draw nothing,
    /// and an axis element without an outline gets a black hairline.
    fn outline(&self) -> Option<(Rgba, f64)> {
        if !self.visible {
            return None;
        }
        match &self.line {
            Some(line) => line.clone(),
            None => Some((Rgba::BLACK, points_to_mm(0.75))),
        }
    }
}

#[derive(Clone, Default)]
struct SeriesSpec {
    name: String,
    values: Vec<Option<f64>>,
    /// Horizontal values of a scatter or bubble series (`c:xVal`).
    x_values: Vec<Option<f64>>,
    /// Bubble sizes (`c:bubbleSize`).
    bubble_sizes: Vec<Option<f64>>,
    fill: Option<Rgba>,
    line: Option<(Rgba, f64)>,
    marker: Option<MarkerSpec>,
    point_fills: Vec<Option<Rgba>>,
    labels: Option<LabelSpec>,
}

struct PlotSpec {
    kind: PlotKind,
    series: Vec<SeriesSpec>,
    categories: Vec<String>,
    /// The numeric value behind each category on a date axis (date serials).
    category_dates: Vec<f64>,
    category_axis: AxisSpec,
    value_axis: AxisSpec,
    vary_colours: bool,
    gap_width: f64,
    labels: Option<LabelSpec>,
    plot_fill: Option<Rgba>,
    plot_line: Option<(Rgba, f64)>,
}

struct Chart {
    text: TextProperties,
    title: Option<TextRuns>,
    /// The title's manual layout: `(x, y)` as fractions of the chart area.
    title_layout: Option<(f64, f64)>,
    legend: Option<LegendSpec>,
    /// The legend's manual layout: `(x, y, w, h)` fractions of the chart area.
    legend_layout: Option<(f64, f64, f64, f64)>,
    plot: PlotSpec,
    /// The plot area's manual layout: `(x, y, w, h)` fractions of the chart
    /// area.
    plot_layout: Option<(f64, f64, f64, f64)>,
    area_fill: Option<Rgba>,
    area_line: Option<(Rgba, f64)>,
}

/// Read the chart model, recording unsupported or approximated features.
fn extract_chart(root: &Element, ctx: &mut ParseCtx) -> Option<Chart> {
    // The chart space's text properties are the chart-wide default.
    let mut text = root
        .child("txPr")
        .map(|tx| tx_properties(tx, ctx))
        .unwrap_or_default();
    let area_fill = root.child("spPr").and_then(|sp| fill_from(sp, ctx));
    let area_line = root
        .child("spPr")
        .and_then(|sp| line_from(sp, ctx))
        .flatten();
    let chart = root.child("chart")?;
    if let Some(tx) = chart.child("txPr") {
        text.merge(&tx_properties(tx, ctx));
    }
    let deleted = chart
        .child("autoTitleDeleted")
        .map(|node| node.flag())
        .unwrap_or(false);
    let title = if deleted {
        None
    } else {
        chart
            .child("title")
            .and_then(|title| title_text(title, ctx))
            .filter(|text| !text.is_empty())
    };
    let legend_layout = manual_layout(chart.child("legend"));
    let legend = chart.child("legend").map(|legend| LegendSpec {
        position: match legend
            .child("legendPos")
            .and_then(|position| position.val())
            .unwrap_or("r")
        {
            "t" => LegendPosition::Top,
            "l" => LegendPosition::Left,
            "r" | "tr" => LegendPosition::Right,
            _ => LegendPosition::Bottom,
        },
        props: legend
            .child("txPr")
            .map(|tx| tx_properties(tx, ctx))
            .unwrap_or_default(),
    });
    let title_node = chart.child("title");
    let title_layout = manual_position(title_node);
    let plot_area = chart.child("plotArea")?;
    let plot_layout = manual_layout(Some(plot_area));
    let plot = extract_plot(plot_area, ctx)?;
    Some(Chart {
        text,
        title,
        title_layout,
        legend,
        legend_layout,
        plot,
        plot_layout,
        area_fill,
        area_line,
    })
}

/// Read an element's manual layout position: `(x, y)` fractions of the chart
/// area.
fn manual_position(node: Option<&Element>) -> Option<(f64, f64)> {
    let layout = node?.child("layout")?.child("manualLayout")?;
    Some((layout.child("x")?.number()?, layout.child("y")?.number()?))
}

/// Read an element's `c:layout/c:manualLayout` rectangle as `(x, y, w, h)`
/// fractions of the chart area. Every part must be present.
fn manual_layout(node: Option<&Element>) -> Option<(f64, f64, f64, f64)> {
    let layout = node?.child("layout")?.child("manualLayout")?;
    let number = |name: &str| layout.child(name).and_then(|value| value.number());
    Some((
        number("x")?,
        number("y")?,
        number("w").filter(|width| *width > 0.0)?,
        number("h").filter(|height| *height > 0.0)?,
    ))
}

/// The plot kind an element name names, or the name when it is not drawn yet.
fn plot_kind(name: &str) -> Result<Option<PlotKind>, &'static str> {
    match name {
        "barChart" | "bar3DChart" => Ok(Some(PlotKind::Bar {
            horizontal: false,
            grouping: Grouping::Standard,
        })),
        "lineChart" | "line3DChart" => Ok(Some(PlotKind::Line {
            grouping: Grouping::Standard,
        })),
        "areaChart" | "area3DChart" => Ok(Some(PlotKind::Area {
            grouping: Grouping::Standard,
        })),
        "stockChart" => Ok(Some(PlotKind::Stock)),
        "pieChart" | "pie3DChart" | "doughnutChart" => Ok(Some(PlotKind::Pie)),
        "ofPieChart" => Ok(Some(PlotKind::OfPie)),
        "scatterChart" => Ok(Some(PlotKind::Scatter { lines: true })),
        "bubbleChart" | "bubble3DChart" => Ok(Some(PlotKind::Bubble)),
        "radarChart" => Ok(Some(PlotKind::Radar {
            style: RadarStyle::Standard,
        })),
        "surfaceChart" | "surface3DChart" => Ok(Some(PlotKind::Surface)),
        _ => Ok(None),
    }
}

fn grouping(node: &Element, default: Grouping) -> Grouping {
    match node
        .child("grouping")
        .and_then(|grouping| grouping.val())
        .unwrap_or("")
    {
        "clustered" | "standard" => Grouping::Standard,
        "stacked" => Grouping::Stacked,
        "percentStacked" => Grouping::PercentStacked,
        _ => default,
    }
}

/// Read a `c:dLbls` element.
fn parse_labels(node: &Element, ctx: &ParseCtx) -> LabelSpec {
    LabelSpec {
        value: node
            .child("showVal")
            .map(|node| node.flag())
            .unwrap_or(false),
        percent: node
            .child("showPercent")
            .map(|node| node.flag())
            .unwrap_or(false),
        category: node
            .child("showCatName")
            .map(|node| node.flag())
            .unwrap_or(false),
        series: node
            .child("showSerName")
            .map(|node| node.flag())
            .unwrap_or(false),
        format: node
            .child("numFmt")
            .and_then(|format| format.attr("formatCode"))
            .map(str::to_owned),
        props: node
            .child("txPr")
            .map(|tx| tx_properties(tx, ctx))
            .unwrap_or_default(),
        hidden: node
            .child("delete")
            .map(|node| node.flag())
            .unwrap_or(false),
    }
}

/// Read a `c:ser` element.
fn parse_series(node: &Element, ctx: &ParseCtx) -> SeriesSpec {
    let name = node
        .child("tx")
        .and_then(|tx| {
            if let Some(reference) = tx.child("strRef") {
                reference
                    .child("strCache")
                    .and_then(|cache| cache.all("pt").next())
                    .and_then(|point| point.child("v"))
                    .map(|value| value.text.trim().to_owned())
            } else {
                tx.child("v").map(|value| value.text.trim().to_owned())
            }
        })
        .unwrap_or_default();
    let values = node
        .child("val")
        .or_else(|| node.child("yVal"))
        .and_then(data_source)
        .map(|source| match source {
            Source::Numbers(values, _) => values,
            Source::Text(_) => Vec::new(),
        })
        .unwrap_or_default();
    let x_values = node
        .child("xVal")
        .and_then(data_source)
        .map(|source| match source {
            Source::Numbers(values, _) => values,
            Source::Text(_) => Vec::new(),
        })
        .unwrap_or_default();
    let bubble_sizes = node
        .child("bubbleSize")
        .and_then(data_source)
        .map(|source| match source {
            Source::Numbers(values, _) => values,
            Source::Text(_) => Vec::new(),
        })
        .unwrap_or_default();
    let (fill, line) = match node.child("spPr") {
        Some(sp) => (fill_from(sp, ctx), line_from(sp, ctx).flatten()),
        None => (None, None),
    };
    let mut point_fills = Vec::new();
    for point in node.all("dPt") {
        let index: usize = point
            .child("idx")
            .and_then(|idx| idx.number())
            .map(|value| value.max(0.0) as usize)
            .unwrap_or(point_fills.len());
        if point_fills.len() <= index {
            point_fills.resize(index + 1, None);
        }
        point_fills[index] = point.child("spPr").and_then(|sp| fill_from(sp, ctx));
    }
    SeriesSpec {
        name,
        values,
        x_values,
        bubble_sizes,
        fill,
        line,
        marker: node.child("marker").map(|marker| parse_marker(marker, ctx)),
        point_fills,
        labels: node.child("dLbls").map(|labels| parse_labels(labels, ctx)),
    }
}

/// Read an axis element into its id and model.
fn parse_axis(node: &Element, ctx: &ParseCtx) -> (String, AxisSpec) {
    let id = node
        .child("axId")
        .and_then(|id| id.val())
        .unwrap_or("")
        .to_owned();
    let scaling = node.child("scaling");
    let number = |name: &str| {
        scaling
            .and_then(|scaling| scaling.child(name))
            .and_then(|node| node.number())
    };
    let gridlines = node.child("majorGridlines");
    let mut axis = AxisSpec {
        visible: !node
            .child("delete")
            .map(|node| node.flag())
            .unwrap_or(false),
        gridlines: gridlines.is_some(),
        grid_colour: gridlines
            .and_then(|gridlines| gridlines.child("spPr"))
            .and_then(|sp| line_from(sp, ctx))
            .flatten()
            .map(|(colour, _)| colour),
        min: number("min"),
        max: number("max"),
        unit: node.child("majorUnit").and_then(|unit| unit.number()),
        format: node
            .child("numFmt")
            .and_then(|format| format.attr("formatCode"))
            .map(str::to_owned),
        title: node
            .child("title")
            .and_then(|title| title_text(title, ctx))
            .filter(|text| !text.is_empty()),
        props: node
            .child("txPr")
            .map(|tx| tx_properties(tx, ctx))
            .unwrap_or_default(),
        line: node.child("spPr").and_then(|sp| line_from(sp, ctx)),
        reversed: scaling
            .and_then(|scaling| scaling.child("orientation"))
            .and_then(|orientation| orientation.val())
            == Some("maxMin"),
        date: node.name == "dateAx",
        title_layout: node
            .child("title")
            .and_then(|title| manual_position(Some(title))),
        major_time_unit: node
            .child("majorTimeUnit")
            .and_then(|unit| unit.val())
            .map(str::to_owned),
        label_rotation: node
            .child("txPr")
            .and_then(|tx| tx.child("bodyPr"))
            .and_then(|body| body.attr("rot"))
            .and_then(|rot| rot.trim().parse::<f64>().ok())
            .map(|rot| rot / 60_000.0)
            .unwrap_or(0.0),
        value: node.name == "valAx",
    };
    if !axis.visible {
        axis.gridlines = false;
    }
    (id, axis)
}

/// Read the plot area: the first supported plot, its series and the axes.
fn extract_plot(plot_area: &Element, ctx: &mut ParseCtx) -> Option<PlotSpec> {
    let mut plot_node = None;
    for child in &plot_area.children {
        if !child.name.ends_with("Chart") && child.name != "ofPieChart" {
            continue;
        }
        match plot_kind(&child.name) {
            Ok(Some(_)) => {
                if plot_node.is_some() {
                    ctx.approximated_charts
                        .insert("a multi-plot chart (combo) draws only its first plot".to_owned());
                } else {
                    plot_node = Some(child);
                }
            }
            Ok(None) => {}
            Err(kind) => {
                ctx.unsupported_charts.insert(kind.to_owned());
            }
        }
    }
    let plot_node = plot_node?;
    let base_kind = plot_kind(&plot_node.name).ok().flatten()?;
    let name = plot_node.name.as_str();
    let kind = match base_kind {
        PlotKind::Bar { .. } => {
            if name == "bar3DChart" {
                ctx.approximated_charts
                    .insert("a 3-D bar chart is drawn flat".to_owned());
            }
            let horizontal = plot_node
                .child("barDir")
                .and_then(|direction| direction.val())
                .map(|value| value == "bar")
                .unwrap_or(false);
            PlotKind::Bar {
                horizontal,
                grouping: grouping(plot_node, Grouping::Standard),
            }
        }
        PlotKind::Line { .. } => {
            if name == "line3DChart" {
                ctx.approximated_charts
                    .insert("a 3-D line chart is drawn flat".to_owned());
            }
            PlotKind::Line {
                grouping: grouping(plot_node, Grouping::Standard),
            }
        }
        PlotKind::Area { .. } => {
            if name == "area3DChart" {
                ctx.approximated_charts
                    .insert("a 3-D area chart is drawn flat".to_owned());
            }
            PlotKind::Area {
                grouping: grouping(plot_node, Grouping::Standard),
            }
        }
        PlotKind::Stock => {
            ctx.approximated_charts
                .insert("a stock chart is drawn as series lines with high-low ranges".to_owned());
            PlotKind::Stock
        }
        PlotKind::Bubble => {
            if name == "bubble3DChart" {
                ctx.approximated_charts
                    .insert("a 3-D bubble chart is drawn flat".to_owned());
            }
            PlotKind::Bubble
        }
        PlotKind::Radar { .. } => {
            let style = match plot_node.child("radarStyle").and_then(|style| style.val()) {
                Some("filled") => RadarStyle::Filled,
                Some("marker") => RadarStyle::Markers,
                _ => RadarStyle::Standard,
            };
            PlotKind::Radar { style }
        }
        PlotKind::Surface => {
            ctx.approximated_charts
                .insert("a surface chart is drawn as a colour grid".to_owned());
            PlotKind::Surface
        }
        PlotKind::Scatter { .. } => {
            let style = plot_node
                .child("scatterStyle")
                .and_then(|style| style.val())
                .unwrap_or("lineMarker");
            if style.starts_with("smooth") {
                ctx.approximated_charts
                    .insert("smooth chart lines are drawn straight".to_owned());
            }
            if plot_node
                .all("ser")
                .any(|ser| ser.child("smooth").map(|s| s.flag()).unwrap_or(false))
            {
                ctx.approximated_charts
                    .insert("smooth chart lines are drawn straight".to_owned());
            }
            if plot_node
                .all("ser")
                .any(|ser| ser.child("spPr").is_some_and(|sp| sp.has("prstDash")))
            {
                ctx.approximated_charts
                    .insert("dashed and dotted chart lines are drawn solid".to_owned());
            }
            PlotKind::Scatter {
                lines: style.contains("line"),
            }
        }
        PlotKind::Pie => {
            if name == "pie3DChart" {
                ctx.approximated_charts
                    .insert("a 3-D pie chart is drawn flat".to_owned());
            }
            if name == "doughnutChart" {
                ctx.approximated_charts
                    .insert("a doughnut chart is drawn as a pie".to_owned());
            }
            PlotKind::Pie
        }
        PlotKind::OfPie => PlotKind::OfPie,
    };

    let mut series: Vec<SeriesSpec> = plot_node
        .all("ser")
        .map(|ser| parse_series(ser, ctx))
        .collect();
    if series.is_empty() {
        return None;
    }
    // A scatter style that names markers draws a marker on every series; a
    // series without its own marker gets the automatic symbol of its place.
    if matches!(kind, PlotKind::Scatter { .. })
        && plot_node
            .child("scatterStyle")
            .and_then(|style| style.val())
            .unwrap_or("lineMarker")
            .contains("Marker")
    {
        for (index, series) in series.iter_mut().enumerate() {
            if series.marker.is_none() {
                let symbol = match index % 5 {
                    0 => MarkerSymbol::Square,
                    1 => MarkerSymbol::Triangle,
                    2 => MarkerSymbol::Circle,
                    3 => MarkerSymbol::Diamond,
                    _ => MarkerSymbol::Cross,
                };
                series.marker = Some(MarkerSpec {
                    symbol,
                    size: points_to_mm(5.0),
                    fill: None,
                    line: None,
                });
            }
        }
    }

    if matches!(
        kind,
        PlotKind::Radar {
            style: RadarStyle::Markers
        }
    ) {
        for (index, series) in series.iter_mut().enumerate() {
            if series.marker.is_none() {
                let symbol = match index % 5 {
                    0 => MarkerSymbol::Diamond,
                    1 => MarkerSymbol::Square,
                    2 => MarkerSymbol::Triangle,
                    3 => MarkerSymbol::Circle,
                    _ => MarkerSymbol::Cross,
                };
                series.marker = Some(MarkerSpec {
                    symbol,
                    size: points_to_mm(4.0),
                    fill: None,
                    line: None,
                });
            }
        }
    }

    // Axes: match the plot's axId references to the axis elements.
    let mut axes: Vec<(String, AxisSpec, String)> = Vec::new();
    for axis in &plot_area.children {
        if matches!(axis.name.as_str(), "catAx" | "dateAx" | "serAx" | "valAx") {
            let position = axis
                .child("axPos")
                .and_then(|position| position.val())
                .unwrap_or("")
                .to_owned();
            let (id, parsed) = parse_axis(axis, ctx);
            axes.push((id, parsed, position));
        }
    }
    let referenced: Vec<String> = plot_node
        .all("axId")
        .filter_map(|id| id.val().map(str::to_owned))
        .collect();
    let find_axis = |want_value: bool| -> Option<AxisSpec> {
        axes.iter()
            .find(|(id, axis, _)| referenced.contains(id) && axis.value == want_value)
            .or_else(|| axes.iter().find(|(_, axis, _)| axis.value == want_value))
            .map(|(_, axis, _)| axis.clone())
    };
    let (category_axis, value_axis) = if kind.is_numeric_x() {
        // Both axes of a scatter chart are value axes: the bottom one is x
        // and the left one is y. A bubble chart may use a category x axis, so
        // accept that axis as a fallback for x.
        let has = |id: &str| referenced.is_empty() || referenced.iter().any(|item| item == id);
        let mut x: Option<(String, AxisSpec)> = None;
        for (id, axis, position) in &axes {
            if axis.value && has(id) && matches!(position.as_str(), "b" | "t") && x.is_none() {
                x = Some((id.clone(), axis.clone()));
            }
        }
        if x.is_none() && matches!(kind, PlotKind::Bubble) {
            for (id, axis, position) in &axes {
                if !axis.value && has(id) && matches!(position.as_str(), "b" | "t") {
                    x = Some((id.clone(), axis.clone()));
                    break;
                }
            }
        }
        if x.is_none() {
            for (id, axis, _) in &axes {
                if axis.value && has(id) {
                    x = Some((id.clone(), axis.clone()));
                    break;
                }
            }
        }
        let x_id = x.as_ref().map(|(id, _)| id.clone()).unwrap_or_default();
        let mut y: Option<AxisSpec> = None;
        for (id, axis, position) in &axes {
            if axis.value
                && has(id)
                && *id != x_id
                && matches!(position.as_str(), "l" | "r")
                && y.is_none()
            {
                y = Some(axis.clone());
            }
        }
        if y.is_none() {
            for (id, axis, _) in &axes {
                if axis.value && has(id) && *id != x_id {
                    y = Some(axis.clone());
                    break;
                }
            }
        }
        (
            x.map(|(_, axis)| axis).unwrap_or_default(),
            y.unwrap_or_default(),
        )
    } else {
        (
            find_axis(false).unwrap_or_default(),
            find_axis(true).unwrap_or_default(),
        )
    };
    let mut category_axis = category_axis;
    if kind.is_pie() {
        category_axis.visible = false;
        category_axis.gridlines = false;
        category_axis.title = None;
    }

    // Categories, formatted per the category axis (dates on a date axis), and
    // the numeric dates behind them when the categories are numeric.
    let mut categories: Vec<String> = Vec::new();
    let mut category_dates: Vec<f64> = Vec::new();
    if let Some(cat) = plot_node.child("ser").and_then(|ser| ser.child("cat"))
        && let Some(source) = data_source(cat)
    {
        match source {
            Source::Text(labels) => {
                categories = labels
                    .into_iter()
                    .map(|label| label.unwrap_or_default())
                    .collect();
            }
            Source::Numbers(values, format) => {
                let code = category_axis
                    .format
                    .as_deref()
                    .or(format.as_deref())
                    .unwrap_or("");
                let date = category_axis.date || looks_like_date_format(code);
                let code = clean_format(code);
                category_dates = values
                    .iter()
                    .map(|value| value.unwrap_or(f64::NAN))
                    .collect();
                categories = values
                    .into_iter()
                    .map(|value| {
                        let value = value.unwrap_or_default();
                        if date {
                            format_date(value, &code)
                        } else {
                            format_number(value, Some(&code))
                        }
                    })
                    .collect();
            }
        }
    }

    let gap_width = plot_node
        .child("gapWidth")
        .and_then(|gap| gap.number())
        .unwrap_or(150.301176470588);
    let vary_colours = plot_node
        .child("varyColors")
        .map(|vary| vary.flag())
        .unwrap_or(matches!(kind, PlotKind::Pie | PlotKind::OfPie));
    let (plot_fill, plot_line) = match plot_area.child("spPr") {
        Some(sp) => (fill_from(sp, ctx), line_from(sp, ctx).flatten()),
        None => (None, None),
    };
    Some(PlotSpec {
        kind,
        series,
        categories,
        category_dates,
        category_axis,
        value_axis,
        vary_colours,
        gap_width,
        labels: plot_node
            .child("dLbls")
            .map(|labels| parse_labels(labels, ctx)),
        plot_fill,
        plot_line,
    })
}

/// Strip the spreadsheet style parts from a number format code: locale and
/// colour brackets, backslash escapes, quoted literals and the sections after
/// the positive-number one.
fn clean_format(code: &str) -> String {
    let mut out = String::new();
    let mut characters = code.chars().peekable();
    while let Some(character) = characters.next() {
        match character {
            '[' => {
                for inner in characters.by_ref() {
                    if inner == ']' {
                        break;
                    }
                }
            }
            '\\' => {
                if let Some(escaped) = characters.next() {
                    out.push(escaped);
                }
            }
            '"' => {
                for inner in characters.by_ref() {
                    if inner == '"' {
                        break;
                    }
                    out.push(inner);
                }
            }
            '_' | '*' => {
                // Fill characters take no room in the format.
                characters.next();
            }
            ';' => break,
            _ => out.push(character),
        }
    }
    out
}

fn looks_like_date_format(code: &str) -> bool {
    let lower = code.to_ascii_lowercase();
    (lower.contains('y') || lower.contains('d')) && !lower.contains("0.")
}

// --------------------------------------------------------------------------
// Text
// --------------------------------------------------------------------------

/// The resolved style of one run of chart text.
#[derive(Clone)]
struct RunStyle {
    size: f64,
    colour: Rgba,
    bold: bool,
    italic: bool,
    family: String,
}

/// Title runs with the title's manual layout position.
type ResolvedTitle = (Vec<(String, RunStyle)>, Option<(f64, f64)>);

/// The chart's base text settings.
struct TextBase {
    size: f64,
    colour: Rgba,
    family: String,
}

impl TextBase {
    fn style(&self, props: &TextProperties) -> RunStyle {
        RunStyle {
            size: props.size.map(points_to_mm).unwrap_or(self.size),
            colour: props.colour.clone().unwrap_or(self.colour.clone()),
            bold: props.bold,
            italic: props.italic,
            family: props.family.clone().unwrap_or_else(|| self.family.clone()),
        }
    }
}

/// Advance width of a character in ems, close to Calibri's proportions; only
/// used to place text blocks — the layout engine measures real glyphs.
fn advance(character: char) -> f64 {
    match character {
        ' ' => 0.226,
        '0'..='9' => 0.507,
        '.' | ',' | ':' | ';' | '\'' | '|' => 0.252,
        '-' => 0.306,
        '%' => 0.68,
        '/' => 0.36,
        '(' | ')' | '[' | ']' => 0.32,
        'i' | 'l' | 'j' | 'I' | '!' => 0.26,
        't' | 'f' | 'r' => 0.34,
        'm' => 0.86,
        'w' => 0.72,
        'M' | 'W' => 0.88,
        'A'..='Z' => 0.6,
        'a'..='z' => 0.5,
        _ => 0.55,
    }
}

/// The width of a single-line string at an em size, in millimetres.
fn text_width(text: &str, em: f64) -> f64 {
    text.chars().map(advance).sum::<f64>() * em
}

/// The height of a line box at an em size.
fn line_height(size: f64) -> f64 {
    size * 1.22
}

fn text_style(style: &RunStyle) -> TextStyle {
    TextStyle {
        family: FontFamily::new(style.family.clone()),
        size: Twips::from_mm(style.size),
        bold: style.bold,
        italic: style.italic,
        color: style.colour.clone(),
        ..TextStyle::default()
    }
}

fn paragraph_of(runs: &[(String, RunStyle)], align: Align) -> Paragraph {
    Paragraph {
        style: ParaStyle {
            align,
            ..ParaStyle::default()
        },
        runs: runs
            .iter()
            .map(|(text, style)| Inline::Text(TextRun::new(text.clone(), text_style(style))))
            .collect(),
        heading_level: None,
        anchor: None,
        mark: None,
        numbering: None,
    }
}

/// A one-line text block of `runs` in `rect`.
fn runs_block(
    runs: &[(String, RunStyle)],
    align: Align,
    anchor: VerticalAlign,
    rect: Rect,
) -> ComposedItem {
    block_of(vec![paragraph_of(runs, align)], anchor, rect)
}

/// A text block of several paragraphs in `rect`.
fn block_of(paragraphs: Vec<Paragraph>, anchor: VerticalAlign, rect: Rect) -> ComposedItem {
    let width = rect.width.max(0.1);
    let height = rect.height.max(0.1);
    let mut flow = FlowBox::new(
        Size::new(width, height),
        paragraphs
            .into_iter()
            .map(Block::Paragraph)
            .collect::<Vec<_>>(),
    );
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
    flow.anchor = anchor;
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry: Geometry::Rect(Rect::new(0.0, 0.0, width, height)),
        transform: Matrix::translate(rect.x, rect.y),
        fill: None,
        stroke: None,
        rule: FillRule::NonZero,
        text: Some(flow),
        link: None,
        shadow: None,
        text_shadow: None,
        text_reflection: None,
    }))
}

// --------------------------------------------------------------------------
// Shapes
// --------------------------------------------------------------------------

fn stroke_paint((colour, width): (Rgba, f64)) -> StrokePaint {
    StrokePaint {
        paint: Paint::Color(colour),
        style: StrokeStyle {
            width,
            cap: LineCap::Butt,
            join: LineJoin::Miter,
            dash: Vec::new(),
            dash_offset: 0.0,
            miter_limit: 4.0,
        },
    }
}

/// A filled and/or stroked rectangle in the frame's own coordinates.
fn rectangle(rect: Rect, fill: Option<Rgba>, stroke: Option<(Rgba, f64)>) -> ComposedItem {
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry: Geometry::Rect(rect),
        transform: Matrix::IDENTITY,
        fill: fill.map(Paint::Color),
        stroke: stroke.map(stroke_paint),
        rule: FillRule::NonZero,
        text: None,
        link: None,
        shadow: None,
        text_shadow: None,
        text_reflection: None,
    }))
}

/// A stroked path item in the frame's own coordinates.
fn stroked_path(path: Path, stroke: (Rgba, f64)) -> ComposedItem {
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry: Geometry::Path(Arc::new(path)),
        transform: Matrix::IDENTITY,
        fill: None,
        stroke: Some(stroke_paint(stroke)),
        rule: FillRule::NonZero,
        text: None,
        link: None,
        shadow: None,
        text_shadow: None,
        text_reflection: None,
    }))
}

/// A filled path item in the frame's own coordinates.
fn filled_path(path: Path, fill: Rgba) -> ComposedItem {
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry: Geometry::Path(Arc::new(path)),
        transform: Matrix::IDENTITY,
        fill: Some(Paint::Color(fill)),
        stroke: None,
        rule: FillRule::NonZero,
        text: None,
        link: None,
        shadow: None,
        text_shadow: None,
        text_reflection: None,
    }))
}

fn line_path(from: Point, to: Point) -> Path {
    let mut builder = PathBuilder::new();
    builder.move_to(from);
    builder.line_to(to);
    builder.into_path()
}

/// A pie slice from `start` to `end` degrees (0 at three o'clock, clockwise in
/// this y-down space).
fn slice_path(centre: Point, radius: f64, start: f64, end: f64) -> Path {
    let point = |degrees: f64| {
        let radians = degrees.to_radians();
        Point::new(
            centre.x + radius * radians.cos(),
            centre.y + radius * radians.sin(),
        )
    };
    let mut builder = PathBuilder::new();
    builder.move_to(centre);
    builder.line_to(point(start));
    let sweep = end - start;
    let segments = ((sweep.abs() / 90.0).ceil() as usize).clamp(1, 8);
    let step = sweep / segments as f64;
    let mut angle = start;
    for _ in 0..segments {
        let next = angle + step;
        // Handle length of a cubic that approximates `step` degrees of arc.
        let control = (step.abs().to_radians() / 4.0).tan() * 4.0 / 3.0;
        let (sin_a, cos_a) = angle.to_radians().sin_cos();
        let (sin_b, cos_b) = next.to_radians().sin_cos();
        // Control points a third of the way along the arc's tangent.
        let c1 = Point::new(
            centre.x + radius * (cos_a - control * sin_a),
            centre.y + radius * (sin_a + control * cos_a),
        );
        let c2 = Point::new(
            centre.x + radius * (cos_b + control * sin_b),
            centre.y + radius * (sin_b - control * cos_b),
        );
        builder.cubic_to(c1, c2, point(next));
        angle = next;
    }
    builder.close();
    builder.into_path()
}

// --------------------------------------------------------------------------
// The value scale
// --------------------------------------------------------------------------

/// The value axis after automatic scaling.
struct Scale {
    min: f64,
    max: f64,
    ticks: Vec<f64>,
    percent: bool,
    /// Draw the values from the top down (the axis declares `maxMin`).
    reversed: bool,
}

/// A "nice" axis step: one of 1, 2, 2.5 or 5 times a power of ten, choosing
/// the one whose tick count over `range` is closest to five.
fn nice_step(range: f64) -> f64 {
    if !(range.is_finite() && range > 0.0) {
        return 1.0;
    }
    let magnitude = 10_f64.powf((range / 5.0).log10().floor());
    let mut best = magnitude;
    let mut best_error = f64::INFINITY;
    for factor in [1.0, 2.0, 2.5, 5.0, 10.0] {
        let step = factor * magnitude;
        let ticks = range / step;
        let error = (ticks - 5.0).abs();
        if error < best_error - 1e-9 {
            best_error = error;
            best = step;
        }
    }
    best
}

/// Scale the value axis to the data, honouring explicit limits and units.
fn scale_of(plot: &PlotSpec) -> Scale {
    let grouping = plot.kind.grouping();
    if matches!(grouping, Some(Grouping::PercentStacked)) {
        return Scale {
            min: 0.0,
            max: 100.0,
            ticks: (0..=5).map(|index| f64::from(index) * 20.0).collect(),
            percent: true,
            reversed: plot.value_axis.reversed,
        };
    }
    let stacked = matches!(grouping, Some(Grouping::Stacked | Grouping::PercentStacked));
    let categories = plot.categories.len().max(
        plot.series
            .iter()
            .map(|s| s.values.len())
            .max()
            .unwrap_or(0),
    );
    let mut low = f64::INFINITY;
    let mut high = f64::NEG_INFINITY;
    let mut consider = |value: f64| {
        if value.is_finite() {
            low = low.min(value);
            high = high.max(value);
        }
    };
    if stacked {
        for category in 0..categories {
            let mut positive = 0.0;
            let mut negative = 0.0;
            for series in &plot.series {
                if let Some(Some(value)) = series.values.get(category) {
                    if *value >= 0.0 {
                        positive += value;
                    } else {
                        negative += value;
                    }
                }
            }
            consider(positive);
            consider(negative);
        }
    } else {
        for series in &plot.series {
            for value in series.values.iter().flatten() {
                consider(*value);
            }
        }
    }
    if !low.is_finite() {
        low = 0.0;
    }
    if !high.is_finite() {
        high = 0.0;
    }
    scale_from_bounds(
        &plot.value_axis,
        low,
        high,
        matches!(grouping, Some(Grouping::PercentStacked)),
        matches!(plot.kind, PlotKind::Scatter { .. }),
    )
}

/// Scale one value axis to data bounds, honouring explicit limits and units.
fn scale_from_bounds(axis: &AxisSpec, low: f64, high: f64, percent: bool, headroom: bool) -> Scale {
    if percent {
        return Scale {
            min: 0.0,
            max: 100.0,
            ticks: (0..=5).map(|index| f64::from(index) * 20.0).collect(),
            percent: true,
            reversed: axis.reversed,
        };
    }
    // Bar and line charts include zero unless the data lies entirely on one
    // side of it; PowerPoint's auto scaling does the same. Scatter charts
    // leave a tenth of the data range as headroom before rounding to ticks.
    let (data_low, data_high) = if headroom && axis.min.is_none() && axis.max.is_none() {
        let pad = (high - low).abs() * 0.1;
        let low = if low.is_finite() {
            (low - pad).min(0.0)
        } else {
            0.0
        };
        let high = if high.is_finite() {
            (high + pad).max(0.0)
        } else {
            0.0
        };
        (low, high)
    } else {
        (
            if low.is_finite() { low.min(0.0) } else { 0.0 },
            if high.is_finite() { high.max(0.0) } else { 0.0 },
        )
    };
    let axis_range = (data_high - data_low).max(0.0);
    let explicit_unit = axis.unit.filter(|unit| unit.is_finite() && *unit > 0.0);
    let step = if let Some(unit) = explicit_unit {
        unit
    } else if axis.max.is_some() && axis.min.is_none() {
        // An explicit upper limit without a major unit: PowerPoint picks the
        // smallest nice unit that divides the span into at most ten ticks.
        let magnitude = 10_f64.powf((axis_range / 10.0).max(f64::MIN_POSITIVE).log10().floor());
        let mut chosen = magnitude * 10.0;
        for factor in [1.0, 2.0, 2.5, 5.0, 10.0] {
            let candidate = factor * magnitude;
            if axis_range / candidate <= 10.0 + 1e-9 {
                chosen = candidate;
                break;
            }
        }
        chosen
    } else {
        nice_step(axis_range)
    };
    let step = if step.is_finite() && step > 0.0 {
        step
    } else {
        1.0
    };
    let min = axis.min.unwrap_or_else(|| (data_low / step).floor() * step);
    let max = axis.max.unwrap_or_else(|| (data_high / step).ceil() * step);
    let max = if max > min + step * 1e-9 {
        max
    } else {
        min + step
    };
    let unit = explicit_unit.unwrap_or(step);
    let unit = if unit.is_finite() && unit > 0.0 {
        unit
    } else {
        1.0
    };
    let count = (((max - min) / unit).round() as i64).clamp(1, 64);
    let ticks = (0..=count).map(|index| max - index as f64 * unit).collect();
    Scale {
        min,
        max,
        ticks,
        percent: false,
        reversed: axis.reversed,
    }
}

/// Scale the horizontal value axis of a scatter chart to its x data.
fn scatter_x_scale(plot: &PlotSpec) -> Scale {
    let low = plot
        .series
        .iter()
        .flat_map(|series| series.x_values.iter().flatten().copied())
        .filter(|value| value.is_finite())
        .fold(f64::INFINITY, f64::min);
    let high = plot
        .series
        .iter()
        .flat_map(|series| series.x_values.iter().flatten().copied())
        .filter(|value| value.is_finite())
        .fold(f64::NEG_INFINITY, f64::max);
    scale_from_bounds(&plot.category_axis, low, high, false, true)
}

/// Look up an accent colour: the colour map's slot first, then the default.
fn accent(ctx: &ParseCtx, index: usize) -> Rgba {
    crate::shape::scheme_color(ctx, &format!("accent{}", index % 6 + 1))
        .unwrap_or(DEFAULT_ACCENTS[index % 6].clone())
}
// --------------------------------------------------------------------------
// Layout and drawing
// --------------------------------------------------------------------------

/// Where a category sits along its category axis.
enum CategoryAxis {
    /// Equal slots, one per category, centred in the plot.
    Slots {
        /// Number of categories.
        count: usize,
    },
    /// Dates along a date axis, positioned by value and clipped to the axis
    /// limits.
    Dates {
        /// The date serial of each category.
        dates: Vec<f64>,
        /// The axis minimum.
        min: f64,
        /// The axis maximum.
        max: f64,
        /// The width of one category in serial days.
        unit: f64,
    },
}

impl CategoryAxis {
    fn count(&self) -> usize {
        match self {
            Self::Slots { count } => *count,
            Self::Dates { dates, .. } => dates.len(),
        }
    }

    /// The centre of category `index` as a fraction of the plot extent; `None`
    /// when the category lies outside a date axis's limits or carries no date.
    fn position(&self, index: usize) -> Option<f64> {
        match self {
            Self::Slots { count } => {
                if *count == 0 || index >= *count {
                    None
                } else {
                    Some((index as f64 + 0.5) / *count as f64)
                }
            }
            Self::Dates {
                dates, min, max, ..
            } => {
                let date = *dates.get(index)?;
                if !date.is_finite() {
                    return None;
                }
                let span = (*max - *min).max(f64::MIN_POSITIVE);
                let fraction = (date - *min) / span;
                if (-1e-6..=1.0 + 1e-6).contains(&fraction) {
                    Some(fraction)
                } else {
                    None
                }
            }
        }
    }

    /// The width of one category as a fraction of the plot extent.
    fn unit(&self) -> f64 {
        match self {
            Self::Slots { count } => {
                if *count == 0 {
                    0.0
                } else {
                    1.0 / *count as f64
                }
            }
            Self::Dates { min, max, unit, .. } => unit / (*max - *min).max(f64::MIN_POSITIVE),
        }
    }
}

/// The category axis a plot is drawn against.
fn category_axis_of(plot: &PlotSpec) -> CategoryAxis {
    let count = plot.categories.len().max(
        plot.series
            .iter()
            .map(|series| series.values.len())
            .max()
            .unwrap_or(0),
    );
    let spec = &plot.category_axis;
    if spec.date && !plot.category_dates.is_empty() {
        let finite: Vec<f64> = plot
            .category_dates
            .iter()
            .copied()
            .filter(|date| date.is_finite())
            .collect();
        if finite.len() >= 2 {
            let min = spec.min.unwrap_or(finite[0]);
            let max = spec.max.unwrap_or(*finite.last().unwrap_or(&finite[0]));
            if max > min {
                let first = finite[0];
                let last = *finite.last().unwrap_or(&first);
                let unit = ((last - first) / (finite.len() - 1) as f64).max(1e-6);
                return CategoryAxis::Dates {
                    dates: plot.category_dates.clone(),
                    min,
                    max,
                    unit,
                };
            }
        }
    }
    CategoryAxis::Slots { count }
}

/// The step between date axis ticks.
enum DateStep {
    Days(f64),
    Months(i64),
}

/// The category-axis tick labels: where they sit along the axis and how they
/// are rotated.
#[derive(Default)]
struct CategoryTicks {
    /// Positions as fractions of the plot extent.
    positions: Vec<f64>,
    labels: Vec<String>,
    /// Rotation in degrees, from the axis `txPr`.
    rotation: f64,
}

/// Lay out the category-axis tick labels: dates on a date axis with a major
/// unit, otherwise the category labels themselves, thinned to fit `available`
/// millimetres.
fn category_ticks(
    plot: &PlotSpec,
    axis: &CategoryAxis,
    base: &TextBase,
    available: f64,
) -> CategoryTicks {
    let spec = &plot.category_axis;
    if !spec.visible {
        return CategoryTicks::default();
    }
    let size = base.style(&spec.props).size;
    if let CategoryAxis::Dates { min, max, .. } = axis
        && let Some(unit) = spec.unit.filter(|unit| unit.is_finite() && *unit > 0.0)
    {
        let step = match spec.major_time_unit.as_deref() {
            Some("years") => DateStep::Months((unit * 12.0).round().max(1.0) as i64),
            Some("months") => DateStep::Months(unit.round().max(1.0) as i64),
            _ => DateStep::Days(unit),
        };
        let format = spec.format.as_deref().unwrap_or("");
        let span = (*max - *min).max(f64::MIN_POSITIVE);
        let mut positions = Vec::new();
        let mut labels = Vec::new();
        let mut serial = *min;
        let mut guard = 0;
        while serial <= *max + 1e-6 && guard < 512 {
            guard += 1;
            positions.push(((serial - *min) / span).clamp(0.0, 1.0));
            labels.push(format_date(serial, format));
            serial = match step {
                DateStep::Months(months) => add_months(serial, months),
                DateStep::Days(days) => serial + days,
            };
        }
        if !positions.is_empty() {
            return CategoryTicks {
                positions,
                labels,
                rotation: spec.label_rotation,
            };
        }
    }
    let count = axis.count();
    let mut entries: Vec<(f64, String)> = Vec::new();
    for index in 0..count {
        if let Some(fraction) = axis.position(index) {
            let label = plot.categories.get(index).cloned().unwrap_or_default();
            entries.push((fraction, label));
        }
    }
    let total: f64 = entries
        .iter()
        .map(|(_, label)| text_width(label, size) + 0.6 * base.size)
        .sum();
    let stride = if total > available && available > 0.0 {
        ((total / available).ceil() as usize).max(1)
    } else {
        1
    };
    CategoryTicks {
        positions: entries.iter().step_by(stride).map(|(f, _)| *f).collect(),
        labels: entries
            .iter()
            .step_by(stride)
            .map(|(_, l)| l.clone())
            .collect(),
        rotation: spec.label_rotation,
    }
}

/// Where the legend sits and how it is arranged.
enum LegendSpot {
    /// A row centred on a point.
    Row {
        /// The centre of the row.
        centre: Point,
    },
    /// A column with its left edge at `x`, starting at `top`.
    Column {
        /// The left edge.
        x: f64,
        /// The top edge.
        top: f64,
    },
}

/// The bands of the frame around the plot.
struct Layout {
    plot: Rect,
    title: Option<Rect>,
    left_title: Option<Rect>,
    bottom_title: Option<Rect>,
    legend: Option<LegendSpot>,
}

/// Lay the chart out in a frame of `extent` millimetres.
fn render(chart: &Chart, extent: Size, ctx: &ParseCtx) -> Vec<ComposedItem> {
    let plot = &chart.plot;
    let width = extent.width.max(1.0);
    let height = extent.height.max(1.0);
    let base = TextBase {
        size: points_to_mm(chart.text.size.unwrap_or(10.0)),
        colour: chart.text.colour.clone().unwrap_or(Rgba::BLACK),
        family: chart
            .text
            .family
            .clone()
            .or_else(|| ctx.theme.as_ref().and_then(|theme| theme.font("+mn-lt")))
            .unwrap_or_else(|| "Calibri".to_owned()),
    };
    let em = base.size;
    let horizontal = matches!(
        plot.kind,
        PlotKind::Bar {
            horizontal: true,
            ..
        }
    );
    let scale = scale_of(plot);
    let scatter_x = plot.kind.is_numeric_x();
    let x_scale = scatter_x.then(|| scatter_x_scale(plot));
    let value_style = base.style(&plot.value_axis.props);
    let category_style = base.style(&plot.category_axis.props);
    let legend_style = chart
        .legend
        .as_ref()
        .map(|legend| base.style(&legend.props));
    let title_runs: Vec<(String, RunStyle)> = chart
        .title
        .as_ref()
        .map(|title| title.resolved(&base))
        .unwrap_or_default();
    let title_size = title_runs
        .iter()
        .map(|(_, style)| style.size)
        .fold(0.0, f64::max);
    let title_align = if chart.title_layout.is_some() {
        Align::Left
    } else {
        Align::Center
    };

    // Tick labels and the category axis.
    let has_value_axis = !plot.kind.is_pie() && !plot.kind.is_radial();
    let tick_labels: Vec<String> = if has_value_axis {
        scale
            .ticks
            .iter()
            .map(|tick| {
                let text = format_number(*tick, plot.value_axis.format.as_deref());
                if scale.percent {
                    format!("{text}%")
                } else {
                    text
                }
            })
            .collect()
    } else {
        Vec::new()
    };
    let category_axis = category_axis_of(plot);
    let x_ticks: Option<CategoryTicks> = x_scale.as_ref().map(|scale| {
        let span = (scale.max - scale.min).max(f64::MIN_POSITIVE);
        CategoryTicks {
            positions: scale
                .ticks
                .iter()
                .map(|tick| {
                    let fraction = ((tick - scale.min) / span).clamp(0.0, 1.0);
                    if scale.reversed {
                        1.0 - fraction
                    } else {
                        fraction
                    }
                })
                .collect(),
            labels: scale
                .ticks
                .iter()
                .map(|tick| format_number(*tick, plot.category_axis.format.as_deref()))
                .collect(),
            rotation: plot.category_axis.label_rotation,
        }
    });
    let show_value_labels = has_value_axis && !tick_labels.is_empty() && plot.value_axis.visible;
    let has_category_positions = match &x_ticks {
        Some(ticks) => !ticks.labels.is_empty(),
        None => category_axis.count() > 0,
    };
    let show_category_labels =
        has_value_axis && plot.category_axis.visible && has_category_positions;
    let rotated_labels = (plot.category_axis.label_rotation.abs() - 90.0).abs() < 1.0;

    // Axis titles.
    let left_title_runs = if horizontal {
        plot.category_axis
            .title
            .as_ref()
            .map(|title| (title.resolved(&base), plot.category_axis.title_layout))
    } else {
        plot.value_axis
            .title
            .as_ref()
            .map(|title| (title.resolved(&base), plot.value_axis.title_layout))
    };
    let bottom_title_runs = if horizontal {
        plot.value_axis
            .title
            .as_ref()
            .map(|title| (title.resolved(&base), plot.value_axis.title_layout))
    } else {
        plot.category_axis
            .title
            .as_ref()
            .map(|title| (title.resolved(&base), plot.category_axis.title_layout))
    };
    let extent_of = |runs: &Option<ResolvedTitle>| -> f64 {
        runs.as_ref()
            .map(|(runs, _)| {
                line_height(runs.iter().map(|(_, style)| style.size).fold(0.0, f64::max))
            })
            .unwrap_or(0.0)
    };
    let left_title_height = extent_of(&left_title_runs);
    let bottom_title_height = extent_of(&bottom_title_runs);
    // Label extents.
    let left_labels_width = if horizontal {
        if show_category_labels {
            plot.categories
                .iter()
                .map(|label| text_width(label, category_style.size))
                .fold(0.0, f64::max)
        } else {
            0.0
        }
    } else if show_value_labels {
        tick_labels
            .iter()
            .map(|label| text_width(label, value_style.size))
            .fold(0.0, f64::max)
    } else {
        0.0
    };
    let bottom_label_height = if horizontal {
        if show_value_labels {
            line_height(value_style.size)
        } else {
            0.0
        }
    } else if show_category_labels {
        if rotated_labels && !scatter_x {
            plot.categories
                .iter()
                .map(|label| text_width(label, category_style.size))
                .fold(0.0, f64::max)
        } else {
            line_height(category_style.size)
        }
    } else {
        0.0
    };

    // Legend geometry.
    let legend_entries = legend_entries(chart, ctx);
    let legend_size = legend_style.as_ref().map(|style| style.size).unwrap_or(em);
    let legend_line = line_height(legend_size);
    let legend_row_width = legend_entries
        .iter()
        .map(|(name, _)| 0.54 * legend_size + 0.37 * legend_size + text_width(name, legend_size))
        .sum::<f64>()
        + 0.97 * legend_size * legend_entries.len().saturating_sub(1) as f64;
    let legend_column_width = legend_entries
        .iter()
        .map(|(name, _)| 0.54 * legend_size + 0.37 * legend_size + text_width(name, legend_size))
        .fold(0.0, f64::max);
    let legend_position = chart.legend.as_ref().map(|legend| legend.position);
    let legend_manual = chart.legend_layout.is_some();
    let legend_vertical = !legend_manual
        && matches!(
            legend_position,
            Some(LegendPosition::Left | LegendPosition::Right)
        );

    // Top band: gap, optional title, optional top legend.
    let mut top = 0.87 * em;
    let title_band = chart.title.as_ref().map(|_| {
        let title_height = line_height(title_size);
        let rect = Rect::new(0.0, top, width, title_height);
        top += title_height + 0.5 * em;
        rect
    });
    let mut legend_spot = None;
    if !legend_manual && legend_position == Some(LegendPosition::Top) {
        legend_spot = Some(LegendSpot::Row {
            centre: Point::new(width / 2.0, top + legend_line / 2.0),
        });
        top += legend_line + 0.45 * em;
    }
    let plot_top = top;

    // Bottom band, stacked from the frame bottom upwards.
    let mut bottom = height - 0.5 * em;
    if !legend_manual && legend_position == Some(LegendPosition::Bottom) {
        bottom -= legend_line;
        legend_spot = Some(LegendSpot::Row {
            centre: Point::new(width / 2.0, bottom + legend_line / 2.0),
        });
        bottom -= 0.45 * em;
    }
    if bottom_title_height > 0.0 {
        bottom -= bottom_title_height + 0.3 * em;
    }
    if show_category_labels || show_value_labels {
        bottom -= if rotated_labels {
            0.5 * em + bottom_label_height
        } else {
            0.7 * em + bottom_label_height
        };
    }
    let plot_bottom = bottom;

    // Left and right bands.
    let mut left = 0.4 * em;
    if left_title_height > 0.0 {
        left += left_title_height + 0.3 * em;
    }
    if left_labels_width > 0.0 {
        left += left_labels_width + 0.9 * em;
    }
    let mut right = width - 0.63 * em;
    if legend_vertical {
        match legend_position {
            Some(LegendPosition::Left) => {
                legend_spot = Some(LegendSpot::Column {
                    x: 0.4 * em,
                    top: plot_top,
                });
                left += legend_column_width + 0.45 * em;
            }
            _ => {
                legend_spot = Some(LegendSpot::Column {
                    x: right - legend_column_width,
                    top: plot_top,
                });
                right -= legend_column_width + 0.45 * em;
            }
        }
    }

    // The plot rectangle: the chart's manual layout, or the auto layout.
    let plot_rect = match chart.plot_layout {
        Some((x, y, w, h)) => Rect::new(
            x * width,
            y * height,
            (w * width).max(0.5),
            (h * height).max(0.5),
        ),
        None => Rect::new(
            left,
            plot_top,
            (right - left).max(1.0),
            (plot_bottom - plot_top).max(1.0),
        ),
    };

    // Axis title rectangles: placed relative to the plot and the labels, or
    // where the axis title's manual layout puts them.
    let left_title_rect = left_title_runs.as_ref().map(|(_, title)| {
        let title_height = left_title_height;
        if let Some((x, _)) = *title {
            Rect::new(x * width, plot_rect.y, title_height, plot_rect.height)
        } else {
            let label_gap = if left_labels_width > 0.0 {
                left_labels_width + 0.9 * em
            } else {
                0.0
            };
            Rect::new(
                plot_rect.x - label_gap - 0.3 * em - title_height,
                plot_rect.y,
                title_height,
                plot_rect.height,
            )
        }
    });
    let bottom_title_rect = bottom_title_runs.as_ref().map(|(runs, title)| {
        let title_height = bottom_title_height;
        if let Some((x, y)) = *title {
            let text: String = runs.iter().map(|(text, _)| text.as_str()).collect();
            let size = runs.iter().map(|(_, style)| style.size).fold(0.0, f64::max);
            let box_width = (text_width(text.trim(), size) + 0.6 * em).max(1.0);
            Rect::new(
                x * width - box_width / 2.0,
                y * height,
                box_width,
                title_height,
            )
        } else {
            let label_gap = if bottom_label_height > 0.0 {
                bottom_label_height + if rotated_labels { 0.5 * em } else { 0.7 * em }
            } else {
                0.0
            };
            Rect::new(
                plot_rect.x,
                plot_rect.bottom() + label_gap + 0.3 * em,
                plot_rect.width,
                title_height,
            )
        }
    });

    let layout = Layout {
        plot: plot_rect,
        title: if chart.title_layout.is_some() {
            None
        } else {
            title_band
        },
        left_title: left_title_rect,
        bottom_title: bottom_title_rect,
        legend: legend_spot,
    };

    let ticks = if has_value_axis {
        if let Some(ticks) = x_ticks {
            ticks
        } else {
            category_ticks(
                plot,
                &category_axis,
                &base,
                if horizontal {
                    plot_rect.height
                } else {
                    plot_rect.width
                },
            )
        }
    } else {
        CategoryTicks::default()
    };

    let mut items: Vec<ComposedItem> = Vec::new();

    // Chart area and plot area backgrounds.
    if let Some(ref fill) = chart.area_fill {
        items.push(rectangle(
            Rect::new(0.0, 0.0, width, height),
            Some(fill.clone()),
            chart.area_line.clone(),
        ));
    }
    if let Some(ref fill) = plot.plot_fill {
        items.push(rectangle(
            plot_rect,
            Some(fill.clone()),
            plot.plot_line.clone(),
        ));
    } else if let Some(ref stroke) = plot.plot_line {
        items.push(stroked_rect_outline(plot_rect, stroke.clone()));
    }

    // Title.
    if let Some((x, y)) = chart.title_layout {
        if !title_runs.is_empty() {
            let rect = Rect::new(
                x * width,
                y * height,
                (width - x * width).max(1.0),
                line_height(title_size),
            );
            items.push(runs_block(
                &title_runs,
                title_align,
                VerticalAlign::Top,
                rect,
            ));
        }
    } else if let (Some(band), false) = (layout.title, title_runs.is_empty()) {
        items.push(runs_block(
            &title_runs,
            title_align,
            VerticalAlign::Center,
            band,
        ));
    }

    // Axis titles. The left one is rotated a quarter turn (reading upwards).
    if let (Some(band), Some((runs, _))) = (layout.left_title, &left_title_runs) {
        let mut list = runs.clone();
        if list.is_empty() {
            list.push((String::new(), value_style.clone()));
        }
        let box_width = band.height;
        let box_height = band.width;
        let centre = band.center();
        let item = runs_block(
            &list,
            Align::Center,
            VerticalAlign::Center,
            Rect::new(0.0, 0.0, box_width, box_height),
        );
        if let ComposedItem::Shape(mut shape) = item {
            shape.transform = Matrix::translate(-box_width / 2.0, -box_height / 2.0)
                .then(Matrix::rotate(-std::f64::consts::FRAC_PI_2))
                .then(Matrix::translate(centre.x, centre.y));
            items.push(ComposedItem::Shape(shape));
        }
    }
    if let (Some(band), Some((runs, _))) = (layout.bottom_title, &bottom_title_runs) {
        let mut list = runs.clone();
        if list.is_empty() {
            list.push((String::new(), value_style.clone()));
        }
        items.push(runs_block(
            &list,
            Align::Center,
            VerticalAlign::Center,
            band,
        ));
    }

    // Legend.
    if let Some(style) = legend_style.as_ref()
        && !legend_entries.is_empty()
    {
        let swatch = 0.54 * legend_size;
        if let Some((x, y, w, h)) = chart.legend_layout {
            let box_rect = Rect::new(
                x * width,
                y * height,
                (w * width).max(1.0),
                (h * height).max(1.0),
            );
            let pitch = legend_line + 0.5 * legend_size;
            let rows = ((((box_rect.height - legend_line).max(0.0)) / pitch).floor() as usize + 1)
                .max(1)
                .min(legend_entries.len());
            let columns = legend_entries.len().div_ceil(rows);
            let column_width = box_rect.width / columns as f64;
            for (index, (name, colour)) in legend_entries.iter().enumerate() {
                let row = index / columns;
                let column = index % columns;
                let entry_x = box_rect.x + column as f64 * column_width;
                let top = box_rect.y + row as f64 * pitch;
                legend_entry(
                    &mut items,
                    name,
                    colour.clone(),
                    entry_x,
                    top,
                    style,
                    swatch,
                    (column_width - swatch - 0.37 * legend_size).max(1.0),
                );
            }
        } else if let Some(spot) = layout.legend.as_ref() {
            match spot {
                LegendSpot::Row { centre } => {
                    let mut cursor = Point::new(
                        centre.x - legend_row_width / 2.0,
                        centre.y - legend_line / 2.0,
                    );
                    for (name, colour) in &legend_entries {
                        legend_entry(
                            &mut items,
                            name,
                            colour.clone(),
                            cursor.x,
                            cursor.y,
                            style,
                            swatch,
                            text_width(name, legend_size) + 0.5 * em,
                        );
                        cursor.x = cursor.x
                            + swatch
                            + 0.37 * legend_size
                            + text_width(name, legend_size)
                            + 0.97 * legend_size;
                    }
                }
                LegendSpot::Column { x, top } => {
                    let mut cursor = Point::new(*x, *top);
                    for (name, colour) in &legend_entries {
                        legend_entry(
                            &mut items,
                            name,
                            colour.clone(),
                            cursor.x,
                            cursor.y,
                            style,
                            swatch,
                            text_width(name, legend_size) + 0.5 * em,
                        );
                        cursor.y += legend_line + 0.3 * em;
                    }
                }
            }
        }
    }

    // The plot itself.
    match &plot.kind {
        PlotKind::Bar {
            horizontal: true,
            grouping,
        } => draw_bars(
            &mut items,
            plot,
            &layout,
            &scale,
            true,
            *grouping,
            &category_axis,
            &base,
            ctx,
        ),
        PlotKind::Bar {
            horizontal: false,
            grouping,
        } => draw_bars(
            &mut items,
            plot,
            &layout,
            &scale,
            false,
            *grouping,
            &category_axis,
            &base,
            ctx,
        ),
        PlotKind::Line { grouping } => {
            draw_lines(
                &mut items,
                plot,
                &layout,
                &scale,
                *grouping,
                &category_axis,
                &base,
                ctx,
            );
        }
        PlotKind::Area { grouping } => {
            draw_areas(
                &mut items,
                plot,
                &layout,
                &scale,
                *grouping,
                &category_axis,
                &base,
                ctx,
            );
        }
        PlotKind::Stock => {
            draw_stock(
                &mut items,
                plot,
                &layout,
                &scale,
                &category_axis,
                &base,
                ctx,
            );
        }
        PlotKind::Scatter { .. } => {
            draw_scatter(
                &mut items,
                plot,
                &layout,
                &scale,
                x_scale.as_ref().expect("scatter charts have an x scale"),
                &base,
                ctx,
            );
        }
        PlotKind::Bubble => {
            draw_bubble(
                &mut items,
                plot,
                &layout,
                &scale,
                x_scale.as_ref().expect("bubble charts have an x scale"),
                &base,
                ctx,
            );
        }
        PlotKind::Radar { style } => {
            draw_radar(
                &mut items,
                plot,
                &layout,
                &scale,
                *style,
                &category_axis,
                &base,
                ctx,
            );
        }
        PlotKind::Surface => {
            draw_surface(&mut items, plot, &layout, &scale, ctx);
        }
        PlotKind::Pie => draw_pie(&mut items, plot, &layout, &base, ctx),
        PlotKind::OfPie => draw_of_pie(&mut items, plot, &layout, &base, ctx),
    }

    // Grid lines, axis lines and labels.
    if has_value_axis {
        draw_axes(
            &mut items,
            plot,
            &layout,
            &scale,
            &ticks,
            &tick_labels,
            &value_style,
            &category_style,
            &base,
            horizontal,
        );
    }
    items
}

/// One legend entry: its colour swatch and its label.
#[allow(clippy::too_many_arguments)]
fn legend_entry(
    items: &mut Vec<ComposedItem>,
    name: &str,
    colour: Rgba,
    x: f64,
    top: f64,
    style: &RunStyle,
    swatch: f64,
    label_width: f64,
) {
    let line = line_height(style.size);
    let swatch_rect = Rect::new(x, top + (line - swatch) / 2.0, swatch, swatch);
    items.push(rectangle(swatch_rect, Some(colour), None));
    let label_x = swatch_rect.right() + 0.37 * style.size;
    items.push(runs_block(
        &[(name.to_owned(), style.clone())],
        Align::Left,
        VerticalAlign::Center,
        Rect::new(label_x, top, label_width, line),
    ));
}

fn stroked_rect_outline(rect: Rect, stroke: (Rgba, f64)) -> ComposedItem {
    let mut builder = PathBuilder::new();
    builder.move_to(Point::new(rect.x, rect.y));
    builder.line_to(Point::new(rect.right(), rect.y));
    builder.line_to(Point::new(rect.right(), rect.bottom()));
    builder.line_to(Point::new(rect.x, rect.bottom()));
    builder.close();
    let path = builder.into_path();
    stroked_path(path, stroke)
}

/// The legend's entries: series names for bars and lines, categories for pies.
fn legend_entries(chart: &Chart, ctx: &ParseCtx) -> Vec<(String, Rgba)> {
    if chart.plot.kind.is_pie() {
        let first = &chart.plot.series[0];
        return chart
            .plot
            .categories
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let colour = first
                    .point_fills
                    .get(index)
                    .and_then(|colour| colour.clone())
                    .or(first.fill.clone())
                    .unwrap_or_else(|| accent(ctx, index));
                (name.clone(), colour)
            })
            .collect();
    }
    chart
        .plot
        .series
        .iter()
        .enumerate()
        .map(|(index, series)| {
            let colour = match chart.plot.kind {
                PlotKind::Line { .. }
                | PlotKind::Area { .. }
                | PlotKind::Stock
                | PlotKind::Scatter { .. }
                | PlotKind::Bubble
                | PlotKind::Radar { .. }
                | PlotKind::Surface => series
                    .line
                    .clone()
                    .map(|(colour, _)| colour)
                    .or(series.fill.clone())
                    .unwrap_or_else(|| accent(ctx, index)),
                _ => series.fill.clone().unwrap_or_else(|| accent(ctx, index)),
            };
            (series.name.clone(), colour)
        })
        .collect()
}

// --------------------------------------------------------------------------
// Drawing the plots
// --------------------------------------------------------------------------

/// The position of a value along the plot's value axis.
fn value_position(scale: &Scale, plot: &Rect, horizontal: bool, value: f64) -> f64 {
    let span = (scale.max - scale.min).max(f64::MIN_POSITIVE);
    let fraction = (value - scale.min) / span;
    let fraction = if scale.reversed {
        1.0 - fraction
    } else {
        fraction
    };
    if horizontal {
        plot.x + fraction * plot.width
    } else {
        plot.bottom() - fraction * plot.height
    }
}

/// Clamp a value to the value axis's limits, for drawing a bar or line point
/// inside the plot.
fn clamped(scale: &Scale, value: f64) -> f64 {
    value.clamp(scale.min, scale.max)
}

/// The text of a data label, one string per line.
fn label_text(
    labels: &LabelSpec,
    series_name: &str,
    category: usize,
    categories: &[String],
    value: f64,
    percent_value: f64,
) -> Vec<String> {
    let mut parts = Vec::new();
    if labels.series && !series_name.is_empty() {
        parts.push(series_name.to_owned());
    }
    if labels.category {
        parts.push(categories.get(category).cloned().unwrap_or_default());
    }
    if labels.value {
        parts.push(format_number(value, labels.format.as_deref()));
    }
    if labels.percent {
        parts.push(format!("{}%", format_number(percent_value, Some("0"))));
    }
    parts
}

/// A data label centred on a point.
fn label_items(parts: &[String], style: &RunStyle, centre: Point) -> Vec<ComposedItem> {
    if parts.is_empty() {
        return Vec::new();
    }
    let paragraphs: Vec<Paragraph> = parts
        .iter()
        .map(|part| paragraph_of(&[(part.clone(), style.clone())], Align::Center))
        .collect();
    let width = parts
        .iter()
        .map(|part| text_width(part, style.size))
        .fold(0.0, f64::max)
        + 0.6 * style.size;
    let height = line_height(style.size) * parts.len() as f64;
    vec![block_of(
        paragraphs,
        VerticalAlign::Center,
        Rect::new(
            centre.x - width / 2.0,
            centre.y - height / 2.0,
            width,
            height,
        ),
    )]
}

#[allow(clippy::too_many_arguments)]
fn draw_bars(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    horizontal: bool,
    grouping: Grouping,
    categories: &CategoryAxis,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let series_count = plot.series.len();
    let count = categories.count();
    if series_count == 0 || count == 0 {
        return;
    }
    let unit = categories.unit();
    if unit.is_nan() || unit <= 0.0 {
        return;
    }
    let stacked = !matches!(grouping, Grouping::Standard);
    // Bars narrower than a hairline at normal screen resolution leave no
    // visible gap: close the sub-pixel gap so the plot reads as the solid
    // colour band PowerPoint draws instead of a pale hatch.
    let slot_mm = if horizontal {
        unit * rect.height
    } else {
        unit * rect.width
    };
    let dense = slot_mm < 0.2;
    let gap = if dense {
        0.0
    } else {
        plot.gap_width.max(0.0) / 100.0
    };
    // Bar width and cluster offset as fractions of the plot extent.
    let (mut bar_unit, mut offset) = if stacked {
        (unit / (1.0 + gap), 0.0)
    } else {
        let width = unit / (series_count as f64 + gap);
        (width, gap * width / 2.0)
    };
    if dense {
        // Overlap sub-pixel bars slightly so adjacent bars of the same colour
        // rasterize as one solid band instead of a pale hatch of seams.
        let along = if horizontal { rect.height } else { rect.width };
        bar_unit = bar_unit.max(0.22 / along.max(1.0));
        offset = 0.0;
    }

    // Totals for percent-stacked bars.
    let mut positive_totals = vec![0.0_f64; count];
    let mut negative_totals = vec![0.0_f64; count];
    if matches!(grouping, Grouping::PercentStacked) {
        for series in &plot.series {
            for (category, value) in series.values.iter().enumerate() {
                if let Some(value) = value
                    && category < count
                {
                    if *value >= 0.0 {
                        positive_totals[category] += value;
                    } else {
                        negative_totals[category] += value;
                    }
                }
            }
        }
    }

    // The running stack total of each category, across the series.
    let mut positive_cursors = vec![0.0_f64; count];
    let mut negative_cursors = vec![0.0_f64; count];
    for (series_index, series) in plot.series.iter().enumerate() {
        let colour = series
            .fill
            .clone()
            .unwrap_or_else(|| accent(ctx, series_index));
        let labels = series.labels.clone().or_else(|| plot.labels.clone());
        for category in 0..count {
            let Some(fraction) = categories.position(category) else {
                continue;
            };
            let Some(Some(value)) = series.values.get(category).copied() else {
                continue;
            };
            let colour = series
                .point_fills
                .get(category)
                .and_then(|colour| colour.clone())
                .unwrap_or_else(|| {
                    if plot.vary_colours {
                        accent(ctx, category)
                    } else {
                        colour.clone()
                    }
                });
            let percent_value = if matches!(grouping, Grouping::PercentStacked) {
                let total = if value >= 0.0 {
                    positive_totals[category]
                } else {
                    negative_totals[category]
                };
                if total.abs() < f64::MIN_POSITIVE {
                    0.0
                } else {
                    value / total * 100.0
                }
            } else {
                value
            };
            let previous = if value >= 0.0 {
                positive_cursors[category]
            } else {
                negative_cursors[category]
            };
            let next = if stacked {
                previous + percent_value
            } else {
                percent_value
            };
            if stacked {
                if value >= 0.0 {
                    positive_cursors[category] = next;
                } else {
                    negative_cursors[category] = next;
                }
            }
            let (from, to) = if stacked {
                (previous, next)
            } else {
                (0.0, percent_value)
            };
            let along_from = value_position(scale, &rect, horizontal, clamped(scale, from));
            let along_to = value_position(scale, &rect, horizontal, clamped(scale, to));
            let across_from = if stacked {
                fraction - bar_unit / 2.0
            } else {
                fraction - unit / 2.0 + offset + series_index as f64 * bar_unit
            };
            let across_width = bar_unit;
            let bar = if horizontal {
                // Categories run bottom-up; the series of a cluster run
                // top-down within their slot.
                let top = rect.bottom() - (across_from + across_width) * rect.height;
                Rect::new(
                    along_from.min(along_to),
                    top,
                    (along_to - along_from).abs(),
                    across_width * rect.height,
                )
            } else {
                Rect::new(
                    rect.x + across_from * rect.width,
                    along_from.min(along_to),
                    across_width * rect.width,
                    (along_to - along_from).abs(),
                )
            };
            if bar.width > 0.0 && bar.height > 0.0 {
                items.push(rectangle(bar, Some(colour), None));
            }
            if let Some(labels) = &labels
                && labels.shown()
            {
                let style = base.style(&labels.props);
                let parts = label_text(
                    labels,
                    &series.name,
                    category,
                    &plot.categories,
                    value,
                    percent_value,
                );
                let height = line_height(style.size) * parts.len() as f64;
                let centre = if stacked {
                    bar.center()
                } else if horizontal {
                    let width = text_width(&parts.join(" "), style.size);
                    Point::new(
                        if value >= 0.0 {
                            bar.right() + 0.4 * style.size + width / 2.0
                        } else {
                            bar.x - 0.4 * style.size - width / 2.0
                        },
                        bar.y + bar.height / 2.0,
                    )
                } else {
                    Point::new(
                        bar.x + bar.width / 2.0,
                        if value >= 0.0 {
                            bar.y - 0.2 * style.size - height / 2.0
                        } else {
                            bar.bottom() + 0.2 * style.size + height / 2.0
                        },
                    )
                };
                items.extend(label_items(&parts, &style, centre));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_lines(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    grouping: Grouping,
    categories: &CategoryAxis,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let count = categories.count();
    if count == 0 {
        return;
    }
    let stacked = !matches!(grouping, Grouping::Standard);
    let mut positive_cursors = vec![0.0_f64; count];
    let mut negative_cursors = vec![0.0_f64; count];
    let mut positive_totals = vec![0.0_f64; count];
    let mut negative_totals = vec![0.0_f64; count];
    if matches!(grouping, Grouping::PercentStacked) {
        for series in &plot.series {
            for (category, value) in series.values.iter().enumerate() {
                if let Some(value) = value
                    && category < count
                {
                    if *value >= 0.0 {
                        positive_totals[category] += value;
                    } else {
                        negative_totals[category] += value;
                    }
                }
            }
        }
    }
    for (series_index, series) in plot.series.iter().enumerate() {
        let colour = series
            .line
            .clone()
            .map(|(colour, _)| colour)
            .unwrap_or_else(|| {
                series
                    .fill
                    .clone()
                    .unwrap_or_else(|| accent(ctx, series_index))
            });
        let width = series
            .line
            .clone()
            .map(|(_, width)| width)
            .unwrap_or_else(|| points_to_mm(2.25));
        let labels = series.labels.clone().or_else(|| plot.labels.clone());
        let mut builder = PathBuilder::new();
        let mut started = false;
        let mut marker_points: Vec<Point> = Vec::new();
        for category in 0..count {
            let Some(fraction) = categories.position(category) else {
                started = false;
                continue;
            };
            let Some(Some(value)) = series.values.get(category).copied() else {
                started = false;
                continue;
            };
            let percent_value = if matches!(grouping, Grouping::PercentStacked) {
                let total = if value >= 0.0 {
                    positive_totals[category]
                } else {
                    negative_totals[category]
                };
                if total.abs() < f64::MIN_POSITIVE {
                    0.0
                } else {
                    value / total * 100.0
                }
            } else {
                value
            };
            let display = if stacked {
                let previous = if value >= 0.0 {
                    positive_cursors[category]
                } else {
                    negative_cursors[category]
                };
                let next = previous + percent_value;
                if value >= 0.0 {
                    positive_cursors[category] = next;
                } else {
                    negative_cursors[category] = next;
                }
                next
            } else {
                value
            };
            let x = rect.x + fraction * rect.width;
            let y = value_position(scale, &rect, false, clamped(scale, display));
            marker_points.push(Point::new(x, y));
            if started {
                builder.line_to(Point::new(x, y));
            } else {
                builder.move_to(Point::new(x, y));
                started = true;
            }
            if let Some(labels) = &labels
                && labels.shown()
            {
                let style = base.style(&labels.props);
                let parts = label_text(
                    labels,
                    &series.name,
                    category,
                    &plot.categories,
                    value,
                    percent_value,
                );
                let height = line_height(style.size) * parts.len() as f64;
                let centre = Point::new(x, y - 0.2 * style.size - height / 2.0);
                items.extend(label_items(&parts, &style, centre));
            }
        }
        let path = builder.into_path();
        if !path.is_empty() {
            items.push(stroked_path(path, (colour.clone(), width)));
        }
        if let Some(marker) = &series.marker {
            for point in marker_points {
                push_marker(items, point, marker, colour.clone());
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_areas(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    grouping: Grouping,
    categories: &CategoryAxis,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let count = categories.count();
    if count == 0 {
        return;
    }
    let stacked = !matches!(grouping, Grouping::Standard);
    let mut positive_cursors = vec![0.0_f64; count];
    let mut negative_cursors = vec![0.0_f64; count];
    let mut positive_totals = vec![0.0_f64; count];
    let mut negative_totals = vec![0.0_f64; count];
    if matches!(grouping, Grouping::PercentStacked) {
        for series in &plot.series {
            for (category, value) in series.values.iter().enumerate() {
                if let Some(value) = value
                    && category < count
                {
                    if *value >= 0.0 {
                        positive_totals[category] += value;
                    } else {
                        negative_totals[category] += value;
                    }
                }
            }
        }
    }
    for (series_index, series) in plot.series.iter().enumerate() {
        let colour = series
            .fill
            .clone()
            .unwrap_or_else(|| accent(ctx, series_index));
        let line = series
            .line
            .clone()
            .unwrap_or((colour.clone(), points_to_mm(1.0)));
        let labels = series.labels.clone().or_else(|| plot.labels.clone());
        let mut run: Vec<(f64, f64, f64, usize, f64, f64)> = Vec::new();
        let flush = |items: &mut Vec<ComposedItem>,
                     run: &mut Vec<(f64, f64, f64, usize, f64, f64)>,
                     labels: &Option<LabelSpec>| {
            if run.is_empty() {
                return;
            }
            let mut area = PathBuilder::new();
            let first = run[0];
            let y_of = |value: f64| value_position(scale, &rect, false, clamped(scale, value));
            area.move_to(Point::new(rect.x + first.0 * rect.width, y_of(first.1)));
            for point in run.iter() {
                area.line_to(Point::new(rect.x + point.0 * rect.width, y_of(point.2)));
            }
            for point in run.iter().rev() {
                area.line_to(Point::new(rect.x + point.0 * rect.width, y_of(point.1)));
            }
            area.close();
            items.push(filled_path(area.into_path(), colour.clone()));
            let mut top = PathBuilder::new();
            for (index, point) in run.iter().enumerate() {
                let p = Point::new(rect.x + point.0 * rect.width, y_of(point.2));
                if index == 0 {
                    top.move_to(p);
                } else {
                    top.line_to(p);
                }
            }
            let top = top.into_path();
            if !top.is_empty() {
                items.push(stroked_path(top, line.clone()));
            }
            if let Some(labels) = labels
                && labels.shown()
            {
                for point in run.iter() {
                    let style = base.style(&labels.props);
                    let parts = label_text(
                        labels,
                        &series.name,
                        point.3,
                        &plot.categories,
                        point.4,
                        point.5,
                    );
                    let height = line_height(style.size) * parts.len() as f64;
                    let centre = Point::new(
                        rect.x + point.0 * rect.width,
                        y_of(point.2) - 0.2 * style.size - height / 2.0,
                    );
                    items.extend(label_items(&parts, &style, centre));
                }
            }
            run.clear();
        };
        for category in 0..count {
            let Some(fraction) = categories.position(category) else {
                flush(items, &mut run, &labels);
                continue;
            };
            let Some(Some(value)) = series.values.get(category).copied() else {
                flush(items, &mut run, &labels);
                continue;
            };
            let percent_value = if matches!(grouping, Grouping::PercentStacked) {
                let total = if value >= 0.0 {
                    positive_totals[category]
                } else {
                    negative_totals[category]
                };
                if total.abs() < f64::MIN_POSITIVE {
                    0.0
                } else {
                    value / total * 100.0
                }
            } else {
                value
            };
            let previous = if value >= 0.0 {
                positive_cursors[category]
            } else {
                negative_cursors[category]
            };
            let next = if stacked {
                previous + percent_value
            } else {
                percent_value
            };
            if stacked {
                if value >= 0.0 {
                    positive_cursors[category] = next;
                } else {
                    negative_cursors[category] = next;
                }
            }
            let from = if stacked { previous } else { 0.0 };
            run.push((fraction, from, next, category, value, percent_value));
        }
        flush(items, &mut run, &labels);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_stock(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    categories: &CategoryAxis,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    draw_lines(
        items,
        plot,
        layout,
        scale,
        Grouping::Standard,
        categories,
        base,
        ctx,
    );
    let rect = layout.plot;
    for category in 0..categories.count() {
        let Some(fraction) = categories.position(category) else {
            continue;
        };
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        for series in &plot.series {
            if let Some(Some(value)) = series.values.get(category)
                && value.is_finite()
            {
                low = low.min(*value);
                high = high.max(*value);
            }
        }
        if !low.is_finite() || !high.is_finite() {
            continue;
        }
        let x = rect.x + fraction * rect.width;
        let top = value_position(scale, &rect, false, clamped(scale, high));
        let bottom = value_position(scale, &rect, false, clamped(scale, low));
        items.push(stroked_path(
            line_path(Point::new(x, top), Point::new(x, bottom)),
            (Rgba::BLACK, points_to_mm(0.75)),
        ));
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_bubble(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    y_scale: &Scale,
    x_scale: &Scale,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let x_span = (x_scale.max - x_scale.min).max(f64::MIN_POSITIVE);
    let y_span = (y_scale.max - y_scale.min).max(f64::MIN_POSITIVE);
    let point_of = |x: f64, y: f64| -> Option<Point> {
        let mut x_fraction = (x - x_scale.min) / x_span;
        let mut y_fraction = (y - y_scale.min) / y_span;
        if !(0.0..=1.0).contains(&x_fraction) || !(0.0..=1.0).contains(&y_fraction) {
            return None;
        }
        if x_scale.reversed {
            x_fraction = 1.0 - x_fraction;
        }
        if y_scale.reversed {
            y_fraction = 1.0 - y_fraction;
        }
        Some(Point::new(
            rect.x + x_fraction * rect.width,
            rect.bottom() - y_fraction * rect.height,
        ))
    };
    let max_bubble = plot
        .series
        .iter()
        .flat_map(|series| series.bubble_sizes.iter().flatten().copied())
        .filter(|value| value.is_finite() && *value > 0.0)
        .fold(0.0_f64, f64::max);
    let min_dimension = rect.width.min(rect.height);
    let base_radius = min_dimension * 0.035;
    let max_radius = min_dimension * 0.16;
    for (series_index, series) in plot.series.iter().enumerate() {
        let colour = series
            .fill
            .clone()
            .unwrap_or_else(|| accent(ctx, series_index));
        let labels = series.labels.clone().or_else(|| plot.labels.clone());
        for (index, y) in series.values.iter().enumerate() {
            let (Some(y), Some(Some(x))) = (y, series.x_values.get(index)) else {
                continue;
            };
            let Some(point) = point_of(*x, *y) else {
                continue;
            };
            let size = series
                .bubble_sizes
                .get(index)
                .copied()
                .flatten()
                .unwrap_or(0.0);
            let fraction = if max_bubble > 0.0 && size > 0.0 {
                (size / max_bubble).sqrt().clamp(0.0, 1.0)
            } else {
                0.0
            };
            let radius = base_radius + fraction * (max_radius - base_radius);
            let colour = series
                .point_fills
                .get(index)
                .and_then(|colour| colour.clone())
                .unwrap_or(colour.clone());
            items.push(filled_path(circle_path(point, radius), colour.clone()));
            if let Some(marker) = &series.marker {
                push_marker(items, point, marker, colour);
            }
            if let Some(labels) = &labels
                && labels.shown()
            {
                let style = base.style(&labels.props);
                let parts = label_text(labels, &series.name, index, &plot.categories, *y, *y);
                let height = line_height(style.size) * parts.len() as f64;
                let centre =
                    Point::new(point.x, point.y - radius - 0.2 * style.size - height / 2.0);
                items.extend(label_items(&parts, &style, centre));
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_radar(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    style: RadarStyle,
    categories: &CategoryAxis,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let count = categories.count();
    if count == 0 {
        return;
    }
    let centre = rect.center();
    let radius = rect.width.min(rect.height) * 0.42;
    if radius <= 0.0 {
        return;
    }
    let angle_of = |index: usize| {
        -std::f64::consts::FRAC_PI_2 + std::f64::consts::TAU * index as f64 / count as f64
    };
    let ring = |fraction: f64| -> Path {
        let mut builder = PathBuilder::new();
        for index in 0..count {
            let angle = angle_of(index);
            let point = Point::new(
                centre.x + radius * fraction * angle.cos(),
                centre.y + radius * fraction * angle.sin(),
            );
            if index == 0 {
                builder.move_to(point);
            } else {
                builder.line_to(point);
            }
        }
        builder.close();
        builder.into_path()
    };
    let grid_colour = plot
        .value_axis
        .grid_colour
        .clone()
        .unwrap_or_else(|| Rgba::new(160, 160, 160, 255));
    let grid_stroke = (grid_colour, points_to_mm(0.5));
    for fraction in [0.25, 0.5, 0.75, 1.0] {
        items.push(stroked_path(ring(fraction), grid_stroke.clone()));
    }
    for index in 0..count {
        let angle = angle_of(index);
        items.push(stroked_path(
            line_path(
                centre,
                Point::new(
                    centre.x + radius * angle.cos(),
                    centre.y + radius * angle.sin(),
                ),
            ),
            grid_stroke.clone(),
        ));
    }
    let category_style = base.style(&plot.category_axis.props);
    for index in 0..count {
        let label = plot.categories.get(index).cloned().unwrap_or_default();
        if label.is_empty() {
            continue;
        }
        let angle = angle_of(index);
        let point = Point::new(
            centre.x + radius * 1.12 * angle.cos(),
            centre.y + radius * 1.12 * angle.sin(),
        );
        let width = text_width(&label, category_style.size) + 0.6 * base.size;
        let height = line_height(category_style.size);
        items.push(runs_block(
            &[(label, category_style.clone())],
            Align::Center,
            VerticalAlign::Center,
            Rect::new(point.x - width / 2.0, point.y - height / 2.0, width, height),
        ));
    }
    let span = (scale.max - scale.min).max(f64::MIN_POSITIVE);
    for (series_index, series) in plot.series.iter().enumerate() {
        let colour = series
            .fill
            .clone()
            .unwrap_or_else(|| accent(ctx, series_index));
        let line_colour = series
            .line
            .clone()
            .map(|(colour, _)| colour)
            .unwrap_or(colour.clone());
        let line_width = series
            .line
            .clone()
            .map(|(_, width)| width)
            .unwrap_or_else(|| points_to_mm(2.0));
        let labels = series.labels.clone().or_else(|| plot.labels.clone());
        let mut points = Vec::new();
        let mut builder = PathBuilder::new();
        let mut started = false;
        for index in 0..count {
            let Some(Some(value)) = series.values.get(index).copied() else {
                continue;
            };
            let fraction = ((value - scale.min) / span).clamp(0.0, 1.0);
            let fraction = if scale.reversed {
                1.0 - fraction
            } else {
                fraction
            };
            let angle = angle_of(index);
            let point = Point::new(
                centre.x + radius * fraction * angle.cos(),
                centre.y + radius * fraction * angle.sin(),
            );
            points.push((index, point));
            if started {
                builder.line_to(point);
            } else {
                builder.move_to(point);
                started = true;
            }
        }
        if started {
            builder.close();
            let path = builder.into_path();
            if matches!(style, RadarStyle::Filled) {
                let fill = Rgba::new(
                    colour.r,
                    colour.g,
                    colour.b,
                    if colour.a < 255 { colour.a } else { 170 },
                );
                items.push(filled_path(path.clone(), fill));
            }
            items.push(stroked_path(path, (line_colour, line_width)));
        }
        if let Some(marker) = &series.marker {
            for (_, point) in &points {
                push_marker(items, *point, marker, colour.clone());
            }
        }
        if let Some(labels) = &labels
            && labels.shown()
        {
            for (index, point) in &points {
                let Some(Some(value)) = series.values.get(*index).copied() else {
                    continue;
                };
                let style = base.style(&labels.props);
                let parts =
                    label_text(labels, &series.name, *index, &plot.categories, value, value);
                let height = line_height(style.size) * parts.len() as f64;
                items.extend(label_items(
                    &parts,
                    &style,
                    Point::new(point.x, point.y - 0.2 * style.size - height / 2.0),
                ));
            }
        }
    }
}

fn surface_colour(value: f64) -> Rgba {
    const STOPS: [(f64, [u8; 3]); 4] = [
        (0.0, [68, 114, 196]),
        (0.33, [112, 173, 71]),
        (0.66, [255, 192, 0]),
        (1.0, [255, 0, 0]),
    ];
    let value = value.clamp(0.0, 1.0);
    let mut index = 0;
    while index + 2 < STOPS.len() && value > STOPS[index + 1].0 {
        index += 1;
    }
    let (from_t, from) = STOPS[index];
    let (to_t, to) = STOPS[index + 1];
    let t = if to_t > from_t {
        (value - from_t) / (to_t - from_t)
    } else {
        0.0
    };
    Rgba::new(
        (f64::from(from[0]) + t * (f64::from(to[0]) - f64::from(from[0]))).round() as u8,
        (f64::from(from[1]) + t * (f64::from(to[1]) - f64::from(from[1]))).round() as u8,
        (f64::from(from[2]) + t * (f64::from(to[2]) - f64::from(from[2]))).round() as u8,
        255,
    )
}

fn draw_surface(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    _ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let rows = plot.series.len();
    let columns = plot.categories.len().max(
        plot.series
            .iter()
            .map(|series| series.values.len())
            .max()
            .unwrap_or(0),
    );
    if rows == 0 || columns == 0 {
        return;
    }
    let cell_width = rect.width / columns as f64;
    let cell_height = rect.height / rows as f64;
    let span = (scale.max - scale.min).max(f64::MIN_POSITIVE);
    for (row, series) in plot.series.iter().enumerate() {
        for column in 0..columns {
            let Some(Some(value)) = series.values.get(column).copied() else {
                continue;
            };
            let fraction = ((value - scale.min) / span).clamp(0.0, 1.0);
            let cell = Rect::new(
                rect.x + column as f64 * cell_width,
                rect.y + row as f64 * cell_height,
                cell_width,
                cell_height,
            );
            items.push(rectangle(
                cell,
                Some(surface_colour(fraction)),
                Some((Rgba::WHITE, points_to_mm(0.25))),
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_pie_series(
    items: &mut Vec<ComposedItem>,
    series: &SeriesSpec,
    categories: &[String],
    count: usize,
    centre: Point,
    radius: f64,
    fallback_labels: &Option<LabelSpec>,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    if radius <= 0.0 || count == 0 {
        return;
    }
    let total: f64 = series
        .values
        .iter()
        .flatten()
        .filter(|value| **value > 0.0)
        .sum();
    if total <= 0.0 {
        return;
    }
    let labels = series.labels.clone().or_else(|| fallback_labels.clone());
    let mut start = -90.0_f64;
    for index in 0..count {
        let value = series.values.get(index).copied().flatten().unwrap_or(0.0);
        let sweep = if value > 0.0 {
            value / total * 360.0
        } else {
            0.0
        };
        let end = start + sweep;
        if sweep > 0.0 {
            let colour = series
                .point_fills
                .get(index)
                .and_then(|colour| colour.clone())
                .or(series.fill.clone())
                .unwrap_or_else(|| accent(ctx, index));
            items.push(filled_path(slice_path(centre, radius, start, end), colour));
            if let Some(labels) = &labels
                && labels.shown()
            {
                let style = base.style(&labels.props);
                let parts = label_text(
                    labels,
                    &series.name,
                    index,
                    categories,
                    value,
                    value / total * 100.0,
                );
                if !parts.is_empty() {
                    let middle = ((start + end) / 2.0).to_radians();
                    let point = Point::new(
                        centre.x + radius * 0.7 * middle.cos(),
                        centre.y + radius * 0.7 * middle.sin(),
                    );
                    items.extend(label_items(&parts, &style, point));
                }
            }
        }
        start = end;
    }
}

fn draw_of_pie(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let Some(first) = plot.series.first() else {
        return;
    };
    if plot.series.len() < 2 {
        draw_pie(items, plot, layout, base, ctx);
        return;
    }
    let second = &plot.series[1];
    let primary_width = rect.width * 0.55;
    let primary_radius = (primary_width.min(rect.height) / 2.0) * 0.9;
    let primary_centre = Point::new(rect.x + primary_width / 2.0, rect.center().y);
    let second_radius = ((rect.width * 0.4).min(rect.height) / 2.0) * 0.75;
    let second_centre = Point::new(rect.x + rect.width * 0.78, rect.center().y);
    let count = |series: &SeriesSpec| plot.categories.len().max(series.values.len());
    draw_pie_series(
        items,
        first,
        &plot.categories,
        count(first),
        primary_centre,
        primary_radius,
        &plot.labels,
        base,
        ctx,
    );
    draw_pie_series(
        items,
        second,
        &plot.categories,
        count(second),
        second_centre,
        second_radius,
        &plot.labels,
        base,
        ctx,
    );
}

/// Draw a series marker centred on a data point.
fn push_marker(items: &mut Vec<ComposedItem>, point: Point, marker: &MarkerSpec, fallback: Rgba) {
    let Some(path) = marker_path(point, marker.size, marker.symbol) else {
        return;
    };
    items.push(filled_path(
        path.clone(),
        marker.fill.clone().unwrap_or(fallback),
    ));
    if let Some((ref colour, width)) = marker.line {
        items.push(stroked_path(path, (colour.clone(), width)));
    }
}

/// The outline of one marker symbol, centred on `centre`.
fn marker_path(centre: Point, size: f64, symbol: MarkerSymbol) -> Option<Path> {
    let half = (size / 2.0).max(0.05);
    let polygon = |points: &[(f64, f64)]| -> Path {
        let mut builder = PathBuilder::new();
        for (index, (x, y)) in points.iter().enumerate() {
            let point = Point::new(centre.x + x * half, centre.y + y * half);
            if index == 0 {
                builder.move_to(point);
            } else {
                builder.line_to(point);
            }
        }
        builder.close();
        builder.into_path()
    };
    let path = match symbol {
        MarkerSymbol::None => return None,
        MarkerSymbol::Auto | MarkerSymbol::Square => {
            polygon(&[(-1.0, -1.0), (1.0, -1.0), (1.0, 1.0), (-1.0, 1.0)])
        }
        MarkerSymbol::Diamond => polygon(&[(0.0, -1.15), (1.15, 0.0), (0.0, 1.15), (-1.15, 0.0)]),
        MarkerSymbol::Triangle => polygon(&[(0.0, -1.15), (1.0, 0.75), (-1.0, 0.75)]),
        MarkerSymbol::Circle => circle_path(centre, half),
        MarkerSymbol::Dot => circle_path(centre, half * 0.55),
        MarkerSymbol::Dash => polygon(&[(-1.0, -0.35), (1.0, -0.35), (1.0, 0.35), (-1.0, 0.35)]),
        MarkerSymbol::Plus => polygon(&[
            (-0.35, -1.0),
            (0.35, -1.0),
            (0.35, -0.35),
            (1.0, -0.35),
            (1.0, 0.35),
            (0.35, 0.35),
            (0.35, 1.0),
            (-0.35, 1.0),
            (-0.35, 0.35),
            (-1.0, 0.35),
            (-1.0, -0.35),
            (-0.35, -0.35),
        ]),
        MarkerSymbol::Cross => polygon(&[
            (-0.25, -1.0),
            (0.25, -1.0),
            (1.0, -0.25),
            (1.0, 0.25),
            (0.25, 1.0),
            (-0.25, 1.0),
            (-1.0, 0.25),
            (-1.0, -0.25),
        ]),
        MarkerSymbol::Star => {
            let mut points = Vec::with_capacity(10);
            for index in 0..10 {
                let angle =
                    -std::f64::consts::FRAC_PI_2 + index as f64 * std::f64::consts::PI / 5.0;
                let radius = if index % 2 == 0 { 1.15 } else { 0.46 };
                points.push((radius * angle.cos(), radius * angle.sin()));
            }
            polygon(&points)
        }
    };
    Some(path)
}

/// A circle as four cubic Bézier arcs.
fn circle_path(centre: Point, radius: f64) -> Path {
    let k = 0.552_284_749_830_793_4 * radius;
    let mut builder = PathBuilder::new();
    builder.move_to(Point::new(centre.x + radius, centre.y));
    builder.cubic_to(
        Point::new(centre.x + radius, centre.y + k),
        Point::new(centre.x + k, centre.y + radius),
        Point::new(centre.x, centre.y + radius),
    );
    builder.cubic_to(
        Point::new(centre.x - k, centre.y + radius),
        Point::new(centre.x - radius, centre.y + k),
        Point::new(centre.x - radius, centre.y),
    );
    builder.cubic_to(
        Point::new(centre.x - radius, centre.y - k),
        Point::new(centre.x - k, centre.y - radius),
        Point::new(centre.x, centre.y - radius),
    );
    builder.cubic_to(
        Point::new(centre.x + k, centre.y - radius),
        Point::new(centre.x + radius, centre.y - k),
        Point::new(centre.x + radius, centre.y),
    );
    builder.close();
    builder.into_path()
}

/// Draw a scatter chart: straight series lines through the (x, y) pairs and
/// the series markers.
#[allow(clippy::too_many_arguments)]
fn draw_scatter(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    y_scale: &Scale,
    x_scale: &Scale,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let x_span = (x_scale.max - x_scale.min).max(f64::MIN_POSITIVE);
    let y_span = (y_scale.max - y_scale.min).max(f64::MIN_POSITIVE);
    let point_of = |x: f64, y: f64| -> Option<Point> {
        let mut x_fraction = (x - x_scale.min) / x_span;
        let mut y_fraction = (y - y_scale.min) / y_span;
        if !(0.0..=1.0).contains(&x_fraction) || !(0.0..=1.0).contains(&y_fraction) {
            return None;
        }
        if x_scale.reversed {
            x_fraction = 1.0 - x_fraction;
        }
        if y_scale.reversed {
            y_fraction = 1.0 - y_fraction;
        }
        Some(Point::new(
            rect.x + x_fraction * rect.width,
            rect.bottom() - y_fraction * rect.height,
        ))
    };
    let draw_connecting_lines = matches!(plot.kind, PlotKind::Scatter { lines: true });
    for (series_index, series) in plot.series.iter().enumerate() {
        let colour = series
            .line
            .clone()
            .map(|(colour, _)| colour)
            .unwrap_or_else(|| {
                series
                    .fill
                    .clone()
                    .unwrap_or_else(|| accent(ctx, series_index))
            });
        let width = series
            .line
            .clone()
            .map(|(_, width)| width)
            .unwrap_or_else(|| points_to_mm(2.25));
        let labels = series.labels.clone().or_else(|| plot.labels.clone());
        let mut builder = PathBuilder::new();
        let mut started = false;
        let mut index_points: Vec<(usize, Point)> = Vec::new();
        for (index, y) in series.values.iter().enumerate() {
            let (Some(y), Some(Some(x))) = (y, series.x_values.get(index)) else {
                started = false;
                continue;
            };
            let Some(point) = point_of(*x, *y) else {
                started = false;
                continue;
            };
            index_points.push((index, point));
            if draw_connecting_lines {
                if started {
                    builder.line_to(point);
                } else {
                    builder.move_to(point);
                    started = true;
                }
            }
        }
        if draw_connecting_lines {
            let path = builder.into_path();
            if !path.is_empty() {
                items.push(stroked_path(path, (colour.clone(), width)));
            }
        }
        if let Some(marker) = &series.marker {
            for (index, point) in &index_points {
                push_marker(items, *point, marker, colour.clone());
                if let Some(labels) = &labels
                    && labels.shown()
                    && let Some(Some(value)) = series.values.get(*index)
                {
                    let style = base.style(&labels.props);
                    let parts = label_text(
                        labels,
                        &series.name,
                        *index,
                        &plot.categories,
                        *value,
                        *value,
                    );
                    let height = line_height(style.size) * parts.len() as f64;
                    let centre = Point::new(point.x, point.y - 0.2 * style.size - height / 2.0);
                    items.extend(label_items(&parts, &style, centre));
                }
            }
        }
    }
}

fn draw_pie(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    base: &TextBase,
    ctx: &ParseCtx,
) {
    let rect = layout.plot;
    let centre = rect.center();
    let radius = rect.width.min(rect.height) / 2.0;
    if radius <= 0.0 {
        return;
    }
    let first = &plot.series[0];
    let categories = &plot.categories;
    let count = categories.len().max(first.values.len());
    let total: f64 = first
        .values
        .iter()
        .flatten()
        .filter(|value| **value > 0.0)
        .sum();
    if count == 0 || total <= 0.0 {
        return;
    }
    let labels = first.labels.clone().or_else(|| plot.labels.clone());
    let mut start = -90.0_f64;
    for index in 0..count {
        let value = first.values.get(index).copied().flatten().unwrap_or(0.0);
        let sweep = if value > 0.0 {
            value / total * 360.0
        } else {
            0.0
        };
        let end = start + sweep;
        if sweep > 0.0 {
            let colour = first
                .point_fills
                .get(index)
                .and_then(|colour| colour.clone())
                .or(first.fill.clone())
                .unwrap_or_else(|| accent(ctx, index));
            items.push(filled_path(slice_path(centre, radius, start, end), colour));
            if let Some(labels) = &labels
                && labels.shown()
            {
                let style = base.style(&labels.props);
                let parts = label_text(
                    labels,
                    &first.name,
                    index,
                    categories,
                    value,
                    value / total * 100.0,
                );
                if !parts.is_empty() {
                    let middle = ((start + end) / 2.0).to_radians();
                    let point = Point::new(
                        centre.x + radius * 0.7 * middle.cos(),
                        centre.y + radius * 0.7 * middle.sin(),
                    );
                    items.extend(label_items(&parts, &style, point));
                }
            }
        }
        start = end;
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_axes(
    items: &mut Vec<ComposedItem>,
    plot: &PlotSpec,
    layout: &Layout,
    scale: &Scale,
    ticks: &CategoryTicks,
    tick_labels: &[String],
    value_style: &RunStyle,
    category_style: &RunStyle,
    base: &TextBase,
    horizontal: bool,
) {
    let rect = layout.plot;
    let grid_colour = plot.value_axis.grid_colour.clone().unwrap_or(Rgba::BLACK);
    let grid_stroke = (grid_colour, points_to_mm(0.75));
    if plot.value_axis.gridlines {
        for tick in &scale.ticks {
            // The tick on the axis line is drawn by the axis itself.
            if (*tick - scale.min).abs() < 1e-9 && plot.value_axis.visible {
                continue;
            }
            let position = value_position(scale, &rect, horizontal, *tick);
            let item = if horizontal {
                stroked_path(
                    line_path(
                        Point::new(position, rect.y),
                        Point::new(position, rect.bottom()),
                    ),
                    grid_stroke.clone(),
                )
            } else {
                stroked_path(
                    line_path(
                        Point::new(rect.x, position),
                        Point::new(rect.right(), position),
                    ),
                    grid_stroke.clone(),
                )
            };
            items.push(item);
        }
    }
    if plot.kind.is_numeric_x() && plot.category_axis.gridlines {
        let colour = plot
            .category_axis
            .grid_colour
            .clone()
            .unwrap_or(Rgba::BLACK);
        let stroke = (colour, points_to_mm(0.75));
        for fraction in &ticks.positions {
            let x = rect.x + fraction * rect.width;
            items.push(stroked_path(
                line_path(Point::new(x, rect.y), Point::new(x, rect.bottom())),
                stroke.clone(),
            ));
        }
    }
    if !plot.kind.is_numeric_x() && plot.category_axis.gridlines {
        // Category and date axes draw their gridlines across the plot at the
        // major tick positions.
        let colour = plot
            .category_axis
            .grid_colour
            .clone()
            .unwrap_or(Rgba::BLACK);
        let stroke = (colour, points_to_mm(0.75));
        for fraction in &ticks.positions {
            let item = if horizontal {
                let y = rect.bottom() - fraction * rect.height;
                stroked_path(
                    line_path(Point::new(rect.x, y), Point::new(rect.right(), y)),
                    stroke.clone(),
                )
            } else {
                let x = rect.x + fraction * rect.width;
                stroked_path(
                    line_path(Point::new(x, rect.y), Point::new(x, rect.bottom())),
                    stroke.clone(),
                )
            };
            items.push(item);
        }
    }
    if let Some((colour, width)) = plot.value_axis.outline() {
        let item = if horizontal {
            stroked_path(
                line_path(
                    Point::new(rect.x, rect.bottom()),
                    Point::new(rect.right(), rect.bottom()),
                ),
                (colour, width),
            )
        } else {
            stroked_path(
                line_path(
                    Point::new(rect.x, rect.y),
                    Point::new(rect.x, rect.bottom()),
                ),
                (colour, width),
            )
        };
        items.push(item);
    }
    if let Some((colour, width)) = plot.category_axis.outline() {
        let item = if horizontal {
            stroked_path(
                line_path(
                    Point::new(rect.x, rect.y),
                    Point::new(rect.x, rect.bottom()),
                ),
                (colour, width),
            )
        } else {
            stroked_path(
                line_path(
                    Point::new(rect.x, rect.bottom()),
                    Point::new(rect.right(), rect.bottom()),
                ),
                (colour, width),
            )
        };
        items.push(item);
    }

    // Value tick labels.
    if plot.value_axis.visible {
        let size = value_style.size;
        for (index, tick) in scale.ticks.iter().enumerate() {
            let Some(label) = tick_labels.get(index) else {
                continue;
            };
            if label.is_empty() {
                continue;
            }
            let position = value_position(scale, &rect, horizontal, *tick);
            let width = text_width(label, size) + 0.6 * base.size;
            if horizontal {
                let centre = Point::new(
                    position,
                    rect.bottom() + 0.7 * base.size + line_height(size) / 2.0,
                );
                items.push(runs_block(
                    &[(label.clone(), value_style.clone())],
                    Align::Center,
                    VerticalAlign::Center,
                    Rect::new(
                        centre.x - width / 2.0,
                        centre.y - line_height(size) / 2.0,
                        width,
                        line_height(size),
                    ),
                ));
            } else {
                let right = rect.x - 0.9 * base.size;
                items.push(runs_block(
                    &[(label.clone(), value_style.clone())],
                    Align::Right,
                    VerticalAlign::Center,
                    Rect::new(
                        right - width,
                        position - line_height(size) / 2.0,
                        width,
                        line_height(size),
                    ),
                ));
            }
        }
    }

    // Category tick labels.
    if plot.category_axis.visible && !ticks.labels.is_empty() {
        let size = category_style.size;
        let row = line_height(size);
        let rotated = (ticks.rotation.abs() - 90.0).abs() < 1.0;
        for (fraction, label) in ticks.positions.iter().zip(ticks.labels.iter()) {
            if label.is_empty() {
                continue;
            }
            let width = text_width(label, size) + 0.6 * base.size;
            if horizontal {
                let centre = Point::new(
                    rect.x - 0.9 * base.size - width / 2.0,
                    rect.bottom() - fraction * rect.height,
                );
                items.push(runs_block(
                    &[(label.clone(), category_style.clone())],
                    Align::Right,
                    VerticalAlign::Center,
                    Rect::new(centre.x - width / 2.0, centre.y - row / 2.0, width, row),
                ));
            } else if rotated {
                // Vertical labels read bottom-to-top, with their end next to
                // the axis.
                let centre_x = rect.x + fraction * rect.width;
                let centre_y = rect.bottom() + 0.45 * base.size + width / 2.0;
                let item = runs_block(
                    &[(label.clone(), category_style.clone())],
                    Align::Center,
                    VerticalAlign::Center,
                    Rect::new(0.0, 0.0, width, row),
                );
                if let ComposedItem::Shape(mut shape) = item {
                    shape.transform = Matrix::translate(-width / 2.0, -row / 2.0)
                        .then(Matrix::rotate(-std::f64::consts::FRAC_PI_2))
                        .then(Matrix::translate(centre_x, centre_y));
                    items.push(ComposedItem::Shape(shape));
                }
            } else {
                let centre = Point::new(
                    rect.x + fraction * rect.width,
                    rect.bottom() + 0.7 * base.size + row / 2.0,
                );
                items.push(runs_block(
                    &[(label.clone(), category_style.clone())],
                    Align::Center,
                    VerticalAlign::Center,
                    Rect::new(centre.x - width / 2.0, centre.y - row / 2.0, width, row),
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AxisSpec, MarkerSymbol, ParseCtx, Point, marker_path, read, scale_from_bounds, slice_path,
    };
    use ofdbox_folio_ir::{PathSegment, Size};

    fn number_values(values: &[f64]) -> String {
        let mut points = String::new();
        for (index, value) in values.iter().enumerate() {
            points.push_str(&format!(r#"<c:pt idx="{index}"><c:v>{value}</c:v></c:pt>"#));
        }
        format!(
            r#"<c:numRef><c:numCache><c:formatCode>General</c:formatCode>{points}</c:numCache></c:numRef>"#
        )
    }

    fn string_values(values: &[&str]) -> String {
        let mut points = String::new();
        for (index, value) in values.iter().enumerate() {
            points.push_str(&format!(r#"<c:pt idx="{index}"><c:v>{value}</c:v></c:pt>"#));
        }
        format!(r#"<c:strRef><c:strCache>{points}</c:strCache></c:strRef>"#)
    }

    fn series(name: &str, values: &[f64], extra: &str) -> String {
        format!(
            "<c:ser><c:tx><c:v>{name}</c:v></c:tx><c:cat>{}</c:cat><c:val>{}</c:val>{extra}</c:ser>",
            string_values(&["A", "B", "C"]),
            number_values(values)
        )
    }

    fn axes(first: &str, second: &str) -> String {
        format!(
            "<c:{first}><c:axId val=\"1\"/><c:scaling/></c:{first}><c:{second}><c:axId val=\"2\"/><c:scaling/></c:{second}>"
        )
    }

    fn plot(plot_name: &str, body: &str, axes_xml: &str) -> String {
        format!(
            "<c:chartSpace><c:chart><c:plotArea><c:{plot_name}>{body}<c:axId val=\"1\"/><c:axId val=\"2\"/></c:{plot_name}>{axes_xml}</c:plotArea></c:chart></c:chartSpace>"
        )
    }

    fn rendered(xml: &str) -> (Vec<ofdbox_folio_ir::ComposedItem>, ParseCtx) {
        let mut ctx = ParseCtx::default();
        let items = read(xml, Size::new(300.0, 180.0), &mut ctx)
            .expect("chart parser")
            .expect("chart items");
        assert!(!items.is_empty(), "the chart must draw content");
        assert!(
            ctx.unsupported_charts.is_empty(),
            "unexpected unsupported charts: {:?}",
            ctx.unsupported_charts
        );
        (items, ctx)
    }

    #[test]
    fn an_area_chart_draws_filled_areas() {
        let xml = plot(
            "areaChart",
            &series("One", &[1.0, 3.0, 2.0], ""),
            &axes("catAx", "valAx"),
        );
        let (items, _) = rendered(&xml);
        assert!(
            items
                .iter()
                .any(|item| matches!(item, ofdbox_folio_ir::ComposedItem::Shape(_)))
        );
    }

    #[test]
    fn a_stock_chart_draws_high_low_ranges() {
        let xml = plot(
            "stockChart",
            &format!(
                "{}{}{}",
                series("High", &[10.0, 12.0, 11.0], ""),
                series("Low", &[5.0, 6.0, 7.0], ""),
                series("Close", &[8.0, 9.0, 8.5], "")
            ),
            &axes("catAx", "valAx"),
        );
        let (_, ctx) = rendered(&xml);
        assert!(
            ctx.approximated_charts
                .iter()
                .any(|message| message.contains("stock chart"))
        );
    }

    #[test]
    fn a_bubble_chart_draws_bubbles() {
        let extra = format!(
            "<c:xVal>{}</c:xVal><c:bubbleSize>{}</c:bubbleSize>",
            number_values(&[1.0, 2.0, 3.0]),
            number_values(&[4.0, 9.0, 16.0])
        );
        let xml = plot(
            "bubbleChart",
            &series("Bubbles", &[5.0, 8.0, 6.0], &extra),
            &axes("valAx", "valAx"),
        );
        let (_, ctx) = rendered(&xml);
        assert!(!ctx.unsupported_charts.contains("bubble"));
    }

    #[test]
    fn a_radar_chart_draws_spokes_and_series() {
        let xml = plot(
            "radarChart",
            &format!(
                r#"<c:radarStyle val="filled"/><c:varyColors val="0"/>{}{}"#,
                series("One", &[1.0, 3.0, 2.0], ""),
                series("Two", &[2.0, 2.0, 3.0], "")
            ),
            &axes("catAx", "valAx"),
        );
        let (_, ctx) = rendered(&xml);
        assert!(!ctx.unsupported_charts.contains("radar"));
    }

    #[test]
    fn a_surface_chart_draws_a_colour_grid() {
        let xml = plot(
            "surfaceChart",
            &format!(
                "{}{}",
                series("Row one", &[1.0, 2.0, 3.0], ""),
                series("Row two", &[3.0, 2.0, 1.0], "")
            ),
            &axes("catAx", "valAx"),
        );
        let (_, ctx) = rendered(&xml);
        assert!(
            ctx.approximated_charts
                .iter()
                .any(|message| message.contains("surface chart"))
        );
    }

    #[test]
    fn a_pie_of_pie_chart_draws_two_pies() {
        let xml = plot(
            "ofPieChart",
            &format!(
                "{}{}",
                series("Primary", &[4.0, 3.0, 5.0], ""),
                series("Secondary", &[1.0, 2.0, 3.0], "")
            ),
            "",
        );
        let (_, ctx) = rendered(&xml);
        assert!(!ctx.unsupported_charts.contains("pie of pie"));
    }

    #[test]
    fn a_scatter_axis_with_an_explicit_max_uses_unit_ticks() {
        let axis = AxisSpec {
            max: Some(9.0),
            ..AxisSpec::default()
        };
        let scale = scale_from_bounds(&axis, 0.0, 7.83, false, true);
        assert_eq!(scale.ticks.len(), 10);
        assert_eq!(scale.ticks.first(), Some(&9.0));
        assert_eq!(scale.ticks.last(), Some(&0.0));
    }

    #[test]
    fn scatter_data_gets_headroom_before_rounding() {
        let scale = scale_from_bounds(&AxisSpec::default(), 4.57, 28.58, false, true);
        assert_eq!(scale.min, 0.0);
        assert_eq!(scale.max, 35.0);
    }

    #[test]
    fn a_circle_marker_is_a_closed_path() {
        let path = marker_path(Point::new(0.0, 0.0), 2.0, MarkerSymbol::Circle)
            .expect("the circle symbol has a path");
        assert!(!path.is_empty());
    }

    #[test]
    fn a_quarter_slice_follows_the_circle() {
        let centre = Point::new(0.0, 0.0);
        let radius = 10.0;
        let path = slice_path(centre, radius, 0.0, 90.0);
        let segments = path.segments();
        let PathSegment::LineTo(start) = &segments[1] else {
            panic!("expected the radius line, got {segments:?}");
        };
        let PathSegment::CubicTo(control_a, control_b, end) = &segments[2] else {
            panic!("expected the arc cubic, got {segments:?}");
        };
        let midpoint = Point::new(
            (start.x + 3.0 * control_a.x + 3.0 * control_b.x + end.x) / 8.0,
            (start.y + 3.0 * control_a.y + 3.0 * control_b.y + end.y) / 8.0,
        );
        // The midpoint of a quarter circle sits at angle 45 degrees, on the
        // circle: its x coordinate is radius * cos(45 deg).
        let expected = radius * std::f64::consts::FRAC_1_SQRT_2;
        assert!(
            (midpoint.x - expected).abs() < 1e-3 && (midpoint.y - expected).abs() < 1e-3,
            "midpoint = {:?}, expected {expected}",
            midpoint
        );
        let distance = midpoint.x.hypot(midpoint.y);
        assert!((distance - radius).abs() < 1e-3, "distance = {distance}");
    }
}
