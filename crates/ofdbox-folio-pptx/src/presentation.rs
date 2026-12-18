//! Presentation part parsing: slide size, slide order, package resources, and
//! the composed pages.
//!
//! This module resolves the master, layout and theme, then walks each slide
//! shape tree into composed items, including placeholders, tables, charts,
//! SmartArt drawings, OLE previews and picture resources.

use std::collections::HashMap;
use std::sync::Arc;

use ofdbox_folio_ir::{
    AssetId, ComposedDocument, ComposedPage, Diagnostic, DiagnosticCode, ImageAsset, Metadata,
    ResourceStore, Size, detect_image_format, image_dimensions,
};

use crate::package::{Package, Relation};
use crate::template::SlideTemplate;
use crate::theme::{ColorMap, Theme};
use crate::{PptxError, PptxReadOptions};

/// Default 16:9 slide size in EMU (13.333 in by 7.5 in).
const DEFAULT_CX: i64 = 12_192_000;
/// Default 16:9 slide height in EMU.
const DEFAULT_CY: i64 = 6_858_000;
/// PowerPoint's minimum slide extent: 1 inch.
const MIN_EMU: i64 = 914_400;
/// PowerPoint's maximum slide extent: 56 inches.
const MAX_EMU: i64 = 51_206_400;

/// EMU per millimetre, exactly: 914400 EMU per inch and 25.4 mm per inch.
const EMU_PER_MM: f64 = 36_000.0;

/// Convert a DrawingML extent in EMU to millimetres.
pub fn emu_to_mm(emu: i64) -> f64 {
    emu as f64 / EMU_PER_MM
}

/// Convert millimetres back to EMU, rounding to the nearest unit.
///
/// `emu_to_mm` followed by this function is exact for every extent a presentation
/// may contain, which is what makes a read/write round trip lossless.
pub fn mm_to_emu(mm: f64) -> i64 {
    (mm * EMU_PER_MM).round() as i64
}

