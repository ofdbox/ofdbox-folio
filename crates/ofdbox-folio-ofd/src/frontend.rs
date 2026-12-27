//! OFD page frontend: converts OFD content into the Fixed IR of OFDBox Folio.
//!
//! Reading is based on the strongly typed `model` and `Stored<T>` session of ofdbox 0.0.2:
//! page content, template pages and resources are all loaded on demand through [`crate::loc`],
//! and path resolution tolerates relative paths, package-root paths and case differences.
//!
//! In real files many attributes rely on XSD defaults when absent (for example `LineWidth`
//! defaults to 0.353 and `Visible` defaults to true). The strongly typed model collapses
//! "absent" into the default value, so here we compare against the default value to restore the
//! `Some`/`None` semantics of the old `*View` API.
//!
//! Template pages referenced by a page become `Page.templates` layers instead of being
//! flattened into page content. Nested template references are resolved inside the referenced
//! template's scene, because Fixed IR models one template layer per page reference.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

use ofdbox_core::model::definition::{Actions, PageArea, StArray, StBox, StId, StLoc, StRefId};
use ofdbox_core::model::document::{Document, PageZOrder};
use ofdbox_core::model::page::{
    Cap, ClipContent, Color, ColorKind, CompositeObject, GraphicObject, GraphicUnit, ImageObject,
    Join, MapType, Page as PageModel, PageContent, PathObject, PathRule, Pattern, PatternReflect,
    PatternRelativeTo, RadialShd, ShdSegment, Template, TemplateZOrder, TextObject,
};
use ofdbox_core::model::res::{Charset, CompositeGraphicUnit, DrawParam, Res};
use ofdbox_folio_ir::cff::{parse_bare_cff, wrap_otf};
use ofdbox_folio_ir::{
    AnnotationElement, Clip, Cluster, Diagnostic, DiagnosticCode, Element, FillRule, FontAsset,
    FontProvider, FontRequest, Glyph, GlyphRun, GradientExtend, GradientStop, Group, ImageAsset,
    ImageElement, ImageFormat, LineCap, LineJoin, LinearGradient, LinkArea, Matrix, NativeFill,
    Page, PageInfo, Paint, Path, PathElement, PathSegment, PatternFill,
    PatternReflect as IrPatternReflect, Point, RadialGradient, RadialShading, Rect, Rgba, Rotation,
    Scene, Size, StrokePaint, StrokeStyle, TemplateId, TemplateLayer,
    TemplateZOrder as IrTemplateZOrder, TextElement, TextItem, TextLayer, TextLine,
    detect_image_format, image_dimensions,
};

use crate::OfdError;
use crate::package::Loaded;

/// Default value of `LineWidth` in OFD (millimeters).
const DEFAULT_LINE_WIDTH: f64 = 0.353;
/// Default value of `MiterLimit` in OFD.
const DEFAULT_MITER_LIMIT: f64 = 4.234;

/// OFD frontend options.
#[derive(Clone, Debug)]
pub struct OfdReadOptions {
    /// Whether annotations are rendered.
    pub draw_annotations: bool,
    /// Behavior when an unsupported feature is encountered.
    pub unsupported: UnsupportedPolicy,
    /// Maximum number of pixels allowed for a single image.
    pub max_image_pixels: u64,
    /// Lenient parsing mode.
    pub lenient: crate::LenientMode,
    /// Password of an encrypted document.
    pub password: Option<String>,
    /// Certificate private key of an encrypted document (32-byte SM2 scalar).
    pub certificate_private_key: Option<Vec<u8>>,
}

impl Default for OfdReadOptions {
    fn default() -> Self {
        Self {
            draw_annotations: true,
            unsupported: UnsupportedPolicy::Skip,
            max_image_pixels: 64 * 1024 * 1024,
            lenient: crate::LenientMode::OnFailure,
            password: None,
            certificate_private_key: None,
        }
    }
}

/// Policy for handling unsupported features.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnsupportedPolicy {
    /// Skip and record a diagnostic.
    Skip,
    /// Return an error.
    Error,
}

/// Builds the Fixed IR of one page.
pub fn build_page(
    document: &Loaded<Document>,
    page: &Loaded<PageModel>,
    page_index: usize,
    options: &OfdReadOptions,
    store: &mut ofdbox_folio_ir::ResourceStore,
    font_cache: &mut HashMap<String, Option<ResolvedFont>>,
    font_provider: &mut Option<Box<dyn FontProvider>>,
) -> Result<Page, OfdError> {
    let (scene, templates, links) = build_scene(
        document,
        page,
        page_index,
        options,
        store,
        font_cache,
        font_provider,
    )?;
    let size = scene.size;
    let info = PageInfo {
        media_box: Rect::new(0.0, 0.0, size.width, size.height),
        crop_box: Rect::new(0.0, 0.0, size.width, size.height),
        rotation: Rotation::None,
        label: None,
    };
    let mut page = Page {
        info,
        content: scene,
        text: TextLayer::default(),
        templates,
        links,
    };
    page.text = build_text_layer(&page.composed_scene());
    Ok(page)
}

type BuiltScene = (Scene, Vec<Arc<TemplateLayer>>, Vec<LinkArea>);

fn build_scene(
    document: &Loaded<Document>,
    page: &Loaded<PageModel>,
    page_index: usize,
    options: &OfdReadOptions,
    store: &mut ofdbox_folio_ir::ResourceStore,
    font_cache: &mut HashMap<String, Option<ResolvedFont>>,
    font_provider: &mut Option<Box<dyn FontProvider>>,
) -> Result<BuiltScene, OfdError> {
    let common = &document.data.common_data;

    // Template pages: `CommonData/TemplatePage` is indexed by numeric ID; an in-page `Template`
    // references it via `TemplateID`, and when ZOrder is absent the template page's own
    // declaration is used.
    let mut templates = HashMap::new();
    for template in &common.template_pages {
        let id = template.id.to_string();
        let Ok(content) = document.context().load_page(&template.base_loc) else {
            continue;
        };
        templates.insert(
            id.clone(),
            TemplateEntry {
                id: id.clone(),
                numeric_id: template.id.0,
                name: template.name.clone(),
                z_order: template.z_order.clone().unwrap_or_default(),
                content: Rc::new(content),
            },
        );
    }

    let mut resources = ResourceSet::default();
    resources.collect_document(document);
    for template in templates.values() {
        resources.collect_page(&template.content);
    }
    resources.collect_page(page);

    let physical_box = page_area_box(page.data.area.as_ref())
        .or_else(|| {
            page.data.templates.iter().find_map(|reference| {
                let template = templates.get(&reference.template_id.to_string())?;
                page_area_box(template.content.data.area.as_ref())
            })
        })
        .or_else(|| declared_box(common.page_area.physical_box))
        .unwrap_or_else(|| StBox::new(0.0, 0.0, 210.0, 297.0));
    let physical = Rect::new(
        physical_box.x,
        physical_box.y,
        physical_box.width,
        physical_box.height,
    );
    let application_box = page
        .data
        .area
        .as_ref()
        .and_then(|area| page_application_box(Some(area)))
        .or_else(|| {
            page.data.templates.iter().find_map(|reference| {
                let template = templates.get(&reference.template_id.to_string())?;
                page_application_box(template.content.data.area.as_ref())
            })
        })
        .or_else(|| page_application_box(Some(&common.page_area)));
    let visible = visible_page_box(
        physical,
        application_box.map(|box_| Rect::new(box_.x, box_.y, box_.width, box_.height)),
    );
    let default_color_space = common.default_cs.map(|id| id.to_string());
    let page_id = page.id().map(str::to_owned);
    let page_indices: HashMap<String, usize> = document
        .data
        .pages
        .pages
        .iter()
        .enumerate()
        .map(|(index, page)| (page.id.clone(), index))
        .collect();
    let mut builder = Builder {
        document,
        page_id: page_id.clone(),
        page_index,
        store,
        resources: resources.clone(),
        templates: templates.clone(),
        default_color_space: default_color_space.clone(),
        font_cache,
        font_provider,
        diagnostics: Vec::new(),
        depth: 0,
        composites: HashSet::new(),
        layer_draw_param: None,
        page_indices: page_indices.clone(),
        physical,
        links: Vec::new(),
    };
    if page.data.area.is_none() && common.page_area.physical_box == StBox::default() {
        builder.diagnostic(
            DiagnosticCode::Geometry,
            page_id.as_deref(),
            "page declares no size; using the A4 default",
        );
    }
    let mut children = Vec::new();
    if let Some(content) = &page.data.content {
        builder.render_layers(content, &mut children);
    }
    if options.draw_annotations {
        builder.render_annotations(&mut children);
    }
    builder.push_actions(
        page.data.actions.as_ref(),
        Rect::new(0.0, 0.0, physical.width, physical.height),
    );
    let links = std::mem::take(&mut builder.links);
    let mut diagnostics = std::mem::take(&mut builder.diagnostics);
    drop(builder);
    if visible.is_none() {
        children.clear();
    }

    // Template references are kept as reusable layers instead of being flattened into each
    // page's content. Nested template pages are resolved into the referenced template's scene.
    let mut template_layers = Vec::new();
    if visible.is_some() {
        let size = Size::new(physical.width, physical.height);
        let mut cache = HashMap::new();
        for reference in &page.data.templates {
            if reference.template_id.0 == 0 {
                continue;
            }
            let id = reference.template_id.to_string();
            let Some(template) = templates.get(&id) else {
                let mut diagnostic = Diagnostic::warning(
                    DiagnosticCode::UnsupportedObject,
                    format!("template page is missing: {id}"),
                );
                diagnostic.location = Some(ofdbox_folio_ir::Location {
                    page: None,
                    block: None,
                    item: None,
                    object: Some(id.clone()),
                });
                diagnostics.push(diagnostic);
                continue;
            };
            let reference_order = match &reference.z_order {
                TemplateZOrder::Background => template_page_order(&template.z_order),
                other => template_ref_order(other),
            };
            let z_order = if reference_order == TemplateOrder::Foreground {
                IrTemplateZOrder::Foreground
            } else {
                IrTemplateZOrder::Background
            };
            if !cache.contains_key(&id) {
                let (scene, template_diagnostics) = build_template_scene(
                    document,
                    page_id.as_deref(),
                    page_index,
                    template,
                    &resources,
                    &templates,
                    default_color_space.as_deref(),
                    store,
                    font_cache,
                    font_provider,
                    physical,
                    visible,
                    size,
                );
                diagnostics.extend(template_diagnostics);
                cache.insert(id.clone(), scene);
            }
            let Some(scene) = cache.get(&id) else {
                continue;
            };
            template_layers.push(Arc::new(TemplateLayer {
                id: TemplateId::new(u64::from(template.numeric_id)),
                name: template.name.clone(),
                z_order,
                scene: scene.clone(),
            }));
        }
    }
    if options.unsupported == UnsupportedPolicy::Error
        && let Some(diagnostic) = diagnostics.first()
    {
        return Err(OfdError::Unsupported(diagnostic.message.clone()));
    }
    let root = page_content_root(children, physical, visible);
    Ok((
        Scene {
            size: Size::new(physical.width, physical.height),
            root,
            diagnostics,
        },
        template_layers,
        links,
    ))
}

/// Builds the root group that applies the page origin and visible-area clip.
fn page_content_root(children: Vec<Element>, physical: Rect, visible: Option<Rect>) -> Group {
    let mut root = Group::new(Matrix::translate(-physical.x, -physical.y));
    root.children = children;
    if let Some(visible) = visible
        && visible != physical
    {
        root.clip = Some(Arc::new(Clip {
            path: Arc::new(visible.to_path()),
            rule: FillRule::NonZero,
        }));
    }
    root
}

#[allow(clippy::too_many_arguments)]
fn build_template_scene(
    document: &Loaded<Document>,
    page_id: Option<&str>,
    page_index: usize,
    template: &TemplateEntry,
    resources: &ResourceSet,
    templates: &HashMap<String, TemplateEntry>,
    default_color_space: Option<&str>,
    store: &mut ofdbox_folio_ir::ResourceStore,
    font_cache: &mut HashMap<String, Option<ResolvedFont>>,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    physical: Rect,
    visible: Option<Rect>,
    size: Size,
) -> (Scene, Vec<Diagnostic>) {
    let mut builder = Builder {
        document,
        page_id: page_id.map(str::to_owned),
        page_index,
        store,
        resources: resources.clone(),
        templates: templates.clone(),
        default_color_space: default_color_space.map(str::to_owned),
        font_cache,
        font_provider,
        diagnostics: Vec::new(),
        depth: 0,
        composites: HashSet::new(),
        layer_draw_param: None,
        page_indices: document
            .data
            .pages
            .pages
            .iter()
            .enumerate()
            .map(|(index, page)| (page.id.clone(), index))
            .collect(),
        physical,
        links: Vec::new(),
    };
    let mut children = Vec::new();
    let mut visited = HashSet::new();
    builder.render_template(template, &mut children, &mut visited);
    let diagnostics = builder.diagnostics;
    let root = page_content_root(children, physical, visible);
    (
        Scene {
            size,
            root,
            diagnostics: diagnostics.clone(),
        },
        diagnostics,
    )
}

/// An all-zero `StBox` is equivalent to "not declared" (the model expresses absent attributes with default values).
fn declared_box(value: StBox) -> Option<StBox> {
    (value != StBox::default()).then_some(value)
}

/// The physical box declared in the page area.
fn page_area_box(area: Option<&PageArea>) -> Option<StBox> {
    area.and_then(|area| declared_box(area.physical_box))
}

/// The application (display) box declared in the page area.
fn page_application_box(area: Option<&PageArea>) -> Option<StBox> {
    area.and_then(|area| area.application_box)
        .filter(|value| *value != StBox::default())
}

/// Intersect a page display box with the physical page. A zero-sized result
/// means the page has no visible area.
fn visible_page_box(physical: Rect, application: Option<Rect>) -> Option<Rect> {
    let application = application.unwrap_or(physical);
    if !(application.width.is_finite()
        && application.height.is_finite()
        && physical.width.is_finite()
        && physical.height.is_finite())
    {
        return Some(physical);
    }
    let left = physical.x.max(application.x);
    let top = physical.y.max(application.y);
    let right = (physical.x + physical.width).min(application.x + application.width);
    let bottom = (physical.y + physical.height).min(application.y + application.height);
    if right <= left || bottom <= top {
        None
    } else {
        Some(Rect::new(left, top, right - left, bottom - top))
    }
}

#[derive(Clone, Default)]
struct ResourceSet {
    fonts: HashMap<String, FontResource>,
    images: HashMap<String, MediaResource>,
    colors: HashMap<String, ColorSpaceResource>,
    draw_params: HashMap<String, DrawParamResource>,
    composites: HashMap<String, CompositeGraphicUnit>,
}

#[derive(Clone)]
struct FontResource {
    id: String,
    file: Option<StLoc>,
    name: Option<String>,
    family: Option<String>,
    charset: Option<String>,
    bold: bool,
    italic: bool,
    serif: bool,
    fixed_width: bool,
    /// The `Res` the font belongs to, used to read `FontFile`.
    res: Rc<Loaded<Res>>,
}

fn font_asset(data: Arc<[u8]>, resource: &FontResource) -> FontAsset {
    let mut asset = FontAsset::new(data, 0);
    if let Some(name) = &resource.name {
        asset = asset.with_font_name(name.clone());
    }
    if let Some(family) = &resource.family {
        asset = asset.with_family(family.clone());
    }
    asset
}

#[derive(Clone)]
pub(crate) struct ResolvedFont {
    asset: Arc<FontAsset>,
    fallback: bool,
    /// CID to glyph mapping for bare CFF fonts wrapped at load time.
    cid_to_gid: HashMap<u16, u16>,
    /// Glyph count of the resolved font (0 when unknown).
    glyph_count: u16,
}

/// Wraps a bare CFF table (exported by some OFD producers instead of OpenType) into a minimal
/// OpenType container so the rasterizer can parse it.
fn wrap_bare_cff_font(bytes: &[u8]) -> Option<(Vec<u8>, HashMap<u16, u16>, u16)> {
    // A bare CFF table starts with major version 1 / minor version 0 and has no SFNT magic.
    if bytes.len() < 4 || bytes[0] != 1 || bytes[1] != 0 {
        return None;
    }
    let cff = parse_bare_cff(bytes).ok()?;
    let glyphs = cff.glyphs.max(1);
    let advances = vec![1000_u16; usize::from(glyphs)];
    let wrapped = wrap_otf(&cff, bytes, &advances, [-500, -250, 1500, 1000]).ok()?;
    Some((wrapped, cff.cid_to_gid, cff.glyphs))
}

