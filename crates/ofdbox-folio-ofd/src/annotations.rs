//! Annotation metadata exposed through `DocumentInfo`.
//!
//! OFD `Annot/@Type` maps to `AnnotationInfo::subtype` and `Annot/@Subtype` maps to
//! `AnnotationInfo::appearance_state`. The visibility, print, zoom, rotation and read-only
//! attributes are packed into the existing annotation flag bits. The appearance boundary
//! supplies the rectangle; when it is omitted, the union of the appearance object boundaries
//! is used. OFD annotation `Parameters` are exposed through
//! `AnnotationInfo::parameters`, and URI/Goto actions on appearance objects are exposed
//! through `AnnotationInfo::actions` with page IDs resolved to page indices. An annotation index entry whose
//! `PageID` matches no page falls back to a `Page_<n>` file-path segment so malformed writers do
//! not hide otherwise valid annotations.

use std::collections::HashMap;

use ofdbox_core::model::annotation::Annot;
use ofdbox_core::model::definition::{Action, ActionEvent, ActionKind, GotoKind};
use ofdbox_core::model::document::{Document, PageEntry};
use ofdbox_core::model::page::{GraphicObject, GraphicUnit};
use ofdbox_folio_ir::{
    AnnotationAction, AnnotationActionValue, AnnotationInfo, DateTime, LinkTarget, Rect,
};

use crate::package::Loaded;

/// PDF annotation flag bits populated from the OFD visibility and behavior attributes.
const FLAG_HIDDEN: i64 = 1 << 1;
const FLAG_PRINT: i64 = 1 << 2;
const FLAG_NO_ZOOM: i64 = 1 << 3;
const FLAG_NO_ROTATE: i64 = 1 << 4;
const FLAG_READ_ONLY: i64 = 1 << 6;

/// Reads page annotation metadata from the annotation index and per-page annotation files.
///
/// Missing or malformed annotation files are skipped because annotation metadata is optional.
pub(crate) fn read(document: &Loaded<Document>, pages: &[PageEntry]) -> Vec<AnnotationInfo> {
    let Some(location) = document.data.annotations.as_ref() else {
        return Vec::new();
    };
    let Ok(index) = document.context().load_annotations(location) else {
        return Vec::new();
    };

    let mut page_indices = HashMap::with_capacity(pages.len());
    for (index, page) in pages.iter().enumerate() {
        page_indices.entry(page.id.as_str()).or_insert(index);
    }

    let mut annotations = Vec::new();
    for page in &index.data.pages {
        let page_index = page_indices
            .get(page.page_id.as_str())
            .copied()
            .or_else(|| page_index_from_path(page.file_loc.as_str(), pages.len()));
        let Some(page_index) = page_index else {
            continue;
        };
        let Ok(page_annot) = index.context().load_page_annot(&page.file_loc) else {
            continue;
        };
        for annot in &page_annot.annots {
            let mut info = annotation_info(page_index, annot);
            info.actions = annotation_actions(annot, |id| page_indices.get(id).copied());
            annotations.push(info);
        }
    }
    annotations
}

/// Some writers put a template or page-sequence ID in `Annotations/Page/@PageID` while still
/// naming the annotation file after the real page. Use the `Page_<n>` path segment as a fallback.
fn page_index_from_path(path: &str, page_count: usize) -> Option<usize> {
    path_page_number(path).filter(|index| *index < page_count)
}

pub(crate) fn path_page_number(path: &str) -> Option<usize> {
    path.split('/').find_map(|segment| {
        segment
            .strip_prefix("Page_")
            .and_then(|value| value.parse::<usize>().ok())
    })
}

pub(crate) fn annotation_info(page: usize, annot: &Annot) -> AnnotationInfo {
    let rect = appearance_rect(annot);
    let mut flags = 0;
    if !annot.visible {
        flags |= FLAG_HIDDEN;
    }
    if annot.print {
        flags |= FLAG_PRINT;
    }
    if annot.no_zoom {
        flags |= FLAG_NO_ZOOM;
    }
    if annot.no_rotate {
        flags |= FLAG_NO_ROTATE;
    }
    if annot.read_only {
        flags |= FLAG_READ_ONLY;
    }
    AnnotationInfo {
        page: Some(page),
        subtype: annot.annot_type.to_string(),
        rect,
        contents: annot.remark.clone(),
        author: (!annot.creator.is_empty()).then(|| annot.creator.clone()),
        name: Some(annot.id.to_string()),
        appearance_state: annot.subtype.clone(),
        flags,
        has_appearance: !annot.appearance.page_block.objects.is_empty(),
        color: None,
        opacity: None,
        modified_at: parse_ofd_date(&annot.last_mod_date),
        border_width: None,
        border_dash: Vec::new(),
        additional_actions: Vec::new(),
        actions: Vec::new(),
        parameters: annot
            .parameters
            .as_ref()
            .map(|parameters| {
                parameters
                    .parameters
                    .iter()
                    .map(|parameter| {
                        (
                            parameter.name.clone(),
                            AnnotationActionValue::Text(parameter.value.clone()),
                        )
                    })
                    .collect()
            })
            .unwrap_or_default(),
    }
}

pub(crate) fn annotation_actions(
    annot: &Annot,
    page_index: impl Fn(&str) -> Option<usize>,
) -> Vec<AnnotationAction> {
    let mut actions = Vec::new();
    collect_actions(
        &annot.appearance.page_block.objects,
        &page_index,
        &mut actions,
    );
    actions
}

