//! PoC: parse a PDF with hayro-syntax only and build folio Fixed IR text elements.
//!
//! Supports a deliberately small subset: Type0/Identity-H fonts with an embedded
//! TrueType FontFile2, ToUnicode CMap, CIDToGIDMap, basic text operators and solid
//! fill colours. Other operators are counted and skipped.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Instant;

use hayro_syntax::Filter;
use hayro_syntax::Pdf;
use hayro_syntax::content::UntypedIter;
use hayro_syntax::object::{Array, Dict, Name, Object, Stream};
use hayro_syntax::page::{Page, Resources};
use ofdbox_folio_ir::{
    Clip, Cluster, Element, FillRule, FontAsset, Glyph, GlyphRun, Group, ImageAsset, ImageElement,
    ImageFormat, Matrix, Paint, Path, PathElement, Point, Rect, Rgba, Scene, Size, StrokePaint,
    StrokeStyle, TextElement,
};
use ofdbox_folio_render::{CpuRenderer, RasterTarget};

const PT_TO_MM: f64 = 25.4 / 72.0;

#[derive(Default)]
struct Stats {
    text_runs: usize,
    glyphs: usize,
    paths: usize,
    images: usize,
    clips: usize,
    empty_glyphs: usize,
    glyph_samples: Vec<String>,
    skipped_ops: usize,
    missing_glyphs: usize,
}

struct LoadedFont {
    asset: Arc<FontAsset>,
    face: ttf_parser::Face<'static>,
    identity: bool,
    cid_to_gid: Option<Vec<u16>>,
    to_unicode: HashMap<u32, char>,
    base_font: String,
}

impl LoadedFont {
    fn glyph_id(&self, code: u32) -> u32 {
        if self.identity {
            if let Some(map) = &self.cid_to_gid {
                map.get(code as usize).copied().map(u32::from).unwrap_or(0)
            } else {
                code
            }
        } else {
            code
        }
    }
}

fn parse_hex_u16(token: &str) -> Option<Vec<u16>> {
    let token = token.trim();
    let token = token.strip_prefix('<')?.strip_suffix('>')?;
    let mut digits = String::with_capacity(token.len());
    for char in token.chars() {
        if char.is_ascii_hexdigit() {
            digits.push(char);
        }
    }
    if digits.len() % 4 != 0 {
        return None;
    }
    Some(
        digits
            .as_bytes()
            .chunks(4)
            .filter_map(|chunk| std::str::from_utf8(chunk).ok())
            .filter_map(|chunk| u16::from_str_radix(chunk, 16).ok())
            .collect(),
    )
}

fn parse_to_unicode(bytes: &[u8]) -> HashMap<u32, char> {
    let text = String::from_utf8_lossy(bytes);
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut map = HashMap::new();
    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index] {
            "beginbfchar" => {
                index += 1;
                while index + 1 < tokens.len() && tokens[index] != "endbfchar" {
                    if let (Some(source), Some(destination)) = (
                        parse_hex_u16(tokens[index]),
                        parse_hex_u16(tokens[index + 1]),
                    ) {
                        if let Some(code) = source.first() {
                            if let Some(value) = destination.first() {
                                if let Some(character) = char::from_u32(u32::from(*value)) {
                                    map.insert(u32::from(*code), character);
                                }
                            }
                        }
                    }
                    index += 2;
                }
            }
            "beginbfrange" => {
                index += 1;
                while index + 2 < tokens.len() && tokens[index] != "endbfrange" {
                    if let (Some(start), Some(end)) = (
                        parse_hex_u16(tokens[index]),
                        parse_hex_u16(tokens[index + 1]),
                    ) {
                        let Some(start) = start.first().copied() else {
                            index += 3;
                            continue;
                        };
                        let Some(end) = end.first().copied() else {
                            index += 3;
                            continue;
                        };
                        let destination = tokens[index + 2];
                        if destination.starts_with('<') {
                            if let Some(values) = parse_hex_u16(destination) {
                                if values.len() == 1 {
                                    // Single base destination: the whole range maps to
                                    // consecutive code points starting at `values[0]`.
                                    let base = u32::from(values[0]);
                                    for code in start..=end {
                                        let value = base + u32::from(code - start);
                                        if let Some(character) = char::from_u32(value) {
                                            map.insert(u32::from(code), character);
                                        }
                                    }
                                } else {
                                    for (offset, value) in values.iter().enumerate() {
                                        let code = start.saturating_add(offset as u16);
                                        if code > end {
                                            break;
                                        }
                                        if let Some(character) = char::from_u32(u32::from(*value)) {
                                            map.insert(u32::from(code), character);
                                        }
                                    }
                                }
                            }
                        } else if let Ok(base) = destination.parse::<u32>() {
                            for code in start..=end {
                                let value = base + u32::from(code - start);
                                if let Some(character) = char::from_u32(value) {
                                    map.insert(u32::from(code), character);
                                }
                            }
                        }
                    }
                    index += 3;
                }
            }
            _ => index += 1,
        }
    }
    map
}