/// Read a presentation package into a composed document.
pub(crate) fn read(bytes: &[u8], options: &PptxReadOptions) -> Result<ComposedDocument, PptxError> {
    let mut package = Package::open(bytes, options)?;
    let main = main_part(&mut package)?;
    let text = package.read_text(&main)?.ok_or_else(|| {
        PptxError::Structure(format!("the presentation part {main} could not be read"))
    })?;
    let mut parts = parse_presentation(&text)?;
    if parts.slides.len() > options.max_slides {
        return Err(PptxError::Limit(format!(
            "the presentation has {} slides, over the limit of {}",
            parts.slides.len(),
            options.max_slides
        )));
    }
    let relations = package.relations(&main)?;
    let mut diagnostics = std::mem::take(&mut parts.diagnostics);
    let (theme, color_map) = load_theme(
        &mut package,
        &relations,
        parts.masters.first().and_then(|id| id.as_deref()),
        &mut diagnostics,
    )?;
    let mut document = ComposedDocument::new(Metadata::default());
    // `p:defaultTextStyle` is written against the presentation's theme and
    // colour map; parse it now that both are known.
    let default_text_style = {
        let mut ctx = crate::shape::ParseCtx {
            theme: theme.clone(),
            color_map,
            ..crate::shape::ParseCtx::default()
        };
        let style = crate::text::parse_default_text_style(&text, &mut ctx);
        diagnostics.extend(std::mem::take(&mut ctx.diagnostics));
        style
    };
    let default_text_style = default_text_style.as_ref();
    let mut media_cache: HashMap<String, AssetId> = HashMap::new();
    let mut metafile_cache: HashMap<String, Arc<crate::slide::MetafilePicture>> = HashMap::new();
    let mut chart_cache: HashMap<String, Arc<str>> = HashMap::new();
    let templates = load_layouts(
        &mut package,
        &relations,
        &parts,
        theme.clone(),
        color_map,
        default_text_style,
        &mut document.resources,
        &mut media_cache,
        &mut metafile_cache,
        &mut chart_cache,
        &mut diagnostics,
    )?;
    for (index, slide) in parts.slides.iter().enumerate() {
        let mut page = ComposedPage::new(parts.size);
        page.label = Some((index + 1).to_string());
        match slide {
            None => diagnostics.push(Diagnostic::warning(
                DiagnosticCode::CorruptPage,
                format!("slide {} has no relationship id; only its page geometry is known", index + 1),
            )),
            Some(id) => match relations.get(id) {
                Some(relation) if !relation.external => match package.read_text(&relation.target)? {
                    Some(text) => {
                        let slide_relations = package.relations(&relation.target)?;
                        let template = slide_relations
                            .values()
                            .find(|candidate| {
                                candidate.kind.ends_with("/slideLayout") && !candidate.external
                            })
                            .and_then(|layout| templates.get(&layout.target).cloned());
                        let slide_map = crate::theme::scan_color_map(&text).unwrap_or(color_map);
                        let mut resolve = |request: crate::slide::PartRequest<'_>| match request {
                            crate::slide::PartRequest::Image { rel_id, effects } => {
                                resolve_image(
                                    &mut package,
                                    slide_relations.get(rel_id),
                                    &mut media_cache,
                                    &mut metafile_cache,
                                    &mut document.resources,
                                    effects,
                                )
                                .map(crate::slide::Part::Image)
                            }
                            crate::slide::PartRequest::Chart { rel_id } => {
                                resolve_chart(&mut package, slide_relations.get(rel_id), &mut chart_cache)
                                    .map(crate::slide::Part::Chart)
                            }
                            crate::slide::PartRequest::ChartUserShapes { rel_id } => {
                                resolve_chart_user_shapes(
                                    &mut package,
                                    slide_relations.get(rel_id),
                                    &mut chart_cache,
                                )
                                .map(crate::slide::Part::ChartUserShapes)
                            }
                            crate::slide::PartRequest::OlePreview { spid } => {
                                resolve_ole_preview(
                                    &mut package,
                                    &slide_relations,
                                    spid,
                                    &mut media_cache,
                                    &mut metafile_cache,
                                    &mut document.resources,
                                )
                                .map(crate::slide::Part::OlePreview)
                            }
                            crate::slide::PartRequest::DiagramDrawing { data_rel_id } => {
                                resolve_diagram(
                                    &mut package,
                                    &slide_relations,
                                    data_rel_id,
                                    &mut chart_cache,
                                )
                                .map(crate::slide::Part::DiagramDrawing)
                            }
                        };
                        match crate::slide::read(
                            &text,
                            &mut resolve,
                            theme.clone(),
                            slide_map,
                            template.as_deref(),
                            default_text_style,
                            parts.size,
                        ) {
                            Ok(content) => {
                                if let Some(template) = &template {
                                    if content.hide_master_shapes {
                                        page.items = template.items
                                            [template.master_item_count..]
                                            .to_vec();
                                    } else {
                                        page.items = template.items.clone();
                                    }
                                }
                                page.items.extend(content.items);
                                // The slide's own background hides the layout's
                                // and the master's; a picture sits behind every
                                // shape, including the inherited ones.
                                let background = content.background.or_else(|| {
                                    template
                                        .as_ref()
                                        .and_then(|template| template.background.clone())
                                });
                                match background {
                                    Some(crate::slide::PageBackground::Paint(paint)) => {
                                        page.background = Some(paint);
                                    }
                                    Some(crate::slide::PageBackground::Picture(picture)) => {
                                        page.items.insert(0, *picture);
                                    }
                                    None => {}
                                }
                                diagnostics.extend(content.diagnostics);
                            }
                            Err(error) => diagnostics.push(Diagnostic::warning(
                                DiagnosticCode::CorruptPage,
                                format!("slide {} could not be read: {error}", index + 1),
                            )),
                        }
                    }
                    None => diagnostics.push(Diagnostic::warning(
                        DiagnosticCode::CorruptPage,
                        format!(
                            "slide {} points at the missing part {}; only its page geometry is known",
                            index + 1,
                            relation.target
                        ),
                    )),
                },
                _ => diagnostics.push(Diagnostic::warning(
                    DiagnosticCode::CorruptPage,
                    format!("slide {} references the unknown relationship {id}; only its page geometry is known", index + 1),
                )),
            },
        }
        document.push_page(page);
    }
    document.report.diagnostics = diagnostics;
    Ok(document)
}

