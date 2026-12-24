//! AcroForm value filling for PDF documents.
//!
//! This module updates field values and regenerates simple appearance streams. It is
//! available with the `lopdf-pdf` feature because editing needs a mutable PDF object
//! graph; the read-only `hayro-syntax` backend can still read the resulting document.

use std::collections::HashMap;

use lopdf::{Dictionary, Document, Object, ObjectId, Stream, StringFormat, dictionary};

use crate::PdfError;
use crate::error::parse_error;

#[derive(Clone)]
struct FieldSnapshot {
    name: String,
    field_id: ObjectId,
    widget_ids: Vec<ObjectId>,
    kind: String,
    default_appearance: Option<String>,
    quadding: i64,
    flags: i64,
}

#[derive(Clone, Copy)]
struct AppearanceStyle {
    font_size: f64,
    color: [f64; 3],
}

fn resolve<'a>(document: &'a Document, object: &'a Object) -> Option<&'a Object> {
    document.dereference(object).ok().map(|(_, value)| value)
}

fn object_id(object: &Object) -> Option<ObjectId> {
    match object {
        Object::Reference(id) => Some(*id),
        _ => None,
    }
}

fn number(object: &Object) -> Option<f64> {
    match object {
        Object::Integer(value) => Some(*value as f64),
        Object::Real(value) => Some(f64::from(*value)),
        _ => None,
    }
}

fn pdf_text(object: &Object) -> Option<String> {
    match object {
        Object::String(bytes, _) => Some(crate::decode_pdf_string(bytes)),
        Object::Name(name) => Some(String::from_utf8_lossy(name).into_owned()),
        _ => None,
    }
}

fn catalog(document: &Document) -> Option<&Dictionary> {
    let root = document.trailer.get(b"Root").ok()?;
    resolve(document, root)?.as_dict().ok()
}

fn catalog_id(document: &Document) -> Option<ObjectId> {
    let root = document.trailer.get(b"Root").ok()?;
    object_id(root)
}

fn acroform(document: &Document) -> Option<&Dictionary> {
    catalog(document)?
        .get(b"AcroForm")
        .ok()
        .and_then(|object| resolve(document, object))
        .and_then(|object| object.as_dict().ok())
}