/// Maps one value from an OFD `CGTransform` glyph list to a real glyph index.
///
/// Some producers write CIDs there instead of glyph indices; the CFF charset mapping recovered
/// when wrapping the font decides which form applies (values outside the glyph count are CIDs).
fn map_cg_glyph(
    value: u32,
    cid_to_gid: &HashMap<u16, u16>,
    glyph_count: u16,
    cid_mode: bool,
) -> u32 {
    let Ok(value16) = u16::try_from(value) else {
        return 0;
    };
    if cid_mode {
        if let Some(glyph) = cid_to_gid.get(&value16) {
            return u32::from(*glyph);
        }
        return 0;
    }
    if glyph_count > 0 && value16 >= glyph_count {
        0
    } else {
        u32::from(value16)
    }
}

#[derive(Clone)]
struct MediaResource {
    format: ImageFormat,
    file: StLoc,
    /// The `Res` the media resource belongs to, used to read `MediaFile`.
    res: Rc<Loaded<Res>>,
}

#[derive(Clone)]
struct ColorSpaceResource {
    kind: String,
    /// Bits per component; the standard allows 1/2/4/8/16, defaulting to 8.
    bits: u32,
    palette: Vec<StArray>,
}

#[derive(Clone, Default)]
struct DrawParamResource {
    relative: Option<StRefId>,
    line_width: Option<f64>,
    join: Option<LineJoin>,
    cap: Option<LineCap>,
    dash_offset: Option<f64>,
    dash: Option<Vec<f64>>,
    miter_limit: Option<f64>,
    fill_color: Option<Color>,
    stroke_color: Option<Color>,
}

impl ResourceSet {
    fn collect_document(&mut self, document: &Loaded<Document>) {
        let common = &document.data.common_data;
        for location in common.public_res.iter().chain(common.document_res.iter()) {
            if let Ok(res) = document.context().load_res(location) {
                self.collect_res(res);
            }
        }
    }

    /// Merge `<ofd:Font>` declarations that the typed model dropped.
    ///
    /// Real files (the CNOFD invoice samples) contain two `<ofd:Fonts>` elements; the
    /// strongly typed `Res` keeps a single one, so fonts from the other block were unknown and
    /// their text rendered with an empty fallback font.
    fn collect_raw_fonts(&mut self, res: &Rc<Loaded<Res>>) {
        let Ok(bytes) = res.context().read_entry(res.location()) else {
            return;
        };
        let mut reader = quick_xml::Reader::from_reader(bytes.as_slice());
        reader.config_mut().trim_text(true);
        loop {
            match reader.read_event() {
                Ok(
                    quick_xml::events::Event::Start(element)
                    | quick_xml::events::Event::Empty(element),
                ) if element.local_name().as_ref() == "Font" => {
                    let mut id = None;
                    let mut name = None;
                    let mut family = None;
                    let mut file = None;
                    for attribute in element.attributes().flatten() {
                        let value = attribute.value.clone().into_owned();
                        match attribute.key.local_name().as_ref() {
                            "ID" => id = Some(value),
                            "FontName" => name = Some(value),
                            "FamilyName" => family = Some(value),
                            "FontFile" => file = Some(value),
                            _ => {}
                        }
                    }
                    let Some(id) = id else {
                        continue;
                    };
                    if self.fonts.contains_key(&id) {
                        continue;
                    }
                    self.fonts.insert(
                        id.clone(),
                        FontResource {
                            id,
                            file: file
                                .map(|value| value.trim().to_owned())
                                .filter(|value| !value.is_empty())
                                .map(StLoc::new),
                            name: name
                                .map(|value| value.trim().to_owned())
                                .filter(|value| !value.is_empty()),
                            family: family
                                .map(|value| value.trim().to_owned())
                                .filter(|value| !value.is_empty()),
                            charset: None,
                            bold: false,
                            italic: false,
                            serif: false,
                            fixed_width: false,
                            res: Rc::clone(res),
                        },
                    );
                }
                Ok(quick_xml::events::Event::Eof) | Err(_) => break,
                _ => {}
            }
        }
    }

    fn collect_page(&mut self, page: &Loaded<PageModel>) {
        for location in &page.data.page_res {
            if let Ok(res) = page.context().load_res(location) {
                self.collect_res(res);
            }
        }
    }

    fn collect_res(&mut self, res: Rc<Loaded<Res>>) {
        // Some producers repeat `<ofd:Fonts>`; the typed model keeps only one block, so recover
        // the remaining declarations from the raw XML (otherwise their text falls back to an
        // empty font and disappears).
        self.collect_raw_fonts(&res);
        if let Some(fonts) = &res.data.fonts {
            for font in &fonts.fonts {
                self.fonts.insert(
                    font.id.to_string(),
                    FontResource {
                        id: font.id.to_string(),
                        file: font.font_file.clone(),
                        name: Some(font.font_name.trim().to_owned())
                            .filter(|name| !name.is_empty()),
                        family: font
                            .family_name
                            .as_ref()
                            .map(|family| family.trim().to_owned())
                            .filter(|family| !family.is_empty()),
                        // The default charset is unicode; treat it as "absent" to preserve the old behavior.
                        charset: (font.charset != Charset::Unicode)
                            .then(|| font.charset.to_string()),
                        bold: font.bold,
                        italic: font.italic,
                        serif: font.serif,
                        fixed_width: font.fixed_width,
                        res: Rc::clone(&res),
                    },
                );
            }
        }
        if let Some(medias) = &res.data.multi_medias {
            for media in &medias.multi_medias {
                if media.media_file.as_str().trim().is_empty() {
                    continue;
                }
                let format = media
                    .format
                    .as_deref()
                    .map(image_format_from_media)
                    .unwrap_or_else(|| image_format_from_path(media.media_file.as_str()));
                self.images.insert(
                    media.id.to_string(),
                    MediaResource {
                        format,
                        file: media.media_file.clone(),
                        res: Rc::clone(&res),
                    },
                );
            }
        }
        if let Some(spaces) = &res.data.color_spaces {
            for color in &spaces.color_spaces {
                let bits = u32::try_from(color.bits_per_component)
                    .ok()
                    .filter(|value| (1..=16).contains(value))
                    .unwrap_or(8);
                self.colors.insert(
                    color.id.to_string(),
                    ColorSpaceResource {
                        kind: color.color_space_type.to_string(),
                        bits,
                        palette: color
                            .palette
                            .as_ref()
                            .map(|palette| palette.values.clone())
                            .unwrap_or_default(),
                    },
                );
            }
        }
        if let Some(params) = &res.data.draw_params {
            for param in &params.draw_params {
                self.draw_params
                    .insert(param.id.to_string(), draw_param(param));
            }
        }
        if let Some(units) = &res.data.composite_graphic_units {
            for unit in &units.units {
                self.composites.insert(unit.id.to_string(), unit.clone());
            }
        }
    }
}

fn apply_draw_param(style: &mut StrokeStyle, param: &DrawParamResource) {
    if let Some(width) = param.line_width {
        style.width = width;
    }
    if let Some(join) = param.join {
        style.join = join;
    }
    if let Some(cap) = param.cap {
        style.cap = cap;
    }
    if let Some(offset) = param.dash_offset {
        style.dash_offset = offset;
    }
    if let Some(dash) = &param.dash {
        style.dash = dash.clone();
    }
    if let Some(miter) = param.miter_limit {
        style.miter_limit = miter;
    }
}

/// The strongly typed attributes of `DrawParam` always carry XSD default values; a value equal
/// to the default is treated as "not declared", so that the `Relative` inheritance chain behaves
/// like attribute reads in the old `*View` API.
fn draw_param(param: &DrawParam) -> DrawParamResource {
    DrawParamResource {
        relative: param.relative,
        line_width: (param.line_width != DEFAULT_LINE_WIDTH).then_some(param.line_width),
        join: (param.join != "Miter")
            .then(|| parse_join(&param.join))
            .flatten(),
        cap: (param.cap != "Butt")
            .then(|| parse_cap(&param.cap))
            .flatten(),
        dash_offset: (param.dash_offset != 0.0).then_some(param.dash_offset),
        dash: param.dash_pattern.as_ref().map(|pattern| pattern.0.clone()),
        miter_limit: (param.miter_limit != DEFAULT_MITER_LIMIT).then_some(param.miter_limit),
        fill_color: param.fill_color.clone(),
        stroke_color: param.stroke_color.clone(),
    }
}

struct Builder<'a> {
    document: &'a Loaded<Document>,
    page_id: Option<String>,
    page_index: usize,
    store: &'a mut ofdbox_folio_ir::ResourceStore,
    resources: ResourceSet,
    templates: HashMap<String, TemplateEntry>,
    default_color_space: Option<String>,
    font_cache: &'a mut HashMap<String, Option<ResolvedFont>>,
    font_provider: &'a mut Option<Box<dyn FontProvider>>,
    diagnostics: Vec<Diagnostic>,
    depth: usize,
    composites: HashSet<String>,
    layer_draw_param: Option<String>,
    page_indices: HashMap<String, usize>,
    physical: Rect,
    links: Vec<LinkArea>,
}

fn object_common(object: &GraphicObject) -> Option<&GraphicUnit> {
    match object {
        GraphicObject::Text(object) => Some(&object.content.graphic),
        GraphicObject::Path(object) => Some(&object.content.graphic),
        GraphicObject::Image(object) => Some(&object.content.graphic),
        GraphicObject::Composite(object) => Some(&object.content.graphic),
        GraphicObject::PageBlock(_) => None,
    }
}

/// Object identifier used in graphic unit diagnostics; when the ID is absent (0) no location is attached.
fn id_label(id: StId) -> Option<String> {
    (id.0 != 0).then(|| id.to_string())
}

/// ID of a graphic unit object.
fn object_id(object: &GraphicObject) -> StId {
    match object {
        GraphicObject::Text(object) => object.id,
        GraphicObject::Path(object) => object.id,
        GraphicObject::Image(object) => object.id,
        GraphicObject::Composite(object) => object.id,
        GraphicObject::PageBlock(block) => block.id,
    }
}

fn matrix_from_array(values: &StArray) -> Option<Matrix> {
    let values = &values.0;
    if values.len() != 6 {
        return None;
    }
    Some(Matrix::new(
        values[0], values[1], values[2], values[3], values[4], values[5],
    ))
}

fn point_from_pos(position: ofdbox_core::model::definition::StPos) -> Point {
    Point::new(position.x, position.y)
}