/// Load the deck's theme and the master's colour map.
///
/// The theme hangs off the master; a package without one still reads, with
/// scheme colours reported as unresolved.
fn load_theme(
    package: &mut Package<'_>,
    presentation_relations: &HashMap<String, Relation>,
    master_id: Option<&str>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<(Option<Arc<Theme>>, ColorMap), PptxError> {
    let mut color_map = ColorMap::default();
    let master = master_id
        .and_then(|id| presentation_relations.get(id))
        .filter(|relation| !relation.external);
    let Some(master) = master else {
        return Ok((None, color_map));
    };
    let Some(master_text) = package.read_text(&master.target)? else {
        return Ok((None, color_map));
    };
    if let Some(map) = crate::theme::scan_color_map(&master_text) {
        color_map = map;
    }
    let master_relations = package.relations(&master.target)?;
    let Some(theme_relation) = master_relations
        .values()
        .find(|relation| relation.kind.ends_with("/theme") && !relation.external)
    else {
        return Ok((None, color_map));
    };
    let Some(theme_text) = package.read_text(&theme_relation.target)? else {
        diagnostics.push(Diagnostic::warning(
            DiagnosticCode::Other,
            format!(
                "the theme part {} is missing; scheme colours cannot resolve",
                theme_relation.target
            ),
        ));
        return Ok((None, color_map));
    };
    match Theme::parse(&theme_text) {
        Ok(theme) => Ok((Some(Arc::new(theme)), color_map)),
        Err(error) => {
            diagnostics.push(Diagnostic::warning(
                DiagnosticCode::Other,
                format!("the theme could not be read: {error}; scheme colours cannot resolve"),
            ));
            Ok((None, color_map))
        }
    }
}

/// Load every layout template, resolved against its master.
#[allow(clippy::too_many_arguments)]
fn load_layouts(
    package: &mut Package<'_>,
    presentation_relations: &HashMap<String, Relation>,
    parts: &PresentationParts,
    theme: Option<Arc<Theme>>,
    color_map: ColorMap,
    default_text_style: Option<&crate::text::TemplateText>,
    resources: &mut ResourceStore,
    media_cache: &mut HashMap<String, AssetId>,
    metafile_cache: &mut HashMap<String, Arc<crate::slide::MetafilePicture>>,
    chart_cache: &mut HashMap<String, Arc<str>>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<HashMap<String, Arc<SlideTemplate>>, PptxError> {
    let mut templates = HashMap::new();
    for master_id in parts.masters.iter().flatten() {
        let Some(master_relation) = presentation_relations
            .get(master_id)
            .filter(|relation| !relation.external)
            .cloned()
        else {
            continue;
        };
        let Some(master_text) = package.read_text(&master_relation.target)? else {
            diagnostics.push(Diagnostic::warning(
                DiagnosticCode::Other,
                format!(
                    "the master part {} is missing; slides show no inherited content",
                    master_relation.target
                ),
            ));
            continue;
        };
        let master_relations = package.relations(&master_relation.target)?;
        let master_map = crate::theme::scan_color_map(&master_text).unwrap_or(color_map);
        let mut ctx = crate::shape::ParseCtx {
            theme: theme.clone(),
            color_map: master_map,
            default_text_style: default_text_style.cloned(),
            ..crate::shape::ParseCtx::default()
        };
        let master = {
            let mut resolve = |request: crate::slide::PartRequest<'_>| match request {
                crate::slide::PartRequest::Image { rel_id, effects } => resolve_image(
                    package,
                    master_relations.get(rel_id),
                    media_cache,
                    metafile_cache,
                    resources,
                    effects,
                )
                .map(crate::slide::Part::Image),
                crate::slide::PartRequest::Chart { rel_id } => {
                    resolve_chart(package, master_relations.get(rel_id), chart_cache)
                        .map(crate::slide::Part::Chart)
                }
                crate::slide::PartRequest::ChartUserShapes { rel_id } => {
                    resolve_chart_user_shapes(package, master_relations.get(rel_id), chart_cache)
                        .map(crate::slide::Part::ChartUserShapes)
                }
                crate::slide::PartRequest::OlePreview { spid } => resolve_ole_preview(
                    package,
                    &master_relations,
                    spid,
                    media_cache,
                    metafile_cache,
                    resources,
                )
                .map(crate::slide::Part::OlePreview),
                crate::slide::PartRequest::DiagramDrawing { data_rel_id } => {
                    resolve_diagram(package, &master_relations, data_rel_id, chart_cache)
                        .map(crate::slide::Part::DiagramDrawing)
                }
            };
            match crate::template::read_part(&master_text, &mut ctx, &mut resolve, parts.size) {
                Ok(part) => part,
                Err(error) => {
                    diagnostics.push(Diagnostic::warning(
                        DiagnosticCode::Other,
                        format!(
                            "the master part {} could not be read: {error}",
                            master_relation.target
                        ),
                    ));
                    continue;
                }
            }
        };
        diagnostics.extend(std::mem::take(&mut ctx.diagnostics));
        for layout_part in layout_parts(&master_text, &master_relations) {
            let Some(layout_text) = package.read_text(&layout_part)? else {
                continue;
            };
            let layout_relations = package.relations(&layout_part)?;
            let layout_map = crate::theme::scan_color_map(&layout_text).unwrap_or(master_map);
            let mut ctx = crate::shape::ParseCtx {
                theme: theme.clone(),
                color_map: layout_map,
                default_text_style: default_text_style.cloned(),
                ..crate::shape::ParseCtx::default()
            };
            let layout = {
                let mut resolve = |request: crate::slide::PartRequest<'_>| match request {
                    crate::slide::PartRequest::Image { rel_id, effects } => resolve_image(
                        package,
                        layout_relations.get(rel_id),
                        media_cache,
                        metafile_cache,
                        resources,
                        effects,
                    )
                    .map(crate::slide::Part::Image),
                    crate::slide::PartRequest::Chart { rel_id } => {
                        resolve_chart(package, layout_relations.get(rel_id), chart_cache)
                            .map(crate::slide::Part::Chart)
                    }
                    crate::slide::PartRequest::ChartUserShapes { rel_id } => {
                        resolve_chart_user_shapes(
                            package,
                            layout_relations.get(rel_id),
                            chart_cache,
                        )
                        .map(crate::slide::Part::ChartUserShapes)
                    }
                    crate::slide::PartRequest::OlePreview { spid } => resolve_ole_preview(
                        package,
                        &layout_relations,
                        spid,
                        media_cache,
                        metafile_cache,
                        resources,
                    )
                    .map(crate::slide::Part::OlePreview),
                    crate::slide::PartRequest::DiagramDrawing { data_rel_id } => {
                        resolve_diagram(package, &layout_relations, data_rel_id, chart_cache)
                            .map(crate::slide::Part::DiagramDrawing)
                    }
                };
                match crate::template::read_part(&layout_text, &mut ctx, &mut resolve, parts.size) {
                    Ok(part) => part,
                    Err(error) => {
                        diagnostics.push(Diagnostic::warning(
                            DiagnosticCode::Other,
                            format!("the layout part {layout_part} could not be read: {error}"),
                        ));
                        continue;
                    }
                }
            };
            diagnostics.extend(std::mem::take(&mut ctx.diagnostics));
            templates.insert(
                layout_part,
                Arc::new(SlideTemplate::build(&master, &layout)),
            );
        }
    }
    Ok(templates)
}

