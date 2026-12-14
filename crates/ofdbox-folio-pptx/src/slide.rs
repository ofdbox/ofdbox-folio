//! Slide shape tree parsing: `p:spTree` and the shapes inside it.
//!
//! This turn reads what makes a slide recognisable: rectangles, rounded
//! rectangles, ellipses, lines and connector shapes, with their placement,
//! rotation, flips, solid or gradient fills, strokes and grouping. Pictures,
//! tables, charts and text bodies are recognised and reported, not invented.
//!
//! Every coordinate is converted from EMU to millimetres here, and the shape's
//! own space stays `0,0 .. extent`; the transform carries placement, rotation and
//! flips, exactly as Fixed IR expects.

use ofdbox_folio_ir::{
    ComposedGroup, ComposedItem, ComposedShape, Diagnostic, DiagnosticCode, FillRule,
};

use crate::PptxError;
use crate::shape::{ParseCtx, ShapeProperties, parse_group_properties, parse_sp_pr};
use crate::xml::{XmlReader, skip_element, xml_error};

/// Maximum nesting depth of `p:grpSp`.
pub(crate) const MAX_GROUP_DEPTH: u32 = 64;

/// What one slide part contributes to its composed page.
pub(crate) struct SlideContent {
    /// Shapes in z-order.
    pub items: Vec<ComposedItem>,
    /// Diagnostics collected while reading.
    pub diagnostics: Vec<Diagnostic>,
}

/// Parse a `p:sld` part.
pub(crate) fn read(text: &str) -> Result<SlideContent, PptxError> {
    let mut reader = XmlReader::from_str(text);
    let mut items = Vec::new();
    let mut ctx = ParseCtx::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if element.local_name().as_ref() == "spTree" {
                    parse_shape_tree(&mut reader, &mut items, &mut ctx, 0)?;
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    ctx.finish();
    Ok(SlideContent {
        items,
        diagnostics: ctx.diagnostics,
    })
}

fn parse_shape_tree(
    reader: &mut XmlReader<'_>,
    items: &mut Vec<ComposedItem>,
    ctx: &mut ParseCtx,
    depth: u32,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                parse_tree_child(reader, items, ctx, depth, &element)?;
            }
            quick_xml::events::Event::Empty(element) => {
                // A shape with no children carries nothing this slice can use.
                if element.local_name().as_ref() == "sp" {
                    ctx.unplaced_shapes += 1;
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:spTree has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_tree_child(
    reader: &mut XmlReader<'_>,
    items: &mut Vec<ComposedItem>,
    ctx: &mut ParseCtx,
    depth: u32,
    element: &quick_xml::events::BytesStart<'_>,
) -> Result<(), PptxError> {
    match element.local_name().as_ref() {
        "sp" | "cxnSp" => {
            if let Some(item) = parse_shape(reader, ctx)? {
                items.push(item);
            }
        }
        "grpSp" => {
            if let Some(item) = parse_group(reader, ctx, depth, element)? {
                items.push(item);
            }
        }
        "pic" => {
            ctx.skipped_pictures += 1;
            skip_element(reader, element)?;
        }
        "graphicFrame" => {
            ctx.skipped_frames += 1;
            skip_element(reader, element)?;
        }
        "AlternateContent" => {
            // `mc:Choice` and `mc:Fallback` describe the same shape twice; the
            // shape reader does not understand the extension vocabularies yet, so
            // both branches are skipped rather than drawn twice.
            ctx.skipped_alternate_content += 1;
            skip_element(reader, element)?;
        }
        _ => skip_element(reader, element)?,
    }
    Ok(())
}

fn parse_shape(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<Option<ComposedItem>, PptxError> {
    let mut properties = ShapeProperties::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "spPr" => properties = parse_sp_pr(reader, ctx)?,
                "txBody" => {
                    ctx.skipped_text += 1;
                    skip_element(reader, &element)?;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:sp has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    if !properties.xfrm.is_placed() {
        ctx.unplaced_shapes += 1;
        return Ok(None);
    }
    Ok(Some(composed_shape(properties)))
}

fn parse_group(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    depth: u32,
    start: &quick_xml::events::BytesStart<'_>,
) -> Result<Option<ComposedItem>, PptxError> {
    if depth >= MAX_GROUP_DEPTH {
        ctx.warn(
            DiagnosticCode::LimitExceeded,
            "group nesting is deeper than the limit; the subtree was skipped",
        );
        skip_element(reader, start)?;
        return Ok(None);
    }
    let mut xfrm = None;
    let mut children = Vec::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "grpSpPr" => xfrm = Some(parse_group_properties(reader)?),
                "sp" | "cxnSp" => {
                    if let Some(item) = parse_shape(reader, ctx)? {
                        children.push(item);
                    }
                }
                "grpSp" => {
                    if let Some(item) = parse_group(reader, ctx, depth + 1, &element)? {
                        children.push(item);
                    }
                }
                "pic" => {
                    ctx.skipped_pictures += 1;
                    skip_element(reader, &element)?;
                }
                "graphicFrame" => {
                    ctx.skipped_frames += 1;
                    skip_element(reader, &element)?;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:grpSp has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    let xfrm = xfrm.unwrap_or_default();
    if children.is_empty() {
        return Ok(None);
    }
    Ok(Some(ComposedItem::Group(ComposedGroup {
        transform: xfrm.group_matrix(),
        clip: None,
        opacity: 1.0,
        children,
    })))
}

fn composed_shape(properties: ShapeProperties) -> ComposedItem {
    let (geometry, fill, stroke, _approximated) = properties.build();
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry,
        transform: properties.xfrm.matrix(),
        fill,
        stroke,
        rule: FillRule::NonZero,
        text: None,
        link: None,
    }))
}