impl Builder<'_> {
    fn render_object(&mut self, object: &GraphicObject, output: &mut Vec<Element>) {
        if let GraphicObject::PageBlock(block) = object {
            let label = (block.id.0 != 0).then(|| block.id.to_string());
            if self.depth > 8 {
                self.diagnostic(
                    DiagnosticCode::UnsupportedObject,
                    label.as_deref(),
                    "objects nested too deeply",
                );
                return;
            }
            self.depth += 1;
            for child in &block.block.objects {
                self.render_object(child, output);
            }
            self.depth -= 1;
            return;
        }
        let Some(common) = object_common(object) else {
            return;
        };
        if !common.visible {
            return;
        }
        let label = id_label(object_id(object));
        let id = label.as_deref();
        if self.depth > 8 {
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                id,
                "objects nested too deeply",
            );
            return;
        }
        let boxed = common.boundary;
        if boxed.width <= 0.0 || boxed.height <= 0.0 {
            let message = if boxed == StBox::default() {
                "missing a valid Boundary"
            } else {
                "Boundary has invalid size"
            };
            self.diagnostic(DiagnosticCode::Geometry, id, message);
            return;
        }
        let boundary = Rect::new(boxed.x, boxed.y, boxed.width, boxed.height);
        let ctm = match &common.ctm {
            Some(values) => match matrix_from_array(values) {
                Some(matrix) => matrix,
                None => {
                    self.diagnostic(DiagnosticCode::Geometry, id, "invalid CTM");
                    return;
                }
            },
            None => Matrix::IDENTITY,
        };

        let mut elements = Vec::new();
        match object {
            GraphicObject::Path(path) => {
                if let Some(element) = self.build_path(path, &boundary) {
                    elements.push(element);
                }
            }
            GraphicObject::Text(text) => {
                elements.extend(self.build_text(text));
            }
            GraphicObject::Image(image) => {
                if let Some(element) = self.build_image(image) {
                    elements.push(element);
                }
            }
            GraphicObject::Composite(composite) => {
                elements.extend(self.build_composite(composite, &boundary));
            }
            GraphicObject::PageBlock(_) => {}
        }
        if elements.is_empty() {
            return;
        }

        // The clipping area lives in object space (Boundary-local coordinates) and must not be
        // scaled by the object CTM; apply the object-space clip first, then the CTM to the content.
        let mut content = Group::new(ctm);
        content.children = elements;
        let mut clipped = vec![Element::Group(content)];
        for path in self.object_clips(object) {
            clipped = vec![Element::Group(clip_group(path, Matrix::IDENTITY, clipped))];
        }
        // The top-left corner of the Boundary maps object space into parent space.
        let mut object_group = Group::new(Matrix::translate(boundary.x, boundary.y));
        object_group.opacity = (common.alpha.clamp(0, 255) as f32) / 255.0;
        object_group.children = clipped;

        // The Boundary is the bounding rectangle in parent space; anything outside is clipped.
        let mut wrapper = Group::new(Matrix::IDENTITY);
        wrapper.clip = Some(Arc::new(Clip {
            path: Arc::new(boundary.to_path()),
            rule: FillRule::NonZero,
        }));
        wrapper.children.push(Element::Group(object_group));
        output.push(Element::Group(wrapper));
        let link_rect = Rect::new(
            boundary.x - self.physical.x,
            boundary.y - self.physical.y,
            boundary.width,
            boundary.height,
        );
        self.push_actions(common.actions.as_ref(), link_rect);
        if let GraphicObject::Image(image) = object
            && let Some(border) = self.build_image_border(image, &boundary)
        {
            output.push(border);
        }
    }

    fn push_actions(&mut self, actions: Option<&Actions>, rect: Rect) {
        let Some(actions) = actions else {
            return;
        };
        let page_indices = &self.page_indices;
        let mut links = Vec::new();
        for action in &actions.actions {
            if let Some(mapped) =
                crate::annotations::map_action(action, &|id| page_indices.get(id).copied())
                && let Some(target) = mapped.target
            {
                links.push(LinkArea { rect, target });
            }
        }
        self.links.extend(links);
    }

    fn render_layers(&mut self, content: &PageContent, output: &mut Vec<Element>) {
        for layer in &content.layers {
            let previous = self.layer_draw_param.clone();
            self.layer_draw_param = layer.draw_param.map(|id| id.to_string());
            for object in &layer.objects {
                self.render_object(object, output);
            }
            self.layer_draw_param = previous;
        }
    }

    fn build_image_border(&mut self, object: &ImageObject, boundary: &Rect) -> Option<Element> {
        let border = object.content.border.as_ref()?;
        // `Border.LineWidth` defaults to 0.353; an explicit 0 means no border is drawn.
        let line_width = border.line_width;
        if line_width <= 0.0 {
            return None;
        }
        let label = id_label(object.id);
        let paint = border
            .color
            .as_ref()
            .and_then(|color| self.paint(color, label.as_deref()))
            .unwrap_or(Paint::Color(Rgba::BLACK));
        let horizontal = border.horizontal_corner_radius;
        let vertical = border.vertical_corner_radius;
        let path = rounded_rect_path(*boundary, horizontal, vertical);
        let style = StrokeStyle {
            width: line_width,
            dash_offset: border.dash_offset,
            dash: border
                .dash_pattern
                .as_ref()
                .map(|pattern| pattern.0.clone())
                .unwrap_or_default(),
            ..StrokeStyle::default()
        };
        Some(Element::Path(PathElement {
            path: Arc::new(path),
            fill: None,
            stroke: Some(StrokePaint { paint, style }),
            rule: FillRule::NonZero,
            transform: Matrix::IDENTITY,
        }))
    }

    fn object_clips(&mut self, object: &GraphicObject) -> Vec<Arc<Path>> {
        let Some(common) = object_common(object) else {
            return Vec::new();
        };
        let Some(clips) = &common.clips else {
            return Vec::new();
        };
        let label = id_label(object_id(object));
        let id = label.as_deref();
        let mut paths = Vec::new();
        for clip in &clips.clips {
            // Multiple Areas under the same Clip are a union, merged into one path; multiple Clips are then intersected.
            let mut union = Path::new();
            let mut has_area = false;
            for area in &clip.areas {
                let ctm = area
                    .ctm
                    .as_ref()
                    .and_then(matrix_from_array)
                    .unwrap_or(Matrix::IDENTITY);
                match &area.content {
                    ClipContent::Path(content) => {
                        if !content.content.abbreviated_data.is_empty()
                            && let Some(path) = parse_path_data(&content.content.abbreviated_data)
                        {
                            // The abbreviated path is relative to the Clip Path Boundary.
                            let boundary = content.content.graphic.boundary;
                            let offset = Matrix::translate(boundary.x, boundary.y).then(ctm);
                            append_transformed_path(&mut union, &path, offset);
                            has_area = true;
                        }
                    }
                    ClipContent::Text(content) => {
                        // The standard allows text outlines as a clipping area; currently approximated by the bounding box.
                        let boxed = content.content.graphic.boundary;
                        if boxed != StBox::default() {
                            let boundary = Rect::new(boxed.x, boxed.y, boxed.width, boxed.height);
                            append_transformed_path(&mut union, &boundary.to_path(), ctm);
                            has_area = true;
                            self.diagnostic(
                                DiagnosticCode::UnsupportedObject,
                                id,
                                "text clipping approximated by the bounding box",
                            );
                        }
                    }
                    ClipContent::Empty => {}
                }
            }
            if has_area {
                paths.push(Arc::new(union));
            }
        }
        paths
    }

    fn build_path(&mut self, object: &PathObject, boundary: &Rect) -> Option<Element> {
        let data = object.content.abbreviated_data.as_str();
        if data.trim().is_empty() {
            return None;
        }
        let label = id_label(object.id);
        let id = label.as_deref();
        let path = match parse_path_data(data) {
            Some(path) => path,
            None => {
                self.diagnostic(DiagnosticCode::Geometry, id, "invalid path data");
                return None;
            }
        };
        let fill = object.content.fill;
        let stroke = object.content.stroke;
        let fill_color = if fill {
            self.fill_color(&object.content.graphic, object.content.fill_color.as_ref())
        } else {
            None
        };
        let pattern = match fill_color.as_ref().map(|color| &color.kind) {
            Some(ColorKind::Pattern(pattern)) => Some(pattern),
            _ => None,
        };
        let mesh = match fill_color.as_ref().map(|color| &color.kind) {
            Some(ColorKind::GouraudShd(_) | ColorKind::LaGouraudShd(_)) => fill_color.as_ref(),
            _ => None,
        };
        let mut fill_paint = if pattern.is_none() && mesh.is_none() {
            fill_color.as_ref().and_then(|color| self.paint(color, id))
        } else {
            None
        };
        let stroke_paint = if stroke {
            let paint = self
                .stroke_color(
                    &object.content.graphic,
                    object.content.stroke_color.as_ref(),
                )
                .and_then(|color| self.paint(&color, id))
                .or(Some(Paint::Color(Rgba::BLACK)));
            paint.map(|paint| StrokePaint {
                paint,
                style: self.stroke_style(&object.content.graphic),
            })
        } else {
            None
        };
        let rule = path_rule(&object.content.rule);
        if pattern.is_some() || mesh.is_some() {
            let fill_element = if let Some(pattern) = pattern {
                let alpha = fill_color.as_ref().map_or(255, |color| color.alpha);
                self.build_pattern_fill(boundary, &path, pattern, alpha, rule, id)
            } else if let Some(color) = mesh {
                self.build_mesh_fill(&path, color, rule, id)
            } else {
                None
            };
            let mut children = Vec::new();
            if let Some(element) = fill_element {
                children.push(element);
            }
            if let Some(stroke) = stroke_paint {
                children.push(Element::Path(PathElement {
                    path: Arc::new(path),
                    fill: None,
                    stroke: Some(stroke),
                    rule,
                    transform: Matrix::IDENTITY,
                }));
            }
            if children.is_empty() {
                return None;
            }
            let mut group = Group::new(Matrix::IDENTITY);
            group.children = children;
            return Some(Element::Group(group));
        }
        let (gradient_clip, radial_bounds) = if fill_paint.is_some() {
            fill_color
                .as_ref()
                .map(|color| gradient_fill(color, boundary))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        if let Some((low, high)) = radial_bounds
            && let Some(Paint::RadialGradient(gradient)) = &mut fill_paint
            && let Some(shading) = &mut gradient.shading
        {
            // Bound unbounded Extend sides to the finite parameter interval
            // that the support clip covers so every backend, including PDF,
            // can express the color cycle without an infinite Domain.
            shading.parameter_start = low;
            shading.parameter_end = high;
        }
        if let Some(clip) = gradient_clip {
            let fill = Element::Path(PathElement {
                path: Arc::new(path.clone()),
                fill: fill_paint,
                stroke: None,
                rule,
                transform: Matrix::IDENTITY,
            });
            let mut children = vec![Element::Group(clip_group(
                Arc::new(clip),
                Matrix::IDENTITY,
                vec![fill],
            ))];
            if let Some(stroke) = stroke_paint {
                children.push(Element::Path(PathElement {
                    path: Arc::new(path),
                    fill: None,
                    stroke: Some(stroke),
                    rule,
                    transform: Matrix::IDENTITY,
                }));
            }
            let mut group = Group::new(Matrix::IDENTITY);
            group.children = children;
            return Some(Element::Group(group));
        }
        Some(Element::Path(PathElement {
            path: Arc::new(path),
            fill: fill_paint,
            stroke: stroke_paint,
            rule,
            transform: Matrix::IDENTITY,
        }))
    }

    /// Expands the pattern into cells laid out by XStep/YStep, then clips them to the fill path.
    fn build_pattern_fill(
        &mut self,
        boundary: &Rect,
        path: &Path,
        pattern: &Pattern,
        alpha: i32,
        rule: FillRule,
        object_id: Option<&str>,
    ) -> Option<Element> {
        let width = pattern.width;
        let height = pattern.height;
        if !(width > 0.0 && height > 0.0) {
            self.diagnostic(DiagnosticCode::Paint, object_id, "pattern has invalid size");
            return None;
        }
        let x_step = pattern.x_step.unwrap_or(width).max(width);
        let y_step = pattern.y_step.unwrap_or(height).max(height);
        let relative_to_page = matches!(&pattern.relative_to, PatternRelativeTo::Page)
            || matches!(&pattern.relative_to, PatternRelativeTo::Other(value) if value.eq_ignore_ascii_case("Page"));
        let origin_x = if relative_to_page { -boundary.x } else { 0.0 };
        let origin_y = if relative_to_page { -boundary.y } else { 0.0 };
        let start_col = ((0.0 - origin_x) / x_step).floor() as i64;
        let end_col = ((boundary.width - origin_x) / x_step).ceil() as i64;
        let start_row = ((0.0 - origin_y) / y_step).floor() as i64;
        let end_row = ((boundary.height - origin_y) / y_step).ceil() as i64;
        let columns = end_col - start_col + 1;
        let rows = end_row - start_row + 1;
        if columns <= 0 || rows <= 0 {
            return None;
        }
        let count = i128::from(columns) * i128::from(rows);
        if count > 4096 {
            self.diagnostic(DiagnosticCode::Paint, object_id, "too many pattern cells");
            return None;
        }

        let mut tile = Vec::new();
        self.depth += 1;
        for child in &pattern.cell_content.objects {
            self.render_object(child, &mut tile);
        }
        self.depth -= 1;
        if tile.is_empty() {
            return None;
        }

        let mirror_columns = matches!(
            &pattern.reflect_method,
            PatternReflect::Column | PatternReflect::RowAndColumn
        ) || matches!(&pattern.reflect_method, PatternReflect::Other(value)
                if value.eq_ignore_ascii_case("Column") || value.eq_ignore_ascii_case("RowAndColumn"));
        let mirror_rows = matches!(
            &pattern.reflect_method,
            PatternReflect::Row | PatternReflect::RowAndColumn
        ) || matches!(&pattern.reflect_method, PatternReflect::Other(value)
                if value.eq_ignore_ascii_case("Row") || value.eq_ignore_ascii_case("RowAndColumn"));
        // Adjacent cells each antialias on their shared edge, leaving white seams; enlarge the
        // cell and expand it outward slightly to create overlap.
        const PATTERN_OVERLAP: f64 = 0.25;
        let factor_x = (width + PATTERN_OVERLAP * 2.0) / width;
        let factor_y = (height + PATTERN_OVERLAP * 2.0) / height;
        let tile_clip = Arc::new(Rect::new(0.0, 0.0, width, height).to_path());
        let mut cells = Vec::with_capacity(count as usize);
        for row in start_row..=end_row {
            for col in start_col..=end_col {
                let scale_x = if mirror_columns && col.rem_euclid(2) == 1 {
                    -1.0
                } else {
                    1.0
                };
                let scale_y = if mirror_rows && row.rem_euclid(2) == 1 {
                    -1.0
                } else {
                    1.0
                };
                let x = origin_x + col as f64 * x_step;
                let y = origin_y + row as f64 * y_step;
                let translate_x = if scale_x < 0.0 {
                    x + width + PATTERN_OVERLAP
                } else {
                    x - PATTERN_OVERLAP
                };
                let translate_y = if scale_y < 0.0 {
                    y + height + PATTERN_OVERLAP
                } else {
                    y - PATTERN_OVERLAP
                };
                let transform = Matrix::scale(scale_x * factor_x, scale_y * factor_y)
                    .then(Matrix::translate(translate_x, translate_y));
                let mut cell = Group::new(transform);
                cell.clip = Some(Arc::new(Clip {
                    path: Arc::clone(&tile_clip),
                    rule: FillRule::NonZero,
                }));
                cell.children = tile.clone();
                cells.push(Element::Group(cell));
            }
        }

        let mut arrangement = Group::new(
            pattern
                .ctm
                .as_ref()
                .and_then(matrix_from_array)
                .unwrap_or(Matrix::IDENTITY),
        );
        arrangement.children = cells;
        let mut fill = Group::new(Matrix::IDENTITY);
        fill.clip = Some(Arc::new(Clip {
            path: Arc::new(path.clone()),
            rule,
        }));
        fill.opacity = (alpha.clamp(0, 255) as f32) / 255.0;
        let reflect = match &pattern.reflect_method {
            PatternReflect::Row => IrPatternReflect::Row,
            PatternReflect::Column => IrPatternReflect::Column,
            PatternReflect::RowAndColumn => IrPatternReflect::RowAndColumn,
            PatternReflect::Normal | PatternReflect::Other(_) => IrPatternReflect::Normal,
        };
        fill.native_fill = Some(Arc::new(NativeFill::Pattern(PatternFill {
            children: tile,
            width,
            height,
            x_step: pattern.x_step,
            y_step: pattern.y_step,
            reflect,
            relative_to_page,
            origin_offset: relative_to_page.then_some(Point::new(origin_x, origin_y)),
            transform: pattern.ctm.as_ref().and_then(matrix_from_array),
            alpha: 1.0,
        })));
        fill.children.push(Element::Group(arrangement));
        Some(Element::Group(fill))
    }

    /// Subdivides Gouraud/mesh Gouraud shading and expands it into flat-colored triangles.
    ///
    /// vello_cpu/peniko has no mesh-gradient brush, so here we do barycentric subdivision over the
    /// control points and approximate the shading with the average color of each sub-triangle;
    /// mesh Gouraud splits quads according to `VerticesPerRow`.
    fn build_mesh_fill(
        &mut self,
        path: &Path,
        color: &Color,
        rule: FillRule,
        object_id: Option<&str>,
    ) -> Option<Element> {
        let alpha = (color.alpha.clamp(0, 255) as f32) / 255.0;
        let (points, vertices_per_row, back_color, extend) = match &color.kind {
            ColorKind::GouraudShd(shd) => {
                let points = shd
                    .points
                    .iter()
                    .filter_map(|point| {
                        self.mesh_point(Point::new(point.x, point.y), &point.color, alpha)
                    })
                    .collect::<Vec<_>>();
                let back_color =
                    shd.back_color
                        .as_deref()
                        .and_then(|back| match self.solid_paint(back) {
                            Some(Paint::Color(value)) => Some(scale_alpha(value, alpha)),
                            _ => None,
                        });
                (points, None, back_color, shd.extend.unwrap_or(0) != 0)
            }
            ColorKind::LaGouraudShd(shd) => {
                let points = shd
                    .points
                    .iter()
                    .filter_map(|point| {
                        self.mesh_point(Point::new(point.x?, point.y?), &point.color, alpha)
                    })
                    .collect::<Vec<_>>();
                let back_color =
                    shd.back_color
                        .as_deref()
                        .and_then(|back| match self.solid_paint(back) {
                            Some(Paint::Color(value)) => Some(scale_alpha(value, alpha)),
                            _ => None,
                        });
                let per_row = (shd.vertices_per_row > 0)
                    .then(|| usize::try_from(shd.vertices_per_row).ok())
                    .flatten();
                (points, per_row, back_color, shd.extend.unwrap_or(0) != 0)
            }
            _ => return None,
        };

        let mut triangles = Vec::new();
        match vertices_per_row {
            Some(per_row) if per_row >= 2 && points.len() >= per_row * 2 => {
                let rows = points.len() / per_row;
                for row in 0..rows - 1 {
                    for column in 0..per_row - 1 {
                        let index = row * per_row + column;
                        let a = points[index].clone();
                        let b = points[index + 1].clone();
                        let c = points[index + per_row].clone();
                        let d = points[index + per_row + 1].clone();
                        triangles.push([a.clone(), b.clone(), d.clone()]);
                        triangles.push([a, d, c]);
                    }
                }
            }
            _ => {
                if points.len() < 3 {
                    self.diagnostic(
                        DiagnosticCode::Paint,
                        object_id,
                        "mesh gradient has too few control points",
                    );
                    return None;
                }
                for index in 1..points.len() - 1 {
                    triangles.push([
                        points[0].clone(),
                        points[index].clone(),
                        points[index + 1].clone(),
                    ]);
                }
            }
        }
        if triangles.is_empty() {
            return None;
        }
        const MAX_TRIANGLES: usize = 8192;
        if triangles.len() > MAX_TRIANGLES {
            self.diagnostic(
                DiagnosticCode::Paint,
                object_id,
                "too many mesh gradient cells",
            );
            triangles.truncate(MAX_TRIANGLES);
        }
        let mut depth = 3u8;
        while depth > 0
            && triangles.len().saturating_mul(4usize.pow(u32::from(depth))) > MAX_TRIANGLES
        {
            depth -= 1;
        }
        let mut output = Vec::new();
        for triangle in &triangles {
            subdivide_mesh(triangle.clone(), depth, &mut output);
        }

        let mut fill = Group::new(Matrix::IDENTITY);
        fill.clip = Some(Arc::new(Clip {
            path: Arc::new(path.clone()),
            rule,
        }));
        fill.native_fill = Some(Arc::new(NativeFill::Mesh(ofdbox_folio_ir::MeshFill {
            points: points
                .iter()
                .map(|point| ofdbox_folio_ir::MeshPoint {
                    position: point.position,
                    color: point.color.clone(),
                })
                .collect(),
            triangles: None,
            vertices_per_row,
            back_color: back_color.clone(),
            extend,
            alpha: 1.0,
        })));
        if extend && let Some(back) = back_color.clone() {
            fill.children.push(Element::Path(PathElement {
                path: Arc::new(path.clone()),
                fill: Some(Paint::Color(back)),
                stroke: None,
                rule,
                transform: Matrix::IDENTITY,
            }));
        }
        // Lay down the average color of each original triangle first, so that the antialiasing
        // gaps between subdivided pieces no longer show the background color.
        for triangle in &triangles {
            fill.children.push(Element::Path(PathElement {
                path: Arc::new(triangle_path(triangle)),
                fill: Some(Paint::Color(average_color(triangle))),
                stroke: None,
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
            }));
        }
        for triangle in output {
            fill.children.push(Element::Path(PathElement {
                path: Arc::new(triangle_path(&triangle)),
                fill: Some(Paint::Color(average_color(&triangle))),
                stroke: None,
                rule: FillRule::NonZero,
                transform: Matrix::IDENTITY,
            }));
        }
        Some(Element::Group(fill))
    }

    fn mesh_point(&self, position: Point, color: &Color, alpha: f32) -> Option<MeshPoint> {
        let value = match self.solid_paint(color)? {
            Paint::Color(value) => value,
            _ => return None,
        };
        Some(MeshPoint {
            position,
            color: scale_alpha(value, alpha),
        })
    }

    fn build_text(&mut self, object: &TextObject) -> Vec<Element> {
        let label = id_label(object.id);
        let id = label.as_deref();
        if object.content.font.0 == 0 {
            self.diagnostic(DiagnosticCode::Font, id, "text is missing Font");
            return Vec::new();
        }
        let font_id = object.content.font.to_string();
        let size = object.content.size;
        if size == 0.0 {
            self.diagnostic(DiagnosticCode::Geometry, id, "text is missing a valid Size");
            return Vec::new();
        }
        if size < 0.0 {
            self.diagnostic(DiagnosticCode::Geometry, id, "font size must be positive");
            return Vec::new();
        }
        let mut read_direction = object.content.read_direction;
        if !matches!(read_direction, 0 | 90 | 180 | 270) {
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                id,
                format!("unsupported ReadDirection: {read_direction}"),
            );
            read_direction = 0;
        }
        let mut char_direction = object.content.char_direction;
        if !matches!(char_direction, 0 | 90 | 180 | 270) {
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                id,
                format!("unsupported CharDirection: {char_direction}"),
            );
            char_direction = 0;
        }
        let runs = collect_code_runs(object);
        let all_chars = runs
            .iter()
            .flat_map(|run| run.chars.iter().copied())
            .collect::<Vec<_>>();
        if all_chars.is_empty() {
            return Vec::new();
        }
        let (font, used_fallback, cid_to_gid, glyph_count) = match self.font(&font_id) {
            Some(resolved) => (
                resolved.asset,
                resolved.fallback,
                resolved.cid_to_gid,
                resolved.glyph_count,
            ),
            None => {
                self.diagnostic(
                    DiagnosticCode::Font,
                    id,
                    "font resource is missing; the text layer uses an estimated layout",
                );
                let asset = match self.resources.fonts.get(&font_id) {
                    Some(resource) => font_asset(Arc::from(&b""[..]), resource),
                    None => FontAsset::new(Arc::from(&b""[..]), 0),
                };
                let asset_id = self.store.add_font_asset(asset);
                match self.store.font(asset_id).cloned() {
                    Some(font) => (font, true, HashMap::new(), 0),
                    None => return Vec::new(),
                }
            }
        };
        let face = ttf_parser::Face::parse(font.data(), font.face_index()).ok();
        let has_face = face.is_some();
        let h_scale = object.content.h_scale;
        let weight = if (100..=900).contains(&object.content.weight) {
            object.content.weight
        } else {
            400
        };
        let italic = object.content.italic;
        let fill = object.content.fill;
        let stroke = object.content.stroke;
        let fill_paint = if fill {
            self.fill_color(&object.content.graphic, object.content.fill_color.as_ref())
                .map(|color| self.paint(&color, id))
                .unwrap_or(Some(Paint::Color(Rgba::BLACK)))
        } else {
            None
        };
        let stroke_paint = if stroke {
            self.stroke_color(
                &object.content.graphic,
                object.content.stroke_color.as_ref(),
            )
            .and_then(|color| self.paint(&color, id))
            .map(|paint| StrokePaint {
                paint,
                style: self.stroke_style(&object.content.graphic),
            })
        } else {
            None
        };
        // When Weight >= 600 and there is no explicit stroke, simulate bold with a thin stroke.
        let synthetic_bold = if weight >= 600 && stroke_paint.is_none() {
            fill_paint.as_ref().map(|paint| {
                let style = StrokeStyle {
                    width: (size * 0.03).max(0.01),
                    cap: LineCap::Round,
                    join: LineJoin::Round,
                    ..StrokeStyle::default()
                };
                StrokePaint {
                    paint: paint.clone(),
                    style,
                }
            })
        } else {
            None
        };

        let mut slots = glyph_slots(object, all_chars.len());
        // Provider fonts do not carry a known glyph count; fall back to the parsed face so glyph
        // indices from CGTransform can still be validated.
        let glyph_count = if glyph_count > 0 {
            glyph_count
        } else {
            face.as_ref()
                .map(ttf_parser::Face::number_of_glyphs)
                .unwrap_or(0)
        };
        let highest_glyph = slots.iter().flatten().flatten().copied().max().unwrap_or(0);
        let cid_mode = !cid_to_gid.is_empty() && highest_glyph >= u32::from(glyph_count.max(1));
        for glyphs in slots.iter_mut().flatten() {
            for glyph in glyphs.iter_mut() {
                *glyph = map_cg_glyph(*glyph, &cid_to_gid, glyph_count, cid_mode);
            }
        }
        if used_fallback {
            // The fallback font cannot reuse the glyph indices of the original font, so look glyphs up again by Unicode.
            slots.fill(None);
        }

        let mut elements = Vec::new();
        let mut offset = 0usize;
        let rotate_glyphs = char_direction != 0;
        let scale_glyphs = (h_scale - 1.0).abs() > f64::EPSILON;
        let transform_glyphs = rotate_glyphs || scale_glyphs || italic;
        let shear = if italic {
            Matrix::new(1.0, 0.0, -0.21, 1.0, 0.0, 0.0)
        } else {
            Matrix::IDENTITY
        };
        for run in runs {
            let mut x = run.x;
            let mut y = run.y;
            let mut glyphs = Vec::with_capacity(run.chars.len());
            let mut clusters = Vec::with_capacity(run.chars.len());
            // After CGTransform, DeltaX/DeltaY give the offset per "glyph" rather than per character;
            // a many-to-one/one-to-many/many-to-many cluster consumes only one offset.
            let mut delta_index = 0usize;
            for (index, character) in run.chars.iter().enumerate() {
                let slot = offset + index;
                let slot_glyphs = match slots.get(slot) {
                    Some(Some(glyphs)) => glyphs.clone(),
                    Some(None) | None => face
                        .as_ref()
                        .and_then(|face| glyph_for(face, *character))
                        .map(|id| vec![u32::from(id.0)])
                        .unwrap_or_else(|| vec![0]),
                };
                let cluster_glyph_start = glyphs.len() as u32;
                // DeltaX is the actual advance supplied by the typesetter and must be preserved into
                // the IR; otherwise recomputing it from font metrics on write-out accumulates drift
                // and the end of the line gets clipped.
                let delta_x = run.delta_x.get(delta_index).copied();
                let delta_y = run.delta_y.get(delta_index).copied();
                for glyph_id in slot_glyphs.iter().copied() {
                    let advance = if has_face {
                        glyph_advance(face.as_ref(), glyph_id, size)
                    } else {
                        estimate_advance(*character, size)
                    };
                    let effective_advance = delta_x.unwrap_or(advance * h_scale.max(0.0));
                    if transform_glyphs {
                        let transform = Matrix::scale(h_scale.max(0.0), 1.0)
                            .then(shear)
                            .then(Matrix::rotate(f64::from(char_direction).to_radians()))
                            .then(Matrix::translate(x, y));
                        elements.push(Element::Text(TextElement {
                            font: Arc::clone(&font),
                            font_size: size,
                            transform,
                            run: Arc::new(GlyphRun::new(
                                character.to_string(),
                                vec![Glyph {
                                    id: glyph_id,
                                    x: 0.0,
                                    y: 0.0,
                                    advance,
                                }],
                                vec![Cluster {
                                    text_start: 0,
                                    text_end: 1,
                                    glyph_start: 0,
                                    glyph_end: 1,
                                }],
                            )),
                            fill: fill_paint.clone(),
                            stroke: stroke_paint.clone().or_else(|| synthetic_bold.clone()),
                        }));
                    } else {
                        glyphs.push(Glyph {
                            id: glyph_id,
                            x,
                            y,
                            advance: effective_advance,
                        });
                    }
                    if let Some(delta) = delta_x {
                        x += delta;
                    } else {
                        match read_direction {
                            180 => x -= advance * h_scale.max(0.0),
                            90 | 270 => {}
                            _ => x += advance * h_scale.max(0.0),
                        }
                    }
                    if let Some(delta) = delta_y {
                        y += delta;
                    } else {
                        match read_direction {
                            90 => y += advance,
                            270 => y -= advance,
                            _ => {}
                        }
                    }
                    delta_index += 1;
                }
                clusters.push(Cluster {
                    text_start: index as u32,
                    text_end: index as u32 + 1,
                    glyph_start: cluster_glyph_start,
                    glyph_end: glyphs.len() as u32,
                });
            }
            offset += run.chars.len();
            if !glyphs.is_empty() {
                elements.push(Element::Text(TextElement {
                    font: Arc::clone(&font),
                    font_size: size,
                    transform: Matrix::IDENTITY,
                    run: Arc::new(GlyphRun::new(
                        run.chars.iter().collect::<String>(),
                        glyphs,
                        clusters,
                    )),
                    fill: fill_paint.clone(),
                    stroke: stroke_paint.clone().or_else(|| synthetic_bold.clone()),
                }));
            }
        }
        elements
    }

    fn build_image(&mut self, object: &ImageObject) -> Option<Element> {
        let label = id_label(object.id);
        let id = label.as_deref();
        if object.content.resource_id.0 == 0 {
            return None;
        }
        let resource_id = object.content.resource_id.to_string();
        let mut candidates = Vec::new();
        if let Some(substitution) = object
            .content
            .substitution
            .and_then(|id| self.resources.images.get(&id.to_string()).cloned())
        {
            candidates.push(substitution);
        }
        if let Some(primary) = self.resources.images.get(&resource_id).cloned() {
            candidates.push(primary);
        }
        if candidates.is_empty() {
            return None;
        }
        let mask = object
            .content
            .image_mask
            .and_then(|id| self.resources.images.get(&id.to_string()).cloned())
            .and_then(|mask| {
                let bytes = mask
                    .res
                    .context()
                    .read_res_file(&mask.res, &mask.file)
                    .ok()?;
                let format = detect_image_format(&bytes).unwrap_or(mask.format);
                Some((format, Arc::<[u8]>::from(bytes)))
            });

        let mut loaded = None;
        let mut last_error = None;
        for media in candidates {
            let bytes = match media.res.context().read_res_file(&media.res, &media.file) {
                Ok(bytes) => Arc::<[u8]>::from(bytes),
                Err(error) => {
                    last_error = Some(format!("failed to read image: {error}"));
                    continue;
                }
            };
            let format = detect_image_format(&bytes).unwrap_or(media.format);
            let Some((width, height)) = image_dimensions(&bytes) else {
                last_error = Some("could not determine image dimensions".to_owned());
                continue;
            };
            let mut asset = ImageAsset::new(format, bytes, width, height);
            if let Some((mask_format, mask_bytes)) = &mask {
                let mask_id = self.store.add_image(ImageAsset::new(
                    *mask_format,
                    Arc::clone(mask_bytes),
                    0,
                    0,
                ));
                if let Some(mask) = self.store.image(mask_id).cloned() {
                    asset = asset.with_mask(mask);
                }
            }
            let id = self.store.add_image(asset);
            if let Some(image) = self.store.image(id).cloned() {
                loaded = Some((image, width, height));
                break;
            }
        }
        let Some((image, width, height)) = loaded else {
            self.diagnostic(
                DiagnosticCode::Image,
                id,
                last_error.unwrap_or_else(|| "image resource is missing".to_owned()),
            );
            return None;
        };
        let scale_x = 1.0 / f64::from(width.max(1));
        let scale_y = 1.0 / f64::from(height.max(1));
        let alpha = (object.content.graphic.alpha.clamp(0, 255) as f32) / 255.0;
        Some(Element::Image(ImageElement {
            image,
            rect: Rect::default(),
            transform: Matrix::scale(scale_x, scale_y),
            alpha,
        }))
    }

    fn build_composite(&mut self, object: &CompositeObject, boundary: &Rect) -> Vec<Element> {
        let label = id_label(object.id);
        let id = label.as_deref();
        if object.content.resource_id.0 == 0 {
            self.diagnostic(
                DiagnosticCode::Geometry,
                id,
                "composite object is missing ResourceID",
            );
            return Vec::new();
        }
        let resource_id = object.content.resource_id.to_string();
        let Some(unit) = self.resources.composites.get(&resource_id).cloned() else {
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                id,
                "composite object resource is missing",
            );
            return Vec::new();
        };
        if !self.composites.insert(resource_id.clone()) {
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                id,
                "composite object has a cyclic reference",
            );
            return Vec::new();
        }
        let unit_width = unit.width;
        let unit_height = unit.height;
        let mut elements = Vec::new();
        if unit_width > 0.0 && unit_height > 0.0 {
            let mut nested = Vec::new();
            self.depth += 1;
            for child in &unit.content.objects {
                self.render_object(child, &mut nested);
            }
            self.depth -= 1;
            let mut group = Group::new(Matrix::scale(
                boundary.width / unit_width,
                boundary.height / unit_height,
            ));
            group.children = nested;
            elements.push(Element::Group(group));
        }
        self.composites.remove(&resource_id);
        elements
    }

    fn render_annotations(&mut self, output: &mut Vec<Element>) {
        let Some(loc) = self.document.data.annotations.as_ref() else {
            return;
        };
        let Ok(index) = self.document.context().load_annotations(loc) else {
            let page_id = self.page_id.clone();
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                page_id.as_deref(),
                "failed to read the annotation index".to_owned(),
            );
            return;
        };
        for entry in &index.data.pages {
            let matches_id = self.page_id.as_deref() == Some(entry.page_id.as_str());
            let matches_path = crate::annotations::path_page_number(entry.file_loc.as_str())
                == Some(self.page_index);
            if !matches_id && !matches_path {
                continue;
            }
            let Ok(page_annot) = index.context().load_page_annot(&entry.file_loc) else {
                continue;
            };
            let page_indices = self
                .document
                .data
                .pages
                .pages
                .iter()
                .enumerate()
                .map(|(index, page)| (page.id.as_str(), index))
                .collect::<HashMap<_, _>>();
            for annot in &page_annot.annots {
                let mut info = crate::annotations::annotation_info(self.page_index, annot);
                info.actions = crate::annotations::annotation_actions(annot, |id| {
                    page_indices.get(id).copied()
                });
                let mut children = Vec::new();
                for object in &annot.appearance.page_block.objects {
                    self.render_object(object, &mut children);
                }
                let mut appearance = Group {
                    children,
                    ..Group::default()
                };
                // OFD normally places appearance objects in annotation-local coordinates and
                // positions them with `Appearance/@Boundary`. Some writers omit the boundary
                // and leave the objects in page coordinates; normalize those to the same local
                // model so renderers can use the annotation rectangle uniformly.
                if annot.appearance.boundary.is_none() {
                    appearance.transform = Matrix::translate(-info.rect.x, -info.rect.y);
                }
                let parameters = info.parameters.clone();
                output.push(Element::Annotation(AnnotationElement {
                    info,
                    appearance,
                    parameters,
                }));
            }
        }
    }

    fn render_templates(
        &mut self,
        references: &[Template],
        order: TemplateOrder,
        output: &mut Vec<Element>,
        visited: &mut HashSet<String>,
    ) {
        for reference in references {
            if reference.template_id.0 == 0 {
                continue;
            }
            let id = reference.template_id.to_string();
            let Some(template) = self.templates.get(&id).cloned() else {
                self.diagnostic(
                    DiagnosticCode::UnsupportedObject,
                    Some(&id),
                    format!("template page is missing: {id}"),
                );
                continue;
            };
            // When the in-page `Template` has its default ZOrder (Background), the template page's declaration is used.
            let reference_order = match &reference.z_order {
                TemplateZOrder::Background => template_page_order(&template.z_order),
                other => template_ref_order(other),
            };
            if reference_order == order {
                self.render_template(&template, output, visited);
            }
        }
    }

    fn render_template(
        &mut self,
        template: &TemplateEntry,
        output: &mut Vec<Element>,
        visited: &mut HashSet<String>,
    ) {
        if !visited.insert(template.id.clone()) {
            self.diagnostic(
                DiagnosticCode::UnsupportedObject,
                Some(&template.id),
                "template page has a cyclic reference",
            );
            return;
        }
        let content = &template.content;
        let references = content.data.templates.as_slice();
        self.render_templates(references, TemplateOrder::Background, output, visited);
        self.render_templates(references, TemplateOrder::Body, output, visited);
        if let Some(page_content) = &content.data.content {
            self.render_layers(page_content, output);
        }
        self.render_templates(references, TemplateOrder::Foreground, output, visited);
        visited.remove(&template.id);
    }

    fn font(&mut self, id: &str) -> Option<ResolvedFont> {
        let resource = self.resources.fonts.get(id).cloned()?;
        let key = format!("{}/{id}", resource.res.location().as_str());
        if let Some(Some(cached)) = self.font_cache.get(&key) {
            return Some(cached.clone());
        }
        let embedded = resource.file.as_ref().and_then(|file| {
            resource
                .res
                .context()
                .read_res_file(&resource.res, file)
                .ok()
        });
        let (data, fallback, cid_to_gid, glyph_count) =
            if let Some(bytes) = embedded.filter(|bytes| !bytes.is_empty()) {
                match wrap_bare_cff_font(&bytes) {
                    Some((wrapped, mapping, glyphs)) => {
                        (Arc::<[u8]>::from(wrapped), false, mapping, glyphs)
                    }
                    None => {
                        let glyphs = ttf_parser::Face::parse(&bytes, 0)
                            .map(|face| face.number_of_glyphs())
                            .unwrap_or(0);
                        (Arc::<[u8]>::from(bytes), false, HashMap::new(), glyphs)
                    }
                }
            } else {
                let provider = self.font_provider.as_mut()?;
                let request = FontRequest {
                    font_id: Some(resource.id.as_str()),
                    font_name: resource.name.as_deref(),
                    family_name: resource.family.as_deref(),
                    charset: resource.charset.as_deref(),
                    bold: resource.bold,
                    italic: resource.italic,
                    serif: resource.serif,
                    fixed_width: resource.fixed_width,
                    font_file: resource.file.as_ref().map(|file| file.as_str()),
                };
                (provider.load(&request).ok()??, true, HashMap::new(), 0)
            };
        let asset_id = self.store.add_font_asset(font_asset(data, &resource));
        let asset = self
            .store
            .font(asset_id)
            .cloned()
            .map(|asset| ResolvedFont {
                asset,
                fallback,
                cid_to_gid,
                glyph_count,
            });
        self.font_cache.insert(key, asset.clone());
        asset
    }

    fn resolved_draw_param(&self, id: &str) -> Option<DrawParamResource> {
        let mut chain = Vec::new();
        let mut current = Some(id.to_owned());
        let mut seen = HashSet::new();
        while let Some(id) = current {
            if !seen.insert(id.clone()) {
                break;
            }
            let Some(resource) = self.resources.draw_params.get(&id) else {
                break;
            };
            current = resource.relative.map(|relative| relative.to_string());
            chain.push(resource.clone());
        }
        if chain.is_empty() {
            return None;
        }
        let mut merged = DrawParamResource::default();
        for resource in chain.iter().rev() {
            if resource.line_width.is_some() {
                merged.line_width = resource.line_width;
            }
            if resource.join.is_some() {
                merged.join = resource.join;
            }
            if resource.cap.is_some() {
                merged.cap = resource.cap;
            }
            if resource.dash_offset.is_some() {
                merged.dash_offset = resource.dash_offset;
            }
            if resource.dash.is_some() {
                merged.dash = resource.dash.clone();
            }
            if resource.miter_limit.is_some() {
                merged.miter_limit = resource.miter_limit;
            }
            if resource.fill_color.is_some() {
                merged.fill_color = resource.fill_color.clone();
            }
            if resource.stroke_color.is_some() {
                merged.stroke_color = resource.stroke_color.clone();
            }
        }
        Some(merged)
    }

    fn object_draw_param(&self, common: &GraphicUnit) -> Option<DrawParamResource> {
        common
            .draw_param
            .and_then(|id| self.resolved_draw_param(&id.to_string()))
    }

    fn layer_draw_param_resource(&self) -> Option<DrawParamResource> {
        self.layer_draw_param
            .as_deref()
            .and_then(|id| self.resolved_draw_param(id))
    }

    fn fill_color(&self, common: &GraphicUnit, color: Option<&Color>) -> Option<Color> {
        color
            .cloned()
            .or_else(|| {
                self.object_draw_param(common)
                    .and_then(|param| param.fill_color)
            })
            .or_else(|| {
                self.layer_draw_param_resource()
                    .and_then(|param| param.fill_color)
            })
    }

    fn stroke_color(&self, common: &GraphicUnit, color: Option<&Color>) -> Option<Color> {
        color
            .cloned()
            .or_else(|| {
                self.object_draw_param(common)
                    .and_then(|param| param.stroke_color)
            })
            .or_else(|| {
                self.layer_draw_param_resource()
                    .and_then(|param| param.stroke_color)
            })
    }

    fn stroke_style(&mut self, common: &GraphicUnit) -> StrokeStyle {
        let mut style = StrokeStyle::default();
        if let Some(param) = self.layer_draw_param_resource() {
            apply_draw_param(&mut style, &param);
        }
        if let Some(param) = self.object_draw_param(common) {
            apply_draw_param(&mut style, &param);
        }
        // A value equal to the XSD default is treated as "not declared", preserving the old behavior (default width 1.0).
        if common.line_width != DEFAULT_LINE_WIDTH {
            style.width = common.line_width;
        }
        if common.miter_limit != DEFAULT_MITER_LIMIT {
            style.miter_limit = common.miter_limit;
        }
        if common.dash_offset != 0.0 {
            style.dash_offset = common.dash_offset;
        }
        if let Some(pattern) = &common.dash_pattern {
            style.dash = pattern.0.clone();
        }
        if let Some(cap) = cap_from(&common.cap) {
            style.cap = cap;
        }
        if let Some(join) = join_from(&common.join) {
            style.join = join;
        }
        style.width = style.width.max(0.0);
        style
    }

    fn paint(&mut self, color: &Color, object_id: Option<&str>) -> Option<Paint> {
        match &color.kind {
            ColorKind::None => self.solid_paint(color),
            ColorKind::AxialShd(shd) => {
                let start = point_from_pos(shd.start_point);
                let end = point_from_pos(shd.end_point);
                let (start, end) = gradient_axis(start, end, &shd.map_type, shd.map_unit);
                Some(Paint::LinearGradient(LinearGradient {
                    start,
                    end,
                    stops: self.gradient_stops(&shd.segments, color.alpha),
                    extend: gradient_extend(&shd.map_type),
                    extend_start: shd.extend & 1 != 0,
                    extend_end: shd.extend & 2 != 0,
                }))
            }
            ColorKind::RadialShd(shd) => {
                if !radial_eccentricity_is_drawable(shd.eccentricity) {
                    self.diagnostic(
                        DiagnosticCode::Paint,
                        object_id,
                        "radial gradient eccentricity must be less than 1.0",
                    );
                    return None;
                }
                let start_center = point_from_pos(shd.start_point);
                let end_center = point_from_pos(shd.end_point);
                let (parameter_start, parameter_end) = radial_parameter_range(shd);
                let color_frequency =
                    radial_color_frequency(&shd.map_type, shd.map_unit, start_center, end_center);
                Some(Paint::RadialGradient(RadialGradient {
                    start_center,
                    start_radius: shd.start_radius,
                    end_center,
                    end_radius: shd.end_radius,
                    stops: self.gradient_stops(&shd.segments, color.alpha),
                    extend: gradient_extend(&shd.map_type),
                    extend_start: shd.extend & 1 != 0,
                    extend_end: shd.extend & 2 != 0,
                    eccentricity: shd.eccentricity,
                    angle: shd.angle,
                    shading: Some(RadialShading {
                        parameter_start,
                        parameter_end,
                        color_frequency,
                    }),
                }))
            }
            other => {
                self.diagnostic(
                    DiagnosticCode::Paint,
                    object_id,
                    format!("color kind not supported yet: {}", color_kind_name(other)),
                );
                None
            }
        }
    }

    fn solid_paint(&self, color: &Color) -> Option<Paint> {
        let space = color
            .color_space
            .and_then(|id| self.resources.colors.get(&id.to_string()))
            .or_else(|| {
                self.default_color_space
                    .as_deref()
                    .and_then(|id| self.resources.colors.get(id))
            });
        let bits = space.map_or(8, |space| space.bits);
        let default_value = match space
            .map(|space| space.kind.to_ascii_uppercase())
            .as_deref()
        {
            Some("GRAY") => "0",
            Some("CMYK") => "0 0 0 0",
            _ => "0 0 0",
        };
        let value = if let Some(index) = color.index {
            if index < 0 {
                return None;
            }
            space?.palette.get(index as usize)?.to_string()
        } else {
            color
                .value
                .as_ref()
                .map(ToString::to_string)
                .unwrap_or_else(|| default_value.to_owned())
        };
        let components = parse_color_components(&value, bits);
        let kind = space.map_or("", |space| space.kind.as_str());
        let alpha = (color.alpha.clamp(0, 255) as f32) / 255.0;
        Some(Paint::Color(components_to_rgba(&components, kind, alpha)?))
    }

    fn gradient_stops(&mut self, segments: &[ShdSegment], alpha: i32) -> Vec<GradientStop> {
        let alpha = (alpha.clamp(0, 255) as f32) / 255.0;
        let collected = segments
            .iter()
            .filter_map(|segment| {
                let mut stop = match self.solid_paint(&segment.color)? {
                    Paint::Color(color) => GradientStop {
                        offset: segment.position.unwrap_or(f64::NAN),
                        color,
                    },
                    _ => return None,
                };
                stop.color = scale_alpha(stop.color, alpha);
                Some(stop)
            })
            .collect::<Vec<_>>();
        distribute_stops(collected)
    }

    fn diagnostic(&mut self, code: DiagnosticCode, id: Option<&str>, message: impl Into<String>) {
        let mut diagnostic = Diagnostic::warning(code, message);
        if let Some(id) = id {
            diagnostic.location = Some(ofdbox_folio_ir::Location {
                page: None,
                block: None,
                item: None,
                object: Some(id.to_owned()),
            });
        }
        self.diagnostics.push(diagnostic);
    }
}