fn collect_actions(
    objects: &[GraphicObject],
    page_index: &impl Fn(&str) -> Option<usize>,
    output: &mut Vec<AnnotationAction>,
) {
    for object in objects {
        if let GraphicObject::PageBlock(block) = object {
            collect_actions(&block.block.objects, page_index, output);
            continue;
        }
        let Some(unit) = object_common_unit(object) else {
            continue;
        };
        let Some(actions) = &unit.actions else {
            continue;
        };
        for action in &actions.actions {
            if let Some(action) = map_action(action, page_index) {
                output.push(action);
            }
        }
    }
}

fn object_common_unit(object: &GraphicObject) -> Option<&GraphicUnit> {
    match object {
        GraphicObject::Text(object) => Some(&object.content.graphic),
        GraphicObject::Path(object) => Some(&object.content.graphic),
        GraphicObject::Image(object) => Some(&object.content.graphic),
        GraphicObject::Composite(object) => Some(&object.content.graphic),
        GraphicObject::PageBlock(_) => None,
    }
}

pub(crate) fn map_action(
    action: &Action,
    page_index: &impl Fn(&str) -> Option<usize>,
) -> Option<AnnotationAction> {
    let event = match &action.event {
        ActionEvent::Do => "DO".to_owned(),
        ActionEvent::Po => "PO".to_owned(),
        ActionEvent::Click => "A".to_owned(),
        ActionEvent::Other(event) if event.eq_ignore_ascii_case("click") => "A".to_owned(),
        ActionEvent::Other(event) => event.clone(),
    };
    let (kind, target) = match &action.kind {
        ActionKind::Goto(goto) => match &goto.kind {
            GotoKind::Dest(destination) => (
                "Goto",
                LinkTarget::Page(page_index(destination.page_id.to_string().as_str())?),
            ),
            GotoKind::Bookmark(_) => return None,
        },
        ActionKind::Uri(uri) => ("Uri", LinkTarget::Uri(uri.uri.clone())),
        _ => return None,
    };
    Some(AnnotationAction {
        event,
        kind: kind.to_owned(),
        target: Some(target),
        parameters: Vec::new(),
        next: Vec::new(),
    })
}

fn appearance_rect(annot: &Annot) -> Rect {
    if let Some(boundary) = annot.appearance.boundary {
        return Rect::new(boundary.x, boundary.y, boundary.width, boundary.height);
    }
    let mut bounds = None;
    collect_bounds(&annot.appearance.page_block.objects, &mut bounds);
    bounds.unwrap_or_default()
}

fn collect_bounds(objects: &[GraphicObject], bounds: &mut Option<Rect>) {
    for object in objects {
        let boundary = match object {
            GraphicObject::Text(object) => object.content.graphic.boundary,
            GraphicObject::Path(object) => object.content.graphic.boundary,
            GraphicObject::Image(object) => object.content.graphic.boundary,
            GraphicObject::Composite(object) => object.content.graphic.boundary,
            GraphicObject::PageBlock(block) => {
                collect_bounds(&block.block.objects, bounds);
                continue;
            }
        };
        if boundary.width <= 0.0 || boundary.height <= 0.0 {
            continue;
        }
        let rect = Rect::new(boundary.x, boundary.y, boundary.width, boundary.height);
        *bounds = Some(match *bounds {
            None => rect,
            Some(current) => union(current, rect),
        });
    }
}

fn union(left: Rect, right: Rect) -> Rect {
    let x = left.x.min(right.x);
    let y = left.y.min(right.y);
    let right_edge = (left.x + left.width).max(right.x + right.width);
    let bottom_edge = (left.y + left.height).max(right.y + right.height);
    Rect::new(x, y, right_edge - x, bottom_edge - y)
}

pub(crate) fn parse_ofd_date(value: &str) -> Option<DateTime> {
    let text = value.trim();
    let bytes = text.as_bytes();
    if bytes.len() >= 14 && bytes[..14].iter().all(|byte| byte.is_ascii_digit()) {
        let year = i32::try_from(number_from(text, 0, 4)?).ok()?;
        let month = number_from(text, 4, 2)?;
        let day = number_from(text, 6, 2)?;
        let hour = number_from(text, 8, 2)?;
        let minute = number_from(text, 10, 2)?;
        let second = number_from(text, 12, 2)?;
        return checked_datetime(year, month, day, hour, minute, second);
    }
    if bytes.len() < 10 {
        return None;
    }
    if !matches!(bytes[4], b'-' | b'/') || !matches!(bytes[7], b'-' | b'/') {
        return None;
    }
    let year = i32::try_from(number_from(text, 0, 4)?).ok()?;
    let month = number_from(text, 5, 2)?;
    let day = number_from(text, 8, 2)?;
    let time = text
        .get(10..)
        .map(|value| value.trim_start_matches([' ', 'T']))
        .unwrap_or_default();
    let (hour, minute, second) = if time.len() >= 8 && matches!(time.as_bytes()[2], b':') {
        (
            number_from(time, 0, 2)?,
            number_from(time, 3, 2)?,
            number_from(time, 6, 2)?,
        )
    } else {
        (0, 0, 0)
    };
    checked_datetime(year, month, day, hour, minute, second)
}

fn checked_datetime(
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
) -> Option<DateTime> {
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    Some(DateTime {
        year,
        month: u8::try_from(month).ok()?,
        day: u8::try_from(day).ok()?,
        hour: u8::try_from(hour).ok()?,
        minute: u8::try_from(minute).ok()?,
        second: u8::try_from(second).ok()?,
        utc_offset_minutes: 0,
    })
}

fn number_from(text: &str, start: usize, length: usize) -> Option<u32> {
    let bytes = text.as_bytes();
    if start + length > bytes.len() {
        return None;
    }
    let mut value = 0_u32;
    for &byte in &bytes[start..start + length] {
        if !byte.is_ascii_digit() {
            return None;
        }
        value = value * 10 + u32::from(byte - b'0');
    }
    Some(value)
}
