//! Slide shape tree parsing: `p:spTree` and the shapes, pictures and text inside
//! it, plus the template mode used for masters and layouts.
//!
//! A shape's placement, rotation and flips are converted from EMU to millimetres
//! here, and its own space stays `0,0 .. extent`; the transform carries the rest,
//! exactly as Fixed IR expects. Text bodies become flow boxes and are typeset by
//! the page engine.
//!
//! A placeholder that declares no placement of its own inherits it from the
//! layout (or master) through [`SlideTemplate`], which is how a real deck's title
//! and body get their geometry.

use std::sync::Arc;

use ofdbox_folio_ir::{
    AssetId, Block, Clip, ColumnWidth, ComposedGroup, ComposedImage, ComposedItem, ComposedShape,
    Diagnostic, DiagnosticCode, FillRule, FlowBox, Geometry, Inline, Insets, Margins, Matrix,
    Paint, Paragraph, Path, PathBuilder, PathSegment, Point, Rect, Rgba, Shadow, Size, StrokePaint,
    StrokeStyle, Table, TableWidth, TextReflection, Twips,
};

use crate::PptxError;
use crate::pattern;
use crate::shape::{
    LineEndKind, ParseCtx, ShapeEffects, ShapeProperties, Xfrm, parse_background,
    parse_group_properties, parse_sp_pr,
};
use crate::template::{PlaceholderTemplate, SlideTemplate, role_of};
use crate::text::TextBody;
use crate::xml::{XmlReader, attr, attr_f64, attr_prefixed, attr_u64, skip_element, xml_error};

/// Maximum nesting depth of `p:grpSp`.
const MAX_GROUP_DEPTH: u32 = 64;

/// What a slide part asks for besides its own XML.
pub(crate) enum PartRequest<'a> {
    /// A picture relationship; `effects` are the `a:blip` colour effects
    /// (`a:duotone`, `a:lum`, ...) to bake into a raster image.
    Image {
        /// The relationship id.
        rel_id: &'a str,
        /// The colour effects listed on the blip.
        effects: &'a [ofdbox_folio_ir::ImageEffect],
    },
    /// A chart relationship; the chart part's XML is the answer.
    Chart {
        /// The relationship id.
        rel_id: &'a str,
    },
    /// A SmartArt diagram; `data_rel_id` is the `r:dm` relationship of its
    /// `dgm:relIds`, which identifies the matching stored drawing part.
    DiagramDrawing {
        /// The diagram data relationship id.
        data_rel_id: &'a str,
    },
    /// A chart's user-shape drawing; `rel_id` names the chart relationship
    /// from the same slide, master or layout as the other parts.
    ChartUserShapes {
        /// The chart relationship id.
        rel_id: &'a str,
    },
    /// An embedded OLE object's VML preview image, looked up by its VML shape
    /// id (`o:spid` on the object, or the shape's `id` when it has none).
    OlePreview {
        /// The VML shape id.
        spid: &'a str,
    },
}

/// What a part a slide points at turned out to be.
pub(crate) enum Part {
    /// A picture: a raster asset, or items read from a metafile.
    Image(ImageSource),
    /// A chart part's XML.
    Chart(Arc<str>),
    /// A chart's user-shape drawing XML (`c:userShapes`).
    ChartUserShapes(Arc<str>),
    /// An embedded OLE object's preview image and crop.
    OlePreview(Arc<OlePreview>),
    /// A SmartArt diagram's stored drawing XML.
    DiagramDrawing(Arc<str>),
}

/// An embedded OLE object's preview picture from the slide's VML drawing.
pub(crate) struct OlePreview {
    /// The preview image source, raster or vector metafile.
    source: ImageSource,
    /// The crop fractions declared on the VML `v:imagedata`.
    crop: Crop,
}

impl OlePreview {
    /// Combine an image source with the crop read from its VML shape.
    pub(crate) fn new(source: ImageSource, crop: Crop) -> Self {
        Self { source, crop }
    }
}