fn load_font(fonts: &Dict<'_>, name: &Name<'_>) -> Option<LoadedFont> {
    let font = fonts.get::<Dict<'_>>(name.as_ref())?;
    let subtype = font.get::<Name<'_>>(b"Subtype")?;
    if subtype.as_ref() != b"Type0" {
        return None;
    }
    let descendants = font.get::<Array<'_>>(b"DescendantFonts")?;
    let descendant = descendants.iter::<Dict<'_>>().next()?;
    let descriptor = descendant.get::<Dict<'_>>(b"FontDescriptor")?;
    let font_file = descriptor
        .get::<Stream<'_>>(b"FontFile2")
        .or_else(|| descriptor.get::<Stream<'_>>(b"FontFile3"))?;
    let data = font_file.decoded_data().ok()?.into_owned();
    // The PoC leaks the font bytes so the parsed face can borrow them for the
    // process lifetime; a production backend would keep an owned font store.
    let data: &'static [u8] = Box::leak(data.into_boxed_slice());
    let face = ttf_parser::Face::parse(data, 0).ok()?;

    let cid_to_gid = match descendant.get::<Object<'_>>(b"CIDToGIDMap") {
        Some(Object::Name(name)) if name.as_ref() == b"Identity" => None,
        Some(Object::Stream(stream)) => {
            let bytes = stream.decoded_data().ok()?.into_owned();
            let mut map = Vec::with_capacity(bytes.len() / 2);
            for pair in bytes.chunks_exact(2) {
                map.push(u16::from_be_bytes([pair[0], pair[1]]));
            }
            Some(map)
        }
        _ => None,
    };
    let to_unicode = font
        .get::<Stream<'_>>(b"ToUnicode")
        .and_then(|stream| stream.decoded_data().ok())
        .map(|bytes| parse_to_unicode(&bytes))
        .unwrap_or_default();
    let base_font = font
        .get::<Name<'_>>(b"BaseFont")
        .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned());
    let base_font_name = base_font.clone().unwrap_or_else(|| "?".to_owned());
    let mut asset = FontAsset::new(Arc::from(data), 0);
    if let Some(base_font) = base_font {
        asset = asset.with_postscript_name(base_font);
    }
    Some(LoadedFont {
        asset: Arc::new(asset),
        face,
        identity: true,
        cid_to_gid,
        to_unicode,
        base_font: base_font_name,
    })
}

struct State {
    ctm: Matrix,
    font: Option<Arc<LoadedFont>>,
    font_size: f64,
    horizontal_scale: f64,
    leading: f64,
    char_spacing: f64,
    word_spacing: f64,
    text_matrix: Matrix,
    line_matrix: Matrix,
    fill: Rgba,
    stroke: Rgba,
    line_width: f64,
    fill_alpha: f32,
    stroke_alpha: f32,
    clip: Option<Arc<Clip>>,
}

impl Default for State {
    fn default() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            font: None,
            font_size: 0.0,
            horizontal_scale: 1.0,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            text_matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
            fill: Rgba::BLACK,
            stroke: Rgba::BLACK,
            line_width: 1.0,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            clip: None,
        }
    }
}

fn number(value: hayro_syntax::object::Number) -> f64 {
    value.as_f64()
}

fn matrix(values: [hayro_syntax::object::Number; 6]) -> Matrix {
    Matrix::new(
        number(values[0]),
        number(values[1]),
        number(values[2]),
        number(values[3]),
        number(values[4]),
        number(values[5]),
    )
}

struct NullOutline;

impl ttf_parser::OutlineBuilder for NullOutline {
    fn move_to(&mut self, _x: f32, _y: f32) {}
    fn line_to(&mut self, _x: f32, _y: f32) {}
    fn quad_to(&mut self, _x1: f32, _y1: f32, _x: f32, _y: f32) {}
    fn curve_to(&mut self, _x1: f32, _y1: f32, _x2: f32, _y2: f32, _x: f32, _y: f32) {}
    fn close(&mut self) {}
}

fn glyph_has_outline(face: &ttf_parser::Face<'_>, glyph_id: u32) -> bool {
    let Ok(glyph_id) = u16::try_from(glyph_id) else {
        return false;
    };
    face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut NullOutline)
        .is_some()
}