/// The layout parts a master references, in order.
fn layout_parts(master_text: &str, master_relations: &HashMap<String, Relation>) -> Vec<String> {
    let mut reader = crate::xml::XmlReader::from_str(master_text);
    let mut ids = Vec::new();
    loop {
        match reader.read_event() {
            Ok(quick_xml::events::Event::Start(element))
            | Ok(quick_xml::events::Event::Empty(element)) => {
                if element.local_name().as_ref() == "sldLayoutId"
                    && let Some(id) = crate::xml::attr_prefixed(&element, "id")
                {
                    ids.push(id);
                }
            }
            Ok(quick_xml::events::Event::Eof) | Err(_) => break,
            _ => {}
        }
    }
    ids.iter()
        .filter_map(|id| master_relations.get(id))
        .filter(|relation| !relation.external)
        .map(|relation| relation.target.clone())
        .collect()
}

/// Resolve the stored drawing of a SmartArt diagram.
///
/// `dgm:relIds` names only the data, layout, quick-style and colour parts; the
/// drawing is related to the slide without being referenced from its XML.
/// PowerPoint names it after the data part (`dataN.xml` / `drawingN.xml`), so
/// the drawing with the same trailing number is used.
fn resolve_diagram(
    package: &mut Package<'_>,
    relations: &HashMap<String, Relation>,
    data_rel_id: &str,
    cache: &mut HashMap<String, Arc<str>>,
) -> Result<Arc<str>, String> {
    let data = relations
        .get(data_rel_id)
        .ok_or_else(|| "a diagram points at an unknown relationship".to_owned())?;
    if data.external {
        return Err(format!(
            "the linked diagram data {} is not in the package; it was skipped",
            data.target
        ));
    }
    let drawings: Vec<&Relation> = relations
        .values()
        .filter(|relation| relation.kind.ends_with("/diagramDrawing") && !relation.external)
        .collect();
    let number = part_number(&data.target);
    let drawing = drawings
        .iter()
        .copied()
        .find(|relation| number.is_some() && part_number(&relation.target) == number)
        .or_else(|| (drawings.len() == 1).then(|| drawings[0]))
        .ok_or_else(|| "the diagram has no drawing part; it was not drawn".to_owned())?;
    if let Some(xml) = cache.get(&drawing.target) {
        return Ok(Arc::clone(xml));
    }
    let text = package
        .read_text(&drawing.target)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the diagram drawing part {} is missing", drawing.target))?;
    let xml: Arc<str> = Arc::from(text);
    cache.insert(drawing.target.clone(), Arc::clone(&xml));
    Ok(xml)
}