fn encode_pdf_text(value: &str) -> Object {
    if value.is_ascii() {
        Object::String(value.as_bytes().to_vec(), StringFormat::Literal)
    } else {
        let mut bytes = vec![0xFE, 0xFF];
        for unit in value.encode_utf16() {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        Object::String(bytes, StringFormat::Hexadecimal)
    }
}

fn dict_text(dict: &Dictionary, key: &[u8]) -> Option<String> {
    dict.get(key)
        .ok()
        .and_then(pdf_text)
        .filter(|text| !text.is_empty())
}

fn dict_number(dict: &Dictionary, key: &[u8]) -> Option<f64> {
    dict.get(key).ok().and_then(number)
}

#[allow(clippy::too_many_arguments)]
fn collect_fields(
    document: &Document,
    object: &Object,
    prefix: &str,
    inherited_kind: Option<&str>,
    inherited_da: Option<&str>,
    inherited_quadding: Option<i64>,
    inherited_flags: Option<i64>,
    fields: &mut Vec<FieldSnapshot>,
    seen: &mut Vec<ObjectId>,
    depth: usize,
) {
    if depth > 16 {
        return;
    }
    let Some((id, dict)) = document
        .dereference(object)
        .ok()
        .and_then(|(id, value)| value.as_dict().ok().map(|dict| (id, dict)))
    else {
        return;
    };
    if let Some(id) = id
        && seen.contains(&id)
    {
        return;
    }
    if let Some(id) = id {
        seen.push(id);
    }
    let partial = dict_text(dict, b"T").unwrap_or_default();
    let name = if prefix.is_empty() {
        partial.clone()
    } else if partial.is_empty() {
        prefix.to_owned()
    } else {
        format!("{prefix}.{partial}")
    };
    let kind = dict
        .get(b"FT")
        .ok()
        .and_then(pdf_text)
        .or_else(|| inherited_kind.map(str::to_owned));
    let da = dict
        .get(b"DA")
        .ok()
        .and_then(pdf_text)
        .or_else(|| inherited_da.map(str::to_owned));
    let quadding = dict_number(dict, b"Q")
        .map(|value| value as i64)
        .or(inherited_quadding)
        .unwrap_or(0);
    let flags = dict_number(dict, b"Ff")
        .map(|value| value as i64)
        .or(inherited_flags)
        .unwrap_or(0);

    let mut widgets = Vec::new();
    if dict.get(b"Subtype").ok().and_then(pdf_text).as_deref() == Some("Widget")
        && let Some(field_id) = id
    {
        widgets.push(field_id);
    }
    let mut child_fields = 0usize;
    let kids = dict
        .get(b"Kids")
        .ok()
        .and_then(|object| resolve(document, object))
        .and_then(|object| object.as_array().ok());
    if let Some(kids) = kids {
        for kid in kids {
            let Some((kid_id, kid_dict)) = document
                .dereference(kid)
                .ok()
                .and_then(|(id, value)| value.as_dict().ok().map(|dict| (id, dict)))
            else {
                continue;
            };
            let kid_partial = dict_text(kid_dict, b"T");
            let is_widget =
                kid_dict.get(b"Subtype").ok().and_then(pdf_text).as_deref() == Some("Widget");
            if is_widget && kid_partial.as_deref().is_none_or(str::is_empty) {
                if let Some(kid_id) = kid_id {
                    widgets.push(kid_id);
                }
            } else {
                child_fields += 1;
                if let Some(kid_id) = kid_id {
                    collect_fields(
                        document,
                        &Object::Reference(kid_id),
                        &name,
                        kind.as_deref(),
                        da.as_deref(),
                        Some(quadding),
                        Some(flags),
                        fields,
                        seen,
                        depth + 1,
                    );
                }
            }
        }
    }
    if !name.is_empty()
        && child_fields == 0
        && let (Some(field_id), Some(kind)) = (id, kind)
    {
        fields.push(FieldSnapshot {
            name,
            field_id,
            widget_ids: widgets,
            kind,
            default_appearance: da,
            quadding,
            flags,
        });
    }
}

fn form_fields(document: &Document) -> Vec<FieldSnapshot> {
    let mut fields = Vec::new();
    let Some(form) = acroform(document) else {
        return fields;
    };
    let Some(entries) = form
        .get(b"Fields")
        .ok()
        .and_then(|object| resolve(document, object))
        .and_then(|object| object.as_array().ok())
    else {
        return fields;
    };
    let mut seen = Vec::new();
    for entry in entries {
        collect_fields(
            document,
            entry,
            "",
            None,
            None,
            None,
            None,
            &mut fields,
            &mut seen,
            0,
        );
    }
    fields
}

fn parse_appearance(value: Option<&str>) -> AppearanceStyle {
    let mut style = AppearanceStyle {
        font_size: 12.0,
        color: [0.0, 0.0, 0.0],
    };
    let Some(value) = value else {
        return style;
    };
    let tokens: Vec<&str> = value.split_ascii_whitespace().collect();
    for index in 0..tokens.len() {
        match tokens[index] {
            "Tf" if index >= 2 => {
                if let Ok(size) = tokens[index - 1].parse::<f64>()
                    && size > 0.0
                {
                    style.font_size = size;
                }
            }
            "g" if index >= 1 => {
                if let Ok(gray) = tokens[index - 1].parse::<f64>() {
                    style.color = [gray, gray, gray];
                }
            }
            "rg" if index >= 3 => {
                if let (Ok(r), Ok(g), Ok(b)) = (
                    tokens[index - 3].parse::<f64>(),
                    tokens[index - 2].parse::<f64>(),
                    tokens[index - 1].parse::<f64>(),
                ) {
                    style.color = [r, g, b];
                }
            }
            "k" if index >= 4 => {
                if let (Ok(c), Ok(m), Ok(y), Ok(k)) = (
                    tokens[index - 4].parse::<f64>(),
                    tokens[index - 3].parse::<f64>(),
                    tokens[index - 2].parse::<f64>(),
                    tokens[index - 1].parse::<f64>(),
                ) {
                    style.color = [
                        (1.0 - c) * (1.0 - k),
                        (1.0 - m) * (1.0 - k),
                        (1.0 - y) * (1.0 - k),
                    ];
                }
            }
            _ => {}
        }
    }
    style
}

fn appearance_font_name(value: Option<&str>) -> String {
    let Some(value) = value else {
        return "Helv".to_owned();
    };
    let tokens: Vec<&str> = value.split_ascii_whitespace().collect();
    for index in 0..tokens.len() {
        if tokens[index] == "Tf" && index >= 2 {
            let name = tokens[index - 2].trim_start_matches('/');
            if !name.is_empty() {
                return name.to_owned();
            }
        }
    }
    "Helv".to_owned()
}

fn encode_winansi(text: &str) -> Vec<u8> {
    use crate::glyph_names::BaseEncoding;
    let mut bytes = Vec::with_capacity(text.len());
    for character in text.chars() {
        if let Some(code) = (0..=255_u8).find(|code| {
            BaseEncoding::WinAnsi
                .glyph_name(*code)
                .and_then(crate::glyph_names::name_to_unicode)
                == Some(character)
        }) {
            bytes.push(code);
        } else {
            bytes.push(b'?');
        }
    }
    bytes
}

fn pdf_literal_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('(');
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\{byte:03o}")),
        }
    }
    out.push(')');
    out
}