fn show_text(bytes: &[u8], state: &mut State, scene: &mut Scene, stats: &mut Stats) {
    let Some(font) = state.font.clone() else {
        return;
    };
    if bytes.is_empty() {
        return;
    }
    let mut glyphs = Vec::new();
    let mut text = String::new();
    let mut clusters = Vec::new();
    let mut x = 0.0;
    let codes: Vec<u32> = if font.identity {
        bytes
            .chunks_exact(2)
            .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
            .collect()
    } else {
        bytes.iter().map(|byte| u32::from(*byte)).collect()
    };
    for code in codes {
        let mut glyph_id = if font.identity {
            font.glyph_id(code)
        } else {
            font.face
                .glyph_index(
                    font.to_unicode
                        .get(&code)
                        .copied()
                        .or_else(|| char::from_u32(code))
                        .unwrap_or('\u{FFFD}'),
                )
                .map(|glyph| u32::from(glyph.0))
                .unwrap_or(code)
        };
        let character = font
            .to_unicode
            .get(&code)
            .copied()
            .or_else(|| font.identity.then(|| char::from_u32(code)).flatten())
            .or_else(|| (!font.identity).then(|| char::from_u32(code)).flatten())
            .unwrap_or('\u{FFFD}');
        // Prefer the font's own Unicode cmap: PDF CIDToGIDMaps are often stale
        // or use CIDs that are not glyph ids. Fall back to the PDF mapping only
        // when the font has no cmap entry for this character.
        if let Some(mapped) = font.face.glyph_index(character) {
            if mapped.0 != 0 {
                glyph_id = u32::from(mapped.0);
            }
        }
        if glyph_id == 0 || glyph_id >= u32::from(font.face.number_of_glyphs()) {
            if let Some(fallback) = font.face.glyph_index(character) {
                glyph_id = u32::from(fallback.0);
            }
        }
        if !glyph_has_outline(&font.face, glyph_id) {
            stats.empty_glyphs += 1;
            if stats.glyph_samples.len() < 12 {
                let cmap = font.face.glyph_index(character).map(|glyph| glyph.0);
                stats.glyph_samples.push(format!(
                    "{} code={code} gid={glyph_id} char={character:?} cmap={cmap:?} \
                     font={} glyphs={} cidmap={}",
                    if font.identity { "cid" } else { "simple" },
                    font.base_font,
                    font.face.number_of_glyphs(),
                    font.cid_to_gid.is_some(),
                ));
            }
        }
        let units = f64::from(font.face.units_per_em());
        let advance_units = font
            .face
            .glyph_hor_advance(ttf_parser::GlyphId(u16::try_from(glyph_id).unwrap_or(0)))
            .unwrap_or(0);
        let advance = state.font_size * f64::from(advance_units) / units
            + state.char_spacing
            + if character == ' ' {
                state.word_spacing
            } else {
                0.0
            };
        let index = text.chars().count() as u32;
        text.push(character);
        clusters.push(Cluster {
            text_start: index,
            text_end: index + 1,
            glyph_start: glyphs.len() as u32,
            glyph_end: glyphs.len() as u32 + 1,
        });
        glyphs.push(Glyph {
            id: glyph_id,
            x,
            y: 0.0,
            advance,
        });
        x += advance;
    }
    if glyphs.is_empty() {
        return;
    }
    let run = Arc::new(GlyphRun::new(text, glyphs, clusters));
    let transform = Matrix::scale(state.horizontal_scale, 1.0)
        .then(Matrix::scale(1.0, -1.0))
        .then(state.text_matrix)
        .then(state.ctm);
    let fill = Rgba::new(
        state.fill.r,
        state.fill.g,
        state.fill.b,
        alpha_value(state.fill_alpha),
    );
    let element = TextElement {
        font: Arc::clone(&font.asset),
        font_size: state.font_size,
        transform,
        run,
        fill: Some(Paint::Color(fill)),
        stroke: None,
    };
    push_element(scene, state, Element::Text(element));
    stats.text_runs += 1;
    stats.glyphs += bytes.len() / 2;
    state.text_matrix = Matrix::translate(x, 0.0).then(state.text_matrix);
}

fn number_of(object: &Object<'_>) -> Option<f64> {
    match object {
        Object::Number(value) => Some(value.as_f64()),
        _ => None,
    }
}

fn matrix_operands(operands: &[&Object<'_>]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        number_of(operands[0])?,
        number_of(operands[1])?,
        number_of(operands[2])?,
        number_of(operands[3])?,
        number_of(operands[4])?,
        number_of(operands[5])?,
    ))
}

fn clone_state(state: &State) -> State {
    State {
        ctm: state.ctm,
        font: state.font.clone(),
        font_size: state.font_size,
        horizontal_scale: state.horizontal_scale,
        leading: state.leading,
        char_spacing: state.char_spacing,
        word_spacing: state.word_spacing,
        text_matrix: state.text_matrix,
        line_matrix: state.line_matrix,
        fill: state.fill,
        stroke: state.stroke,
        line_width: state.line_width,
        fill_alpha: state.fill_alpha,
        stroke_alpha: state.stroke_alpha,
        clip: state.clip.clone(),
    }
}