/// The trailing part number of a package path such as `ppt/diagrams/data2.xml`.
fn part_number(path: &str) -> Option<&str> {
    let file = path.rsplit('/').next().unwrap_or(path);
    let stem = file.rsplit_once('.').map_or(file, |(stem, _)| stem);
    let start = stem
        .rfind(|c: char| !c.is_ascii_digit())
        .map_or(0, |index| index + 1);
    (start < stem.len()).then(|| &stem[start..])
}

/// Resolve a chart's relationship into the chart part's XML, cached by part
/// name since one chart may be placed more than once.
fn resolve_chart(
    package: &mut Package<'_>,
    relation: Option<&Relation>,
    cache: &mut HashMap<String, Arc<str>>,
) -> Result<Arc<str>, String> {
    let relation =
        relation.ok_or_else(|| "a chart points at an unknown relationship".to_owned())?;
    if relation.external {
        return Err(format!(
            "the linked chart {} is not in the package; it was skipped",
            relation.target
        ));
    }
    if let Some(xml) = cache.get(&relation.target) {
        return Ok(Arc::clone(xml));
    }
    let text = package
        .read_text(&relation.target)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the chart part {} is missing", relation.target))?;
    let xml: Arc<str> = Arc::from(text);
    cache.insert(relation.target.clone(), Arc::clone(&xml));
    Ok(xml)
}