fn clip_group(path: Arc<Path>, transform: Matrix, children: Vec<Element>) -> Group {
    let mut group = Group::new(transform);
    group.clip = Some(Arc::new(Clip {
        path,
        rule: FillRule::NonZero,
    }));
    group.children = children;
    group
}

/// Short name of a color kind, used in diagnostic text.
fn color_kind_name(kind: &ColorKind) -> &'static str {
    match kind {
        ColorKind::Pattern(_) => "Pattern",
        ColorKind::AxialShd(_) => "AxialShd",
        ColorKind::RadialShd(_) => "RadialShd",
        ColorKind::GouraudShd(_) => "GouraudShd",
        ColorKind::LaGouraudShd(_) => "LaGouraudShd",
        ColorKind::None => "None",
    }
}

struct CodeRun {
    chars: Vec<char>,
    x: f64,
    y: f64,
    delta_x: Vec<f64>,
    delta_y: Vec<f64>,
}

fn collect_code_runs(object: &TextObject) -> Vec<CodeRun> {
    let mut runs = Vec::new();
    let mut last_x = 0.0;
    let mut last_y = 0.0;
    for code in &object.content.text_codes {
        let x = code.x.unwrap_or(last_x);
        let y = code.y.unwrap_or(last_y);
        last_x = x;
        last_y = y;
        runs.push(CodeRun {
            chars: decode_text(&code.text),
            x,
            y,
            delta_x: code
                .delta_x
                .as_ref()
                .map(|values| values.0.clone())
                .unwrap_or_default(),
            delta_y: code
                .delta_y
                .as_ref()
                .map(|values| values.0.clone())
                .unwrap_or_default(),
        });
    }
    runs
}