/// Read the preview of the VML shape `spid` from a VML drawing part.
///
/// Returns the `v:imagedata` relationship id and its crop fractions.
pub(crate) fn vml_preview(text: &str, spid: &str) -> Option<(String, Crop)> {
    let mut reader = XmlReader::from_str(text);
    let mut matching = false;
    let mut found: Option<(String, Crop)> = None;
    loop {
        match reader.read_event().ok()? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "shape" => {
                    matching = attr(&element, "spid").as_deref() == Some(spid)
                        || attr(&element, "id").as_deref() == Some(spid);
                }
                "imagedata" if matching => {
                    if let Some(image) = vml_image(&element) {
                        found = Some(image);
                    }
                }
                _ => {}
            },
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "imagedata"
                    && matching
                    && let Some(image) = vml_image(&element)
                {
                    found = Some(image);
                }
            }
            quick_xml::events::Event::End(element) => {
                if element.local_name().as_ref() == "shape" && matching {
                    if found.is_some() {
                        return found;
                    }
                    matching = false;
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    found
}

fn vml_image(element: &quick_xml::events::BytesStart<'_>) -> Option<(String, Crop)> {
    let rel_id = attr(element, "relid")?;
    Some((
        rel_id,
        Crop {
            left: vml_fraction(attr(element, "cropleft").as_deref()),
            top: vml_fraction(attr(element, "croptop").as_deref()),
            right: vml_fraction(attr(element, "cropright").as_deref()),
            bottom: vml_fraction(attr(element, "cropbottom").as_deref()),
        },
    ))
}

/// A VML percentage: `xxxxf` is fixed-point 1/65536, `xx%` a percentage and a
/// plain value a fraction.
fn vml_fraction(value: Option<&str>) -> f64 {
    let Some(text) = value.map(str::trim) else {
        return 0.0;
    };
    if let Some(fixed) = text.strip_suffix(['f', 'F']) {
        return fixed
            .parse::<f64>()
            .map(|value| value / 65_536.0)
            .unwrap_or(0.0);
    }
    if let Some(percent) = text.strip_suffix('%') {
        return percent
            .parse::<f64>()
            .map(|value| value / 100.0)
            .unwrap_or(0.0);
    }
    text.parse::<f64>().unwrap_or(0.0)
}

/// Place an embedded object's preview image in its graphic frame.
pub(crate) fn compose_ole_preview(
    preview: &OlePreview,
    xfrm: Xfrm,
    ctx: &mut ParseCtx,
) -> ComposedItem {
    match &preview.source {
        ImageSource::Raster(asset) => {
            composed_picture(*asset, preview.crop.clamped(), 1.0, xfrm, None)
        }
        ImageSource::Metafile(picture) => {
            metafile_picture(picture, preview.crop.clamped(), 1.0, xfrm, None, ctx)
        }
    }
}

/// What a picture's relationship resolves to.
pub(crate) enum ImageSource {
    /// A raster image asset, with any `a:blip` colour effects already baked in.
    Raster(AssetId),
    /// A vector metafile read into composed items in its own millimetre space.
    Metafile(Arc<MetafilePicture>),
}

/// A metafile picture: its natural size and its drawing.
pub(crate) struct MetafilePicture {
    /// Natural width in millimetres.
    pub width: f64,
    /// Natural height in millimetres.
    pub height: f64,
    /// Drawing in paint order, in millimetres from the frame's top-left corner.
    pub items: Vec<ComposedItem>,
    /// Drawing records that were not reproduced.
    pub skipped: usize,
    /// Package part name, used in diagnostics.
    pub part: String,
    /// Native EMF+ coverage and legacy fallback details.
    pub diagnostics: ofdbox_folio_metafile::PictureDiagnostics,
}

/// Resolves the relationship ids a slide part points at — pictures, metafiles
/// and charts.
///
/// The resolver lives in [`crate::presentation`], which owns the package; the
/// error string is user-facing and ends up in a diagnostic.
pub(crate) type ImageResolver<'a> = &'a mut dyn FnMut(PartRequest<'_>) -> Result<Part, String>;

/// What one slide part contributes to its composed page.
pub(crate) struct SlideContent {
    /// Shapes in z-order.
    pub items: Vec<ComposedItem>,
    /// Page background declared by the slide itself.
    pub background: Option<PageBackground>,
    /// The slide declares `showMasterSp="0"`: master shapes are hidden.
    pub hide_master_shapes: bool,
    /// Diagnostics collected while reading.
    pub diagnostics: Vec<Diagnostic>,
}

/// A part's background: a fill over the page, or a picture behind everything.
#[derive(Clone, Debug)]
pub(crate) enum PageBackground {
    /// Solid or gradient fill over the whole page.
    Paint(Paint),
    /// A picture stretched over the whole page; a cropped one arrives as a
    /// clipped group.
    Picture(Box<ComposedItem>),
}

/// What a master or layout shape tree contributes.
pub(crate) struct TemplateTree {
    /// Non-placeholder shapes.
    pub items: Vec<ComposedItem>,
    /// Placeholders available for inheritance.
    pub placeholders: Vec<PlaceholderTemplate>,
}

/// Parse a `p:sld` part.
pub(crate) fn read(
    text: &str,
    resolve_image: ImageResolver<'_>,
    theme: Option<Arc<crate::theme::Theme>>,
    color_map: crate::theme::ColorMap,
    template: Option<&SlideTemplate>,
    default_text_style: Option<&crate::text::TemplateText>,
    page_size: Size,
) -> Result<SlideContent, PptxError> {
    let mut reader = XmlReader::from_str(text);
    let mut items = Vec::new();
    let mut background = None;
    let mut hide_master_shapes = false;
    let mut ctx = ParseCtx {
        theme,
        color_map,
        default_text_style: default_text_style.cloned(),
        ..ParseCtx::default()
    };
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "sld" => {
                    hide_master_shapes = matches!(
                        attr(&element, "showMasterSp").as_deref(),
                        Some("0" | "false")
                    );
                }
                "bg" => {
                    background = parse_background(&mut reader, &mut ctx, resolve_image, page_size)?;
                }
                "spTree" => parse_shape_tree(
                    &mut reader,
                    &mut items,
                    &mut ctx,
                    0,
                    resolve_image,
                    template,
                )?,
                _ => {}
            },
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    ctx.finish();
    Ok(SlideContent {
        items,
        background,
        hide_master_shapes,
        diagnostics: ctx.diagnostics,
    })
}

fn parse_shape_tree(
    reader: &mut XmlReader<'_>,
    items: &mut Vec<ComposedItem>,
    ctx: &mut ParseCtx,
    depth: u32,
    resolve_image: ImageResolver<'_>,
    template: Option<&SlideTemplate>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                parse_tree_child(reader, items, ctx, depth, &element, resolve_image, template)?;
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

#[allow(clippy::too_many_arguments)]
fn parse_tree_child(
    reader: &mut XmlReader<'_>,
    items: &mut Vec<ComposedItem>,
    ctx: &mut ParseCtx,
    depth: u32,
    element: &quick_xml::events::BytesStart<'_>,
    resolve_image: ImageResolver<'_>,
    template: Option<&SlideTemplate>,
) -> Result<(), PptxError> {
    match element.local_name().as_ref() {
        "sp" | "cxnSp" => {
            if let Some(item) = parse_shape(reader, ctx, template)? {
                items.push(item);
            }
        }
        "grpSp" => {
            if let Some(item) = parse_group(reader, ctx, depth, element, resolve_image, template)? {
                items.push(item);
            }
        }
        "pic" => {
            if let Some(item) = parse_picture(reader, ctx, resolve_image)? {
                items.push(item);
            }
        }
        "graphicFrame" => {
            if let Some(item) = crate::table::read_frame(reader, ctx, resolve_image)? {
                items.push(item);
            }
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
    template: Option<&SlideTemplate>,
) -> Result<Option<ComposedItem>, PptxError> {
    let mut properties = ShapeProperties::default();
    let mut text: Option<TextBody> = None;
    let mut reference: Option<(String, Option<String>)> = None;
    let mut matched: Option<&PlaceholderTemplate> = None;
    let mut style: Option<crate::shape::StyleText> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "nvSpPr" => {
                    reference = parse_placeholder_reference(reader)?;
                    matched = reference
                        .as_ref()
                        .and_then(|(kind, idx)| template?.placeholder(kind, idx.as_deref()));
                }
                "spPr" => properties = parse_sp_pr(reader, ctx)?,
                "style" => style = Some(crate::shape::parse_style_text(reader, ctx)?),
                "txBody" => {
                    let role = matched
                        .map(|placeholder| placeholder.role)
                        .or_else(|| reference.as_ref().map(|(kind, _)| role_of(kind)));
                    let role_template: Option<crate::text::TemplateText> = match (template, role) {
                        (Some(template), Some(role)) => Some(template.text_for(role).clone()),
                        // A shape without a placeholder role takes the
                        // master's `otherStyle`, refined by the
                        // presentation's `defaultTextStyle`.
                        (Some(template), None) => {
                            let other = template.text_for(crate::template::Role::Other);
                            Some(match &ctx.default_text_style {
                                Some(default) => other.merged_with(default),
                                None => other.clone(),
                            })
                        }
                        (None, Some(_)) => None,
                        (None, None) => ctx.default_text_style.clone(),
                    };
                    // The layout or master placeholder's `a:lstStyle` refines the
                    // role's text styles; the shape's own `a:lstStyle` refines
                    // those again inside the text body parser.
                    let mut merged = match (
                        role_template.as_ref(),
                        matched.and_then(|placeholder| placeholder.list_style.as_ref()),
                    ) {
                        (Some(role), Some(list)) => Some(role.merged_with(list)),
                        (None, Some(list)) => Some(list.clone()),
                        (role, None) => role.cloned(),
                    };
                    // A non-placeholder shape's `p:style` font reference gives
                    // its default face and colour (SmartArt drawings rely on
                    // it); the shape's own `a:lstStyle` still refines it.
                    if matched.is_none()
                        && let Some(style) = &style
                    {
                        let overlay = crate::text::font_reference_style(
                            style.family.clone(),
                            style.color.clone(),
                        );
                        merged = Some(match merged {
                            Some(base) => base.merged_with(&overlay),
                            None => overlay,
                        });
                    }
                    let base = matched.and_then(|placeholder| placeholder.body.as_ref());
                    text = Some(crate::text::parse_tx_body(
                        reader,
                        ctx,
                        base,
                        merged.as_ref(),
                    )?);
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
    if let Some(crate::shape::GeometryKind::Unsupported(name)) = &properties.geometry
        && ctx.skipped_presets.contains(name)
    {
        return Ok(None);
    }
    if !properties.xfrm.is_placed()
        && let Some(xfrm) = matched.and_then(|placeholder| placeholder.xfrm)
    {
        properties.xfrm = xfrm;
    }
    if !properties.xfrm.is_placed() {
        ctx.unplaced_shapes += 1;
        return Ok(None);
    }
    Ok(Some(composed_shape(properties, text)))
}

/// Read `p:nvSpPr`; the caller has consumed its start tag.
fn parse_placeholder_reference(
    reader: &mut XmlReader<'_>,
) -> Result<Option<(String, Option<String>)>, PptxError> {
    let mut reference = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "nvPr" => reference = parse_non_visual_properties(reader)?,
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => return Ok(reference),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:nvSpPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// Read `p:nvPr` and return the placeholder it declares.
fn parse_non_visual_properties(
    reader: &mut XmlReader<'_>,
) -> Result<Option<(String, Option<String>)>, PptxError> {
    let mut reference = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if element.local_name().as_ref() == "ph" {
                    reference = Some(placeholder_reference(&element));
                }
                skip_element(reader, &element)?;
            }
            quick_xml::events::Event::Empty(element) => {
                if element.local_name().as_ref() == "ph" {
                    reference = Some(placeholder_reference(&element));
                }
            }
            quick_xml::events::Event::End(_) => return Ok(reference),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:nvPr has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// The `(type, idx)` a `p:ph` declares; the type defaults to `obj`.
fn placeholder_reference(element: &quick_xml::events::BytesStart<'_>) -> (String, Option<String>) {
    let kind = attr(element, "type").unwrap_or_else(|| "obj".to_owned());
    let idx = attr(element, "idx").filter(|value| !value.is_empty() && value != "0");
    (kind, idx)
}

/// Read the shapes of a chart's user-shape drawing (`c:userShapes`).
///
/// PowerPoint stores annotations and text boxes drawn over a chart in a
/// separate drawing part related to the chart. The anchors only group the
/// shapes; each shape carries its own transform in chart-relative millimetres.
pub(crate) fn read_chart_user_shapes(
    xml: &str,
    ctx: &mut ParseCtx,
    resolve_image: ImageResolver<'_>,
) -> Result<Vec<ComposedItem>, PptxError> {
    let mut reader = XmlReader::from_str(xml);
    let mut items = Vec::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "sp" | "cxnSp" => {
                    if let Some(item) = parse_shape(&mut reader, ctx, None)? {
                        items.push(item);
                    }
                }
                "grpSp" => {
                    if let Some(item) =
                        parse_group(&mut reader, ctx, 1, &element, resolve_image, None)?
                    {
                        items.push(item);
                    }
                }
                "pic" => {
                    if let Some(item) = parse_picture(&mut reader, ctx, resolve_image)? {
                        items.push(item);
                    }
                }
                _ => {}
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => {}
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    Ok(items)
}

/// Read the shapes of a SmartArt diagram's stored drawing.
///
/// PowerPoint writes the laid-out shapes of a diagram into `drawingN.xml`, next
/// to the data and layout parts. Each shape carries its own transform, geometry
/// and text and uses the ordinary DrawingML element names, so the shapes go
/// through the normal shape reader; their coordinates are relative to the
/// diagram frame's origin.
pub(crate) fn read_diagram_drawing(
    xml: &str,
    ctx: &mut ParseCtx,
    resolve_image: ImageResolver<'_>,
) -> Result<Vec<ComposedItem>, PptxError> {
    let mut reader = XmlReader::from_str(xml);
    let mut items = Vec::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => {
                if element.local_name().as_ref() == "spTree" {
                    read_diagram_tree(&mut reader, ctx, resolve_image, 0, &mut items)?;
                    break;
                }
            }
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => {}
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    Ok(items)
}

/// Read the children of a diagram's `dsp:spTree`.
fn read_diagram_tree(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve_image: ImageResolver<'_>,
    depth: u32,
    items: &mut Vec<ComposedItem>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "sp" | "cxnSp" => {
                    if let Some(item) = parse_shape(reader, ctx, None)? {
                        items.push(item);
                    }
                }
                "grpSp" => {
                    if let Some(item) =
                        parse_group(reader, ctx, depth + 1, &element, resolve_image, None)?
                    {
                        items.push(item);
                    }
                }
                "pic" => {
                    if let Some(item) = parse_picture(reader, ctx, resolve_image)? {
                        items.push(item);
                    }
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure(
                    "a diagram drawing has no end tag".to_owned(),
                ));
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_group(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    depth: u32,
    start: &quick_xml::events::BytesStart<'_>,
    resolve_image: ImageResolver<'_>,
    template: Option<&SlideTemplate>,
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
    let mut scale_x = 1.0_f64;
    let mut scale_y = 1.0_f64;
    let mut children = Vec::new();
    let mut scaled_charts: Vec<usize> = Vec::new();
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "grpSpPr" => {
                    let group = parse_group_properties(reader)?;
                    let matrix = group.group_matrix();
                    scale_x = matrix.a.hypot(matrix.b);
                    scale_y = matrix.c.hypot(matrix.d);
                    xfrm = Some(group);
                }
                "sp" | "cxnSp" => {
                    if let Some(item) = parse_shape(reader, ctx, template)? {
                        children.push(item);
                    }
                }
                "grpSp" => {
                    if let Some(item) =
                        parse_group(reader, ctx, depth + 1, &element, resolve_image, template)?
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
                    if let Some((item, chart)) = crate::table::read_frame_scaled(
                        reader,
                        ctx,
                        resolve_image,
                        scale_x,
                        scale_y,
                    )? {
                        if chart {
                            scaled_charts.push(children.len());
                        }
                        children.push(item);
                    }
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
    let matrix = xfrm.group_matrix();
    if scale_x > 0.0
        && scale_y > 0.0
        && ((scale_x - 1.0).abs() > 1e-9 || (scale_y - 1.0).abs() > 1e-9)
    {
        compensate_scale(&mut children, &scaled_charts, scale_x, scale_y);
    }
    Ok(Some(ComposedItem::Group(ComposedGroup {
        transform: matrix,
        clip: None,
        opacity: 1.0,
        children,
    })))
}

/// Re-express a scaled group's descendants in display millimetres.
///
/// A group maps its child coordinate space onto its box, so its matrix scales
/// the geometry. PresentationML keeps text sizes, stroke widths and shadows
/// absolute, though, so a child's own local lengths (its shape, flow box,
/// table grid and picture rect) are multiplied by the group's per-axis scale
/// and the linear part of the child's transform is divided by it. Applying
/// the group matrix then cancels the division again: geometry lands where it
/// did before while absolute lengths are drawn at their authored size.
fn compensate_scale(items: &mut [ComposedItem], skip: &[usize], scale_x: f64, scale_y: f64) {
    for (index, item) in items.iter_mut().enumerate() {
        if skip.contains(&index) {
            continue;
        }
        match item {
            ComposedItem::Group(group) => {
                compensate_scale(&mut group.children, &[], scale_x, scale_y)
            }
            ComposedItem::Shape(shape) => {
                scale_geometry(&mut shape.geometry, scale_x, scale_y);
                if let Some(text) = &mut shape.text {
                    scale_flow_box(text, scale_x, scale_y);
                }
                divide_linear(&mut shape.transform, scale_x, scale_y);
            }
            ComposedItem::Flow(flow) => {
                scale_flow_box(flow, scale_x, scale_y);
                divide_linear(&mut flow.transform, scale_x, scale_y);
            }
            ComposedItem::Image(image) => {
                image.rect = scale_rect(image.rect, scale_x, scale_y);
                divide_linear(&mut image.transform, scale_x, scale_y);
            }
            ComposedItem::Table(table) => {
                scale_table(&mut table.table, scale_x, scale_y);
                divide_linear(&mut table.transform, scale_x, scale_y);
            }
            _ => {}
        }
    }
}

fn divide_linear(matrix: &mut Matrix, scale_x: f64, scale_y: f64) {
    matrix.a /= scale_x;
    matrix.b /= scale_x;
    matrix.c /= scale_y;
    matrix.d /= scale_y;
}

fn scale_point(point: Point, scale_x: f64, scale_y: f64) -> Point {
    Point::new(point.x * scale_x, point.y * scale_y)
}

fn scale_rect(rect: Rect, scale_x: f64, scale_y: f64) -> Rect {
    Rect::new(
        rect.x * scale_x,
        rect.y * scale_y,
        rect.width * scale_x,
        rect.height * scale_y,
    )
}

fn scale_twips(value: Twips, scale: f64) -> Twips {
    Twips::new((value.0 as f64 * scale).round() as i64)
}

fn scale_path(path: &Path, scale_x: f64, scale_y: f64) -> Path {
    let mut output = PathBuilder::new();
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(point) => {
                output.move_to(scale_point(*point, scale_x, scale_y));
            }
            PathSegment::LineTo(point) => {
                output.line_to(scale_point(*point, scale_x, scale_y));
            }
            PathSegment::QuadTo(control, to) => {
                output.quad_to(
                    scale_point(*control, scale_x, scale_y),
                    scale_point(*to, scale_x, scale_y),
                );
            }
            PathSegment::CubicTo(control_a, control_b, to) => {
                output.cubic_to(
                    scale_point(*control_a, scale_x, scale_y),
                    scale_point(*control_b, scale_x, scale_y),
                    scale_point(*to, scale_x, scale_y),
                );
            }
            PathSegment::ArcTo {
                rx,
                ry,
                rotation,
                large_arc,
                sweep,
                to,
            } => {
                output.arc_to(
                    rx * scale_x,
                    ry * scale_y,
                    *rotation,
                    *large_arc,
                    *sweep,
                    scale_point(*to, scale_x, scale_y),
                );
            }
            PathSegment::Close => {
                output.close();
            }
            _ => {}
        }
    }
    output.into_path()
}

fn scale_geometry(geometry: &mut Geometry, scale_x: f64, scale_y: f64) {
    match geometry {
        Geometry::Path(path) => *path = Arc::new(scale_path(path, scale_x, scale_y)),
        Geometry::Rect(rect) => *rect = scale_rect(*rect, scale_x, scale_y),
        Geometry::RoundRect { rect, radius } => {
            *rect = scale_rect(*rect, scale_x, scale_y);
            *radius *= scale_x.min(scale_y);
        }
        Geometry::Ellipse(rect) => *rect = scale_rect(*rect, scale_x, scale_y),
        _ => {}
    }
}

fn scale_flow_box(flow: &mut FlowBox, scale_x: f64, scale_y: f64) {
    flow.extent = Size::new(flow.extent.width * scale_x, flow.extent.height * scale_y);
    flow.insets = Insets {
        left: flow.insets.left * scale_x,
        top: flow.insets.top * scale_y,
        right: flow.insets.right * scale_x,
        bottom: flow.insets.bottom * scale_y,
    };
    for block in &mut flow.blocks {
        scale_block(block, scale_x, scale_y);
    }
}

fn scale_block(block: &mut Block, scale_x: f64, scale_y: f64) {
    match block {
        Block::Paragraph(paragraph) => scale_paragraph(paragraph, scale_x, scale_y),
        Block::Table(table) => scale_table(table, scale_x, scale_y),
        Block::Image(image) => {
            image.size = image
                .size
                .map(|(width, height)| (scale_twips(width, scale_x), scale_twips(height, scale_y)));
        }
        Block::Floating(floating) => {
            floating.position = scale_point(floating.position, scale_x, scale_y);
            floating.width = floating.width.map(|width| scale_twips(width, scale_x));
            scale_block(&mut floating.block, scale_x, scale_y);
        }
        Block::Row(row) => {
            row.gap = scale_twips(row.gap, scale_x);
            for cell in &mut row.cells {
                cell.width = scale_twips(cell.width, scale_x);
                for block in &mut cell.blocks {
                    scale_block(block, scale_x, scale_y);
                }
            }
        }
        Block::Columns(columns) => {
            columns.column_gap = scale_twips(columns.column_gap, scale_x);
            for block in &mut columns.blocks {
                scale_block(block, scale_x, scale_y);
            }
        }
        _ => {}
    }
}

fn scale_paragraph(paragraph: &mut Paragraph, scale_x: f64, scale_y: f64) {
    let style = &mut paragraph.style;
    style.first_line_indent = scale_twips(style.first_line_indent, scale_x);
    style.left_indent = scale_twips(style.left_indent, scale_x);
    style.right_indent = scale_twips(style.right_indent, scale_x);
    for tab in &mut style.tabs {
        tab.position = scale_twips(tab.position, scale_x);
    }
    let _ = scale_y;
    for inline in &mut paragraph.runs {
        if let Inline::Image(image) = inline {
            image.size = image
                .size
                .map(|(width, height)| (scale_twips(width, scale_x), scale_twips(height, scale_y)));
        }
        if let Inline::Math(math) = inline {
            math.style.size = scale_twips(math.style.size, scale_y);
        }
    }
}

fn scale_margins(margins: Margins, scale_x: f64, scale_y: f64) -> Margins {
    Margins {
        top: scale_twips(margins.top, scale_y),
        right: scale_twips(margins.right, scale_x),
        bottom: scale_twips(margins.bottom, scale_y),
        left: scale_twips(margins.left, scale_x),
    }
}

fn scale_table(table: &mut Table, scale_x: f64, scale_y: f64) {
    for column in &mut table.columns {
        if let ColumnWidth::Twips(width) = &mut column.width {
            *width = scale_twips(*width, scale_x);
        }
    }
    if let TableWidth::Twips(width) = &mut table.width {
        *width = scale_twips(*width, scale_x);
    }
    table.indent = scale_twips(table.indent, scale_x);
    table.cell_padding = scale_margins(table.cell_padding, scale_x, scale_y);
    for row in &mut table.rows {
        row.height = row.height.map(|height| scale_twips(height, scale_y));
        for cell in &mut row.cells {
            if let Some(padding) = &mut cell.padding {
                *padding = scale_margins(*padding, scale_x, scale_y);
            }
            for block in &mut cell.blocks {
                scale_block(block, scale_x, scale_y);
            }
        }
    }
}

/// Parse a master's or layout's `p:spTree`; the caller has consumed its start tag.
///
/// Placeholder shapes contribute placement and body properties only, never their
/// prompt text.
pub(crate) fn read_template_tree(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve_image: ImageResolver<'_>,
) -> Result<TemplateTree, PptxError> {
    let mut tree = TemplateTree {
        items: Vec::new(),
        placeholders: Vec::new(),
    };
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "sp" | "cxnSp" => match parse_template_shape(reader, ctx)? {
                    Some(TemplateShape::Item(item)) => tree.items.push(item),
                    Some(TemplateShape::Placeholder(placeholder)) => {
                        tree.placeholders.push(placeholder);
                    }
                    None => {}
                },
                "grpSp" => {
                    if let Some(item) = parse_group(reader, ctx, 0, &element, resolve_image, None)?
                    {
                        tree.items.push(item);
                    }
                }
                "pic" => {
                    if let Some(item) = parse_picture(reader, ctx, resolve_image)? {
                        tree.items.push(item);
                    }
                }
                "graphicFrame" => {
                    if let Some(item) = crate::table::read_frame(reader, ctx, resolve_image)? {
                        tree.items.push(item);
                    }
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(_) => {}
            quick_xml::events::Event::End(_) => return Ok(tree),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("p:spTree has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

enum TemplateShape {
    Item(ComposedItem),
    Placeholder(PlaceholderTemplate),
}

fn parse_template_shape(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
) -> Result<Option<TemplateShape>, PptxError> {
    let mut properties = ShapeProperties::default();
    let mut body: Option<TextBody> = None;
    let mut body_overlay: Option<crate::text::BodyOverlay> = None;
    let mut body_list_style: Option<crate::text::TemplateText> = None;
    let mut reference: Option<(String, Option<String>)> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "nvSpPr" => reference = parse_placeholder_reference(reader)?,
                "spPr" => properties = parse_sp_pr(reader, ctx)?,
                "txBody" => {
                    if reference.is_some() {
                        // A placeholder only contributes its body declarations
                        // and list style; its prompt text is never drawn.
                        let (overlay, list_style) =
                            crate::text::parse_placeholder_body(reader, ctx)?;
                        body_overlay = Some(overlay);
                        body_list_style = list_style;
                    } else {
                        let default = ctx.default_text_style.clone();
                        body = Some(crate::text::parse_tx_body(
                            reader,
                            ctx,
                            None,
                            default.as_ref(),
                        )?);
                    }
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
    if let Some((kind, idx)) = reference {
        return Ok(Some(TemplateShape::Placeholder(PlaceholderTemplate {
            role: role_of(&kind),
            kind,
            idx,
            xfrm: properties.xfrm.is_placed().then_some(properties.xfrm),
            body: body_overlay,
            list_style: body_list_style,
        })));
    }
    if !properties.xfrm.is_placed() {
        return Ok(None);
    }
    Ok(Some(TemplateShape::Item(composed_shape(properties, body))))
}

/// The cropped-away part of a picture, as fractions of the source image.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct Crop {
    left: f64,
    top: f64,
    right: f64,
    bottom: f64,
}

impl Crop {
    fn is_empty(self) -> bool {
        self.left == 0.0 && self.top == 0.0 && self.right == 0.0 && self.bottom == 0.0
    }

    /// Clamp into a range that still leaves a picture to show. Negative values
    /// are kept: they inset the picture inside its box (an outset crop).
    pub(crate) fn clamped(self) -> Self {
        let edge = 0.999;
        let left = self.left.clamp(-10.0, edge);
        let top = self.top.clamp(-10.0, edge);
        let right = self.right.clamp(-10.0, edge - left);
        let bottom = self.bottom.clamp(-10.0, edge - top);
        Self {
            left,
            top,
            right,
            bottom,
        }
    }
}

pub(crate) fn parse_picture(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    resolve_image: ImageResolver<'_>,
) -> Result<Option<ComposedItem>, PptxError> {
    let mut embed: Option<String> = None;
    let mut crop = Crop::default();
    let mut alpha = 1.0_f32;
    let mut effects: Vec<ofdbox_folio_ir::ImageEffect> = Vec::new();
    let mut xfrm = Xfrm::default();
    let mut shadow: Option<ofdbox_folio_ir::Shadow> = None;
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "blipFill" => {
                    parse_blip_fill(reader, ctx, &mut embed, &mut crop, &mut alpha, &mut effects)?
                }
                "spPr" => {
                    let properties = parse_sp_pr(reader, ctx)?;
                    xfrm = properties.xfrm;
                    shadow = properties.shadow;
                }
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
    let source = match resolve_image(PartRequest::Image {
        rel_id: &embed,
        effects: &effects,
    }) {
        Ok(Part::Image(source)) => source,
        Ok(Part::Chart(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture's relationship names a chart; the picture was skipped",
            );
            return Ok(None);
        }
        Ok(Part::ChartUserShapes(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture's relationship names chart user shapes; the picture was skipped",
            );
            return Ok(None);
        }
        Ok(Part::OlePreview(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture's relationship names an OLE preview; the picture was skipped",
            );
            return Ok(None);
        }
        Ok(Part::DiagramDrawing(_)) => {
            ctx.warn(
                DiagnosticCode::Image,
                "a picture's relationship names a diagram; the picture was skipped",
            );
            return Ok(None);
        }
        Err(message) => {
            ctx.warn(DiagnosticCode::Image, message);
            return Ok(None);
        }
    };
    if !xfrm.is_placed() {
        ctx.unplaced_shapes += 1;
        return Ok(None);
    }
    Ok(Some(match source {
        ImageSource::Raster(asset) => composed_picture(asset, crop.clamped(), alpha, xfrm, shadow),
        ImageSource::Metafile(picture) => {
            metafile_picture(&picture, crop.clamped(), alpha, xfrm, shadow, ctx)
        }
    }))
}

/// Place a vector metafile picture in its box: the metafile's own millimetres
/// are scaled into the picture's extent and the box's transform puts it on the
/// page, with the same crop arithmetic a raster picture gets.
fn metafile_picture(
    picture: &MetafilePicture,
    crop: Crop,
    alpha: f32,
    xfrm: Xfrm,
    shadow: Option<ofdbox_folio_ir::Shadow>,
    ctx: &mut ParseCtx,
) -> ComposedItem {
    let width = xfrm.extent.width.max(0.0);
    let height = xfrm.extent.height.max(0.0);
    if shadow.is_some() {
        ctx.warn(
            DiagnosticCode::Approximation,
            "a vector metafile picture's shadow is not drawn",
        );
    }
    if picture.skipped > 0 {
        ctx.warn(
            DiagnosticCode::Image,
            format!(
                "{} drawing record(s) of metafile {} were not reproduced",
                picture.skipped, picture.part
            ),
        );
    }
    if picture.diagnostics.emf_plus_fallback {
        ctx.warn(
            DiagnosticCode::Image,
            format!(
                "the EMF+ stream of metafile {} is not fully supported; it was rendered from legacy GDI records",
                picture.part
            ),
        );
    }
    if picture.diagnostics.legacy_fallback_records > 0 {
        let kinds = picture
            .diagnostics
            .legacy_fallback_kinds
            .iter()
            .map(|(kind, count)| format!("{kind:#x}x{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        ctx.warn(
            DiagnosticCode::Image,
            format!(
                "metafile {} drew {} legacy GDI record(s) after EMF+ GetDC ({kinds})",
                picture.part, picture.diagnostics.legacy_fallback_records
            ),
        );
    }
    if !picture.diagnostics.emf_plus_skipped_records.is_empty() {
        let kinds = picture
            .diagnostics
            .emf_plus_skipped_records
            .iter()
            .map(|(kind, count)| format!("{kind:#x}x{count}"))
            .collect::<Vec<_>>()
            .join(", ");
        ctx.warn(
            DiagnosticCode::Image,
            format!(
                "metafile {} skipped unsupported EMF+ record(s) ({kinds})",
                picture.part
            ),
        );
    }
    let scaled = |box_width: f64, box_height: f64| {
        Matrix::scale(
            if picture.width > 0.0 {
                box_width / picture.width
            } else {
                1.0
            },
            if picture.height > 0.0 {
                box_height / picture.height
            } else {
                1.0
            },
        )
    };
    let items = picture.items.clone();
    if crop.is_empty() {
        return ComposedItem::Group(ComposedGroup {
            // The items are in the metafile's own millimetres; the group scales
            // them into the picture box and the box's transform places it.
            transform: scaled(width, height).then(xfrm.matrix()),
            clip: None,
            opacity: alpha,
            children: items,
        });
    }
    let full_width = width / (1.0 - crop.left - crop.right).max(0.01);
    let full_height = height / (1.0 - crop.top - crop.bottom).max(0.01);
    let clip = Rect::new(0.0, 0.0, width, height).to_path();
    ComposedItem::Group(ComposedGroup {
        transform: xfrm.matrix(),
        clip: Some(Arc::new(Clip {
            path: Arc::new(clip),
            rule: FillRule::NonZero,
        })),
        opacity: 1.0,
        children: vec![ComposedItem::Group(ComposedGroup {
            // Draw the uncropped picture at the size it would need and shift it
            // by the crop, inside the clip.
            transform: scaled(full_width, full_height).then(Matrix::translate(
                -crop.left * full_width,
                -crop.top * full_height,
            )),
            clip: None,
            opacity: alpha,
            children: items,
        })],
    })
}

pub(crate) fn parse_blip_fill(
    reader: &mut XmlReader<'_>,
    ctx: &mut ParseCtx,
    embed: &mut Option<String>,
    crop: &mut Crop,
    alpha: &mut f32,
    effects: &mut Vec<ofdbox_folio_ir::ImageEffect>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "blip" => {
                    *embed = image_reference(&element);
                    parse_blip(reader, ctx, alpha, effects)?;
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
    effects: &mut Vec<ofdbox_folio_ir::ImageEffect>,
) -> Result<(), PptxError> {
    loop {
        match reader.read_event().map_err(xml_error)? {
            quick_xml::events::Event::Start(element) => match element.local_name().as_ref() {
                "alphaModFix" => {
                    set_alpha(alpha, &element);
                    skip_element(reader, &element)?;
                }
                "duotone" => {
                    match crate::shape::parse_duotone_effect(reader, ctx, true)? {
                        Some((dark, light)) => effects.push(
                            ofdbox_folio_ir::ImageEffect::Duotone { dark, light },
                        ),
                        None => ctx.warn(
                            DiagnosticCode::Paint,
                            "a:duotone has no readable pair of colours; the picture is drawn unmodified",
                        ),
                    }
                }
                "lum" => {
                    effects.push(read_lum_effect(&element));
                    skip_element(reader, &element)?;
                }
                "grayscl" => {
                    effects.push(ofdbox_folio_ir::ImageEffect::Grayscale);
                    skip_element(reader, &element)?;
                }
                "biLevel" => {
                    effects.push(read_bilevel_effect(&element));
                    skip_element(reader, &element)?;
                }
                "clrChange" => {
                    ctx.warn(
                        DiagnosticCode::Paint,
                        "a:clrChange on a picture is not supported; the picture is drawn unmodified",
                    );
                    skip_element(reader, &element)?;
                }
                _ => skip_element(reader, &element)?,
            },
            quick_xml::events::Event::Empty(element) => match element.local_name().as_ref() {
                "alphaModFix" => set_alpha(alpha, &element),
                "lum" => effects.push(read_lum_effect(&element)),
                "grayscl" => effects.push(ofdbox_folio_ir::ImageEffect::Grayscale),
                "biLevel" => effects.push(read_bilevel_effect(&element)),
                _ => {}
            },
            quick_xml::events::Event::End(_) => return Ok(()),
            quick_xml::events::Event::Eof => {
                return Err(PptxError::Structure("a:blip has no end tag".to_owned()));
            }
            _ => {}
        }
    }
}

/// `a:lum` on a blip: brightness and contrast, each `-1.0..=1.0`.
fn read_lum_effect(element: &quick_xml::events::BytesStart<'_>) -> ofdbox_folio_ir::ImageEffect {
    let read = |name: &str| {
        attr_f64(element, name).map_or(0.0, |value| (value / 100_000.0).clamp(-1.0, 1.0))
    };
    ofdbox_folio_ir::ImageEffect::Luminance {
        brightness: read("bright"),
        contrast: read("contrast"),
    }
}

/// `a:biLevel` on a blip: the luminance threshold, one half by default.
fn read_bilevel_effect(
    element: &quick_xml::events::BytesStart<'_>,
) -> ofdbox_folio_ir::ImageEffect {
    let threshold =
        attr_f64(element, "thresh").map_or(0.5, |value| (value / 100_000.0).clamp(0.0, 1.0));
    ofdbox_folio_ir::ImageEffect::Threshold { threshold }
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
pub(crate) fn composed_picture(
    asset: AssetId,
    crop: Crop,
    alpha: f32,
    xfrm: Xfrm,
    shadow: Option<ofdbox_folio_ir::Shadow>,
) -> ComposedItem {
    let width = xfrm.extent.width.max(0.0);
    let height = xfrm.extent.height.max(0.0);
    if crop.is_empty() {
        return ComposedItem::Image(ComposedImage {
            asset,
            rect: Rect::new(0.0, 0.0, width, height),
            transform: xfrm.matrix(),
            alpha,
            link: None,
            shadow,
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
            shadow,
        })],
    })
}

/// Build the arrowhead or other line-end decorations for a straight line.
///
/// DrawingML puts line ends on `a:headEnd` and `a:tailEnd`; the IR has no
/// marker stroke attribute, so represent them as separate painted shapes in
/// the same local coordinates as the line.
fn line_end_items(
    properties: &ShapeProperties,
    geometry: &Geometry,
    stroke: &StrokePaint,
) -> Vec<ComposedItem> {
    let Geometry::Path(path) = geometry else {
        return Vec::new();
    };
    if stroke.style.width <= 0.0 {
        return Vec::new();
    }
    struct OpenContour {
        start: Point,
        start_direction: Option<Point>,
        end: Point,
        end_direction: Option<Point>,
        closed: bool,
    }
    let mut contours: Vec<OpenContour> = Vec::new();
    let mut current: Option<OpenContour> = None;
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(point) => {
                if let Some(contour) = current.take() {
                    contours.push(contour);
                }
                current = Some(OpenContour {
                    start: *point,
                    start_direction: None,
                    end: *point,
                    end_direction: None,
                    closed: false,
                });
            }
            PathSegment::LineTo(point) => {
                if let Some(contour) = &mut current {
                    contour.start_direction.get_or_insert(Point::new(
                        point.x - contour.start.x,
                        point.y - contour.start.y,
                    ));
                    contour.end_direction =
                        Some(Point::new(point.x - contour.end.x, point.y - contour.end.y));
                    contour.end = *point;
                }
            }
            PathSegment::QuadTo(control, point) => {
                if let Some(contour) = &mut current {
                    contour.start_direction.get_or_insert(Point::new(
                        control.x - contour.start.x,
                        control.y - contour.start.y,
                    ));
                    contour.end_direction =
                        Some(Point::new(point.x - control.x, point.y - control.y));
                    contour.end = *point;
                }
            }
            PathSegment::CubicTo(first, second, point) => {
                if let Some(contour) = &mut current {
                    contour.start_direction.get_or_insert(Point::new(
                        first.x - contour.start.x,
                        first.y - contour.start.y,
                    ));
                    contour.end_direction =
                        Some(Point::new(point.x - second.x, point.y - second.y));
                    contour.end = *point;
                }
            }
            PathSegment::Close => {
                if let Some(mut contour) = current.take() {
                    contour.closed = true;
                    contours.push(contour);
                }
            }
            _ => {}
        }
    }
    if let Some(contour) = current.take() {
        contours.push(contour);
    }
    let mut items = Vec::new();
    for contour in contours.into_iter().filter(|contour| !contour.closed) {
        for (end, tip, direction) in [
            (
                properties.head_end.as_ref(),
                contour.start,
                contour
                    .start_direction
                    .map(|dir| Point::new(-dir.x, -dir.y)),
            ),
            (
                properties.tail_end.as_ref(),
                contour.end,
                contour.end_direction,
            ),
        ] {
            let Some(end) = end else {
                continue;
            };
            let Some(direction) = direction else {
                continue;
            };
            let direction_length = direction.x.hypot(direction.y);
            if direction_length <= 1e-9 {
                continue;
            }
            let dir = Point::new(
                direction.x / direction_length,
                direction.y / direction_length,
            );
            let half = stroke.style.width * end.width * 0.5;
            let length = stroke.style.width * end.length;
            if half <= 0.0 || length <= 0.0 {
                continue;
            }
            let normal = Point::new(-dir.y, dir.x);
            let base = Point::new(tip.x - dir.x * length, tip.y - dir.y * length);
            let wing_a = Point::new(base.x + normal.x * half, base.y + normal.y * half);
            let wing_b = Point::new(base.x - normal.x * half, base.y - normal.y * half);
            let (geometry, fill, marker_stroke) = match end.kind {
                LineEndKind::Arrow => {
                    let mut path = Path::new();
                    path.move_to(wing_a);
                    path.line_to(tip);
                    path.line_to(wing_b);
                    let mut style = stroke.style.clone();
                    style.dash.clear();
                    style.dash_offset = 0.0;
                    (
                        Geometry::Path(Arc::new(path)),
                        None,
                        Some(StrokePaint {
                            paint: stroke.paint.clone(),
                            style,
                        }),
                    )
                }
                LineEndKind::Triangle => {
                    let mut path = Path::new();
                    path.move_to(tip);
                    path.line_to(wing_a);
                    path.line_to(wing_b);
                    path.close();
                    (
                        Geometry::Path(Arc::new(path)),
                        Some(stroke.paint.clone()),
                        None,
                    )
                }
                LineEndKind::Stealth => {
                    let notch = Point::new(
                        base.x + dir.x * length * 0.35,
                        base.y + dir.y * length * 0.35,
                    );
                    let mut path = Path::new();
                    path.move_to(tip);
                    path.line_to(wing_a);
                    path.line_to(notch);
                    path.line_to(wing_b);
                    path.close();
                    (
                        Geometry::Path(Arc::new(path)),
                        Some(stroke.paint.clone()),
                        None,
                    )
                }
                LineEndKind::Diamond => {
                    let middle =
                        Point::new(tip.x - dir.x * length * 0.5, tip.y - dir.y * length * 0.5);
                    let side_a = Point::new(middle.x + normal.x * half, middle.y + normal.y * half);
                    let side_b = Point::new(middle.x - normal.x * half, middle.y - normal.y * half);
                    let mut path = Path::new();
                    path.move_to(tip);
                    path.line_to(side_a);
                    path.line_to(base);
                    path.line_to(side_b);
                    path.close();
                    (
                        Geometry::Path(Arc::new(path)),
                        Some(stroke.paint.clone()),
                        None,
                    )
                }
                LineEndKind::Oval => {
                    let center =
                        Point::new(tip.x - dir.x * length * 0.5, tip.y - dir.y * length * 0.5);
                    (
                        Geometry::Ellipse(Rect::new(
                            center.x - half,
                            center.y - half,
                            half * 2.0,
                            half * 2.0,
                        )),
                        Some(stroke.paint.clone()),
                        None,
                    )
                }
            };
            items.push(ComposedItem::Shape(Box::new(ComposedShape {
                geometry,
                transform: properties.xfrm.matrix(),
                fill,
                stroke: marker_stroke,
                rule: FillRule::NonZero,
                text: None,
                link: None,
                shadow: None,
                text_shadow: None,
                text_reflection: None,
            })));
        }
    }
    items
}

fn composed_shape(properties: ShapeProperties, text: Option<TextBody>) -> ComposedItem {
    let pattern_spec = properties.pattern().cloned();
    let (geometry, mut fill, stroke, _approximated) = properties.build();
    let marker_items = stroke
        .as_ref()
        .map(|stroke| line_end_items(&properties, &geometry, stroke))
        .unwrap_or_default();
    let extent = properties.xfrm.extent;
    let pattern_overlay = pattern_spec.as_ref().and_then(|pattern| {
        pattern::compose_group(pattern, extent, &geometry, properties.xfrm.matrix())
    });
    if let Some(pattern) = &pattern_spec {
        fill = Some(Paint::Color(if pattern_overlay.is_some() {
            pattern.background.clone()
        } else {
            pattern.blend()
        }));
    }
    let effects = properties.effects.clone();
    let effect_geometry = geometry.clone();
    let effect_transform = properties.xfrm.matrix();
    let effect_fill = fill.clone();
    let effect_stroke = stroke.clone();
    // A text box can be smaller than its insets, and a decorative shape can have
    // no area at all; the IR rejects a flow box with no room for text, so those
    // bodies are dropped here instead of failing the whole page.
    let text_shadow = text.as_ref().and_then(|body| body.text_shadow.clone());
    let text_reflection = text
        .as_ref()
        .and_then(|body| body.text_reflection.as_ref())
        .map(|reflection| TextReflection {
            opacity: reflection.opacity,
            distance: reflection.distance,
        });
    let flow = text
        .filter(|_| extent.width > 0.0 && extent.height > 0.0)
        .map(|body| body.into_flow_box(extent));
    let base = if let Some(overlay) = pattern_overlay {
        let pattern = pattern_spec.as_ref().expect("pattern overlay has a spec");
        let transform = properties.xfrm.matrix();
        let fill_layer = ComposedShape {
            geometry: geometry.clone(),
            transform,
            fill: Some(Paint::Color(pattern.background.clone())),
            stroke: None,
            rule: FillRule::NonZero,
            text: None,
            link: None,
            shadow: properties.shadow,
            text_shadow: None,
            text_reflection: None,
        };
        let outline = ComposedShape {
            geometry: geometry.clone(),
            transform,
            fill: None,
            stroke,
            rule: FillRule::NonZero,
            text: None,
            link: None,
            shadow: None,
            text_shadow: None,
            text_reflection: None,
        };
        let mut children = vec![ComposedItem::Shape(Box::new(fill_layer)), overlay];
        if let Some(flow) = flow {
            if properties.xfrm.flip_h || properties.xfrm.flip_v {
                children.push(ComposedItem::Shape(Box::new(outline)));
                children.push(ComposedItem::Shape(Box::new(ComposedShape {
                    geometry: Geometry::Rect(Rect::new(0.0, 0.0, 0.0, 0.0)),
                    transform: properties.xfrm.text_matrix(),
                    fill: None,
                    stroke: None,
                    rule: FillRule::NonZero,
                    text: Some(flow),
                    link: None,
                    shadow: None,
                    text_shadow,
                    text_reflection,
                })));
            } else {
                children.push(ComposedItem::Shape(Box::new(ComposedShape {
                    text: Some(flow),
                    text_shadow,
                    text_reflection,
                    ..outline
                })));
            }
        } else {
            children.push(ComposedItem::Shape(Box::new(outline)));
        }
        ComposedItem::Group(ComposedGroup {
            transform: Matrix::IDENTITY,
            clip: None,
            opacity: 1.0,
            children,
        })
    } else {
        match flow {
            Some(flow) if properties.xfrm.flip_h || properties.xfrm.flip_v => {
                // PowerPoint mirrors a flipped shape's outline but keeps its glyphs
                // upright. Draw the outline with the flipped transform and the text
                // in an unfilled sibling that keeps only the placement and the
                // rotation.
                let outline = ComposedShape {
                    geometry,
                    transform: properties.xfrm.matrix(),
                    fill,
                    stroke,
                    rule: FillRule::NonZero,
                    text: None,
                    link: None,
                    shadow: properties.shadow,
                    text_shadow: None,
                    text_reflection: None,
                };
                let label = ComposedShape {
                    geometry: Geometry::Rect(Rect::new(0.0, 0.0, 0.0, 0.0)),
                    transform: properties.xfrm.text_matrix(),
                    fill: None,
                    stroke: None,
                    rule: FillRule::NonZero,
                    text: Some(flow),
                    link: None,
                    shadow: None,
                    text_shadow,
                    text_reflection,
                };
                ComposedItem::Group(ComposedGroup {
                    transform: Matrix::IDENTITY,
                    clip: None,
                    opacity: 1.0,
                    children: vec![
                        ComposedItem::Shape(Box::new(outline)),
                        ComposedItem::Shape(Box::new(label)),
                    ],
                })
            }
            flow => ComposedItem::Shape(Box::new(ComposedShape {
                geometry,
                transform: properties.xfrm.matrix(),
                fill,
                stroke,
                rule: FillRule::NonZero,
                text: flow,
                link: None,
                shadow: properties.shadow,
                text_shadow,
                text_reflection,
            })),
        }
    };
    let base = apply_shape_effects(
        base,
        &effects,
        &effect_geometry,
        effect_transform,
        effect_fill.as_ref(),
        effect_stroke.as_ref(),
        extent,
    );
    if marker_items.is_empty() {
        base
    } else {
        ComposedItem::Group(ComposedGroup {
            transform: Matrix::IDENTITY,
            clip: None,
            opacity: 1.0,
            children: std::iter::once(base).chain(marker_items).collect(),
        })
    }
}

/// Approximate the decorative shape effects using extra composed layers. The
/// shape itself stays in `base`; glow, soft-edge and reflection layers sit
/// behind it, while an inner shadow is clipped to the shape and placed above.
fn apply_shape_effects(
    base: ComposedItem,
    effects: &ShapeEffects,
    geometry: &Geometry,
    transform: Matrix,
    fill: Option<&Paint>,
    stroke: Option<&StrokePaint>,
    extent: Size,
) -> ComposedItem {
    if effects.glow.is_none()
        && effects.inner_shadow.is_none()
        && effects.reflection.is_none()
        && effects.soft_edge.is_none()
    {
        return base;
    }
    let mut behind = Vec::new();
    let make_shape =
        |fill: Option<Paint>, stroke: Option<StrokePaint>, transform: Matrix| -> ComposedItem {
            ComposedItem::Shape(Box::new(ComposedShape {
                geometry: geometry.clone(),
                transform,
                fill,
                stroke,
                rule: FillRule::NonZero,
                text: None,
                link: None,
                shadow: None,
                text_shadow: None,
                text_reflection: None,
            }))
        };
    if let Some(reflection) = &effects.reflection {
        let reflect = Matrix::scale(1.0, -1.0).then(Matrix::translate(
            0.0,
            2.0 * extent.height + reflection.distance,
        ));
        let reflected_transform = reflect.then(transform);
        let bounds =
            reflected_transform.transform_rect(Rect::new(0.0, 0.0, extent.width, extent.height));
        let base_opacity = reflection.opacity as f32;
        let mut bands = Vec::new();
        if bounds.is_finite() && bounds.height > 1.0e-6 {
            const BANDS: usize = 4;
            for band in 0..BANDS {
                let top = band as f64 / BANDS as f64;
                let bottom = (band + 1) as f64 / BANDS as f64;
                let band_rect = Rect::new(
                    bounds.x,
                    bounds.y + bounds.height * top,
                    bounds.width,
                    bounds.height * (bottom - top),
                );
                let fade = 1.0 - 0.8 * ((band as f64 + 0.5) / BANDS as f64);
                bands.push(ComposedItem::Group(ComposedGroup {
                    transform: Matrix::IDENTITY,
                    clip: Some(Arc::new(Clip {
                        path: Arc::new(band_rect.to_path()),
                        rule: FillRule::NonZero,
                    })),
                    opacity: base_opacity * fade as f32,
                    children: vec![make_shape(
                        fill.cloned(),
                        stroke.cloned(),
                        reflected_transform,
                    )],
                }));
            }
        }
        if bands.is_empty() {
            bands.push(make_shape(
                fill.cloned(),
                stroke.cloned(),
                reflected_transform,
            ));
        }
        behind.push(ComposedItem::Group(ComposedGroup {
            transform: Matrix::IDENTITY,
            clip: None,
            opacity: 1.0,
            children: bands,
        }));
    }
    if let Some(radius) = effects.soft_edge {
        let color = match fill {
            Some(Paint::Color(color)) => color.clone(),
            _ => Rgba::new(0, 0, 0, 180),
        };
        for step in 1..=4 {
            let fraction = f64::from(step) / 4.0;
            let alpha = (f64::from(color.a) * 0.5 * (1.0 - fraction * 0.8)).round() as u8;
            behind.push(make_shape(
                None,
                Some(StrokePaint {
                    paint: Paint::Color(Rgba::new(color.r, color.g, color.b, alpha)),
                    style: StrokeStyle {
                        width: radius * 2.0 * fraction,
                        join: ofdbox_folio_ir::LineJoin::Round,
                        cap: ofdbox_folio_ir::LineCap::Round,
                        ..StrokeStyle::default()
                    },
                }),
                transform,
            ));
        }
    }
    if let Some(glow) = &effects.glow {
        if fill.is_some() {
            let mut glow_shape =
                make_shape(Some(Paint::Color(glow.color.clone())), None, transform);
            if let ComposedItem::Shape(shape) = &mut glow_shape {
                shape.shadow = Some(Shadow {
                    color: glow.color.clone(),
                    offset: (0.0, 0.0),
                    blur: glow.radius * 0.5,
                });
            }
            behind.push(glow_shape);
        } else {
            behind.push(make_shape(
                None,
                Some(StrokePaint {
                    paint: Paint::Color(glow.color.clone()),
                    style: StrokeStyle {
                        width: glow.radius * 2.0,
                        join: ofdbox_folio_ir::LineJoin::Round,
                        cap: ofdbox_folio_ir::LineCap::Round,
                        ..StrokeStyle::default()
                    },
                }),
                transform,
            ));
        }
    }
    let mut layers = behind;
    layers.push(base);
    if let Some(inner) = &effects.inner_shadow {
        let outer = geometry.to_path().transformed(transform);
        if inner.blur > 0.0 && outer.bounds().is_some() {
            const STEPS: usize = 4;
            let alpha = (f64::from(inner.color.a) * 1.5 / (STEPS as f64 + 1.0))
                .round()
                .clamp(1.0, 255.0) as u8;
            let mut strokes = Vec::with_capacity(STEPS);
            for step in 1..=STEPS {
                let width = inner.blur * 2.0 * step as f64 / STEPS as f64;
                strokes.push(ComposedItem::Shape(Box::new(ComposedShape {
                    geometry: Geometry::Path(Arc::new(outer.clone())),
                    transform: Matrix::IDENTITY,
                    fill: None,
                    stroke: Some(StrokePaint {
                        paint: Paint::Color(Rgba::new(
                            inner.color.r,
                            inner.color.g,
                            inner.color.b,
                            alpha,
                        )),
                        style: StrokeStyle {
                            width,
                            ..StrokeStyle::default()
                        },
                    }),
                    rule: FillRule::NonZero,
                    text: None,
                    link: None,
                    shadow: None,
                    text_shadow: None,
                    text_reflection: None,
                })));
            }
            layers.push(ComposedItem::Group(ComposedGroup {
                transform: Matrix::IDENTITY,
                clip: Some(Arc::new(Clip {
                    path: Arc::new(outer.clone()),
                    rule: FillRule::NonZero,
                })),
                opacity: 1.0,
                children: strokes,
            }));
        }
        if inner.offset.0.hypot(inner.offset.1) > 1e-6
            && let Some(bounds) = outer.bounds()
        {
            let shifted = geometry
                .to_path()
                .transformed(Matrix::translate(inner.offset.0, inner.offset.1).then(transform));
            let mut segments = outer.segments().to_vec();
            segments.extend_from_slice(shifted.segments());
            let clip_path = Path::from_segments(segments);
            let rect = Rect::new(
                bounds.x - 1.0,
                bounds.y - 1.0,
                bounds.width + 2.0,
                bounds.height + 2.0,
            );
            layers.push(ComposedItem::Group(ComposedGroup {
                transform: Matrix::IDENTITY,
                clip: Some(Arc::new(Clip {
                    path: Arc::new(clip_path),
                    rule: FillRule::EvenOdd,
                })),
                opacity: 1.0,
                children: vec![ComposedItem::Shape(Box::new(ComposedShape {
                    geometry: Geometry::Rect(rect),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::Color(inner.color.clone())),
                    stroke: None,
                    rule: FillRule::NonZero,
                    text: None,
                    link: None,
                    shadow: None,
                    text_shadow: None,
                    text_reflection: None,
                }))],
            }));
        }
    }
    if layers.len() == 1 {
        return layers.pop().expect("base layer");
    }
    ComposedItem::Group(ComposedGroup {
        transform: Matrix::IDENTITY,
        clip: None,
        opacity: 1.0,
        children: layers,
    })
}

#[cfg(test)]
mod tests {
    use super::{Crop, composed_picture, composed_shape};
    use crate::pattern::PatternSpec;
    use crate::shape::{
        FillSpec, GeometryKind, Glow, LineEnd, LineEndKind, Reflection, ShapeEffects,
        ShapeProperties, Xfrm,
    };
    use ofdbox_folio_ir::{
        AssetId, ComposedItem, Geometry, Matrix, Paint, Point, Rgba, Shadow, Size, StrokePaint,
        StrokeStyle,
    };

    fn xfrm() -> Xfrm {
        Xfrm {
            offset: Point::new(10.0, 20.0),
            extent: Size::new(40.0, 20.0),
            ..Xfrm::default()
        }
    }

    #[test]
    fn zero_offset_inner_shadow_without_blur_does_not_darken_the_fill() {
        let properties = ShapeProperties {
            xfrm: xfrm(),
            effects: ShapeEffects {
                inner_shadow: Some(Shadow {
                    color: Rgba::new(0, 0, 0, 180),
                    offset: (0.0, 0.0),
                    blur: 0.0,
                }),
                ..ShapeEffects::default()
            },
            ..ShapeProperties::default()
        };
        assert!(matches!(
            composed_shape(properties, None),
            ComposedItem::Shape(_)
        ));
    }

    #[test]
    fn inner_shadow_blur_adds_clipped_stroke_layers() {
        let properties = ShapeProperties {
            xfrm: xfrm(),
            effects: ShapeEffects {
                inner_shadow: Some(Shadow {
                    color: Rgba::new(0, 0, 0, 180),
                    offset: (0.0, 0.0),
                    blur: 3.0,
                }),
                ..ShapeEffects::default()
            },
            ..ShapeProperties::default()
        };
        let ComposedItem::Group(group) = composed_shape(properties, None) else {
            panic!("expected inner-shadow blur layers");
        };
        assert_eq!(group.children.len(), 2);
        let ComposedItem::Group(inner) = group.children.last().expect("inner shadow") else {
            panic!("expected clipped blur strokes");
        };
        assert!(inner.clip.is_some());
        assert_eq!(inner.children.len(), 4);
        assert!(inner.children.iter().all(|item| matches!(
            item,
            ComposedItem::Shape(shape) if shape.fill.is_none() && shape.stroke.is_some()
        )));
    }

    #[test]
    fn pattern_fill_composes_background_pattern_and_outline_layers() {
        let properties = ShapeProperties {
            xfrm: xfrm(),
            fill: Some(FillSpec::Pattern(PatternSpec {
                preset: "pct25".to_owned(),
                foreground: Rgba::new(255, 0, 0, 255),
                background: Rgba::new(0, 0, 255, 255),
            })),
            ..ShapeProperties::default()
        };
        let ComposedItem::Group(group) = composed_shape(properties, None) else {
            panic!("expected pattern fill layers");
        };
        assert_eq!(group.children.len(), 3);
        let ComposedItem::Shape(fill) = &group.children[0] else {
            panic!("expected background fill layer");
        };
        assert_eq!(fill.fill, Some(Paint::Color(Rgba::new(0, 0, 255, 255))));
        assert!(fill.stroke.is_none());
        let ComposedItem::Group(pattern) = &group.children[1] else {
            panic!("expected a clipped pattern overlay");
        };
        assert!(pattern.clip.is_some());
        assert!(!pattern.children.is_empty());
        assert!(pattern.children.iter().all(|item| matches!(
            item,
            ComposedItem::Shape(shape)
                if shape.fill == Some(Paint::Color(Rgba::new(255, 0, 0, 255)))
        )));
        let ComposedItem::Shape(outline) = &group.children[2] else {
            panic!("expected outline layer");
        };
        assert!(outline.fill.is_none());
    }

    #[test]
    fn decoration_effects_add_approximation_layers() {
        let properties = ShapeProperties {
            xfrm: xfrm(),
            fill: Some(FillSpec::Solid(Rgba::new(0, 255, 0, 255))),
            effects: ShapeEffects {
                glow: Some(Glow {
                    color: Rgba::new(255, 0, 0, 120),
                    radius: 2.0,
                }),
                inner_shadow: Some(Shadow {
                    color: Rgba::new(0, 0, 0, 100),
                    offset: (1.0, 1.0),
                    blur: 0.0,
                }),
                reflection: Some(Reflection {
                    opacity: 0.4,
                    distance: 2.0,
                }),
                soft_edge: Some(1.5),
            },
            ..ShapeProperties::default()
        };
        let ComposedItem::Group(group) = composed_shape(properties, None) else {
            panic!("expected effect layers");
        };
        // Reflection, four soft-edge rings, glow, base shape and inner shadow.
        assert_eq!(group.children.len(), 8);
        let ComposedItem::Group(reflection) = &group.children[0] else {
            panic!("expected the reflection bands");
        };
        assert_eq!(reflection.children.len(), 4);
        assert!(reflection.children.iter().all(|band| matches!(
            band,
            ComposedItem::Group(group) if group.clip.is_some()
        )));
        let ComposedItem::Shape(glow) = &group.children[5] else {
            panic!("expected the blurred glow layer");
        };
        let shadow = glow.shadow.as_ref().expect("glow shadow");
        assert_eq!(shadow.offset, (0.0, 0.0));
        assert!((shadow.blur - 1.0).abs() < 1.0e-6);
        let ComposedItem::Group(inner) = group.children.last().expect("inner shadow layer") else {
            panic!("expected the inner-shadow clip group");
        };
        assert!(inner.clip.is_some());
        assert!(matches!(group.children[0], ComposedItem::Group(_)));
    }

    #[test]
    fn a_tail_arrow_adds_an_open_marker_at_the_line_end() {
        let properties = ShapeProperties {
            xfrm: Xfrm {
                extent: Size::new(10.0, 0.0),
                ..Xfrm::default()
            },
            geometry: Some(GeometryKind::Line),
            stroke: Some(StrokePaint {
                paint: Paint::Color(Rgba::new(0, 0, 255, 255)),
                style: StrokeStyle {
                    width: 0.264_583_333_333_333_3,
                    ..StrokeStyle::default()
                },
            }),
            tail_end: Some(LineEnd {
                kind: LineEndKind::Arrow,
                width: 9.0,
                length: 9.0,
            }),
            ..ShapeProperties::default()
        };
        let (geometry, _, _, _) = properties.build();
        let items = super::line_end_items(
            &properties,
            &geometry,
            properties.stroke.as_ref().expect("stroke"),
        );
        assert_eq!(items.len(), 1);
        let ComposedItem::Shape(marker) = &items[0] else {
            panic!("expected a marker shape");
        };
        assert!(marker.fill.is_none());
        assert!(marker.stroke.is_some());
        let Geometry::Path(path) = &marker.geometry else {
            panic!("expected an open marker path");
        };
        assert_eq!(path.segments().len(), 3);
    }

    #[test]
    fn an_open_custom_path_gets_markers_at_its_two_ends() {
        let properties = ShapeProperties {
            xfrm: Xfrm {
                extent: Size::new(10.0, 5.0),
                ..Xfrm::default()
            },
            stroke: Some(StrokePaint {
                paint: Paint::Color(Rgba::new(0, 0, 0, 255)),
                style: StrokeStyle {
                    width: 0.5,
                    ..StrokeStyle::default()
                },
            }),
            head_end: Some(LineEnd {
                kind: LineEndKind::Triangle,
                width: 9.0,
                length: 9.0,
            }),
            tail_end: Some(LineEnd {
                kind: LineEndKind::Arrow,
                width: 9.0,
                length: 9.0,
            }),
            ..ShapeProperties::default()
        };
        let mut path = ofdbox_folio_ir::Path::new();
        path.move_to(Point::new(0.0, 0.0));
        path.line_to(Point::new(5.0, 0.0));
        path.line_to(Point::new(10.0, 5.0));
        let geometry = Geometry::Path(std::sync::Arc::new(path));
        let items = super::line_end_items(
            &properties,
            &geometry,
            properties.stroke.as_ref().expect("stroke"),
        );
        assert_eq!(items.len(), 2);
        let base = super::line_end_items(
            &properties,
            &Geometry::Path(std::sync::Arc::new(ofdbox_folio_ir::Path::new())),
            properties.stroke.as_ref().expect("stroke"),
        );
        assert!(base.is_empty());
    }

    #[test]
    fn an_uncropped_picture_is_a_plain_image() {
        let item = composed_picture(AssetId::new(1), Crop::default(), 1.0, xfrm(), None);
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
        let item = composed_picture(AssetId::new(1), crop, 1.0, xfrm(), None);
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

    #[test]
    fn vml_preview_reads_fixed_point_crop() {
        let text = r#"<xml xmlns:v="urn:schemas-microsoft-com:vml"
              xmlns:o="urn:schemas-microsoft-com:office:office">
            <v:shape id="Object_x0020_2" o:spid="_x0000_s3074">
              <v:imagedata o:relid="rId1" croptop="7099f" cropleft="25089f"
                cropright="-1682f"/>
            </v:shape></xml>"#;
        let (rel_id, crop) = super::vml_preview(text, "_x0000_s3074").expect("preview");
        assert_eq!(rel_id, "rId1");
        assert!((crop.left - 25_089.0 / 65_536.0).abs() < 1e-9);
        assert!((crop.top - 7_099.0 / 65_536.0).abs() < 1e-9);
        assert!((crop.right + 1_682.0 / 65_536.0).abs() < 1e-9);
        assert!(crop.bottom.abs() < 1e-9);
        assert!(super::vml_preview(text, "_x0000_s0").is_none());

        // Shapes without `o:spid` are matched by their plain id.
        let by_id = r#"<xml xmlns:v="urn:schemas-microsoft-com:vml"
              xmlns:o="urn:schemas-microsoft-com:office:office">
            <v:shape id="_x0000_s9317"><v:imagedata o:relid="rId2"/></v:shape></xml>"#;
        let (rel_id, _) = super::vml_preview(by_id, "_x0000_s9317").expect("preview");
        assert_eq!(rel_id, "rId2");
    }
}