/// Resolve an embedded object's VML preview: find the `v:shape` whose id (or
/// `o:spid`) is `spid`, read its `v:imagedata`, then resolve that image through
/// the VML drawing part's own relationships.
fn resolve_ole_preview(
    package: &mut Package<'_>,
    relations: &HashMap<String, Relation>,
    spid: &str,
    media_cache: &mut HashMap<String, AssetId>,
    metafiles: &mut HashMap<String, Arc<crate::slide::MetafilePicture>>,
    resources: &mut ResourceStore,
) -> Result<Arc<crate::slide::OlePreview>, String> {
    let drawings: Vec<String> = relations
        .values()
        .filter(|relation| relation.kind.ends_with("/vmlDrawing") && !relation.external)
        .map(|relation| relation.target.clone())
        .collect();
    for target in drawings {
        let Some(text) = package
            .read_text(&target)
            .map_err(|error| error.to_string())?
        else {
            continue;
        };
        let Some((rel_id, crop)) = crate::slide::vml_preview(&text, spid) else {
            continue;
        };
        let vml_relations = package
            .relations(&target)
            .map_err(|error| error.to_string())?;
        let relation = vml_relations.get(&rel_id).ok_or_else(|| {
            "an embedded object's preview image relationship is missing".to_owned()
        })?;
        let source = resolve_image(
            package,
            Some(relation),
            media_cache,
            metafiles,
            resources,
            &[],
        )?;
        return Ok(Arc::new(crate::slide::OlePreview::new(source, crop)));
    }
    Err("an embedded object has no VML preview image; it was not drawn".to_owned())
}

/// Resolve a chart's user-shape drawing: charts relate their `c:userShapes`
/// annotations through a separate relationship, so the chart part's own
/// relationship table is read. A chart without annotations resolves to an
/// empty string.
fn resolve_chart_user_shapes(
    package: &mut Package<'_>,
    relation: Option<&Relation>,
    cache: &mut HashMap<String, Arc<str>>,
) -> Result<Arc<str>, String> {
    let chart = relation
        .filter(|relation| !relation.external)
        .ok_or_else(|| "the chart is external; its user shapes were skipped".to_owned())?;
    let relations = package
        .relations(&chart.target)
        .map_err(|error| error.to_string())?;
    let shapes = relations
        .values()
        .find(|relation| relation.kind.ends_with("/chartUserShapes") && !relation.external)
        .cloned();
    let Some(shapes) = shapes else {
        return Ok(Arc::from(""));
    };
    if let Some(xml) = cache.get(&shapes.target) {
        return Ok(Arc::clone(xml));
    }
    let text = package
        .read_text(&shapes.target)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the chart user shapes part {} is missing", shapes.target))?;
    let xml: Arc<str> = Arc::from(text);
    cache.insert(shapes.target, Arc::clone(&xml));
    Ok(xml)
}

/// Resolve a picture's relationship into an image: a raster asset read from the
/// package, or a vector metafile read into composed items. Raster images are
/// cached by part name; metafile pictures are cached whole.
fn resolve_image(
    package: &mut Package<'_>,
    relation: Option<&Relation>,
    cache: &mut HashMap<String, AssetId>,
    metafiles: &mut HashMap<String, Arc<crate::slide::MetafilePicture>>,
    resources: &mut ResourceStore,
    effects: &[ofdbox_folio_ir::ImageEffect],
) -> Result<crate::slide::ImageSource, String> {
    let relation =
        relation.ok_or_else(|| "a picture points at an unknown relationship".to_owned())?;
    if relation.external {
        return Err(format!(
            "the linked image {} is not in the package; it was skipped",
            relation.target
        ));
    }
    // Only an unadorned picture can be cached by relationship: the same image can
    // be used twice with different `a:blip` colour effects.
    if effects.is_empty()
        && let Some(asset) = cache.get(&relation.target)
    {
        return Ok(crate::slide::ImageSource::Raster(*asset));
    }
    if let Some(picture) = metafiles.get(&relation.target) {
        return Ok(crate::slide::ImageSource::Metafile(Arc::clone(picture)));
    }
    let bytes = package
        .read(&relation.target)
        .map_err(|error| error.to_string())?
        .ok_or_else(|| format!("the image part {} is missing", relation.target))?;
    if ofdbox_folio_metafile::is_metafile(&bytes) {
        let picture = ofdbox_folio_metafile::read(&bytes, &mut |image| resources.add_image(image))
            .map_err(|error| {
                format!(
                    "the metafile {} could not be read ({error}); the picture was skipped",
                    relation.target
                )
            })?;
        let picture = Arc::new(crate::slide::MetafilePicture {
            width: picture.width,
            height: picture.height,
            items: picture.items,
            skipped: picture.skipped,
            part: relation.target.clone(),
            diagnostics: picture.diagnostics,
        });
        metafiles.insert(relation.target.clone(), Arc::clone(&picture));
        return Ok(crate::slide::ImageSource::Metafile(picture));
    }
    let format = detect_image_format(&bytes).ok_or_else(|| {
        format!(
            "the image format of {} is not supported yet; the picture was skipped",
            relation.target
        )
    })?;
    let (width, height) = image_dimensions(&bytes).ok_or_else(|| {
        format!(
            "the dimensions of {} could not be read; the picture was skipped",
            relation.target
        )
    })?;
    let mut image = ImageAsset::new(format, Arc::from(bytes), width, height);
    if !effects.is_empty() {
        image = image.with_effects(effects.to_vec());
    }
    let asset = resources.add_image(image);
    if effects.is_empty() {
        cache.insert(relation.target.clone(), asset);
    }
    Ok(crate::slide::ImageSource::Raster(asset))
}