fn flush_path(
    path: &mut Path,
    state: &State,
    scene: &mut Scene,
    stats: &mut Stats,
    fill_rule: FillRule,
    fill: bool,
    stroke: bool,
) {
    if path.is_empty() {
        return;
    }
    if fill || stroke {
        let fill_color = Rgba::new(
            state.fill.r,
            state.fill.g,
            state.fill.b,
            alpha_value(state.fill_alpha),
        );
        let stroke_color = Rgba::new(
            state.stroke.r,
            state.stroke.g,
            state.stroke.b,
            alpha_value(state.stroke_alpha),
        );
        let fill_paint = fill.then_some(Paint::Color(fill_color));
        let stroke_paint = stroke.then_some(StrokePaint {
            paint: Paint::Color(stroke_color),
            style: StrokeStyle {
                width: state.line_width,
                ..StrokeStyle::default()
            },
        });
        let element = Element::Group(Group {
            transform: state.ctm,
            children: vec![Element::Path(PathElement {
                path: Arc::new(std::mem::take(path)),
                transform: Matrix::IDENTITY,
                fill: fill_paint,
                stroke: stroke_paint,
                rule: fill_rule,
            })],
            ..Group::default()
        });
        push_element(scene, state, element);
        stats.paths += 1;
    }
    *path = Path::new();
}

fn point_of(objects: &[&Object<'_>], index: usize) -> Option<Point> {
    let x = number_of(objects.get(index)?)?;
    let y = number_of(objects.get(index + 1)?)?;
    Some(Point::new(x, y))
}

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(rgba).expect("png data");
    }
    out
}

fn image_color_space(dict: &Dict<'_>) -> Option<Vec<u8>> {
    let object = dict.get::<Object<'_>>(b"ColorSpace")?;
    let name = match object {
        Object::Name(name) => name,
        Object::Array(array) => array.iter::<Name<'_>>().next()?,
        _ => return None,
    };
    Some(name.as_ref().to_vec())
}

fn pdf_image(stream: &Stream<'_>, state: &State, scene: &mut Scene, stats: &mut Stats) {
    let dict = stream.dict();
    let width = dict
        .get::<Object<'_>>(b"Width")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    let height = dict
        .get::<Object<'_>>(b"Height")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    if width == 0 || height == 0 {
        return;
    }
    let bits = dict
        .get::<Object<'_>>(b"BitsPerComponent")
        .and_then(|object| number_of(&object))
        .unwrap_or(8.0) as u32;
    let image_mask = dict
        .get::<Object<'_>>(b"ImageMask")
        .and_then(|object| match object {
            Object::Boolean(value) => Some(value),
            _ => None,
        })
        .unwrap_or(false);
    if dict.get::<Object<'_>>(b"SMask").is_some() {
        stats.skipped_ops += 1;
        return;
    }
    let filters = stream.filters();
    let filter = filters.first();
    let asset = match filter {
        Some(Filter::DctDecode) => {
            let data = stream.raw_data().into_owned();
            ImageAsset::new(ImageFormat::Jpeg, Arc::from(data), width, height)
        }
        Some(Filter::Jbig2Decode) => {
            let data = stream.raw_data().into_owned();
            ImageAsset::new(ImageFormat::Jbig2, Arc::from(data), width, height)
        }
        Some(Filter::CcittFaxDecode) => {
            let data = stream.raw_data().into_owned();
            ImageAsset::new(ImageFormat::Ccitt, Arc::from(data), width, height)
        }
        Some(Filter::JpxDecode) => {
            stats.skipped_ops += 1;
            return;
        }
        _ => {
            let Ok(data) = stream.decoded_data() else {
                return;
            };
            let color_space = if image_mask {
                Vec::new()
            } else {
                let Some(space) = image_color_space(dict) else {
                    return;
                };
                space
            };
            if bits != 8 && !image_mask {
                stats.skipped_ops += 1;
                return;
            }
            let pixels = width as usize * height as usize;
            let rgba = if image_mask {
                if data.len() < pixels.div_ceil(8) * height as usize {
                    return;
                }
                let mut rgba = vec![0u8; pixels * 4];
                for y in 0..height as usize {
                    for x in 0..width as usize {
                        let byte = data[y * (width as usize).div_ceil(8) + x / 8];
                        let value = (byte >> (7 - (x % 8))) & 1;
                        if value == 0 {
                            rgba[(y * width as usize + x) * 4..][..4]
                                .copy_from_slice(&state.fill.to_array());
                        }
                    }
                }
                rgba
            } else if color_space.as_slice() == b"DeviceRGB" && data.len() >= pixels * 3 {
                let mut rgba = Vec::with_capacity(pixels * 4);
                for pixel in data.chunks_exact(3).take(pixels) {
                    rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
                }
                rgba
            } else if color_space.as_slice() == b"DeviceGray" && data.len() >= pixels {
                let mut rgba = Vec::with_capacity(pixels * 4);
                for &value in data.iter().take(pixels) {
                    rgba.extend_from_slice(&[value, value, value, 255]);
                }
                rgba
            } else {
                stats.skipped_ops += 1;
                return;
            };
            let encoded = encode_png_rgba(width, height, &rgba);
            ImageAsset::new(ImageFormat::Png, Arc::from(encoded), width, height)
        }
    };
    let local = Matrix::scale(1.0 / f64::from(width), 1.0 / f64::from(height))
        .then(Matrix::scale(1.0, -1.0))
        .then(Matrix::translate(0.0, 1.0));
    let element = Element::Group(Group {
        transform: state.ctm,
        children: vec![Element::Image(ImageElement {
            image: Arc::new(asset),
            rect: Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
            transform: local,
            alpha: state.fill_alpha,
        })],
        ..Group::default()
    });
    push_element(scene, state, element);
    stats.images += 1;
}