enum AppearanceTextEncoding {
    WinAnsi,
    Type0(HashMap<char, u16>),
}

fn decode_utf16be(bytes: &[u8]) -> Option<char> {
    let units: Vec<u16> = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_be_bytes(*pair))
        .collect();
    char::decode_utf16(units).find_map(|character| character.ok())
}

fn parse_cmap_hex(token: &str) -> Option<Vec<u8>> {
    let hex = token.strip_prefix('<')?.strip_suffix('>')?;
    if hex.len() % 2 != 0 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let mut bytes = Vec::with_capacity(hex.len() / 2);
    for pair in hex.as_bytes().as_chunks::<2>().0 {
        let pair = std::str::from_utf8(pair).ok()?;
        bytes.push(u8::from_str_radix(pair, 16).ok()?);
    }
    Some(bytes)
}

fn parse_to_unicode_codes(data: &[u8]) -> HashMap<char, u16> {
    let text = String::from_utf8_lossy(data);
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut map = HashMap::new();
    let mut index = 0usize;
    while index < tokens.len() {
        match tokens[index] {
            "beginbfchar" => {
                index += 1;
                while index < tokens.len() && tokens[index] != "endbfchar" {
                    let Some(source) = parse_cmap_hex(tokens[index]) else {
                        index += 1;
                        continue;
                    };
                    let Some(destination) = tokens
                        .get(index + 1)
                        .and_then(|token| parse_cmap_hex(token))
                    else {
                        break;
                    };
                    if let Some(source_bytes) = source.as_chunks::<2>().0.first()
                        && let Some(character) = decode_utf16be(&destination)
                    {
                        map.entry(character)
                            .or_insert(u16::from_be_bytes(*source_bytes));
                    }
                    index += 2;
                }
            }
            "beginbfrange" => {
                index += 1;
                while index < tokens.len() && tokens[index] != "endbfrange" {
                    let Some(start_bytes) = parse_cmap_hex(tokens[index]) else {
                        index += 1;
                        continue;
                    };
                    let Some(end_bytes) = tokens
                        .get(index + 1)
                        .and_then(|token| parse_cmap_hex(token))
                    else {
                        break;
                    };
                    let Some(start) = start_bytes
                        .as_chunks::<2>()
                        .0
                        .first()
                        .map(|bytes| u32::from(u16::from_be_bytes(*bytes)))
                    else {
                        index += 2;
                        continue;
                    };
                    let Some(end) = end_bytes
                        .as_chunks::<2>()
                        .0
                        .first()
                        .map(|bytes| u32::from(u16::from_be_bytes(*bytes)))
                    else {
                        index += 2;
                        continue;
                    };
                    let Some(third) = tokens.get(index + 2).copied() else {
                        break;
                    };
                    if third == "[" {
                        index += 3;
                        let mut code = start;
                        while index < tokens.len() && tokens[index] != "]" {
                            if code <= end
                                && let Some(destination) = parse_cmap_hex(tokens[index])
                                && let Some(character) = decode_utf16be(&destination)
                                && let Ok(code16) = u16::try_from(code)
                            {
                                map.entry(character).or_insert(code16);
                            }
                            code = code.saturating_add(1);
                            index += 1;
                        }
                        if tokens.get(index).is_some() {
                            index += 1;
                        }
                    } else if let Some(destination_bytes) = parse_cmap_hex(third)
                        && let Some(base_character) = decode_utf16be(&destination_bytes)
                    {
                        let base = base_character as u32;
                        for offset in 0..=end.saturating_sub(start) {
                            if let Some(character) = char::from_u32(base.saturating_add(offset))
                                && let Ok(code) = u16::try_from(start.saturating_add(offset))
                            {
                                map.entry(character).or_insert(code);
                            }
                        }
                        index += 3;
                    } else {
                        index += 2;
                    }
                }
            }
            _ => index += 1,
        }
    }
    map
}