/// Locate the presentation part through the package relationships.
fn main_part(package: &mut Package<'_>) -> Result<String, PptxError> {
    let relations = package.relations("")?;
    if let Some(relation) = relations
        .values()
        .find(|relation| relation.kind.ends_with("/officeDocument") && !relation.external)
        && package.contains(&relation.target)
    {
        return Ok(relation.target.clone());
    }
    // A package without a usable root relationship is common in hand-made files;
    // fall back to the conventional location before giving up.
    let fallback = "ppt/presentation.xml";
    if package.contains(fallback) {
        return Ok(fallback.to_owned());
    }
    Err(PptxError::Structure(
        "the package has no presentation part".to_owned(),
    ))
}

/// The parts of `presentation.xml` this slice needs.
struct PresentationParts {
    /// Slide size in millimetres.
    size: Size,
    /// Slide relationship ids, in presentation order; `None` when `p:sldId` had no
    /// `r:id`.
    slides: Vec<Option<String>>,
    /// Master relationship ids; the first one owns the theme.
    masters: Vec<Option<String>>,
    /// Diagnostics collected while reading.
    diagnostics: Vec<Diagnostic>,
}

fn parse_presentation(text: &str) -> Result<PresentationParts, PptxError> {
    let mut reader = crate::xml::XmlReader::from_str(text);
    let mut cx: Option<i64> = None;
    let mut cy: Option<i64> = None;
    let mut slides: Vec<Option<String>> = Vec::new();
    let mut masters: Vec<Option<String>> = Vec::new();
    loop {
        match reader.read_event().map_err(crate::xml::xml_error)? {
            quick_xml::events::Event::Start(element) | quick_xml::events::Event::Empty(element) => {
                if crate::xml::is_element(&element, "sldSz") {
                    cx = crate::xml::attr_u64(&element, "cx")
                        .and_then(|value| i64::try_from(value).ok());
                    cy = crate::xml::attr_u64(&element, "cy")
                        .and_then(|value| i64::try_from(value).ok());
                } else if crate::xml::is_element(&element, "sldId") {
                    slides.push(crate::xml::attr_prefixed(&element, "id"));
                } else if crate::xml::is_element(&element, "sldMasterId") {
                    masters.push(crate::xml::attr_prefixed(&element, "id"));
                }
            }
            quick_xml::events::Event::Eof => break,
            _ => {}
        }
    }
    let mut diagnostics = Vec::new();
    let size = slide_size(cx, cy, &mut diagnostics);
    Ok(PresentationParts {
        size,
        slides,
        masters,
        diagnostics,
    })
}