fn array_matrix(array: &Array<'_>) -> Option<Matrix> {
    let values: Vec<f64> = array
        .iter::<Object<'_>>()
        .filter_map(|object| match object {
            Object::Number(number) => Some(number.as_f64()),
            _ => None,
        })
        .collect();
    if values.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        values[0], values[1], values[2], values[3], values[4], values[5],
    ))
}

fn transformed_path(path: &Path, matrix: Matrix) -> Path {
    let mut out = Path::new();
    let map = |point: Point| {
        let point = matrix.transform_point(point);
        Point::new(point.x, point.y)
    };
    for segment in path.segments() {
        match *segment {
            ofdbox_folio_ir::PathSegment::MoveTo(point) => out.move_to(map(point)),
            ofdbox_folio_ir::PathSegment::LineTo(point) => out.line_to(map(point)),
            ofdbox_folio_ir::PathSegment::QuadTo(control, point) => {
                out.quadratic_to(map(control), map(point));
            }
            ofdbox_folio_ir::PathSegment::CubicTo(control_a, control_b, point) => {
                out.cubic_to(map(control_a), map(control_b), map(point));
            }
            ofdbox_folio_ir::PathSegment::ArcTo { .. } | ofdbox_folio_ir::PathSegment::Close => {
                // Arcs only come from our own builders; close is handled below.
                if matches!(segment, ofdbox_folio_ir::PathSegment::Close) {
                    out.close();
                }
            }
            _ => {}
        }
    }
    out
}

fn push_element(scene: &mut Scene, state: &State, element: Element) {
    if let Some(clip) = &state.clip {
        scene.root.children.push(Element::Group(Group {
            transform: Matrix::IDENTITY,
            clip: Some(Arc::clone(clip)),
            opacity: 1.0,
            children: vec![element],
        }));
    } else {
        scene.root.children.push(element);
    }
}

fn alpha_value(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn build_scene<'a>(page: &'a Page<'a>, stats: &mut Stats) -> Scene {
    let crop = page.intersected_crop_box();
    let width = f64::from(crop.x1 - crop.x0) * PT_TO_MM;
    let height = f64::from(crop.y1 - crop.y0) * PT_TO_MM;
    let page_transform = Matrix::scale(PT_TO_MM, -PT_TO_MM).then(Matrix::translate(
        -f64::from(crop.x0) * PT_TO_MM,
        f64::from(crop.y0) * PT_TO_MM + height,
    ));
    let mut scene = Scene {
        size: Size::new(width, height),
        root: Group::new(page_transform),
        diagnostics: Vec::new(),
    };
    let mut state = State::default();
    let mut font_cache: HashMap<Vec<u8>, Arc<LoadedFont>> = HashMap::new();
    let data = page.page_stream().unwrap_or(&[]);
    execute_content(
        data,
        page.resources(),
        &mut state,
        &mut scene,
        stats,
        &mut font_cache,
        0,
    );
    scene
}

