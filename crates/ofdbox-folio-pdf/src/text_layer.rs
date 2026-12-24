//! Text layer extraction shared by both PDF reading backends.
//!
//! Turning a page scene into selectable text and searchable lines does not depend on how the
//! page was parsed, so this lives outside the `lopdf` reader.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Element, GlyphRun, Group, Matrix, Rect, Scene, TextItem, TextLayer, TextLine,
};
pub(crate) fn build_text_layer(scene: &Scene, index: usize) -> TextLayer {
    let mut items = Vec::new();
    let mut lines = Vec::new();
    collect_text(&scene.root, Matrix::IDENTITY, &mut items, &mut lines);
    merge_lines(&mut lines);
    TextLayer {
        page: index,
        items,
        lines,
    }
}

fn collect_text(
    group: &Group,
    parent: Matrix,
    items: &mut Vec<TextItem>,
    lines: &mut Vec<TextLine>,
) {
    let transform = group.transform.then(parent);
    for element in &group.children {
        collect_text_element(element, transform, items, lines);
    }
}

fn collect_text_element(
    element: &Element,
    transform: Matrix,
    items: &mut Vec<TextItem>,
    lines: &mut Vec<TextLine>,
) {
    match element {
        Element::Group(child) => collect_text(child, transform, items, lines),
        Element::Text(text) => {
            let item_transform = text.transform.then(transform);
            let bbox = text_bbox(&text.run, text.font_size, item_transform);
            let index = items.len() as u32;
            items.push(TextItem {
                run: Arc::clone(&text.run),
                transform: item_transform,
                bbox,
                font: Arc::clone(&text.font),
                font_size: text.font_size,
            });
            lines.push(TextLine {
                items: index..index + 1,
                bbox,
                baseline: bbox.bottom(),
            });
        }
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                collect_text_element(child, transform, items, lines);
            }
        }
        _ => {}
    }
}

fn merge_lines(lines: &mut Vec<TextLine>) {
    let mut merged: Vec<TextLine> = Vec::with_capacity(lines.len());
    for line in lines.drain(..) {
        if let Some(previous) = merged.last_mut()
            && (previous.baseline - line.baseline).abs() <= line.bbox.height.max(0.1) * 0.5
        {
            previous.bbox = union(previous.bbox, line.bbox);
            previous.items.end = line.items.end;
            continue;
        }
        merged.push(line);
    }
    *lines = merged;
}

pub(crate) fn text_bbox(run: &GlyphRun, size: f64, transform: Matrix) -> Rect {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for glyph in &run.glyphs {
        min_x = min_x.min(glyph.x);
        max_x = max_x.max(glyph.x + glyph.advance);
        min_y = min_y.min(glyph.y - size);
        max_y = max_y.max(glyph.y + size * 0.2);
    }
    if !min_x.is_finite() {
        return Rect::default();
    }
    transform.transform_rect(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

pub(crate) fn union(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = a.right().max(b.right());
    let bottom = a.bottom().max(b.bottom());
    Rect::new(x, y, right - x, bottom - y)
}