/// Resolve the slide size, falling back to 16:9 and clamping to PowerPoint's limits.
fn slide_size(cx: Option<i64>, cy: Option<i64>, diagnostics: &mut Vec<Diagnostic>) -> Size {
    let (cx, cy) = match (cx, cy) {
        (Some(cx), Some(cy)) if cx > 0 && cy > 0 => (cx, cy),
        _ => {
            diagnostics.push(Diagnostic::warning(
                DiagnosticCode::Geometry,
                format!(
                    "the slide size is missing or invalid; assuming the 16:9 default of {DEFAULT_CX}x{DEFAULT_CY} EMU"
                ),
            ));
            (DEFAULT_CX, DEFAULT_CY)
        }
    };
    Size::new(
        emu_to_mm(clamp_extent(cx, "width", diagnostics)),
        emu_to_mm(clamp_extent(cy, "height", diagnostics)),
    )
}

/// Clamp one slide extent into the range PowerPoint can open.
fn clamp_extent(value: i64, axis: &str, diagnostics: &mut Vec<Diagnostic>) -> i64 {
    let clamped = value.clamp(MIN_EMU, MAX_EMU);
    if clamped != value {
        diagnostics.push(Diagnostic::warning(
            DiagnosticCode::Geometry,
            format!(
                "the slide {axis} of {value} EMU is outside the 1in..56in range; clamped to {clamped} EMU"
            ),
        ));
    }
    clamped
}

#[cfg(test)]
mod tests {
    use super::{DEFAULT_CX, DEFAULT_CY, emu_to_mm, mm_to_emu, parse_presentation};

    #[test]
    fn emu_millimetre_round_trip_is_exact() {
        for emu in [
            0_i64, 1, 36_000, 914_400, 12_192_000, 51_206_400, -3_600_000,
        ] {
            assert_eq!(mm_to_emu(emu_to_mm(emu)), emu, "round trip of {emu} EMU");
        }
        assert!((emu_to_mm(36_000) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn reads_slide_size_and_slide_ids() {
        let xml = r#"<p:presentation xmlns:p="p" xmlns:r="r">
            <p:sldIdLst><p:sldId id="256" r:id="rId2"/><p:sldId id="257" r:id="rId3"/></p:sldIdLst>
            <p:sldSz cx="12192000" cy="6858000"/>
        </p:presentation>"#;
        let parts = parse_presentation(xml).expect("parse");
        assert_eq!(
            parts.slides,
            vec![Some("rId2".to_owned()), Some("rId3".to_owned())]
        );
        assert!((parts.size.width - 338.666_666).abs() < 0.001);
        assert!((parts.size.height - 190.5).abs() < 0.001);
        assert!(parts.diagnostics.is_empty());
    }

    #[test]
    fn missing_size_falls_back_to_16_9_with_a_diagnostic() {
        let xml = r#"<p:presentation xmlns:p="p"><p:sldIdLst/></p:presentation>"#;
        let parts = parse_presentation(xml).expect("parse");
        assert!((parts.size.width - emu_to_mm(DEFAULT_CX)).abs() < 1e-9);
        assert!((parts.size.height - emu_to_mm(DEFAULT_CY)).abs() < 1e-9);
        assert_eq!(parts.diagnostics.len(), 1);
    }

    #[test]
    fn an_oversized_slide_is_clamped_and_reported() {
        let xml = r#"<p:presentation xmlns:p="p"><p:sldSz cx="999999999" cy="6858000"/></p:presentation>"#;
        let parts = parse_presentation(xml).expect("parse");
        assert!(
            (parts.size.width - 1422.4).abs() < 0.01,
            "{}",
            parts.size.width
        );
        assert_eq!(parts.diagnostics.len(), 1);
    }

    #[test]
    fn a_slide_id_without_a_relationship_id_is_kept() {
        let xml = r#"<p:presentation xmlns:p="p"><p:sldIdLst><p:sldId id="256"/></p:sldIdLst></p:presentation>"#;
        let parts = parse_presentation(xml).expect("parse");
        assert_eq!(parts.slides, vec![None]);
    }
}