/// Explicit glyphs for each character position.
///
/// - `None`: no CGTransform, take the glyph via the character CMAP;
/// - `Some(vec![])`: covered by a cluster but produces no glyph (the trailing characters of a many-to-one mapping);
/// - `Some(glyphs)`: one or more glyphs, with the whole cluster anchored at this code position.
fn glyph_slots(object: &TextObject, count: usize) -> Vec<Option<Vec<u32>>> {
    let mut slots = vec![None; count];
    // Most producers emit one CGTransform immediately before each TextCode and
    // reuse CodePosition=0 for every pair. In that layout CodePosition is
    // relative to the following TextCode, not to the whole object.
    let paired = !object.content.cg_transforms.is_empty()
        && object.content.cg_transforms.len() == object.content.text_codes.len();
    let mut paired_start = 0usize;
    for (index, transform) in object.content.cg_transforms.iter().enumerate() {
        let glyphs = transform
            .glyphs
            .as_deref()
            .map(parse_u32s)
            .unwrap_or_default();
        if glyphs.is_empty() {
            continue;
        }
        let position = if paired {
            let position = paired_start + transform.code_position.max(0) as usize;
            paired_start += object
                .content
                .text_codes
                .get(index)
                .map(|code| decode_text(&code.text).len())
                .unwrap_or(0);
            position
        } else {
            transform.code_position.max(0) as usize
        };
        if position >= count {
            continue;
        }
        let code_count = transform.code_count.max(1) as usize;
        let glyph_count = transform.glyph_count.max(1) as usize;
        if code_count == glyph_count && glyphs.len() == code_count {
            for (index, glyph) in glyphs.into_iter().enumerate() {
                if let Some(slot) = slots.get_mut(position + index) {
                    *slot = Some(vec![glyph]);
                }
            }
        } else {
            if let Some(slot) = slots.get_mut(position) {
                *slot = Some(glyphs);
            }
            for index in 1..code_count {
                if let Some(slot) = slots.get_mut(position + index) {
                    *slot = Some(Vec::new());
                }
            }
        }
    }
    slots
}

fn glyph_advance(face: Option<&ttf_parser::Face<'_>>, glyph: u32, size: f64) -> f64 {
    let Some(face) = face else {
        return size;
    };
    let units = face.units_per_em();
    if units == 0 {
        return size;
    }
    let advance = glyph
        .try_into()
        .ok()
        .and_then(|id| face.glyph_hor_advance(ttf_parser::GlyphId(id)))
        .map(f64::from)
        .unwrap_or(f64::from(units));
    advance / f64::from(units) * size
}

fn estimate_advance(character: char, size: f64) -> f64 {
    if character.is_whitespace() {
        size * 0.25
    } else if is_cjk(character) {
        size
    } else {
        size * 0.5
    }
}

fn is_cjk(character: char) -> bool {
    matches!(
        u32::from(character),
        0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF
    )
}

fn decode_text(text: &str) -> Vec<char> {
    let mut output = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '\u{E000}' {
            output.push(' ');
            continue;
        }
        if character != '\\' {
            output.push(character);
            continue;
        }
        // Only a complete `\XXXX` consumes the following characters; otherwise the backslash itself is kept.
        let mut lookahead = chars.clone();
        let mut hex = String::with_capacity(4);
        for _ in 0..4 {
            match lookahead.next() {
                Some(next) if next.is_ascii_hexdigit() => hex.push(next),
                _ => {
                    hex.clear();
                    break;
                }
            }
        }
        if hex.len() == 4
            && let Ok(value) = u32::from_str_radix(&hex, 16)
            && let Some(decoded) = char::from_u32(value)
        {
            for _ in 0..4 {
                chars.next();
            }
            output.push(decoded);
        } else {
            output.push('\\');
        }
    }
    output
}