fn type0_code_map(document: &Document, font: &Object) -> Option<HashMap<char, u16>> {
    let font_dict = match font {
        Object::Reference(id) => document.get_dictionary(*id).ok()?,
        Object::Dictionary(dict) => dict,
        _ => return None,
    };
    let subtype = font_dict.get(b"Subtype").ok().and_then(pdf_text)?;
    if subtype != "Type0" {
        return None;
    }
    let to_unicode = font_dict.get(b"ToUnicode").ok()?;
    let stream = resolve(document, to_unicode)?.as_stream().ok()?;
    let bytes = stream.decompressed_content().ok()?;
    let map = parse_to_unicode_codes(&bytes);
    (!map.is_empty()).then_some(map)
}

fn encode_appearance_text(line: &str, encoding: &AppearanceTextEncoding) -> String {
    match encoding {
        AppearanceTextEncoding::WinAnsi => pdf_literal_string(&encode_winansi(line)),
        AppearanceTextEncoding::Type0(map) => {
            let mut encoded = String::from("<");
            for character in line.chars() {
                let code = map.get(&character).copied().unwrap_or(0);
                encoded.push_str(&format!("{code:04X}"));
            }
            encoded.push('>');
            encoded
        }
    }
}

fn format_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let mut text = format!("{value:.4}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

fn color_from_array(object: Option<&Object>) -> Option<[f64; 3]> {
    let values: Vec<f64> = object?.as_array().ok()?.iter().filter_map(number).collect();
    match values.as_slice() {
        [gray] => Some([*gray, *gray, *gray]),
        [r, g, b] => Some([*r, *g, *b]),
        [c, m, y, k] => Some([
            (1.0 - c) * (1.0 - k),
            (1.0 - m) * (1.0 - k),
            (1.0 - y) * (1.0 - k),
        ]),
        _ => None,
    }
}

fn find_font_object(document: &Document, field_id: ObjectId, font_name: &str) -> Option<Object> {
    let lookup = |dr: &Dictionary| -> Option<Object> {
        let fonts = dr
            .get(b"Font")
            .ok()
            .and_then(|object| resolve(document, object))?;
        let font = fonts.as_dict().ok()?.get(font_name.as_bytes()).ok()?;
        match font {
            Object::Reference(_) => Some(font.clone()),
            Object::Dictionary(dict) => Some(Object::Dictionary(dict.clone())),
            _ => None,
        }
    };
    let mut current = Some(field_id);
    for _ in 0..16 {
        let Some(id) = current else {
            break;
        };
        let Ok(dict) = document.get_dictionary(id) else {
            break;
        };
        if let Ok(dr) = dict.get(b"DR")
            && let Some(dr) = resolve(document, dr).and_then(|object| object.as_dict().ok())
            && let Some(font) = lookup(dr)
        {
            return Some(font);
        }
        current = dict.get(b"Parent").ok().and_then(object_id);
    }
    let dr = acroform(document)?
        .get(b"DR")
        .ok()
        .and_then(|object| resolve(document, object))?
        .as_dict()
        .ok()?;
    lookup(dr)
}

fn widget_rect(document: &Document, widget_id: ObjectId) -> Option<(f64, f64, f64, f64)> {
    let dict = document.get_dictionary(widget_id).ok()?;
    let values: Vec<f64> = dict
        .get(b"Rect")
        .ok()?
        .as_array()
        .ok()?
        .iter()
        .filter_map(number)
        .collect();
    if values.len() < 4 {
        return None;
    }
    let (x0, x1) = (values[0].min(values[2]), values[0].max(values[2]));
    let (y0, y1) = (values[1].min(values[3]), values[1].max(values[3]));
    ((x1 - x0) > 1.0e-6 && (y1 - y0) > 1.0e-6).then_some((x0, y0, x1 - x0, y1 - y0))
}

fn widget_style(
    document: &Document,
    widget_id: ObjectId,
) -> (Option<[f64; 3]>, Option<[f64; 3]>, f64) {
    let Ok(dict) = document.get_dictionary(widget_id) else {
        return (None, None, 0.0);
    };
    let mk = dict
        .get(b"MK")
        .ok()
        .and_then(|object| object.as_dict().ok());
    let background = mk.and_then(|mk| color_from_array(mk.get(b"BG").ok()));
    let border_color = mk.and_then(|mk| color_from_array(mk.get(b"BC").ok()));
    let border_width = dict
        .get(b"BS")
        .ok()
        .and_then(|object| object.as_dict().ok())
        .and_then(|bs| bs.get(b"W").ok().and_then(number))
        .or_else(|| {
            dict.get(b"Border")
                .ok()
                .and_then(|object| object.as_array().ok())
                .and_then(|array| array.first().and_then(number))
        })
        .unwrap_or(0.0);
    (background, border_color, border_width)
}

#[allow(clippy::too_many_arguments)]
fn text_appearance_content(
    value: &str,
    width: f64,
    height: f64,
    font_name: &str,
    style: AppearanceStyle,
    quadding: i64,
    background: Option<[f64; 3]>,
    border_color: Option<[f64; 3]>,
    mut border_width: f64,
    text_encoding: &AppearanceTextEncoding,
) -> Vec<u8> {
    let mut content = String::new();
    if let Some([r, g, b]) = background {
        content.push_str(&format!(
            "{} {} {} rg 0 0 {} {} re f\n",
            format_number(r),
            format_number(g),
            format_number(b),
            format_number(width),
            format_number(height)
        ));
    }
    if border_color.is_some() && border_width <= 0.0 {
        border_width = 1.0;
    }
    if let (Some([r, g, b]), true) = (border_color, border_width > 0.0) {
        content.push_str(&format!(
            "{} {} {} RG {} w 0 0 {} {} re S\n",
            format_number(r),
            format_number(g),
            format_number(b),
            format_number(border_width),
            format_number(width),
            format_number(height)
        ));
    }
    if !value.is_empty() {
        let lines: Vec<&str> = value.split('\n').collect();
        let character_count = value.chars().count().max(1) as f64;
        let mut font_size = style.font_size;
        if font_size <= 0.0 {
            let by_height = height * 0.75 / lines.len().max(1) as f64;
            let by_width = width * 0.9 / (character_count * 0.5);
            font_size = by_height.min(by_width).clamp(4.0, 72.0);
        }
        let margin = 1.5_f64;
        let line_height = font_size * 1.2;
        let single_y = ((height - font_size) / 2.0).max(0.0) + font_size * 0.2;
        let multiline_y = height - margin - font_size * 0.8;
        let base_y = if lines.len() == 1 {
            single_y
        } else {
            multiline_y
        };
        for (line_index, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let count = line.chars().count().max(1) as f64;
            let estimate = count * font_size * 0.5;
            let x = match quadding {
                1 => ((width - estimate) / 2.0).max(margin),
                2 => (width - margin - estimate).max(margin),
                _ => margin,
            };
            let y = base_y - line_index as f64 * line_height;
            if y < -font_size {
                break;
            }
            content.push_str(&format!(
                "BT /{} {} Tf {} {} {} rg 1 0 0 1 {} {} Tm {} Tj ET\n",
                font_name,
                format_number(font_size),
                format_number(style.color[0]),
                format_number(style.color[1]),
                format_number(style.color[2]),
                format_number(x),
                format_number(y),
                encode_appearance_text(line, text_encoding)
            ));
        }
    }
    format!(
        "q\n0 0 {} {} re W n\n{}Q\n",
        format_number(width),
        format_number(height),
        content
    )
    .into_bytes()
}

fn add_appearance_stream(
    document: &mut Document,
    width: f64,
    height: f64,
    font_name: Option<&str>,
    font_object: Option<&Object>,
    content: Vec<u8>,
) -> ObjectId {
    let mut stream_dict = dictionary! {
        "Type" => "XObject",
        "Subtype" => "Form",
        "BBox" => vec![0.into(), 0.into(), Object::Real(width as f32), Object::Real(height as f32)]
    };
    if let (Some(name), Some(font)) = (font_name, font_object) {
        let mut fonts = Dictionary::new();
        fonts.set(name.as_bytes().to_vec(), font.clone());
        let mut resources = Dictionary::new();
        resources.set("Font", Object::Dictionary(fonts));
        stream_dict.set("Resources", Object::Dictionary(resources));
    }
    document.add_object(Stream::new(stream_dict, content))
}

fn checkmark_stream(document: &mut Document, width: f64, height: f64, checked: bool) -> ObjectId {
    let content = if checked {
        format!(
            "q 1.5 w 0 G {} {} m {} {} l {} {} l S Q\n",
            format_number(width * 0.18),
            format_number(height * 0.48),
            format_number(width * 0.4),
            format_number(height * 0.2),
            format_number(width * 0.82),
            format_number(height * 0.8)
        )
    } else {
        "q Q\n".to_owned()
    };
    document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), Object::Real(width as f32), Object::Real(height as f32)]
        },
        content.into_bytes(),
    ))
}