#[allow(clippy::too_many_arguments)]
fn execute_content<'a>(
    data: &[u8],
    resources: &Resources<'a>,
    state: &mut State,
    scene: &mut Scene,
    stats: &mut Stats,
    font_cache: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    depth: usize,
) {
    if depth > 8 {
        stats.skipped_ops += 1;
        return;
    }
    let mut stack: Vec<State> = Vec::new();
    let mut path = Path::new();
    let mut current = Point::default();
    let mut operations = UntypedIter::new(data);
    while let Some(instruction) = operations.next() {
        let operator = &**instruction.operator;
        let operands: Vec<&Object<'_>> = instruction.operands().collect();
        match operator {
            b"q" => stack.push(clone_state(&state)),
            b"Q" => {
                if let Some(previous) = stack.pop() {
                    *state = previous;
                }
            }
            b"cm" => {
                if let Some(value) = matrix_operands(&operands) {
                    state.ctm = value.then(state.ctm);
                }
            }
            b"BT" => {
                state.text_matrix = Matrix::IDENTITY;
                state.line_matrix = Matrix::IDENTITY;
            }
            b"ET" => {}
            b"Tf" => {
                let font_name = operands.first().and_then(|object| match object {
                    Object::Name(name) => Some(name.clone()),
                    _ => None,
                });
                let size = operands.get(1).and_then(|object| number_of(object));
                if let Some(size) = size {
                    state.font_size = size;
                }
                if let Some(font_name) = font_name {
                    let key = font_name.as_ref().to_vec();
                    if let Some(loaded) = font_cache.get(&key) {
                        state.font = Some(Arc::clone(loaded));
                    } else if let Some(loaded) = load_font(&resources.fonts, &font_name) {
                        let loaded = Arc::new(loaded);
                        font_cache.insert(key, Arc::clone(&loaded));
                        state.font = Some(loaded);
                    } else {
                        state.font = None;
                        stats.skipped_ops += 1;
                    }
                }
            }
            b"Tm" => {
                if let Some(value) = matrix_operands(&operands) {
                    state.text_matrix = value;
                    state.line_matrix = value;
                }
            }
            b"Td" => {
                if let (Some(tx), Some(ty)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                ) {
                    state.line_matrix = Matrix::translate(tx, ty).then(state.line_matrix);
                    state.text_matrix = state.line_matrix;
                }
            }
            b"TD" => {
                if let (Some(tx), Some(ty)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                ) {
                    state.leading = -ty;
                    state.line_matrix = Matrix::translate(tx, ty).then(state.line_matrix);
                    state.text_matrix = state.line_matrix;
                }
            }
            b"T*" => {
                state.line_matrix = Matrix::translate(0.0, -state.leading).then(state.line_matrix);
                state.text_matrix = state.line_matrix;
            }
            b"TL" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.leading = value;
                }
            }
            b"Tc" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.char_spacing = value;
                }
            }
            b"Tw" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.word_spacing = value;
                }
            }
            b"Tz" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.horizontal_scale = value / 100.0;
                }
            }
            b"rg" => {
                if let (Some(r), Some(g), Some(b)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                    operands.get(2).and_then(|object| number_of(object)),
                ) {
                    state.fill = Rgba::new(
                        (r * 255.0).round().clamp(0.0, 255.0) as u8,
                        (g * 255.0).round().clamp(0.0, 255.0) as u8,
                        (b * 255.0).round().clamp(0.0, 255.0) as u8,
                        255,
                    );
                }
            }
            b"g" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    let value = (value * 255.0).round().clamp(0.0, 255.0) as u8;
                    state.fill = Rgba::new(value, value, value, 255);
                }
            }
            b"Tj" => {
                if let Some(Object::String(string)) = operands.first().copied() {
                    show_text(string.as_bytes(), state, scene, stats);
                }
            }
            b"'" => {
                state.line_matrix = Matrix::translate(0.0, -state.leading).then(state.line_matrix);
                state.text_matrix = state.line_matrix;
                if let Some(Object::String(string)) = operands.first().copied() {
                    show_text(string.as_bytes(), state, scene, stats);
                }
            }
            b"\"" => {
                if let (Some(word_spacing), Some(char_spacing)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                ) {
                    state.word_spacing = word_spacing;
                    state.char_spacing = char_spacing;
                }
                state.line_matrix = Matrix::translate(0.0, -state.leading).then(state.line_matrix);
                state.text_matrix = state.line_matrix;
                if let Some(Object::String(string)) = operands.get(2).copied() {
                    show_text(string.as_bytes(), state, scene, stats);
                }
            }
            b"TJ" => {
                if let Some(Object::Array(array)) = operands.first().copied() {
                    let mut iter = array.flex_iter();
                    while let Some(object) = iter.next::<Object<'_>>() {
                        match object {
                            Object::Number(adjust) => {
                                let amount = -adjust.as_f64() / 1000.0
                                    * state.font_size
                                    * state.horizontal_scale;
                                state.text_matrix =
                                    Matrix::translate(amount, 0.0).then(state.text_matrix);
                            }
                            Object::String(string) => {
                                show_text(string.as_bytes(), state, scene, stats);
                            }
                            _ => {}
                        }
                    }
                }
            }
            b"m" => {
                if let Some(point) = point_of(&operands, 0) {
                    current = point;
                    path.move_to(point);
                }
            }
            b"l" => {
                if let Some(point) = point_of(&operands, 0) {
                    current = point;
                    path.line_to(point);
                }
            }
            b"c" => {
                if let (Some(c1), Some(c2), Some(end)) = (
                    point_of(&operands, 0),
                    point_of(&operands, 2),
                    point_of(&operands, 4),
                ) {
                    path.cubic_to(c1, c2, end);
                    current = end;
                }
            }
            b"v" => {
                if let (Some(c2), Some(end)) = (point_of(&operands, 0), point_of(&operands, 2)) {
                    path.cubic_to(current, c2, end);
                    current = end;
                }
            }
            b"y" => {
                if let (Some(c1), Some(end)) = (point_of(&operands, 0), point_of(&operands, 2)) {
                    path.cubic_to(c1, end, end);
                    current = end;
                }
            }
            b"h" => path.close(),
            b"re" => {
                let x = operands
                    .first()
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                let y = operands
                    .get(1)
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                let width = operands
                    .get(2)
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                let height = operands
                    .get(3)
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                path.move_to(Point::new(x, y));
                path.line_to(Point::new(x + width, y));
                path.line_to(Point::new(x + width, y + height));
                path.line_to(Point::new(x, y + height));
                path.close();
                current = Point::new(x, y);
            }
            b"f" | b"F" => flush_path(
                &mut path,
                state,
                scene,
                stats,
                FillRule::NonZero,
                true,
                false,
            ),
            b"f*" => flush_path(
                &mut path,
                state,
                scene,
                stats,
                FillRule::EvenOdd,
                true,
                false,
            ),
            b"S" => flush_path(
                &mut path,
                state,
                scene,
                stats,
                FillRule::NonZero,
                false,
                true,
            ),
            b"s" => {
                path.close();
                flush_path(
                    &mut path,
                    state,
                    scene,
                    stats,
                    FillRule::NonZero,
                    false,
                    true,
                );
            }
            b"B" => flush_path(
                &mut path,
                state,
                scene,
                stats,
                FillRule::NonZero,
                true,
                true,
            ),
            b"B*" => flush_path(
                &mut path,
                state,
                scene,
                stats,
                FillRule::EvenOdd,
                true,
                true,
            ),
            b"b" => {
                path.close();
                flush_path(
                    &mut path,
                    state,
                    scene,
                    stats,
                    FillRule::NonZero,
                    true,
                    true,
                );
            }
            b"b*" => {
                path.close();
                flush_path(
                    &mut path,
                    state,
                    scene,
                    stats,
                    FillRule::EvenOdd,
                    true,
                    true,
                );
            }
            b"n" => path = Path::new(),
            b"w" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.line_width = value;
                }
            }
            b"RG" => {
                if let (Some(r), Some(g), Some(bl)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                    operands.get(2).and_then(|object| number_of(object)),
                ) {
                    state.stroke = Rgba::new(
                        (r * 255.0).round().clamp(0.0, 255.0) as u8,
                        (g * 255.0).round().clamp(0.0, 255.0) as u8,
                        (bl * 255.0).round().clamp(0.0, 255.0) as u8,
                        255,
                    );
                }
            }
            b"G" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    let value = (value * 255.0).round().clamp(0.0, 255.0) as u8;
                    state.stroke = Rgba::new(value, value, value, 255);
                }
            }
            b"Do" => {
                if let Some(Object::Name(name)) = operands.first().copied() {
                    if let Some(stream) = resources.x_objects.get::<Stream<'_>>(name.as_ref()) {
                        let subtype = stream.dict().get::<Name<'_>>(b"Subtype");
                        if subtype
                            .as_ref()
                            .is_some_and(|name| name.as_ref() == b"Form")
                        {
                            let form_resources = stream
                                .dict()
                                .get::<Dict<'_>>(b"Resources")
                                .map(|dict| Resources::new(dict))
                                .unwrap_or_else(|| resources.clone());
                            let form_matrix = stream
                                .dict()
                                .get::<Array<'_>>(b"Matrix")
                                .and_then(|array| array_matrix(&array))
                                .unwrap_or(Matrix::IDENTITY);
                            let saved = clone_state(&state);
                            state.ctm = form_matrix.then(state.ctm);
                            if let Ok(data) = stream.decoded_data() {
                                execute_content(
                                    &data,
                                    &form_resources,
                                    state,
                                    scene,
                                    stats,
                                    font_cache,
                                    depth + 1,
                                );
                            }
                            *state = saved;
                        } else {
                            pdf_image(&stream, state, scene, stats);
                        }
                    }
                }
            }
            b"BI" => {
                if let Some(stream) = operands.iter().find_map(|object| match object {
                    Object::Stream(stream) => Some(stream.clone()),
                    _ => None,
                }) {
                    pdf_image(&stream, state, scene, stats);
                }
            }
            b"W" | b"W*" => {
                if !path.is_empty() {
                    let rule = if operator == b"W*" {
                        FillRule::EvenOdd
                    } else {
                        FillRule::NonZero
                    };
                    let clip_path = transformed_path(&path, state.ctm);
                    state.clip = Some(Arc::new(Clip {
                        path: Arc::new(clip_path),
                        rule,
                    }));
                    stats.clips += 1;
                }
            }
            b"gs" => {
                if let Some(Object::Name(name)) = operands.first().copied() {
                    if let Some(ext) = resources.ext_g_states.get::<Dict<'_>>(name.as_ref()) {
                        if let Some(alpha) = ext
                            .get::<Object<'_>>(b"ca")
                            .and_then(|object| number_of(&object))
                        {
                            state.fill_alpha = alpha as f32;
                        }
                        if let Some(alpha) = ext
                            .get::<Object<'_>>(b"CA")
                            .and_then(|object| number_of(&object))
                        {
                            state.stroke_alpha = alpha as f32;
                        }
                    }
                }
            }
            _ => stats.skipped_ops += 1,
        }
    }
}