fn rounded_rect_path(rect: Rect, horizontal: f64, vertical: f64) -> Path {
    let rx = horizontal.max(0.0).min(rect.width / 2.0);
    let ry = vertical.max(0.0).min(rect.height / 2.0);
    if rx <= 0.0 || ry <= 0.0 {
        return rect.to_path();
    }
    let mut path = Path::new();
    path.move_to(Point::new(rect.x + rx, rect.y));
    path.line_to(Point::new(rect.x + rect.width - rx, rect.y));
    path.arc_to(
        rx,
        ry,
        0.0,
        false,
        true,
        Point::new(rect.x + rect.width, rect.y + ry),
    );
    path.line_to(Point::new(rect.x + rect.width, rect.y + rect.height - ry));
    path.arc_to(
        rx,
        ry,
        0.0,
        false,
        true,
        Point::new(rect.x + rect.width - rx, rect.y + rect.height),
    );
    path.line_to(Point::new(rect.x + rx, rect.y + rect.height));
    path.arc_to(
        rx,
        ry,
        0.0,
        false,
        true,
        Point::new(rect.x, rect.y + rect.height - ry),
    );
    path.line_to(Point::new(rect.x, rect.y + ry));
    path.arc_to(rx, ry, 0.0, false, true, Point::new(rect.x + rx, rect.y));
    path.close();
    path
}

fn append_transformed_path(target: &mut Path, source: &Path, matrix: Matrix) {
    let scale = ((matrix.a * matrix.a + matrix.b * matrix.b).sqrt()
        + (matrix.c * matrix.c + matrix.d * matrix.d).sqrt())
        / 2.0;
    let extra_rotation = matrix.b.atan2(matrix.a);
    for segment in source.segments() {
        match *segment {
            PathSegment::MoveTo(point) => target.move_to(matrix.apply(point)),
            PathSegment::LineTo(point) => target.line_to(matrix.apply(point)),
            PathSegment::QuadTo(control, to) => {
                target.quadratic_to(matrix.apply(control), matrix.apply(to));
            }
            PathSegment::CubicTo(control1, control2, to) => {
                target.cubic_to(
                    matrix.apply(control1),
                    matrix.apply(control2),
                    matrix.apply(to),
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
                target.arc_to(
                    rx * scale,
                    ry * scale,
                    rotation + extra_rotation,
                    large_arc,
                    sweep,
                    matrix.apply(to),
                );
            }
            PathSegment::Close => target.close(),
            _ => {}
        }
    }
}

fn parse_path_data(data: &str) -> Option<Path> {
    let tokens = tokenize_path(data)?;
    let mut path = Path::new();
    let mut index = 0usize;
    let mut command = None;
    while index < tokens.len() {
        if let PathToken::Command(value) = tokens[index] {
            command = Some(value);
            index += 1;
            if command == Some('C') {
                path.close();
                continue;
            }
        }
        let command = command?;
        match command {
            // S defines the start of a subpath and M moves the current point: both begin a new subpath.
            'S' | 'M' => {
                let x = number(tokens.get(index)?)?;
                let y = number(tokens.get(index + 1)?)?;
                index += 2;
                path.move_to(Point::new(x, y));
            }
            'L' => {
                let x = number(tokens.get(index)?)?;
                let y = number(tokens.get(index + 1)?)?;
                index += 2;
                path.line_to(Point::new(x, y));
            }
            'Q' => {
                let x1 = number(tokens.get(index)?)?;
                let y1 = number(tokens.get(index + 1)?)?;
                let x = number(tokens.get(index + 2)?)?;
                let y = number(tokens.get(index + 3)?)?;
                index += 4;
                path.quadratic_to(Point::new(x1, y1), Point::new(x, y));
            }
            'B' => {
                let x1 = number(tokens.get(index)?)?;
                let y1 = number(tokens.get(index + 1)?)?;
                let x2 = number(tokens.get(index + 2)?)?;
                let y2 = number(tokens.get(index + 3)?)?;
                let x = number(tokens.get(index + 4)?)?;
                let y = number(tokens.get(index + 5)?)?;
                index += 6;
                path.cubic_to(Point::new(x1, y1), Point::new(x2, y2), Point::new(x, y));
            }
            'A' => {
                let rx = number(tokens.get(index)?)?;
                let ry = number(tokens.get(index + 1)?)?;
                let angle = number(tokens.get(index + 2)?)?;
                let large = number(tokens.get(index + 3)?)? != 0.0;
                let sweep = number(tokens.get(index + 4)?)? != 0.0;
                let x = number(tokens.get(index + 5)?)?;
                let y = number(tokens.get(index + 6)?)?;
                index += 7;
                let to = Point::new(x, y);
                path.arc_to(rx.abs(), ry.abs(), angle.to_radians(), large, sweep, to);
            }
            _ => return None,
        }
    }
    Some(path)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum PathToken {
    Command(char),
    Number(f64),
}

/// Lexical tokenization of abbreviated path data.
///
/// The standard only says that `AbbreviatedData` is "abbreviated operators and operands" and does
/// not prescribe separators; real files contain both `M 0 0 L 1 0` and `M 0 0L 1 0`. Here we scan
/// along letter/digit boundaries and also accept spaces, commas, signs and decimal points as
/// implicit separators.
fn tokenize_path(data: &str) -> Option<Vec<PathToken>> {
    let bytes = data.as_bytes();
    let mut tokens = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte.is_ascii_whitespace() || byte == b',' {
            index += 1;
            continue;
        }
        if byte.is_ascii_alphabetic() {
            tokens.push(PathToken::Command((byte as char).to_ascii_uppercase()));
            index += 1;
            continue;
        }
        let start = index;
        if byte == b'+' || byte == b'-' {
            index += 1;
        }
        let mut digits = false;
        while index < bytes.len() && bytes[index].is_ascii_digit() {
            index += 1;
            digits = true;
        }
        if index < bytes.len() && bytes[index] == b'.' {
            index += 1;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
                digits = true;
            }
        }
        if !digits {
            return None;
        }
        if index < bytes.len() && (bytes[index] == b'e' || bytes[index] == b'E') {
            let exponent = index;
            index += 1;
            if index < bytes.len() && (bytes[index] == b'+' || bytes[index] == b'-') {
                index += 1;
            }
            let mut exponent_digits = false;
            while index < bytes.len() && bytes[index].is_ascii_digit() {
                index += 1;
                exponent_digits = true;
            }
            if !exponent_digits {
                index = exponent;
            }
        }
        tokens.push(PathToken::Number(data[start..index].parse::<f64>().ok()?));
    }
    Some(tokens)
}

fn number(token: &PathToken) -> Option<f64> {
    match token {
        PathToken::Number(value) => Some(*value),
        PathToken::Command(_) => None,
    }
}

fn parse_u32s(text: &str) -> Vec<u32> {
    text.split_whitespace()
        .filter_map(|value| value.parse().ok())
        .collect()
}

fn path_rule(rule: &PathRule) -> FillRule {
    match rule {
        PathRule::EvenOdd => FillRule::EvenOdd,
        PathRule::NonZero => FillRule::NonZero,
        PathRule::Other(value)
            if value.eq_ignore_ascii_case("Even-Odd") || value.eq_ignore_ascii_case("EvenOdd") =>
        {
            FillRule::EvenOdd
        }
        PathRule::Other(_) => FillRule::NonZero,
    }
}

fn parse_cap(text: &str) -> Option<LineCap> {
    match text {
        "Butt" | "butt" => Some(LineCap::Butt),
        "Round" | "round" => Some(LineCap::Round),
        "Square" | "square" => Some(LineCap::Square),
        _ => None,
    }
}

fn parse_join(text: &str) -> Option<LineJoin> {
    match text {
        "Miter" | "miter" => Some(LineJoin::Miter),
        "Round" | "round" => Some(LineJoin::Round),
        "Bevel" | "bevel" => Some(LineJoin::Bevel),
        _ => None,
    }
}

fn cap_from(cap: &Cap) -> Option<LineCap> {
    match cap {
        Cap::Butt => None,
        Cap::Round => Some(LineCap::Round),
        Cap::Square => Some(LineCap::Square),
        Cap::Other(value) => parse_cap(value),
    }
}

fn join_from(join: &Join) -> Option<LineJoin> {
    match join {
        Join::Miter => None,
        Join::Round => Some(LineJoin::Round),
        Join::Bevel => Some(LineJoin::Bevel),
        Join::Other(value) => parse_join(value),
    }
}

/// Parses the per-channel color values and normalizes them to `[0, 1]`.
///
/// The standard allows decimal values or `#`-prefixed hexadecimal values in the range
/// `[0, 2^BitsPerComponent - 1]`; real files also contain already-normalized forms such as
/// `0.0 0.0 0.0`, which are treated as decimals.
fn parse_color_components(value: &str, bits: u32) -> Vec<f64> {
    let bits = bits.clamp(1, 16);
    let max = f64::from((1u32 << bits) - 1);
    value
        .split(|character: char| character.is_whitespace() || character == ',')
        .filter(|token| !token.is_empty())
        .filter_map(|token| parse_color_component(token, max))
        .collect()
}

fn parse_color_component(token: &str, max: f64) -> Option<f64> {
    let token = token.trim();
    if let Some(hex) = token.strip_prefix('#') {
        let value = i64::from_str_radix(hex, 16).ok()?;
        return Some((value as f64 / max).clamp(0.0, 1.0));
    }
    let value = token.parse::<f64>().ok()?;
    if token.contains('.') || token.contains('e') || token.contains('E') {
        Some(value.clamp(0.0, 1.0))
    } else {
        Some((value / max).clamp(0.0, 1.0))
    }
}

fn components_to_rgba(components: &[f64], kind: &str, alpha: f32) -> Option<Rgba> {
    let normalized = |value: f64| value.clamp(0.0, 1.0);
    let (r, g, b) = match components.len() {
        1 => {
            let value = normalized(components[0]);
            (value, value, value)
        }
        4 => {
            let c = normalized(components[0]);
            let m = normalized(components[1]);
            let y = normalized(components[2]);
            let k = normalized(components[3]);
            (
                (1.0 - c) * (1.0 - k),
                (1.0 - m) * (1.0 - k),
                (1.0 - y) * (1.0 - k),
            )
        }
        3 if kind.eq_ignore_ascii_case("CMYK") => {
            let c = normalized(components[0]);
            let m = normalized(components[1]);
            let y = normalized(components[2]);
            (1.0 - c, 1.0 - m, 1.0 - y)
        }
        3 => (
            normalized(components[0]),
            normalized(components[1]),
            normalized(components[2]),
        ),
        _ => return None,
    };
    Some(Rgba::new(
        to_byte(r),
        to_byte(g),
        to_byte(b),
        to_byte(f64::from(alpha.clamp(0.0, 1.0))),
    ))
}

fn to_byte(value: f64) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn scale_alpha(color: Rgba, alpha: f32) -> Rgba {
    let alpha = alpha.clamp(0.0, 1.0);
    Rgba {
        a: (f32::from(color.a) * alpha).round() as u8,
        ..color
    }
}

/// `MapType` decides how a gradient interval repeats; `Extend`'s 0/1/2/3 is the end-point
/// extension. The backend only has the three modes Pad/Repeat/Reflect, so Direct is uniformly
/// approximated with Pad.
fn gradient_extend(map_type: &MapType) -> GradientExtend {
    let repeating = match map_type {
        MapType::Repeat => Some(GradientExtend::Repeat),
        MapType::Reflect => Some(GradientExtend::Reflect),
        MapType::Direct => None,
        MapType::Other(value) if value.eq_ignore_ascii_case("Repeat") => {
            Some(GradientExtend::Repeat)
        }
        MapType::Other(value) if value.eq_ignore_ascii_case("Reflect") => {
            Some(GradientExtend::Reflect)
        }
        MapType::Other(_) => None,
    };
    repeating.unwrap_or(GradientExtend::Pad)
}

/// For non-Direct modes, the length of one gradient interval is determined by `MapUnit` (the axis
/// length by default), so the end point is scaled to a distance of `MapUnit` from the start point
/// and then handed to the backend's Repeat/Reflect.
fn gradient_axis(
    start: Point,
    end: Point,
    map_type: &MapType,
    map_unit: Option<f64>,
) -> (Point, Point) {
    if is_direct(map_type) {
        return (start, end);
    }
    let length = distance(start, end);
    let unit = map_unit
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(length);
    if length <= f64::EPSILON || !unit.is_finite() || unit <= 0.0 {
        return (start, end);
    }
    let dx = (end.x - start.x) / length;
    let dy = (end.y - start.y) / length;
    (start, Point::new(start.x + dx * unit, start.y + dy * unit))
}

/// OFD radial eccentricity is defined over [0, 1). Values at or above one do
/// not describe a visible ellipse; writers such as Suwell omit the fill.
fn radial_eccentricity_is_drawable(eccentricity: f64) -> bool {
    eccentricity < 1.0
}

/// Parameter interval of the circle family that the OFD `Extend` flags allow.
/// Radius zero is the natural end of a one-sided extension when the radii
/// shrink in that direction.
fn radial_parameter_range(shd: &RadialShd) -> (f64, f64) {
    let start_radius = shd.start_radius.max(0.0);
    let end_radius = shd.end_radius.max(0.0);
    let delta = end_radius - start_radius;
    let mut low = 0.0;
    let mut high = 1.0;
    if shd.extend & 1 != 0 {
        low = if delta > 0.0 {
            -start_radius / delta
        } else {
            f64::NEG_INFINITY
        };
    }
    if shd.extend & 2 != 0 {
        high = if delta < 0.0 {
            -start_radius / delta
        } else {
            f64::INFINITY
        };
    }
    (low, high)
}

/// Color-cycle frequency per unit circle-family parameter. One interval along
/// the center line has the length of `MapUnit` (the center-line length by
/// default).
fn radial_color_frequency(
    map_type: &MapType,
    map_unit: Option<f64>,
    start: Point,
    end: Point,
) -> f64 {
    if gradient_extend(map_type) == GradientExtend::Pad {
        return 1.0;
    }
    let length = distance(start, end);
    let unit = map_unit
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(length);
    if length <= f64::EPSILON || !unit.is_finite() || unit <= 0.0 {
        return 1.0;
    }
    length / unit
}

/// OFD `Extend` controls where a gradient may paint, independently of `MapType`.
/// Returns the support clip and, for radial shadings, finite parameter bounds
/// that cover every circle family member intersecting the path boundary.
fn gradient_fill(color: &Color, boundary: &Rect) -> (Option<Path>, Option<(f64, f64)>) {
    match &color.kind {
        ColorKind::AxialShd(shd) => {
            let extend = shd.extend;
            if extend == 3 {
                return (None, None);
            }
            let start = point_from_pos(shd.start_point);
            let end = point_from_pos(shd.end_point);
            (axial_clip_path(start, end, extend), None)
        }
        ColorKind::RadialShd(shd) => radial_support(shd, boundary),
        _ => (None, None),
    }
}

fn is_direct(map_type: &MapType) -> bool {
    match map_type {
        MapType::Direct => true,
        MapType::Other(value) => value.eq_ignore_ascii_case("Direct"),
        _ => false,
    }
}

fn axial_clip_path(start: Point, end: Point, extend: i32) -> Option<Path> {
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let length = (dx * dx + dy * dy).sqrt();
    if length <= f64::EPSILON {
        return None;
    }
    let unit_x = dx / length;
    let unit_y = dy / length;
    let normal_x = -unit_y;
    let normal_y = unit_x;
    const BIG: f64 = 1.0e5;
    let along = |origin: Point, distance: f64| {
        Point::new(origin.x + unit_x * distance, origin.y + unit_y * distance)
    };
    let offset = |origin: Point, distance: f64| {
        Point::new(
            origin.x + normal_x * distance,
            origin.y + normal_y * distance,
        )
    };
    let (from, to) = match extend {
        0 => (start, end),
        1 => (along(start, -BIG), end),
        2 => (start, along(end, BIG)),
        _ => return None,
    };
    let mut path = Path::new();
    path.move_to(offset(from, BIG));
    path.line_to(offset(to, BIG));
    path.line_to(offset(to, -BIG));
    path.line_to(offset(from, -BIG));
    path.close();
    Some(path)
}

