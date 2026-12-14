//! Slide shape tree parsing: `p:spTree` and the shapes and pictures inside it.
//!
//! This slice reads what makes a slide recognisable: rectangles, rounded
//! rectangles, ellipses, lines and connector shapes with their placement,
//! rotation, flips, solid or gradient fills, strokes and grouping, plus
//! pictures. Tables, charts, diagrams and text bodies are recognised and
//! reported, not invented.
//!
//! Every coordinate is converted from EMU to millimetres here, and a shape's own
//! space stays `0,0 .. extent`; the transform carries placement, rotation and
//! flips, exactly as Fixed IR expects.

use std::sync::Arc;

use ofdbox_folio_ir::{
    AssetId, Clip, ComposedGroup, ComposedImage, ComposedItem, ComposedShape, Diagnostic,
    DiagnosticCode, FillRule, Matrix, Rect,
};

use crate::PptxError;
use crate::shape::{ParseCtx, ShapeProperties, Xfrm, parse_group_properties, parse_sp_pr};
use crate::text::TextBody;
use crate::xml::{XmlReader, attr, attr_f64, attr_prefixed, attr_u64, skip_element, xml_error};

/// Maximum nesting depth of `p:grpSp`.
const MAX_GROUP_DEPTH: u32 = 64;

/// Resolves a picture's relationship id into an image asset.
///
/// The resolver lives in [`crate::presentation`], which owns the package; the
/// error string is user-facing and ends up in a diagnostic.
pub(crate) type ImageResolver<'a> = &'a mut dyn FnMut(&str) -> Result<AssetId, String>;

/// What one slide part contributes to its composed page.
pub(crate) struct SlideContent {
    /// Shapes in z-order.
    pub items: Vec<ComposedItem>,
    /// Diagnostics collected while reading.
    pub diagnostics: Vec<Diagnostic>,
}