struct TextDumpRow {
    text: String,
    font: String,
    font_size: f64,
    fill: String,
    alpha: u8,
    transform: Matrix,
    glyphs: Vec<(u32, f64, f64)>,
}

fn walk_text(group: &Group, parent: Matrix, rows: &mut Vec<TextDumpRow>) {
    for element in &group.children {
        match element {
            Element::Group(child) => walk_text(child, child.transform.then(parent), rows),
            Element::Text(text) => {
                let fill = match &text.fill {
                    Some(Paint::Color(color)) => {
                        format!("{:02x}{:02x}{:02x}", color.r, color.g, color.b)
                    }
                    _ => "none".to_owned(),
                };
                let alpha = match &text.fill {
                    Some(Paint::Color(color)) => color.a,
                    _ => 0,
                };
                rows.push(TextDumpRow {
                    text: text.run.text.clone(),
                    font: text
                        .font
                        .postscript_name
                        .clone()
                        .or_else(|| text.font.font_name.clone())
                        .unwrap_or_default(),
                    font_size: text.font_size,
                    fill,
                    alpha,
                    transform: text.transform.then(parent),
                    glyphs: text
                        .run
                        .glyphs
                        .iter()
                        .map(|glyph| (glyph.id, glyph.x, glyph.advance))
                        .collect(),
                });
            }
            _ => {}
        }
    }
}