fn widget_button_states(document: &Document, widget_id: ObjectId) -> Option<Vec<Vec<u8>>> {
    let widget = document.get_dictionary(widget_id).ok()?;
    let appearance = resolve(document, widget.get(b"AP").ok()?)?;
    let normal = appearance.as_dict().ok()?.get(b"N").ok()?;
    let states = resolve(document, normal)?.as_dict().ok()?;
    Some(states.iter().map(|(name, _)| name.clone()).collect())
}

fn set_need_appearances(document: &mut Document) {
    let Some(root) = catalog_id(document) else {
        return;
    };
    let form_ref = document
        .get_dictionary(root)
        .ok()
        .and_then(|catalog| catalog.get(b"AcroForm").ok())
        .and_then(object_id);
    if let Some(form_id) = form_ref {
        if let Ok(form) = document.get_dictionary_mut(form_id) {
            form.set("NeedAppearances", false);
        }
    } else if let Ok(catalog) = document.get_dictionary_mut(root)
        && let Ok(Object::Dictionary(form)) = catalog.get_mut(b"AcroForm")
    {
        form.set("NeedAppearances", false);
    }
}

fn update_choice_indices(document: &mut Document, field_id: ObjectId, value: &str) {
    let options: Vec<String> = document
        .get_dictionary(field_id)
        .ok()
        .and_then(|dict| dict.get(b"Opt").ok())
        .and_then(|object| object.as_array().ok())
        .map(|array| {
            array
                .iter()
                .filter_map(|object| match object {
                    Object::Array(pair) => pair.last().and_then(pdf_text),
                    other => pdf_text(other),
                })
                .collect()
        })
        .unwrap_or_default();
    if let Some(index) = options.iter().position(|option| option == value)
        && let Ok(dict) = document.get_dictionary_mut(field_id)
    {
        dict.set("I", Object::Array(vec![Object::Integer(index as i64)]));
    }
}