/// Build the support region of a radial shading. The filled region bounded by
/// the endpoint ellipses at parameters t0 and t1 is the convex hull of the two
/// ellipses minus the intersection of their interiors. Extend moves those
/// parameters beyond the nominal [0, 1] interval.
fn radial_support(shd: &RadialShd, boundary: &Rect) -> (Option<Path>, Option<(f64, f64)>) {
    let local = Rect::new(0.0, 0.0, boundary.width, boundary.height);
    if !local.width.is_finite()
        || !local.height.is_finite()
        || local.width <= 0.0
        || local.height <= 0.0
    {
        return (None, None);
    }
    let start_radius = shd.start_radius.max(0.0);
    let end_radius = shd.end_radius.max(0.0);
    let dr = end_radius - start_radius;
    let mut low = 0.0;
    let mut high = 1.0;
    let mut low_infinite = false;
    let mut high_infinite = false;
    if shd.extend & 1 != 0 {
        if dr > 0.0 {
            low = -start_radius / dr;
        } else {
            low_infinite = true;
        }
    }
    if shd.extend & 2 != 0 {
        if dr < 0.0 {
            high = -start_radius / dr;
        } else {
            high_infinite = true;
        }
    }
    let eccentricity = shd.eccentricity.clamp(0.0, 0.999);
    let ratio = (1.0 - eccentricity * eccentricity).max(1e-4).sqrt();
    let angle = shd.angle;
    let local_area = local.width * local.height;
    let mut far = 1.0;
    let mut previous_area: Option<f64> = None;
    let mut last_support = Path::new();
    let mut last_bounds = (low, high);
    const MAX_GROWTH_STEPS: usize = 24;
    for _ in 0..=MAX_GROWTH_STEPS {
        let low_t = if low_infinite { -far } else { low };
        let high_t = if high_infinite { 1.0 + far } else { high };
        let bounds = (low_t, high_t);
        let (points, hole) = radial_support_polygons(shd, low_t, high_t, ratio, angle);
        let clipped = clip_polygon_to_rect(convex_hull(points), local);
        let clipped_hole = clip_polygon_to_rect(hole, local);
        let area = (polygon_area(&clipped) - polygon_area(&clipped_hole))
            .abs()
            .min(local_area);
        if area >= local_area * (1.0 - 1.0e-9) {
            return (None, Some(bounds));
        }
        let support = radial_support_path(&clipped, &clipped_hole);
        if !low_infinite && !high_infinite {
            return (Some(support), Some(bounds));
        }
        if let Some(previous) = previous_area
            && (previous - area).abs() <= local_area * 1.0e-6
        {
            return (Some(support), Some(bounds));
        }
        previous_area = Some(area);
        last_support = support;
        last_bounds = bounds;
        far *= 2.0;
    }
    (Some(last_support), Some(last_bounds))
}

fn radial_support_polygons(
    shd: &RadialShd,
    low_t: f64,
    high_t: f64,
    ratio: f64,
    angle: f64,
) -> (Vec<Point>, Vec<Point>) {
    let low = radial_ellipse_points(shd, low_t, ratio, angle);
    let high = radial_ellipse_points(shd, high_t, ratio, angle);
    let low_hull = convex_hull(low.clone());
    let high_hull = convex_hull(high.clone());
    let mut combined = low;
    combined.extend(high);
    let outer = convex_hull(combined);
    let hole = intersect_convex_polygons(low_hull, high_hull);
    (outer, hole)
}

fn radial_ellipse_points(shd: &RadialShd, t: f64, ratio: f64, angle: f64) -> Vec<Point> {
    const ELLIPSE_SAMPLES: usize = 128;
    let start = point_from_pos(shd.start_point);
    let end = point_from_pos(shd.end_point);
    let start_radius = shd.start_radius.max(0.0);
    let end_radius = shd.end_radius.max(0.0);
    let dr = end_radius - start_radius;
    let center = Point::new(
        start.x + (end.x - start.x) * t,
        start.y + (end.y - start.y) * t,
    );
    let radius = start_radius + dr * t;
    if radius <= 0.0 {
        return vec![center];
    }
    let (sin_a, cos_a) = angle.to_radians().sin_cos();
    let mut points = Vec::with_capacity(ELLIPSE_SAMPLES);
    for step in 0..ELLIPSE_SAMPLES {
        let theta = std::f64::consts::TAU * step as f64 / ELLIPSE_SAMPLES as f64;
        let (sin_t, cos_t) = theta.sin_cos();
        let x = radius * cos_t;
        let y = radius * ratio * sin_t;
        points.push(Point::new(
            center.x + cos_a * x - sin_a * y,
            center.y + sin_a * x + cos_a * y,
        ));
    }
    points
}

fn radial_support_path(outer: &[Point], hole: &[Point]) -> Path {
    let mut path = polygon_path(outer);
    if outer.len() < 3 || hole.len() < 3 {
        return path;
    }
    let mut reversed = hole.to_vec();
    reversed.reverse();
    path.move_to(reversed[0]);
    for point in &reversed[1..] {
        path.line_to(*point);
    }
    path.close();
    path
}

fn intersect_convex_polygons(subject: Vec<Point>, clip: Vec<Point>) -> Vec<Point> {
    if subject.len() < 3 || clip.len() < 3 {
        return Vec::new();
    }
    let mut output = subject;
    for index in 0..clip.len() {
        let a = clip[index];
        let b = clip[(index + 1) % clip.len()];
        output = clip_half_plane(
            output,
            |point| cross(a, b, point) >= -1.0e-9,
            |p, q| segment_line_intersection(p, q, a, b),
        );
        if output.len() < 3 {
            return Vec::new();
        }
    }
    output
}

fn segment_line_intersection(p: Point, q: Point, a: Point, b: Point) -> Point {
    let dx = b.x - a.x;
    let dy = b.y - a.y;
    let denominator = (q.x - p.x) * dy - (q.y - p.y) * dx;
    if denominator.abs() <= f64::EPSILON {
        return p;
    }
    let t = ((a.x - p.x) * dy - (a.y - p.y) * dx) / denominator;
    Point::new(p.x + (q.x - p.x) * t, p.y + (q.y - p.y) * t)
}

fn convex_hull(mut points: Vec<Point>) -> Vec<Point> {
    const EPSILON: f64 = 1.0e-9;
    points.sort_by(|a, b| a.x.total_cmp(&b.x).then_with(|| a.y.total_cmp(&b.y)));
    points.dedup_by(|a, b| (a.x - b.x).abs() <= EPSILON && (a.y - b.y).abs() <= EPSILON);
    if points.len() <= 2 {
        return points;
    }
    let mut lower: Vec<Point> = Vec::with_capacity(points.len());
    for point in &points {
        while lower.len() >= 2
            && cross(lower[lower.len() - 2], *lower.last().unwrap(), *point) <= 0.0
        {
            lower.pop();
        }
        lower.push(*point);
    }
    let mut upper: Vec<Point> = Vec::with_capacity(points.len());
    for point in points.iter().rev() {
        while upper.len() >= 2
            && cross(upper[upper.len() - 2], *upper.last().unwrap(), *point) <= 0.0
        {
            upper.pop();
        }
        upper.push(*point);
    }
    lower.pop();
    upper.pop();
    lower.extend(upper);
    lower
}

fn cross(origin: Point, a: Point, b: Point) -> f64 {
    (a.x - origin.x) * (b.y - origin.y) - (a.y - origin.y) * (b.x - origin.x)
}

fn clip_polygon_to_rect(points: Vec<Point>, rect: Rect) -> Vec<Point> {
    if points.len() < 3 {
        return Vec::new();
    }
    let left = rect.x;
    let right = rect.x + rect.width;
    let top = rect.y;
    let bottom = rect.y + rect.height;
    let at_x = |a: Point, b: Point, x: f64| {
        let dx = b.x - a.x;
        if dx.abs() <= f64::EPSILON {
            Point::new(x, a.y)
        } else {
            let t = (x - a.x) / dx;
            Point::new(x, a.y + (b.y - a.y) * t)
        }
    };
    let at_y = |a: Point, b: Point, y: f64| {
        let dy = b.y - a.y;
        if dy.abs() <= f64::EPSILON {
            Point::new(a.x, y)
        } else {
            let t = (y - a.y) / dy;
            Point::new(a.x + (b.x - a.x) * t, y)
        }
    };
    let points = clip_half_plane(points, |p| p.x >= left, |a, b| at_x(a, b, left));
    let points = clip_half_plane(points, |p| p.x <= right, |a, b| at_x(a, b, right));
    let points = clip_half_plane(points, |p| p.y >= top, |a, b| at_y(a, b, top));
    clip_half_plane(points, |p| p.y <= bottom, |a, b| at_y(a, b, bottom))
}

fn clip_half_plane(
    points: Vec<Point>,
    inside: impl Fn(Point) -> bool,
    intersect: impl Fn(Point, Point) -> Point,
) -> Vec<Point> {
    if points.is_empty() {
        return Vec::new();
    }
    let mut output = Vec::with_capacity(points.len() + 1);
    let mut previous = *points.last().unwrap();
    let mut previous_inside = inside(previous);
    for current in points {
        let current_inside = inside(current);
        if current_inside {
            if !previous_inside {
                output.push(intersect(previous, current));
            }
            output.push(current);
        } else if previous_inside {
            output.push(intersect(previous, current));
        }
        previous = current;
        previous_inside = current_inside;
    }
    output
}

fn polygon_area(points: &[Point]) -> f64 {
    if points.len() < 3 {
        return 0.0;
    }
    let mut twice_area = 0.0;
    for index in 0..points.len() {
        let a = points[index];
        let b = points[(index + 1) % points.len()];
        twice_area += a.x * b.y - a.y * b.x;
    }
    twice_area * 0.5
}

fn polygon_path(points: &[Point]) -> Path {
    let mut path = Path::new();
    if points.len() < 3 {
        return path;
    }
    path.move_to(points[0]);
    for point in &points[1..] {
        path.line_to(*point);
    }
    path.close();
    path
}

fn distribute_stops(mut stops: Vec<GradientStop>) -> Vec<GradientStop> {
    if stops.is_empty() {
        return stops;
    }
    let last = stops.len() - 1;
    if !stops.iter().any(|stop| stop.offset.is_finite()) {
        let divisor = last.max(1) as f64;
        for (index, stop) in stops.iter_mut().enumerate() {
            stop.offset = index as f64 / divisor;
        }
        return stops;
    }
    if !stops[0].offset.is_finite() {
        stops[0].offset = 0.0;
    }
    if !stops[last].offset.is_finite() {
        stops[last].offset = 1.0;
    }
    let mut index = 0;
    while index < stops.len() {
        if stops[index].offset.is_finite() {
            index += 1;
            continue;
        }
        let start = index - 1;
        let mut end = index;
        while end < stops.len() && !stops[end].offset.is_finite() {
            end += 1;
        }
        let span = end - start;
        let start_offset = stops[start].offset;
        let end_offset = stops[end].offset;
        for step in 1..span {
            stops[start + step].offset =
                start_offset + (end_offset - start_offset) * step as f64 / span as f64;
        }
        index = end;
    }
    stops.sort_by(|a, b| {
        a.offset
            .partial_cmp(&b.offset)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    stops
}

fn distance(a: Point, b: Point) -> f64 {
    ((a.x - b.x).powi(2) + (a.y - b.y).powi(2)).sqrt()
}

#[derive(Clone, Debug)]
struct MeshPoint {
    position: Point,
    color: Rgba,
}

fn mesh_midpoint(a: &MeshPoint, b: &MeshPoint) -> MeshPoint {
    let mix = |a: u8, b: u8| ((u16::from(a) + u16::from(b)) / 2) as u8;
    MeshPoint {
        position: Point::new(
            (a.position.x + b.position.x) * 0.5,
            (a.position.y + b.position.y) * 0.5,
        ),
        color: Rgba::new(
            mix(a.color.r, b.color.r),
            mix(a.color.g, b.color.g),
            mix(a.color.b, b.color.b),
            mix(a.color.a, b.color.a),
        ),
    }
}

fn subdivide_mesh(triangle: [MeshPoint; 3], depth: u8, output: &mut Vec<[MeshPoint; 3]>) {
    if depth == 0 {
        output.push(triangle);
        return;
    }
    let [a, b, c] = triangle;
    let ab = mesh_midpoint(&a, &b);
    let bc = mesh_midpoint(&b, &c);
    let ca = mesh_midpoint(&c, &a);
    subdivide_mesh([a.clone(), ab.clone(), ca.clone()], depth - 1, output);
    subdivide_mesh([ab.clone(), b.clone(), bc.clone()], depth - 1, output);
    subdivide_mesh([ca.clone(), bc.clone(), c.clone()], depth - 1, output);
    subdivide_mesh([ab, bc, ca], depth - 1, output);
}

/// Adjacent flat-color triangles each antialias on their shared edge, leaving white seams; vertices
/// are expanded outward slightly at render time to create overlap.
const MESH_OVERLAP: f64 = 0.25;

fn triangle_path(triangle: &[MeshPoint; 3]) -> Path {
    let center_x = (triangle[0].position.x + triangle[1].position.x + triangle[2].position.x) / 3.0;
    let center_y = (triangle[0].position.y + triangle[1].position.y + triangle[2].position.y) / 3.0;
    let expand = |position: Point| {
        let dx = position.x - center_x;
        let dy = position.y - center_y;
        let length = (dx * dx + dy * dy).sqrt();
        if length <= f64::EPSILON {
            position
        } else {
            Point::new(
                position.x + dx / length * MESH_OVERLAP,
                position.y + dy / length * MESH_OVERLAP,
            )
        }
    };
    let mut path = Path::new();
    path.move_to(expand(triangle[0].position));
    path.line_to(expand(triangle[1].position));
    path.line_to(expand(triangle[2].position));
    path.close();
    path
}

fn average_color(triangle: &[MeshPoint; 3]) -> Rgba {
    let [a, b, c] = triangle;
    let mix = |a: u8, b: u8, c: u8| ((u16::from(a) + u16::from(b) + u16::from(c)) / 3) as u8;
    Rgba::new(
        mix(a.color.r, b.color.r, c.color.r),
        mix(a.color.g, b.color.g, c.color.g),
        mix(a.color.b, b.color.b, c.color.b),
        mix(a.color.a, b.color.a, c.color.a),
    )
}

#[derive(Clone)]
struct TemplateEntry {
    id: String,
    numeric_id: u32,
    name: Option<String>,
    z_order: PageZOrder,
    content: Rc<Loaded<PageModel>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TemplateOrder {
    Background,
    Body,
    Foreground,
}

fn template_page_order(value: &PageZOrder) -> TemplateOrder {
    match value {
        PageZOrder::Foreground => TemplateOrder::Foreground,
        PageZOrder::Background => TemplateOrder::Background,
        PageZOrder::Other(value) => template_order_text(value),
    }
}

fn template_ref_order(value: &TemplateZOrder) -> TemplateOrder {
    match value {
        TemplateZOrder::Foreground => TemplateOrder::Foreground,
        TemplateZOrder::Background => TemplateOrder::Background,
        TemplateZOrder::Other(value) => template_order_text(value),
    }
}

/// Glyph for a character, accepting the code point a Chinese font may use for the same mark.
///
/// The bundled GB2312 faces map the horizontal bar to `U+2015` and have no `U+2014`, so a page
/// number written as "— 2 —" drew .notdef boxes for both dashes while the digit rendered.
fn glyph_for(face: &ttf_parser::Face<'_>, character: char) -> Option<ttf_parser::GlyphId> {
    face.glyph_index(character).or_else(|| {
        ofdbox_folio_ir::equivalent_codepoints(character)
            .iter()
            .find_map(|alternative| face.glyph_index(*alternative))
    })
}

fn template_order_text(value: &str) -> TemplateOrder {
    if value.eq_ignore_ascii_case("Foreground") {
        TemplateOrder::Foreground
    } else if value.eq_ignore_ascii_case("Body") {
        TemplateOrder::Body
    } else {
        TemplateOrder::Background
    }
}

fn build_text_layer(scene: &Scene) -> TextLayer {
    let mut items = Vec::new();
    let mut lines = Vec::new();
    collect_text(&scene.root, Matrix::IDENTITY, &mut items, &mut lines);
    TextLayer {
        page: 0,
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
            let bbox = text_bbox(text, item_transform);
            let index = items.len() as u32;
            let baseline = text
                .run
                .glyphs
                .first()
                .map(|glyph| item_transform.apply(Point::new(0.0, glyph.y)).y)
                .unwrap_or(bbox.y);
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
                baseline,
            });
        }
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            let transform =
                Matrix::translate(annotation.info.rect.x, annotation.info.rect.y).then(transform);
            collect_text(&annotation.appearance, transform, items, lines);
        }
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                collect_text_element(child, transform, items, lines);
            }
        }
        _ => {}
    }
}