fn dump_text(scene: &Scene, path: &str) -> std::io::Result<()> {
    let mut rows = Vec::new();
    walk_text(&scene.root, scene.root.transform, &mut rows);
    let mut out = String::from("text\tfont\tsize\tfill\talpha\ta\tb\tc\td\te\tf\tgids\n");
    for row in rows {
        let m = row.transform;
        let gids = row
            .glyphs
            .iter()
            .map(|(id, _, _)| id.to_string())
            .collect::<Vec<_>>()
            .join(",");
        out.push_str(&format!(
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\n",
            row.text.replace('\t', " ").replace('\n', " "),
            row.font,
            row.font_size,
            row.fill,
            row.alpha,
            m.a,
            m.b,
            m.c,
            m.d,
            m.e,
            m.f,
            gids
        ));
    }
    std::fs::write(path, out)
}

fn write_png(
    path: &str,
    width: u32,
    height: u32,
    rgba: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header()?;
        writer.write_image_data(rgba)?;
    }
    std::fs::write(path, out)?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<String> = std::env::args().collect();
    let path = args
        .get(1)
        .expect("usage: hayro-syntax-ir-poc <pdf> [page] [out.png]");
    let index: usize = args
        .get(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    let output = args.get(3).map(String::as_str).unwrap_or("syntax-ir.png");
    let bytes = std::fs::read(path)?;
    let start = Instant::now();
    let pdf = Pdf::new(Arc::new(bytes)).map_err(|error| format!("{error:?}"))?;
    println!(
        "opened {} pages in {:?}",
        pdf.pages().len(),
        start.elapsed()
    );
    let page = &pdf.pages()[index];
    let mut stats = Stats::default();
    let start = Instant::now();
    let scene = build_scene(page, &mut stats);
    println!(
        "scene {:?}x{:?} in {:?}: text_runs={} glyphs={} paths={} images={} clips={} skipped={}",
        scene.size.width,
        scene.size.height,
        start.elapsed(),
        stats.text_runs,
        stats.glyphs,
        stats.paths,
        stats.images,
        stats.clips,
        stats.skipped_ops
    );
    let mut target = RasterTarget::from_size(scene.size, 96.0)?;
    let mut renderer = CpuRenderer::with_defaults();
    let start = Instant::now();
    renderer.render_scene(&scene, &mut target)?;
    println!("render in {:?}", start.elapsed());
    write_png(
        output,
        u32::from(target.width()),
        u32::from(target.height()),
        target.data(),
    )?;
    if let Some(dump) = args.get(4) {
        dump_text(&scene, dump)?;
        println!("wrote text dump {dump}");
    }
    println!(
        "empty_glyphs={} samples={:?}",
        stats.empty_glyphs, stats.glyph_samples
    );
    for item in scene_text(&scene) {
        println!("text item: {:?}", item);
    }
    Ok(())
}

fn scene_text(scene: &Scene) -> Vec<String> {
    let mut items = Vec::new();
    fn walk(group: &Group, items: &mut Vec<String>) {
        for element in &group.children {
            match element {
                Element::Group(child) => walk(child, items),
                Element::Text(text) => items.push(text.run.text.clone()),
                _ => {}
            }
        }
    }
    walk(&scene.root, &mut items);
    items
}