/// Fills AcroForm fields in an existing PDF and returns the rewritten document.
///
/// `values` contains fully qualified field names (for example `"group.child"`) and their
/// new values. Updated text and choice widgets receive regenerated normal appearance
/// streams; button fields select the requested appearance state. `/NeedAppearances` is
/// cleared because appearances have been regenerated.
pub fn fill_acroform<K: AsRef<str>, V: AsRef<str>>(
    bytes: &[u8],
    values: &[(K, V)],
) -> Result<Vec<u8>, PdfError> {
    fill_acroform_with_password(bytes, values, None)
}

/// Like [`fill_acroform`], opening an encrypted document with `password` when needed.
pub fn fill_acroform_with_password<K: AsRef<str>, V: AsRef<str>>(
    bytes: &[u8],
    values: &[(K, V)],
    password: Option<&str>,
) -> Result<Vec<u8>, PdfError> {
    let mut document = crate::load_document(bytes, password)?;
    fill_document(&mut document, values)?;
    let mut output = Vec::new();
    document.save_to(&mut output).map_err(parse_error)?;
    Ok(output)
}

pub(crate) fn fill_document<K: AsRef<str>, V: AsRef<str>>(
    document: &mut Document,
    values: &[(K, V)],
) -> Result<(), PdfError> {
    let fields = form_fields(document);
    let mut map: HashMap<String, FieldSnapshot> = HashMap::new();
    for field in fields {
        // Duplicate fully qualified names are legal for widget-only siblings; combine
        // their widgets so all physical widgets receive the new appearance.
        map.entry(field.name.clone())
            .and_modify(|existing| {
                for widget in &field.widget_ids {
                    if !existing.widget_ids.contains(widget) {
                        existing.widget_ids.push(*widget);
                    }
                }
            })
            .or_insert(field);
    }
    let mut helvetica: Option<ObjectId> = None;
    for (name, value) in values {
        let name = name.as_ref();
        let value = value.as_ref();
        let Some(field) = map.get(name).cloned() else {
            return Err(PdfError::Unsupported(format!(
                "AcroForm field not found: {name}"
            )));
        };
        match field.kind.as_str() {
            "Tx" | "Ch" => {
                if let Ok(dict) = document.get_dictionary_mut(field.field_id) {
                    dict.set("V", encode_pdf_text(value));
                }
                if field.kind == "Ch" {
                    update_choice_indices(document, field.field_id, value);
                }
                let font_name = appearance_font_name(field.default_appearance.as_deref());
                let font_object = match find_font_object(document, field.field_id, &font_name) {
                    Some(font) => Some(font),
                    None => {
                        let id = if let Some(id) = helvetica {
                            id
                        } else {
                            let id = document.add_object(dictionary! {
                                "Type" => "Font",
                                "Subtype" => "Type1",
                                "BaseFont" => "Helvetica",
                                "Encoding" => "WinAnsiEncoding"
                            });
                            helvetica = Some(id);
                            id
                        };
                        Some(Object::Reference(id))
                    }
                };
                let style = parse_appearance(field.default_appearance.as_deref());
                let text_encoding = font_object
                    .as_ref()
                    .and_then(|font| type0_code_map(document, font))
                    .map(AppearanceTextEncoding::Type0)
                    .unwrap_or(AppearanceTextEncoding::WinAnsi);
                let display_value = if field.kind == "Tx" && field.flags & (1 << 13) != 0 {
                    value
                        .chars()
                        .map(|character| {
                            if character.is_whitespace() {
                                character
                            } else {
                                '*'
                            }
                        })
                        .collect()
                } else {
                    value.to_owned()
                };
                for widget_id in field.widget_ids.clone() {
                    let Some((_, _, width, height)) = widget_rect(document, widget_id) else {
                        continue;
                    };
                    let (background, border_color, border_width) =
                        widget_style(document, widget_id);
                    let content = text_appearance_content(
                        &display_value,
                        width,
                        height,
                        &font_name,
                        style,
                        field.quadding,
                        background,
                        border_color,
                        border_width,
                        &text_encoding,
                    );
                    let stream_id = add_appearance_stream(
                        document,
                        width,
                        height,
                        Some(&font_name),
                        font_object.as_ref(),
                        content,
                    );
                    if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                        dict.set("AP", dictionary! { "N" => Object::Reference(stream_id) });
                    }
                }
            }
            "Btn" => {
                let state = value.trim_start_matches('/').trim().to_owned();
                if state.is_empty() {
                    return Err(PdfError::Unsupported(format!(
                        "button field {name} needs a non-empty state name"
                    )));
                }
                let off = b"Off".to_vec();
                let radio = field.flags & (1 << 15) != 0;
                let widget_states = field
                    .widget_ids
                    .iter()
                    .map(|id| (*id, widget_button_states(document, *id)))
                    .collect::<Vec<_>>();
                if radio {
                    let any_states = widget_states.iter().any(|(_, states)| states.is_some());
                    let state_exists = widget_states.iter().any(|(_, states)| {
                        states.as_ref().is_some_and(|names| {
                            names.iter().any(|name| name.as_slice() == state.as_bytes())
                        })
                    });
                    if state != "Off" {
                        if !any_states {
                            if widget_states.len() != 1 {
                                return Err(PdfError::Unsupported(format!(
                                    "radio button field {name} has no appearance states"
                                )));
                            }
                        } else if !state_exists {
                            return Err(PdfError::Unsupported(format!(
                                "radio button field {name} has no state {state}"
                            )));
                        }
                    }
                    let selected = if state == "Off" {
                        off.clone()
                    } else {
                        state.as_bytes().to_vec()
                    };
                    if let Ok(dict) = document.get_dictionary_mut(field.field_id) {
                        dict.set("V", Object::Name(selected.clone()));
                    }
                    for (widget_id, states) in widget_states {
                        match states {
                            Some(names) => {
                                let widget_state = if selected == off
                                    || names.iter().any(|name| name.as_slice() == selected)
                                {
                                    selected.clone()
                                } else {
                                    off.clone()
                                };
                                if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                    dict.set("AS", Object::Name(widget_state));
                                }
                            }
                            None if state != "Off" && !any_states => {
                                if let Some((_, _, width, height)) =
                                    widget_rect(document, widget_id)
                                {
                                    let off_id = checkmark_stream(document, width, height, false);
                                    let on_id = checkmark_stream(document, width, height, true);
                                    let mut ap_states = Dictionary::new();
                                    ap_states.set("Off", Object::Reference(off_id));
                                    ap_states.set(selected.clone(), Object::Reference(on_id));
                                    if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                        dict.set(
                                            "AP",
                                            dictionary! { "N" => Object::Dictionary(ap_states) },
                                        );
                                        dict.set("AS", Object::Name(selected.clone()));
                                    }
                                } else if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                    dict.set("AS", Object::Name(selected.clone()));
                                }
                            }
                            None => {
                                if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                    dict.set("AS", Object::Name(off.clone()));
                                }
                            }
                        }
                    }
                    continue;
                }
                let any_states = widget_states.iter().any(|(_, states)| states.is_some());
                let selected = if state == "Off" {
                    off.clone()
                } else if any_states {
                    let mut names = widget_states
                        .iter()
                        .filter_map(|(_, states)| states.as_ref())
                        .flat_map(|names| names.iter())
                        .filter(|name| name.as_slice() != off.as_slice())
                        .cloned()
                        .collect::<Vec<_>>();
                    names.sort();
                    names.dedup();
                    if names.iter().any(|name| name.as_slice() == state.as_bytes()) {
                        state.as_bytes().to_vec()
                    } else if names.len() == 1 {
                        names.remove(0)
                    } else {
                        return Err(PdfError::Unsupported(format!(
                            "button field {name} has no state {state}"
                        )));
                    }
                } else {
                    state.as_bytes().to_vec()
                };
                if let Ok(dict) = document.get_dictionary_mut(field.field_id) {
                    dict.set("V", Object::Name(selected.clone()));
                }
                for (widget_id, states) in widget_states {
                    match states {
                        Some(names) => {
                            let widget_state = if selected == off
                                || names.iter().any(|name| name.as_slice() == selected)
                            {
                                selected.clone()
                            } else {
                                off.clone()
                            };
                            if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                dict.set("AS", Object::Name(widget_state));
                            }
                        }
                        None => {
                            let on_state = if selected == off {
                                b"Yes".to_vec()
                            } else {
                                selected.clone()
                            };
                            if let Some((_, _, width, height)) = widget_rect(document, widget_id) {
                                let off_id = checkmark_stream(document, width, height, false);
                                let on_id = checkmark_stream(document, width, height, true);
                                let mut ap_states = Dictionary::new();
                                ap_states.set("Off", Object::Reference(off_id));
                                ap_states.set(on_state, Object::Reference(on_id));
                                if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                    dict.set(
                                        "AP",
                                        dictionary! { "N" => Object::Dictionary(ap_states) },
                                    );
                                    dict.set("AS", Object::Name(selected.clone()));
                                }
                            } else if let Ok(dict) = document.get_dictionary_mut(widget_id) {
                                dict.set("AS", Object::Name(selected.clone()));
                            }
                        }
                    }
                }
            }
            other => {
                return Err(PdfError::Unsupported(format!(
                    "AcroForm field {name} has unsupported type {other}"
                )));
            }
        }
    }
    set_need_appearances(document);
    Ok(())
}