fn text_bbox(element: &TextElement, transform: Matrix) -> Rect {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for glyph in &element.run.glyphs {
        min_x = min_x.min(glyph.x);
        max_x = max_x.max(glyph.x + glyph.advance);
        min_y = min_y.min(glyph.y - element.font_size);
        max_y = max_y.max(glyph.y + element.font_size * 0.2);
    }
    if !min_x.is_finite() {
        return Rect::default();
    }
    transform.transform_rect(Rect::new(min_x, min_y, max_x - min_x, max_y - min_y))
}

fn image_format_from_media(format: &str) -> ImageFormat {
    match format.trim().to_ascii_uppercase().as_str() {
        "PNG" => ImageFormat::Png,
        "JPG" | "JPEG" => ImageFormat::Jpeg,
        "JP2" | "J2K" | "J2C" | "JPEG2000" => ImageFormat::Jpeg2000,
        "BMP" => ImageFormat::Bmp,
        "GIF" => ImageFormat::Gif,
        "JBIG2" | "GBIG2" | "JB2" => ImageFormat::Jbig2,
        "TIF" | "TIFF" => ImageFormat::Tiff,
        _ => ImageFormat::Unknown,
    }
}

fn image_format_from_path(path: &str) -> ImageFormat {
    let extension = path
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .unwrap_or("");
    image_format_from_media(extension)
}

#[cfg(test)]
mod tests {
    use super::glyph_slots;
    use super::{
        components_to_rgba, distribute_stops, gradient_axis, gradient_extend, gradient_fill,
        image_format_from_media, map_cg_glyph, matrix_from_array, parse_color_components,
        parse_path_data, radial_eccentricity_is_drawable, visible_page_box, wrap_bare_cff_font,
    };
    use ofdbox_core::model::definition::{DeltaArray, StArray, StPos};
    use ofdbox_core::model::page::{
        AxialShd, CgTransform, Color, ColorKind, MapType, RadialShd, TextCode, TextObject,
    };
    use ofdbox_folio_ir::{
        GradientExtend, GradientStop, ImageFormat, Matrix, PathSegment, Point, Rect, Rgba,
    };
    use std::str::FromStr;

    #[test]
    fn pairs_each_cg_transform_with_its_text_code() {
        let mut object = TextObject::default();
        object.content.cg_transforms = vec![
            CgTransform {
                code_position: 0,
                code_count: 1,
                glyph_count: 1,
                glyphs: Some("857".to_owned()),
            },
            CgTransform {
                code_position: 0,
                code_count: 1,
                glyph_count: 1,
                glyphs: Some("3113".to_owned()),
            },
        ];
        object.content.text_codes = vec![
            TextCode {
                text: "中".to_owned(),
                ..TextCode::default()
            },
            TextCode {
                text: "国".to_owned(),
                ..TextCode::default()
            },
        ];
        let slots = glyph_slots(&object, 2);
        assert_eq!(slots, vec![Some(vec![857]), Some(vec![3113])]);
    }

    #[test]
    fn parses_spaced_path() {
        let path = parse_path_data("M 0 0 L 10 0 L 10 10 C").expect("path");
        assert_eq!(path.segments().len(), 4);
        assert_eq!(
            path.segments()[0],
            PathSegment::MoveTo(Point::new(0.0, 0.0))
        );
        assert_eq!(
            path.segments()[1],
            PathSegment::LineTo(Point::new(10.0, 0.0))
        );
        assert_eq!(path.segments()[3], PathSegment::Close);
    }

    #[test]
    fn parses_glued_commands() {
        let path =
            parse_path_data("M 0 0L 215.9 0L 215.9 1152.172L 0 1152.172L 0 0 C").expect("path");
        assert_eq!(path.segments().len(), 6);
        assert_eq!(
            path.segments()[0],
            PathSegment::MoveTo(Point::new(0.0, 0.0))
        );
        assert_eq!(
            path.segments()[1],
            PathSegment::LineTo(Point::new(215.9, 0.0))
        );
        assert_eq!(
            path.segments()[2],
            PathSegment::LineTo(Point::new(215.9, 1152.172))
        );
        assert_eq!(path.segments()[5], PathSegment::Close);
    }

    #[test]
    fn parses_numbers_without_separators() {
        // Signs and decimal points act as implicit separators between numbers.
        let path = parse_path_data("M1-2L3.5.5").expect("path");
        assert_eq!(
            path.segments(),
            vec![
                PathSegment::MoveTo(Point::new(1.0, -2.0)),
                PathSegment::LineTo(Point::new(3.5, 0.5)),
            ]
        );
    }

    #[test]
    fn parses_exponent_and_comma() {
        let path = parse_path_data("M0,0L1e1,-1.5e-1").expect("path");
        assert_eq!(
            path.segments(),
            vec![
                PathSegment::MoveTo(Point::new(0.0, 0.0)),
                PathSegment::LineTo(Point::new(10.0, -0.15)),
            ]
        );
    }

    #[test]
    fn starts_new_subpath_on_every_move() {
        let path = parse_path_data("M 0 0 L 1 0 M 2 2 L 3 3").expect("path");
        assert_eq!(
            path.segments(),
            vec![
                PathSegment::MoveTo(Point::new(0.0, 0.0)),
                PathSegment::LineTo(Point::new(1.0, 0.0)),
                PathSegment::MoveTo(Point::new(2.0, 2.0)),
                PathSegment::LineTo(Point::new(3.0, 3.0)),
            ]
        );
    }

    #[test]
    fn maps_gradient_extend_and_map_unit() {
        assert_eq!(gradient_extend(&MapType::Repeat), GradientExtend::Repeat);
        assert_eq!(gradient_extend(&MapType::Reflect), GradientExtend::Reflect);
        assert_eq!(gradient_extend(&MapType::Direct), GradientExtend::Pad);
        assert_eq!(
            gradient_extend(&MapType::Other("Direct".to_owned())),
            GradientExtend::Pad
        );

        let (_, end) = gradient_axis(
            Point::new(0.0, 0.0),
            Point::new(100.0, 0.0),
            &MapType::Repeat,
            Some(25.0),
        );
        assert_eq!(end, Point::new(25.0, 0.0));

        // Direct does not use MapUnit.
        let (_, end) = gradient_axis(
            Point::new(0.0, 0.0),
            Point::new(0.0, 100.0),
            &MapType::Direct,
            Some(25.0),
        );
        assert_eq!(end, Point::new(0.0, 100.0));
    }

    #[test]
    fn intersects_application_box_with_physical_page() {
        let physical = Rect::new(0.0, 0.0, 210.0, 297.0);
        assert_eq!(
            visible_page_box(physical, Some(Rect::new(0.0, 0.0, 150.0, 150.0))),
            Some(Rect::new(0.0, 0.0, 150.0, 150.0))
        );
        assert_eq!(
            visible_page_box(
                Rect::new(10.0, 20.0, 100.0, 100.0),
                Some(Rect::new(0.0, 0.0, 50.0, 50.0))
            ),
            Some(Rect::new(10.0, 20.0, 40.0, 30.0))
        );
        assert_eq!(
            visible_page_box(physical, Some(Rect::new(220.0, 0.0, 20.0, 20.0))),
            None
        );
        assert_eq!(visible_page_box(physical, None), Some(physical));
    }

    #[test]
    fn repeat_gradients_still_respect_extend() {
        let color = Color {
            value: None,
            index: None,
            color_space: None,
            alpha: 255,
            kind: ColorKind::AxialShd(AxialShd {
                map_type: MapType::Repeat,
                extend: 0,
                start_point: StPos { x: 0.0, y: 0.0 },
                end_point: StPos { x: 100.0, y: 0.0 },
                ..Default::default()
            }),
        };
        let clip = gradient_fill(&color, &Rect::new(0.0, 0.0, 100.0, 40.0))
            .0
            .expect("repeat gradient must be clipped");
        let bounds = clip.bounds().expect("clip bounds");
        assert_eq!(bounds.x, 0.0);
        assert_eq!(bounds.width, 100.0);
    }

    #[test]
    fn radial_eccentricity_at_or_above_one_is_not_drawable() {
        assert!(radial_eccentricity_is_drawable(0.0));
        assert!(radial_eccentricity_is_drawable(0.9));
        assert!(!radial_eccentricity_is_drawable(1.0));
        assert!(!radial_eccentricity_is_drawable(1.2));
    }

    #[test]
    fn radial_extend_zero_subtracts_endpoint_intersection() {
        let color = Color {
            value: None,
            index: None,
            color_space: None,
            alpha: 255,
            kind: ColorKind::RadialShd(RadialShd {
                map_type: MapType::Reflect,
                map_unit: Some(3.0),
                eccentricity: 0.0,
                angle: 0.0,
                start_point: StPos { x: 20.0, y: 29.0 },
                start_radius: 8.0,
                end_point: StPos { x: 33.0, y: 29.0 },
                end_radius: 12.0,
                extend: 0,
                ..Default::default()
            }),
        };
        let (clip, bounds) = gradient_fill(&color, &Rect::new(0.0, 0.0, 66.0, 58.0));
        let clip = clip.expect("radial gradient must be clipped");
        assert_eq!(bounds, Some((0.0, 1.0)));
        let moves = clip
            .segments()
            .iter()
            .filter(|segment| matches!(segment, PathSegment::MoveTo(_)))
            .count();
        assert_eq!(moves, 2);
    }

    #[test]
    fn radial_extend_one_includes_start_extension() {
        let color = Color {
            value: None,
            index: None,
            color_space: None,
            alpha: 255,
            kind: ColorKind::RadialShd(RadialShd {
                map_type: MapType::Repeat,
                map_unit: Some(3.0),
                eccentricity: 0.0,
                angle: 0.0,
                start_point: StPos { x: 20.0, y: 29.0 },
                start_radius: 8.0,
                end_point: StPos { x: 33.0, y: 29.0 },
                end_radius: 12.0,
                extend: 1,
                ..Default::default()
            }),
        };
        let (clip, bounds) = gradient_fill(&color, &Rect::new(0.0, 0.0, 66.0, 58.0));
        let clip = clip.expect("radial gradient must be clipped");
        assert_eq!(bounds, Some((-2.0, 1.0)));
        let bounds = clip.bounds().expect("clip bounds");
        assert!(bounds.x < 0.01, "extension must reach the path boundary");
        assert!((bounds.width - 45.0).abs() < 0.1);
    }

    #[test]
    fn radial_unbounded_extend_gets_finite_parameter_bounds() {
        let color = Color {
            value: None,
            index: None,
            color_space: None,
            alpha: 255,
            kind: ColorKind::RadialShd(RadialShd {
                map_type: MapType::Repeat,
                map_unit: Some(3.0),
                eccentricity: 0.0,
                angle: 0.0,
                start_point: StPos { x: 20.0, y: 29.0 },
                start_radius: 8.0,
                end_point: StPos { x: 33.0, y: 29.0 },
                end_radius: 12.0,
                extend: 2,
                ..Default::default()
            }),
        };
        let (_, bounds) = gradient_fill(&color, &Rect::new(0.0, 0.0, 66.0, 58.0));
        let (low, high) = bounds.expect("radial bounds");
        assert_eq!(low, 0.0);
        assert!(high.is_finite());
        assert!(high > 6.0);
    }

    #[test]
    fn recognizes_jpeg2000_media_names() {
        assert_eq!(image_format_from_media("jp2"), ImageFormat::Jpeg2000);
        assert_eq!(image_format_from_media("J2K"), ImageFormat::Jpeg2000);
        assert_eq!(image_format_from_media("png"), ImageFormat::Png);
    }

    /// The `g <count> <value>` compressed form of `DeltaX`/`DeltaY` is parsed by `DeltaArray`.
    #[test]
    fn expands_grouped_deltas() {
        assert_eq!(
            DeltaArray::from_str("1 2 3 g 2 4 5").expect("array").0,
            vec![1.0, 2.0, 3.0, 4.0, 4.0, 5.0]
        );
        assert_eq!(
            DeltaArray::from_str("G 3 1.5").expect("array").0,
            vec![1.5, 1.5, 1.5]
        );
        assert_eq!(
            DeltaArray::from_str("g 0 9").expect("array").0,
            Vec::<f64>::new()
        );
    }

    #[test]
    fn converts_ctm_arrays() {
        assert_eq!(
            matrix_from_array(&StArray::new(vec![1.0, 0.0, 0.0, 1.0, 10.0, 20.0])),
            Some(Matrix::new(1.0, 0.0, 0.0, 1.0, 10.0, 20.0))
        );
        assert_eq!(matrix_from_array(&StArray::new(vec![1.0])), None);
        assert_eq!(matrix_from_array(&StArray::default()), None);
    }

    #[test]
    fn distributes_gradient_positions() {
        let stop = |offset: f64| GradientStop {
            offset,
            color: Rgba::BLACK,
        };
        let stops = distribute_stops(vec![
            stop(f64::NAN),
            stop(f64::NAN),
            stop(0.5),
            stop(f64::NAN),
            stop(f64::NAN),
        ]);
        assert_eq!(
            stops.iter().map(|stop| stop.offset).collect::<Vec<_>>(),
            vec![0.0, 0.25, 0.5, 0.75, 1.0]
        );

        let stops = distribute_stops(vec![stop(f64::NAN), stop(f64::NAN), stop(f64::NAN)]);
        assert_eq!(
            stops.iter().map(|stop| stop.offset).collect::<Vec<_>>(),
            vec![0.0, 0.5, 1.0]
        );
    }

    #[test]
    fn decodes_text_escapes() {
        use super::decode_text;

        assert_eq!(decode_text("A\\0042C"), vec!['A', 'B', 'C']);
        assert_eq!(decode_text("\\0020"), vec![' ']);
        assert_eq!(decode_text("\\00ZZ"), vec!['\\', '0', '0', 'Z', 'Z']);
        assert_eq!(decode_text("\\zzzz"), vec!['\\', 'z', 'z', 'z', 'z']);
    }

    #[test]
    fn parses_hex_colors_with_bpc() {
        assert_eq!(
            parse_color_components("#ff #0 #80", 8),
            vec![1.0, 0.0, 128.0 / 255.0]
        );
        assert_eq!(
            parse_color_components("#ffff #0000 #8000", 16),
            vec![1.0, 0.0, 32768.0 / 65535.0]
        );
        assert_eq!(parse_color_components("#1 #0", 1), vec![1.0, 0.0]);
    }

    #[test]
    fn parses_integer_and_fractional_color_values() {
        assert_eq!(
            parse_color_components("255 0 128", 8),
            vec![1.0, 0.0, 128.0 / 255.0]
        );
        assert_eq!(
            parse_color_components("0.5 0.25 0.0", 8),
            vec![0.5, 0.25, 0.0]
        );
        assert_eq!(parse_color_components("65535 0 0", 16), vec![1.0, 0.0, 0.0]);
    }

    #[test]
    fn converts_rgb_and_cmyk() {
        assert_eq!(
            components_to_rgba(&[1.0, 0.0, 0.0], "RGB", 1.0),
            Some(Rgba::new(255, 0, 0, 255))
        );
        assert_eq!(
            components_to_rgba(&[0.0, 0.0, 0.0, 0.0], "CMYK", 1.0),
            Some(Rgba::new(255, 255, 255, 255))
        );
    }

    #[test]
    fn rejects_incomplete_or_unknown_commands() {
        assert!(parse_path_data("M 0").is_none());
        assert!(parse_path_data("X 0 0").is_none());
        assert!(parse_path_data("M 0 0 L 1").is_none());
    }

    #[test]
    fn cg_transform_cid_values_map_through_the_cff_charset() {
        use std::collections::HashMap;

        let mapping: HashMap<u16, u16> = [(5505, 1)].into_iter().collect();
        assert_eq!(map_cg_glyph(5505, &mapping, 2, true), 1);
        assert_eq!(map_cg_glyph(5506, &mapping, 2, true), 0);
        assert_eq!(map_cg_glyph(5505, &mapping, 2, false), 0);
        assert_eq!(map_cg_glyph(1, &mapping, 2, false), 1);
    }

    #[test]
    fn bare_cff_detection_ignores_sfnt_fonts() {
        assert!(wrap_bare_cff_font(b"OTTO....").is_none());
        assert!(wrap_bare_cff_font(b"\x00\x01\x00\x00....").is_none());
        assert!(wrap_bare_cff_font(b"\x01\x00\x04\x03").is_none());
    }
}