/// Parse a `p:sld` part.
pub(crate) fn read(
    text: &str,
    resolve_image: ImageResolver<'_>,
    theme: Option<Arc<crate::theme::Theme>>,
    color_map: crate::theme::ColorMap,
) -> Result<SlideContent, PptxError> {
    let mut reader = XmlReader::from_str(text);
    let mut items = Vec::new();
    let mut ctx = ParseCtx {
        theme,
        color_map,
        ..ParseCtx::default()
    };
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if element.local_name().as_ref() == "spTree" {
                    parse_shape_tree(&mut reader, &mut items, &mut ctx, 0, resolve_image)?;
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
    resolve_image: ImageResolver<'_>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                parse_tree_child(reader, items, ctx, depth, &element, resolve_image)?;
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
    resolve_image: ImageResolver<'_>,
) -> Result<(), PptxError> {
    match element.local_name().as_ref() {
        "sp" | "cxnSp" => {
            if let Some(item) = parse_shape(reader, ctx)? {
                items.push(item);
            }
        }
        "grpSp" => {
            if let Some(item) = parse_group(reader, ctx, depth, element, resolve_image)? {
                items.push(item);
            }
        }
        "pic" => {
            if let Some(item) = parse_picture(reader, ctx, resolve_image)? {
                items.push(item);
            }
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
    let mut text: Option<TextBody> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "spPr" => properties = parse_sp_pr(reader, ctx)?,
                "txBody" => text = Some(crate::text::parse_tx_body(reader, ctx)?),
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
    Ok(Some(composed_shape(properties, text)))
}

fn parse_group(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    depth: u32,
    start: &quick_xml::events::BytesStart<'_>,
    resolve_image: ImageResolver<'_>,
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
                    if let Some(item) = parse_group(reader, ctx, depth + 1, &element, resolve_image)?
                    {
                        children.push(item);
                    }
                }
                "pic" => {
                    if let Some(item) = parse_picture(reader, ctx, resolve_image)? {
                        children.push(item);
                    }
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

/// The cropped-away part of a picture, as fractions of the source image.
#[derive(Clone, Copy, Debug, Default)]
struct Crop {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Crop {
    fn is_empty(self) -> bool {
        self.left == 0.0 && self.top == 0.0 && self.right == 0.0 && self.bottom == 0.0
    }

    /// Clamp into a range that still leaves a picture to show.
    fn clamped(self) -> Self {
        let edge = 0.999;
        let left = self.left.clamp(0.0, edge);
        let top = self.top.clamp(0.0, edge);
        let right = self.right.clamp(0.0, edge - left);
        let bottom = self.bottom.clamp(0.0, edge - top);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
}

fn parse_picture(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve_image: ImageResolver<'_>,
) -> Result<Option<ComposedItem>, PptxError> {
    let mut embed: Option<String> = None;
    let mut crop = Crop::default();
    let mut alpha = 1.0_f32;
    let mut xfrm = Xfrm::default();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "blipFill" => parse_blip_fill(reader, ctx, &mut embed, &mut crop, &mut alpha)?,
                "spPr" => xfrm = parse_sp_pr(reader, ctx)?.xfrm,
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => break,
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:pic has no end tag".to_owned()));
            }
            _ => {}
        }
    }
    let Some(embed) = embed else {
        ctx.warn(
            DiagnosticCode::Image,
            "a picture has no embedded image reference; it was skipped",
        );
        return Ok(None);
    };
    let asset = match resolve_image(&embed) {
        Ok(asset) => asset,
        Err(message) => {
            ctx.warn(DiagnosticCode::Image, message);
            return Ok(None);
        }
    };
    if !xfrm.is_placed() {
        ctx.unplaced_shapes += 1;
        return Ok(None);
    }
    Ok(Some(composed_picture(asset, crop.clamped(), alpha, xfrm)))
}

fn parse_blip_fill(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    embed: &mut Option<String>,
    crop: &mut Crop,
    alpha: &mut f32,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "blip" => {
                    *embed = image_reference(&element);
                    parse_blip(reader, ctx, alpha)?;
                }
                "srcRect" => {
                    read_crop(&element, crop);
                    skip_element(reader, &element)?;
                }
                "tile" => {
                    ctx.warn(
                        DiagnosticCode::Approximation,
                        "a tiled picture fill is drawn stretched instead",
                    );
                    skip_element(reader, &element)?;
                }
                "stretch" => skip_element(reader, &element)?,
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => match element.local_name().as_ref() {
                "blip" => *embed = image_reference(&element),
                "srcRect" => read_crop(&element, crop),
                _ => {}
            },
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:blipFill has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

fn parse_blip(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    alpha: &mut f32,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "alphaModFix" => {
                    set_alpha(alpha, &element);
                    skip_element(reader, &element)?;
                }
                "duotone" | "biLevel" | "clrChange" => {
                    ctx.warn(
                        DiagnosticCode::Paint,
                        format!(
                            "a:{} on a picture is not supported; the picture is drawn unmodified",
                            element.local_name().as_ref()
                        ),
                    );
                    skip_element(reader, &element)?;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "alphaModFix" {
                    set_alpha(alpha, &element);
                }
            }
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:blip has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// `r:embed` on `a:blip`; the prefixed form is the relationship id.
fn image_reference(element: &quick_xml::events::BytesStart<'_>) -> Option<String> {
    attr_prefixed(element, "embed").or_else(|| attr(element, "embed"))
}

fn set_alpha(alpha: &mut f32, element: &quick_xml::events::BytesStart<'_>) {
    if let Some(amount) = attr_u64(element, "amt") {
        *alpha = (amount.min(100_000) as f32 / 100_000.0).clamp(0.0, 1.0);
    }
}

fn read_crop(element: &quick_xml::events::BytesStart<'_>, crop: &mut Crop) {
    let fraction = |name: &str| attr_f64(element, name).map(|value| value / 100_000.0);
    crop.left = fraction("l").unwrap_or(0.0);
    crop.top = fraction("t").unwrap_or(0.0);
    crop.right = fraction("r").unwrap_or(0.0);
    crop.bottom = fraction("b").unwrap_or(0.0);
}

/// Build the composed item for a picture.
///
/// A cropped picture is drawn larger than its visible box and clipped to it: the
/// renderer has no source rectangle, so the crop is reproduced through the clip
/// instead of through the image.
fn composed_picture(asset: AssetId, crop: Crop, alpha: f32, xfrm: Xfrm) -> ComposedItem {
    let width = xfrm.extent.width.max(0.0);
    let height = xfrm.extent.height.max(0.0);
    if crop.is_empty() {
        return ComposedItem::Image(ComposedImage {
            asset,
            rect: Rect::new(0.0, 0.0, width, height),
            transform: xfrm.matrix(),
            alpha,
            link: None,
        });
    }
    let full_width = width / (1.0 - crop.left - crop.right).max(0.01);
    let full_height = height / (1.0 - crop.top - crop.bottom).max(0.01);
    let clip = Rect::new(0.0, 0.0, width, height).to_path();
    ComposedItem::Group(ComposedGroup {
        // The group carries the picture's placement; the image is drawn at the
        // size the uncropped picture would need and shifted by the crop.
        transform: xfrm.matrix(),
        clip: Some(Arc::new(Clip {
            path: Arc::new(clip),
            rule: FillRule::NonZero,
        })),
        opacity: 1.0,
        children: vec![ComposedItem::Image(ComposedImage {
            asset,
            rect: Rect::new(0.0, 0.0, full_width, full_height),
            transform: Matrix::translate(-crop.left * full_width, -crop.top * full_height),
            alpha,
            link: None,
        })],
    })
}

fn composed_shape(properties: ShapeProperties, text: Option<TextBody>) -> ComposedItem {
    let (geometry, fill, stroke, _approximated) = properties.build();
    let text = text.map(|body| body.into_flow_box(properties.xfrm.extent));
    ComposedItem::Shape(Box::new(ComposedShape {
        geometry,
        transform: properties.xfrm.matrix(),
        fill,
        stroke,
        rule: FillRule::NonZero,
        text,
        link: None,
    }))
}

#[cfg(test)]
mod tests {
    use super::{Crop, composed_picture};
    use crate::shape::Xfrm;
    use ofdbox_folio_ir::{AssetId, ComposedItem, Matrix, Point, Size};

    fn xfrm() -> Xfrm {
        Xfrm {
            offset: Point::new(10.0, 20.0),
            extent: Size::new(40.0, 20.0),
            ..Xfrm::default()
        }
    }

    #[test]
    fn an_uncropped_picture_is_a_plain_image() {
        let item = composed_picture(AssetId::new(1), Crop::default(), 1.0, xfrm());
        match item {
            ComposedItem::Image(image) => {
                assert_eq!(image.rect.width, 40.0);
                assert_eq!(image.transform, Matrix::translate(10.0, 20.0));
            }
            other => panic!("expected an image, got {other:?}"),
        }
    }

    #[test]
    fn a_cropped_picture_is_clipped_and_enlarged() {
        let crop = Crop {
            left: 0.25,
            right: 0.25,
            ..Crop::default()
        };
        let item = composed_picture(AssetId::new(1), crop, 1.0, xfrm());
        match item {
            ComposedItem::Group(group) => {
                assert!(group.clip.is_some());
                assert_eq!(group.transform, Matrix::translate(10.0, 20.0));
                match &group.children[0] {
                    ComposedItem::Image(image) => {
                        // A quarter cut from each side doubles the drawn width.
                        assert!((image.rect.width - 80.0).abs() < 1e-9);
                        assert!((image.transform.e + 20.0).abs() < 1e-9);
                    }
                    other => panic!("expected an image in the group, got {other:?}"),
                }
            }
            other => panic!("expected a clipped group, got {other:?}"),
        }
    }

    #[test]
    fn a_whole_picture_crop_is_clamped() {
        let crop = Crop {
            left: 1.0,
            right: 1.0,
            top: 1.0,
            bottom: 1.0,
        }
        .clamped();
        assert!(1.0 - crop.left - crop.right > 0.0);
        assert!(1.0 - crop.top - crop.bottom > 0.0);
    }
}
