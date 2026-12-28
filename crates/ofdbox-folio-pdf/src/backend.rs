//! Writing Fixed IR out to PDF.
//!
//! Emits vector PDF: page coordinates, paths, clipping, images, gradients,
//! transparency groups and text.
//! Text prefers embedding a subsetted TrueType font and degrades to glyph
//! outlines when the font is unavailable.
//! JPEG is embedded as-is with DCTDecode; raw CCITT fax data uses CCITTFaxDecode;
//! other images are decoded and embedded with FlateDecode.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::{Cursor, Write};
use std::sync::Arc;

use ofdbox_folio_ir::{
    AcroFormInfo, AnnotationAction, AnnotationActionValue, AnnotationElement, AssetId, Attachment,
    BlendMode, CcittImage, ColorSource, ColorSourceSpace, DateTime, Element, FixedDocument,
    FontAsset, FormFieldInfo, FormFieldWidgetInfo, GradientExtend, GradientStop, Group, ImageAsset,
    ImageColorSpace, ImageElement, ImageFormat, LineCap, LineJoin, LinkArea, LinkTarget, Matrix,
    MeshFill, MeshPoint, NativeFill, OptionalContentConfigurationInfo, OptionalContentElement,
    OptionalContentGroupInfo, OptionalContentProperties, OptionalContentUsageInfo,
    OptionalContentUsageValue, OutlineItem, OutputIntentInfo, Page, Paint, Path, PathElement,
    PathSegment, PatternFill, PatternReflect, Point, RadialGradient, RadialShading, RawImage, Rect,
    Rgba, SampledTint, Scene, SoftMaskMode, StrokeStyle, TextElement, apply_image_effects,
    apply_image_mask, subset_truetype,
};

use crate::error::PdfError;

/// PDF version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum PdfVersion {
    /// PDF 1.4, compatible with older readers.
    V14,
    /// PDF 1.7, the default.
    #[default]
    V17,
}

impl PdfVersion {
    fn header(self) -> &'static [u8] {
        match self {
            Self::V14 => b"%PDF-1.4\n%\xE2\xE3\xCF\xD3\n",
            Self::V17 => b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n",
        }
    }
}

/// How text is emitted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum TextMode {
    /// Prefer embedding the font; fall back to glyph outlines on failure.
    #[default]
    EmbedThenOutline,
    /// Always emit glyph outlines.
    Outline,
}

/// PDF output options.
#[derive(Clone, Debug)]
pub struct PdfOptions {
    /// PDF version.
    pub version: PdfVersion,
    /// How text is emitted.
    pub text_mode: TextMode,
    /// Maximum pixels allowed per image.
    pub max_image_pixels: u64,
}

impl Default for PdfOptions {
    fn default() -> Self {
        Self {
            version: PdfVersion::V17,
            text_mode: TextMode::EmbedThenOutline,
            max_image_pixels: 64 * 1024 * 1024,
        }
    }
}

/// PDF document metadata.
#[derive(Clone, Debug, Default)]
pub struct PdfMetadata {
    /// Title.
    pub title: Option<String>,
    /// Author.
    pub author: Option<String>,
    /// Subject.
    pub subject: Option<String>,
    /// Keywords.
    pub keywords: Option<String>,
    /// Creating application.
    pub creator: Option<String>,
    /// Producing application.
    pub producer: Option<String>,
    /// Creation date (`/CreationDate`).
    pub created: Option<DateTime>,
    /// Modification date (`/ModDate`).
    pub modified: Option<DateTime>,
    /// Document language (`/Lang`).
    pub language: Option<String>,
}

/// A PDF bookmark.
#[derive(Clone, Debug, PartialEq)]
pub struct PdfOutline {
    /// Title.
    pub title: String,
    /// Destination page index, zero-based.
    pub page: usize,
    /// Destination coordinates in millimeters, origin at the page's top-left corner.
    pub point: Point,
    /// Child bookmarks.
    pub children: Vec<PdfOutline>,
}

/// Writes a FixedDocument out as PDF.
pub fn write_fixed(document: &FixedDocument, options: &PdfOptions) -> Result<Vec<u8>, PdfError> {
    if document.pages.is_empty() {
        return Err(PdfError::Unsupported("no pages to write".to_owned()));
    }
    let mut writer = Writer::new(options.clone());
    writer.set_metadata(PdfMetadata {
        title: document.metadata.title.clone(),
        author: document.metadata.author.clone(),
        subject: document.metadata.subject.clone(),
        keywords: (!document.metadata.keywords.is_empty())
            .then(|| document.metadata.keywords.join(", ")),
        creator: document.metadata.creator.clone(),
        producer: Some("OFDBox Folio".to_owned()),
        created: document.metadata.created,
        modified: document.metadata.modified,
        language: document.metadata.language.clone(),
    });
    writer.set_optional_content_metadata(
        infer_optional_content_groups(document, document.optional_content_groups.clone()),
        document.optional_content_configurations.clone(),
    );
    writer.set_optional_content_properties(document.optional_content_properties.clone());
    writer.set_output_intents(document.output_intents.clone());
    writer.set_form_metadata(document.form_fields.clone(), document.acroform.clone());
    writer.outlines = outline_tree(&document.outline);
    for attachment in &document.attachments {
        writer.add_attachment(attachment.clone());
    }
    for page in &document.pages {
        writer.add_page(page)?;
    }
    writer.finish()
}

/// Returns the ICC component count declared by a profile header.
fn icc_profile_components(profile: &[u8]) -> u8 {
    if profile.get(16..20) == Some(&b"GRAY"[..]) {
        1
    } else if profile.get(16..20) == Some(&b"CMYK"[..]) {
        4
    } else {
        3
    }
}

/// Converts a Fixed IR outline into a PDF bookmark tree.
fn outline_tree(items: &[OutlineItem]) -> Vec<PdfOutline> {
    items
        .iter()
        .map(|item| PdfOutline {
            title: item.title.clone(),
            page: item.destination.page,
            point: item.destination.point,
            children: outline_tree(&item.children),
        })
        .collect()
}

struct PdfPage {
    width: f64,
    height: f64,
    content: u32,
    resources: String,
    links: Vec<LinkArea>,
    label: Option<String>,
    annotations: Vec<PdfAnnotation>,
}

/// A top-level `Element::Annotation` written as a native PDF annotation.
struct PdfAnnotation {
    element: AnnotationElement,
    appearance: Option<u32>,
}

/// A group that must be written as a Form XObject to preserve its transparency-group state.
struct FormGroup<'a> {
    group: &'a Group,
    content_opacity: f32,
    opacity: f32,
    name: String,
}

/// A soft-mask group that needs its own Form XObject and ExtGState.
///
/// The mask group is defined in the masked group's local space; `owner_transform` maps it
/// into the parent space where the soft-mask form is painted.
struct MaskGroup<'a> {
    owner_key: usize,
    owner_transform: Matrix,
    mask_group: &'a Group,
    mode: SoftMaskMode,
    backdrop: Option<Rgba>,
    transfer: Option<Vec<u8>>,
    name: String,
}

/// The page-level name and ExtGState resources used to paint a form group.
struct FormUse {
    name: String,
    blend: Option<String>,
    mask: Option<String>,
    opacity: Option<u8>,
}

/// Form XObject content built before the page resource dictionary is finalised.
struct BuiltForm {
    name: String,
    content: Vec<u8>,
    bounds: Rect,
    isolated: bool,
    knockout: bool,
}

/// How many PDF points one millimeter equals.
const MM_TO_PT: f64 = 72.0 / 25.4;

/// Object number of an outline node together with its child node numbers.
struct OutlineIds {
    id: u32,
    children: Vec<OutlineIds>,
}

/// Validates that every outline page is within the document range.
fn validate_outline(nodes: &[PdfOutline], page_count: usize) -> Result<(), PdfError> {
    for node in nodes {
        if node.page >= page_count {
            return Err(PdfError::InvalidPage(node.page));
        }
        validate_outline(&node.children, page_count)?;
    }
    Ok(())
}

#[derive(Clone)]
struct ImageResource {
    name: String,
    object: u32,
    width: u32,
    height: u32,
}

#[derive(Clone)]
struct ShadingResource {
    name: String,
    object: u32,
}

#[derive(Clone)]
struct FontResource {
    name: String,
    object: u32,
    embedded: bool,
    file: Option<u32>,
    cid: u32,
}

/// Multi-page PDF writer.
pub struct Writer {
    options: PdfOptions,
    writer: PdfWriter,
    pages: Vec<PdfPage>,
    metadata: PdfMetadata,
    outlines: Vec<PdfOutline>,
    image_cache: HashMap<AssetId, ImageResource>,
    font_cache: HashMap<AssetId, FontResource>,
    font_glyphs: HashMap<AssetId, HashSet<u16>>,
    font_assets: HashMap<AssetId, Arc<FontAsset>>,
    ocg_objects: HashMap<String, u32>,
    ocg_order: Vec<String>,
    ocg_intents: HashMap<String, Vec<String>>,
    ocg_usage: HashMap<String, OptionalContentUsageInfo>,
    ocg_memberships: HashMap<(Vec<String>, bool), u32>,
    optional_content_groups: Vec<OptionalContentGroupInfo>,
    optional_content_configurations: Vec<OptionalContentConfigurationInfo>,
    optional_content_properties: OptionalContentProperties,
    output_intents: Vec<OutputIntentInfo>,
    form_fields: Vec<FormFieldInfo>,
    acroform: AcroFormInfo,
    attachments: Vec<Attachment>,
}

impl Writer {
    /// Creates a PDF writer.
    pub fn new(options: PdfOptions) -> Self {
        Self {
            writer: PdfWriter::new(options.version),
            options,
            pages: Vec::new(),
            metadata: PdfMetadata::default(),
            outlines: Vec::new(),
            image_cache: HashMap::new(),
            font_cache: HashMap::new(),
            font_glyphs: HashMap::new(),
            font_assets: HashMap::new(),
            ocg_objects: HashMap::new(),
            ocg_order: Vec::new(),
            ocg_intents: HashMap::new(),
            ocg_usage: HashMap::new(),
            ocg_memberships: HashMap::new(),
            optional_content_groups: Vec::new(),
            optional_content_configurations: Vec::new(),
            optional_content_properties: OptionalContentProperties::default(),
            output_intents: Vec::new(),
            form_fields: Vec::new(),
            acroform: AcroFormInfo::default(),
            attachments: Vec::new(),
        }
    }

    /// Sets the document metadata.
    pub fn set_metadata(&mut self, metadata: PdfMetadata) {
        self.metadata = metadata;
    }

    /// Adds an embedded document attachment.
    pub fn add_attachment(&mut self, attachment: Attachment) {
        self.attachments.push(attachment);
    }

    /// Sets document-level optional content group metadata and alternate configurations.
    ///
    /// Call this before adding pages so group `/Intent` arrays are written on
    /// the OCG objects created while the pages are added.
    pub fn set_optional_content_metadata(
        &mut self,
        groups: Vec<OptionalContentGroupInfo>,
        configurations: Vec<OptionalContentConfigurationInfo>,
    ) {
        self.ocg_intents = groups
            .iter()
            .filter(|group| !group.intents.is_empty())
            .map(|group| (group.name.clone(), group.intents.clone()))
            .collect();
        self.ocg_usage = groups
            .iter()
            .map(|group| (group.name.clone(), group.usage.clone()))
            .collect();
        for group in &groups {
            if !group.name.is_empty() {
                self.ensure_ocg(&group.name);
            }
        }
        self.optional_content_groups = groups;
        self.optional_content_configurations = configurations;
    }

    /// Sets default optional content configuration properties (`/RBGroups` and
    /// `/ListMode` under `/OCProperties /D`).
    pub fn set_optional_content_properties(&mut self, properties: OptionalContentProperties) {
        self.optional_content_properties = properties;
    }

    /// Sets PDF output intents, including optional destination ICC profiles.
    pub fn set_output_intents(&mut self, intents: Vec<OutputIntentInfo>) {
        self.output_intents = intents;
    }

    /// Sets AcroForm field and document metadata for form creation.
    pub fn set_form_metadata(&mut self, fields: Vec<FormFieldInfo>, acroform: AcroFormInfo) {
        self.form_fields = fields;
        self.acroform = acroform;
    }

    /// Adds a bookmark; the page index is zero-based.
    pub fn add_outline(&mut self, title: impl Into<String>, page: usize) {
        self.outlines.push(PdfOutline {
            title: title.into(),
            page,
            point: Point::new(0.0, 0.0),
            children: Vec::new(),
        });
    }

    /// Adds a page. Template layers are composed into the page content because PDF has no
    /// format-neutral shared template page in Fixed IR.
    pub fn add_page(&mut self, page: &Page) -> Result<(), PdfError> {
        if page.templates.is_empty() {
            self.add_scene(&page.content)?;
        } else {
            self.add_scene(&page.composed_scene())?;
        }
        if let Some(last) = self.pages.last_mut() {
            last.links = page.links.clone();
            last.label = page.info.label.clone();
        }
        Ok(())
    }

    /// Adds a page scene.
    pub fn add_scene(&mut self, scene: &Scene) -> Result<(), PdfError> {
        let scale = 72.0 / 25.4;
        let width = scene.size.width * scale;
        let height = scene.size.height * scale;
        if !(width.is_finite() && width > 0.0 && height.is_finite() && height > 0.0) {
            return Err(PdfError::Unsupported("invalid page size".to_owned()));
        }
        let mut native_annotations = Vec::new();
        for element in &scene.root.children {
            collect_native_annotations(element, Matrix::IDENTITY, &mut native_annotations);
        }
        if !self.form_fields.is_empty() {
            native_annotations.retain(|(_, annotation, _)| {
                !annotation
                    .info
                    .subtype
                    .trim()
                    .eq_ignore_ascii_case("Widget")
            });
        }
        let native_annotation_keys = native_annotations
            .iter()
            .map(|(key, _, _)| *key)
            .collect::<HashSet<_>>();
        let mut collected = HashMap::new();
        collect_images(&scene.root, &mut collected);
        let mut ordered = collected.into_iter().collect::<Vec<_>>();
        ordered.sort_by_key(|(id, _)| *id);
        let mut images = HashMap::new();
        let mut xobjects = String::new();
        for (id, image) in ordered {
            let resource = if let Some(resource) = self.image_cache.get(&id).cloned() {
                resource
            } else {
                let name = format!("Im{}", self.image_cache.len() + 1);
                let resource = self.embed_image(&image, name)?;
                self.image_cache.insert(id, resource.clone());
                resource
            };
            xobjects.push_str(&format!("/{} {} 0 R ", resource.name, resource.object));
            images.insert(id, resource);
        }
        let mut collected_fonts = HashMap::new();
        let mut page_glyphs = HashMap::new();
        collect_fonts(&scene.root, &mut collected_fonts, &mut page_glyphs);
        for (id, glyphs) in page_glyphs {
            self.font_glyphs.entry(id).or_default().extend(glyphs);
        }
        let mut ordered_fonts = collected_fonts.into_iter().collect::<Vec<_>>();
        ordered_fonts.sort_by_key(|(id, _)| *id);
        let mut fonts = HashMap::new();
        let mut font_resources = String::new();
        for (id, font) in ordered_fonts {
            self.font_assets
                .entry(id)
                .or_insert_with(|| Arc::clone(&font));
            let resource = if let Some(resource) = self.font_cache.get(&id).cloned() {
                resource
            } else {
                let name = format!("F{}", self.font_cache.len() + 1);
                let resource = self.embed_font(&font, name)?;
                self.font_cache.insert(id, resource.clone());
                resource
            };
            if resource.embedded {
                font_resources.push_str(&format!("/{} {} 0 R ", resource.name, resource.object));
            }
            fonts.insert(id, resource);
        }

        let mut collected_gradients = HashMap::new();
        collect_gradients(&scene.root, &mut collected_gradients);
        let mut ordered_gradients = collected_gradients.into_iter().collect::<Vec<_>>();
        ordered_gradients.sort_by(|left, right| left.0.cmp(&right.0));
        let mut gradients = HashMap::new();
        let mut shadings = String::new();
        for (key, paint) in ordered_gradients {
            let resource = self.embed_gradient(&paint)?;
            shadings.push_str(&format!("/{} {} 0 R ", resource.name, resource.object));
            gradients.insert(key, resource);
        }
        let mut collected_alphas = HashSet::new();
        collect_alphas(&scene.root, 1.0, &mut collected_alphas);
        let mut ordered_alphas = collected_alphas.into_iter().collect::<Vec<_>>();
        ordered_alphas.sort_unstable();
        let mut alphas = HashMap::new();
        let mut ext_gstates = String::new();
        for alpha in ordered_alphas {
            let object = self.embed_ext_gstate(alpha);
            let name = format!("GS{alpha}");
            ext_gstates.push_str(&format!("/{name} {object} 0 R "));
            alphas.insert(alpha, name);
        }

        let mut collected_blends = HashSet::new();
        collect_blend_modes(&scene.root, &mut collected_blends);
        let mut ordered_blends = collected_blends.into_iter().collect::<Vec<_>>();
        ordered_blends.sort_by_key(|mode| blend_mode_name(*mode).unwrap_or(""));
        let mut blends = HashMap::new();
        for (index, mode) in ordered_blends.into_iter().enumerate() {
            let Some(name) = blend_mode_name(mode) else {
                continue;
            };
            let resource = format!("BM{}", index + 1);
            let object = self
                .writer
                .add(format!("<< /Type /ExtGState /BM /{name} >>").into_bytes());
            ext_gstates.push_str(&format!("/{resource} {object} 0 R "));
            blends.insert(mode, resource);
        }

        let default_off_groups = self
            .optional_content_groups
            .iter()
            .filter(|group| !group.visible)
            .map(|group| group.name.clone())
            .collect::<HashSet<_>>();
        let mut optional_memberships = BTreeSet::new();
        let mut hidden_optional_memberships = BTreeSet::new();
        let mut optional_names = BTreeSet::new();
        collect_optional_content_group(
            &scene.root,
            &mut optional_memberships,
            &mut hidden_optional_memberships,
            &mut optional_names,
        );
        for name in &optional_names {
            self.ensure_ocg(name);
        }
        let mut optional_content = HashMap::new();
        let mut hidden_optional_content = HashMap::new();
        let mut optional_properties = String::new();
        let mut optional_index = 0usize;
        for groups in optional_memberships {
            if groups.is_empty() {
                continue;
            }
            let object = if groups.len() == 1 {
                self.ensure_ocg(&groups[0])
            } else {
                self.ensure_ocg_membership(&groups, false)
            };
            let name = format!("OC{optional_index}");
            optional_index += 1;
            optional_properties.push_str(&format!("/{name} {object} 0 R "));
            optional_content.insert(groups, name);
        }
        for groups in hidden_optional_memberships {
            if groups.is_empty() {
                continue;
            }
            let uses_default_state = groups.iter().all(|name| default_off_groups.contains(name));
            let object = if uses_default_state {
                if groups.len() == 1 {
                    self.ensure_ocg(&groups[0])
                } else {
                    self.ensure_ocg_membership(&groups, false)
                }
            } else {
                self.ensure_ocg_membership(&groups, true)
            };
            let name = format!("OH{optional_index}");
            optional_index += 1;
            optional_properties.push_str(&format!("/{name} {object} 0 R "));
            hidden_optional_content.insert(groups, name);
        }

        let mut form_groups = Vec::new();
        collect_form_groups(&scene.root, &mut form_groups);
        let mut masks = Vec::new();
        collect_masks(&scene.root, &mut masks);
        let mut pattern_groups = Vec::new();
        collect_pattern_groups(&scene.root, &mut pattern_groups);
        let mut mesh_groups = Vec::new();
        collect_mesh_groups(&scene.root, &mut mesh_groups);
        let form_keys = form_groups
            .iter()
            .map(|form| group_key(form.group))
            .collect::<HashSet<_>>();
        masks.retain(|mask| form_keys.contains(&group_key(mask.mask_group)));
        for (index, form) in form_groups.iter_mut().enumerate() {
            form.name = format!("Fm{index}");
        }
        for (index, mask) in masks.iter_mut().enumerate() {
            mask.name = format!("SM{index}");
        }
        let mask_names = masks
            .iter()
            .map(|mask| (mask.owner_key, mask.name.clone()))
            .collect::<HashMap<_, _>>();
        let patterns = pattern_groups
            .iter()
            .enumerate()
            .map(|(index, group)| (group_key(group), format!("P{index}")))
            .collect::<HashMap<_, _>>();
        let forms = form_groups
            .iter()
            .map(|form| {
                let key = group_key(form.group);
                let blend = (form.group.blend != BlendMode::Normal)
                    .then(|| blends.get(&form.group.blend).cloned())
                    .flatten();
                let mask = mask_names.get(&key).cloned();
                let alpha = (form.opacity < 1.0)
                    .then(|| alpha_byte(form.opacity))
                    .filter(|alpha| *alpha < 255);
                (
                    key,
                    FormUse {
                        name: form.name.clone(),
                        blend,
                        mask,
                        opacity: alpha,
                    },
                )
            })
            .collect::<HashMap<_, _>>();
        let mut mesh_shadings = HashMap::new();
        let mut mesh_masks = HashMap::new();
        let mut mesh_index = 0;
        for group in &mesh_groups {
            let Some(mesh) = native_mesh_fill(group) else {
                continue;
            };
            let (model, colorspace) =
                self.shading_color_model(mesh.points.iter().map(|point| point.color.clone()));
            let Some((dict, data)) = build_mesh_shading(mesh, &model, &colorspace) else {
                continue;
            };
            let varying_alpha = mesh_uniform_alpha(mesh).is_none();
            let mut mask_name = None;
            if varying_alpha {
                let Some((alpha_dict, alpha_data)) = build_mesh_alpha_shading(mesh) else {
                    continue;
                };
                let Some((_, bounds)) = mesh_shading_geometry(mesh) else {
                    continue;
                };
                let alpha_name = format!("MhA{mesh_index}");
                let alpha_object = self.writer.stream(&alpha_dict, &deflate(&alpha_data)?);
                let mask_bounds = expand_rect(bounds, 1.0);
                let mask_dict = format!(
                    "/Type /XObject /Subtype /Form /FormType 1 /BBox [{} {} {} {}] /Group << /S /Transparency /CS /DeviceGray /I true >> /Resources << /Shading << /{alpha_name} {alpha_object} 0 R >> >> /Filter /FlateDecode",
                    number(mask_bounds.x),
                    number(mask_bounds.y),
                    number(mask_bounds.right()),
                    number(mask_bounds.bottom()),
                );
                let mask_content = format!("/{alpha_name} sh\n");
                let mask_object = self
                    .writer
                    .stream(&mask_dict, &deflate(mask_content.as_bytes())?);
                let resource = format!("MS{mesh_index}");
                let ext = self.writer.add(
                    format!(
                        "<< /Type /ExtGState /SMask << /S /Luminosity /G {mask_object} 0 R >> >>"
                    )
                    .into_bytes(),
                );
                ext_gstates.push_str(&format!("/{resource} {ext} 0 R "));
                mask_name = Some(resource);
            }
            let name = format!("Mh{mesh_index}");
            let object = self.writer.stream(&dict, &deflate(&data)?);
            shadings.push_str(&format!("/{name} {object} 0 R "));
            let key = group_key(group);
            mesh_shadings.insert(key, name);
            if let Some(mask) = mask_name {
                mesh_masks.insert(key, mask);
            }
            mesh_index += 1;
        }
        let mut collected_color_spaces = HashSet::new();
        collect_color_sources(&scene.root, &mut collected_color_spaces);
        let mut ordered_color_spaces = collected_color_spaces.into_iter().collect::<Vec<_>>();
        ordered_color_spaces.sort_by_key(|space| format!("{space:?}"));
        let mut color_spaces = HashMap::new();
        let mut color_space_resources = String::new();
        for (index, space) in ordered_color_spaces.into_iter().enumerate() {
            let Some(body) = self.pdf_color_space_body(&space) else {
                continue;
            };
            let name = format!("CS{index}");
            color_space_resources.push_str(&format!("/{name} {body} "));
            color_spaces.insert(space, name);
        }
        let content_resources = ContentResources {
            images: &images,
            gradients: &gradients,
            fonts: &fonts,
            alphas: &alphas,
            blends: &blends,
            optional_content: &optional_content,
            hidden_optional_content: &hidden_optional_content,
            forms: &forms,
            patterns: &patterns,
            mesh_shadings: &mesh_shadings,
            mesh_masks: &mesh_masks,
            color_spaces: &color_spaces,
            native_annotations: &native_annotation_keys,
        };
        let mut built_forms = Vec::with_capacity(form_groups.len());
        for form in &form_groups {
            let mut builder = ContentBuilder::new(&content_resources);
            builder.group_contents_at(form.group, form.content_opacity, false);
            let content = builder.into_bytes();
            let bounds = group_element_bounds(form.group)
                .map(|bounds| expand_rect(bounds, 1.0))
                .unwrap_or_else(|| {
                    Rect::new(
                        0.0,
                        0.0,
                        scene.size.width.max(1.0),
                        scene.size.height.max(1.0),
                    )
                });
            built_forms.push(BuiltForm {
                name: form.name.clone(),
                content,
                bounds,
                isolated: form.group.isolated,
                knockout: form.group.knockout,
            });
        }
        for mask in &masks {
            let Some(mask_form) = forms.get(&group_key(mask.mask_group)) else {
                continue;
            };
            // Soft masks are defined in the masked group's local space. The SMask form is
            // painted in the parent space, so apply the owner transform before invoking the
            // mask group form.
            let mut builder = ContentBuilder::new(&content_resources);
            builder.raw("q\n");
            builder.matrix(mask.owner_transform);
            builder.form_invocation(mask_form);
            builder.raw("Q\n");
            let content = builder.into_bytes();
            let bounds = group_element_bounds(mask.mask_group)
                .map(|bounds| mask.owner_transform.transform_rect(bounds))
                .map(|bounds| expand_rect(bounds, 1.0))
                .unwrap_or_else(|| {
                    Rect::new(
                        0.0,
                        0.0,
                        scene.size.width.max(1.0),
                        scene.size.height.max(1.0),
                    )
                });
            let dict = format!(
                "/Type /XObject /Subtype /Form /FormType 1 /BBox [{} {} {} {}] /Group << /S /Transparency /CS /DeviceRGB /I true >> /Filter /FlateDecode",
                number(bounds.x),
                number(bounds.y),
                number(bounds.right()),
                number(bounds.bottom()),
            );
            let object = self.writer.stream(&dict, &deflate(&content)?);
            let mode = match mask.mode {
                SoftMaskMode::Alpha => "Alpha",
                SoftMaskMode::Luminosity => "Luminosity",
            };
            let mut smask = format!("/S /{mode} /G {object} 0 R");
            if mask.mode == SoftMaskMode::Luminosity
                && let Some(backdrop) = mask.backdrop.clone()
            {
                smask.push_str(&format!(
                    " /BC [{} {} {}]",
                    rgb_number(backdrop.r),
                    rgb_number(backdrop.g),
                    rgb_number(backdrop.b)
                ));
            }
            if let Some(transfer) = mask
                .transfer
                .as_ref()
                .filter(|table| table.len() == 256)
                .filter(|table| {
                    table
                        .iter()
                        .enumerate()
                        .any(|(index, value)| usize::from(*value) != index)
                })
            {
                let function = self.writer.stream(
                    "/FunctionType 0 /Domain [0 1] /Range [0 1] /Size [256] /BitsPerSample 8 /Encode [0 255] /Decode [0 1] /Filter /FlateDecode",
                    &deflate(transfer)?,
                );
                smask.push_str(&format!(" /TR {function} 0 R"));
            }
            let ext = self
                .writer
                .add(format!("<< /Type /ExtGState /SMask << {smask} >> >>").into_bytes());
            ext_gstates.push_str(&format!("/{} {ext} 0 R ", mask.name));
        }
        let mut pattern_resources = String::new();
        for group in &pattern_groups {
            let Some(name) = patterns.get(&group_key(group)) else {
                continue;
            };
            let (content, dict) = if let Some(tiling) = &group.tiling {
                let mut builder = ContentBuilder::new(&content_resources);
                builder.raw("q\n");
                builder.elements(&tiling.children, 1.0);
                builder.raw("Q\n");
                let content = builder.into_bytes();
                let bounds = tiling.bbox.unwrap_or_else(|| {
                    Rect::new(
                        0.0,
                        0.0,
                        tiling.cell_width.max(1.0),
                        tiling.cell_height.max(1.0),
                    )
                });
                let mut dict = format!(
                    "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType {} /BBox [{} {} {} {}] /XStep {} /YStep {} /Matrix [{} {} {} {} {} {}]",
                    tiling.tiling_type,
                    number(bounds.x),
                    number(bounds.y),
                    number(bounds.right()),
                    number(bounds.bottom()),
                    number(tiling.cell_width),
                    number(tiling.cell_height),
                    matrix_number(tiling.transform.a),
                    matrix_number(tiling.transform.b),
                    matrix_number(tiling.transform.c),
                    matrix_number(tiling.transform.d),
                    matrix_number(tiling.transform.e),
                    matrix_number(tiling.transform.f),
                );
                if tiling.isolated {
                    dict.push_str(" /Group << /S /Transparency /CS /DeviceRGB /I true >>");
                }
                dict.push_str(" /Filter /FlateDecode");
                (content, dict)
            } else if let Some(pattern) = native_pattern_fill(group) {
                let mut builder = ContentBuilder::new(&content_resources);
                builder.raw("q\n");
                let tile_path = Rect::new(0.0, 0.0, pattern.width, pattern.height).to_path();
                for (x, y, mirror_x, mirror_y) in pattern_reflection_tiles(pattern) {
                    builder.raw("q\n");
                    let transform = if mirror_x || mirror_y {
                        Matrix::scale(
                            if mirror_x { -1.0 } else { 1.0 },
                            if mirror_y { -1.0 } else { 1.0 },
                        )
                        .then(Matrix::translate(
                            x + if mirror_x { pattern.width } else { 0.0 },
                            y + if mirror_y { pattern.height } else { 0.0 },
                        ))
                    } else {
                        Matrix::translate(x, y)
                    };
                    builder.matrix(transform);
                    builder.path(&tile_path);
                    builder.raw("W n\n");
                    builder.elements(&pattern.children, 1.0);
                    builder.raw("Q\n");
                }
                builder.raw("Q\n");
                let content = builder.into_bytes();
                let base_matrix = pattern.transform.unwrap_or(Matrix::IDENTITY);
                let matrix = pattern.origin_offset.map_or(base_matrix, |origin| {
                    Matrix::translate(origin.x, origin.y).then(base_matrix)
                });
                let (bbox_width, bbox_height, x_step, y_step) =
                    pattern_reflection_geometry(pattern);
                let dict = format!(
                    "/Type /Pattern /PatternType 1 /PaintType 1 /TilingType 1 /BBox [0 0 {} {}] /XStep {} /YStep {} /Matrix [{} {} {} {} {} {}] /Filter /FlateDecode",
                    number(bbox_width),
                    number(bbox_height),
                    number(x_step),
                    number(y_step),
                    matrix_number(matrix.a),
                    matrix_number(matrix.b),
                    matrix_number(matrix.c),
                    matrix_number(matrix.d),
                    matrix_number(matrix.e),
                    matrix_number(matrix.f),
                );
                (content, dict)
            } else {
                continue;
            };
            let object = self.writer.stream(&dict, &deflate(&content)?);
            pattern_resources.push_str(&format!("/{name} {object} 0 R "));
        }
        for form in &built_forms {
            let group = transparency_group_entry(form.isolated, form.knockout);
            let dict = format!(
                "/Type /XObject /Subtype /Form /FormType 1 /BBox [{} {} {} {}] {group} /Filter /FlateDecode",
                number(form.bounds.x),
                number(form.bounds.y),
                number(form.bounds.right()),
                number(form.bounds.bottom()),
            );
            let object = self.writer.stream(&dict, &deflate(&form.content)?);
            xobjects.push_str(&format!("/{} {object} 0 R ", form.name));
        }

        let mut resources = Vec::new();
        if !xobjects.is_empty() {
            resources.push(format!("/XObject << {} >>", xobjects.trim_end()));
        }
        if !shadings.is_empty() {
            resources.push(format!("/Shading << {} >>", shadings.trim_end()));
        }
        if !font_resources.is_empty() {
            resources.push(format!("/Font << {} >>", font_resources.trim_end()));
        }
        if !ext_gstates.is_empty() {
            resources.push(format!("/ExtGState << {} >>", ext_gstates.trim_end()));
        }
        if !optional_properties.is_empty() {
            resources.push(format!(
                "/Properties << {} >>",
                optional_properties.trim_end()
            ));
        }
        if !pattern_resources.is_empty() {
            resources.push(format!("/Pattern << {} >>", pattern_resources.trim_end()));
        }
        if !color_space_resources.is_empty() {
            resources.push(format!(
                "/ColorSpace << {} >>",
                color_space_resources.trim_end()
            ));
        }
        let resources = resources.join(" ");

        let mut page_annotations = Vec::with_capacity(native_annotations.len());
        for (_, annotation, transform) in &native_annotations {
            let has_appearance =
                annotation.info.has_appearance || !annotation.appearance.children.is_empty();
            let mut element = (*annotation).clone();
            let local_rect = Rect::new(
                0.0,
                0.0,
                annotation.info.rect.width,
                annotation.info.rect.height,
            );
            let transformed = transform.transform_rect(local_rect);
            if !(transformed.x.is_finite()
                && transformed.y.is_finite()
                && transformed.width.is_finite()
                && transformed.height.is_finite()
                && transformed.width > 0.0
                && transformed.height > 0.0)
            {
                continue;
            }
            element.info.rect = transformed;
            let appearance = if has_appearance {
                let width = transformed.width * MM_TO_PT;
                let height = transformed.height * MM_TO_PT;
                let mut builder = ContentBuilder::new(&content_resources);
                let local = Matrix::translate(-transformed.x, -transformed.y).then(*transform);
                let matrix = local.then(Matrix::new(MM_TO_PT, 0.0, 0.0, -MM_TO_PT, 0.0, height));
                builder.raw("q\n");
                builder.matrix(matrix);
                builder.group(&element.appearance, 1.0);
                builder.raw("Q\n");
                let content = builder.into_bytes();
                let dict = format!(
                    "/Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 {} {}] /Resources << {} >> /Filter /FlateDecode",
                    number(width),
                    number(height),
                    resources
                );
                Some(self.writer.stream(&dict, &deflate(&content)?))
            } else {
                None
            };
            page_annotations.push(PdfAnnotation {
                element,
                appearance,
            });
        }

        let mut content = ContentBuilder::new(&content_resources);
        content.raw(&format!("q\n{scale} 0 0 -{scale} 0 {height} cm\n"));
        content.group(&scene.root, 1.0);
        content.raw("Q\n");
        let content = self
            .writer
            .stream("/Filter /FlateDecode", &deflate(&content.into_bytes())?);
        self.pages.push(PdfPage {
            width,
            height,
            content,
            resources,
            links: Vec::new(),
            label: None,
            annotations: page_annotations,
        });
        Ok(())
    }

    /// Current page count.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Writes AcroForm field and widget objects, returning the AcroForm object id.
    fn write_acroform(&mut self, page_ids: &[u32], page_annots: &mut [Vec<u32>]) -> Option<u32> {
        if self.form_fields.is_empty() {
            return None;
        }
        let mut field_ids = Vec::new();
        let mut field_by_name = HashMap::new();
        let mut appearance_font = None;
        let mut appearance_missing = false;
        let mut appearance_count = 0usize;
        for field in &self.form_fields {
            let field_id = self.writer.placeholder();
            let mut widget_ids = Vec::new();
            for widget in &field.widgets {
                let Some(page_index) = widget.page else {
                    continue;
                };
                let Some(page_id) = page_ids.get(page_index).copied() else {
                    continue;
                };
                let Some(page_height) = self.pages.get(page_index).map(|page| page.height) else {
                    continue;
                };
                let rect = widget.rect;
                let x0 = rect.x * MM_TO_PT;
                let x1 = (rect.x + rect.width) * MM_TO_PT;
                let y0 = page_height - (rect.y + rect.height) * MM_TO_PT;
                let y1 = page_height - rect.y * MM_TO_PT;
                if ![x0, x1, y0, y1].iter().all(|value| value.is_finite()) {
                    continue;
                }
                let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
                let (y0, y1) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
                let appearance = form_widget_appearance(
                    &mut self.writer,
                    field,
                    widget,
                    x1 - x0,
                    y1 - y0,
                    &mut appearance_font,
                );
                let mut dict = format!(
                    "<< /Type /Annot /Subtype /Widget /Rect [{} {} {} {}] /P {page_id} 0 R /Parent {field_id} 0 R",
                    number(x0),
                    number(y0),
                    number(x1),
                    number(y1)
                );
                if let Some(flags) = widget.flags {
                    dict.push_str(&format!(" /F {flags}"));
                }
                if let Some(appearance) = appearance {
                    if !appearance.dict.is_empty() {
                        dict.push(' ');
                        dict.push_str(&appearance.dict);
                    }
                    if let Some(state) = appearance.state.as_deref() {
                        dict.push_str(&format!(" /AS {}", pdf_name(state)));
                    }
                    appearance_count += 1;
                } else {
                    appearance_missing = true;
                    if let Some(state) = widget
                        .appearance_state
                        .as_deref()
                        .map(str::trim)
                        .filter(|state| !state.is_empty())
                    {
                        dict.push_str(&format!(" /AS {}", pdf_name(state)));
                    }
                }
                let mut mk = String::new();
                if widget.rotation != 0 {
                    mk.push_str(&format!(" /R {}", widget.rotation));
                }
                if let Some(color) = widget.background_color.clone() {
                    mk.push_str(&format!(
                        " /BG [{} {} {}]",
                        rgb_number(color.r),
                        rgb_number(color.g),
                        rgb_number(color.b)
                    ));
                }
                if let Some(color) = widget.border_color.clone() {
                    mk.push_str(&format!(
                        " /BC [{} {} {}]",
                        rgb_number(color.r),
                        rgb_number(color.g),
                        rgb_number(color.b)
                    ));
                }
                if let Some(caption) = widget
                    .caption
                    .as_deref()
                    .map(str::trim)
                    .filter(|caption| !caption.is_empty())
                {
                    mk.push_str(&format!(" /CA {}", pdf_text_string(caption)));
                }
                if let Some(icon) = widget
                    .icon
                    .as_deref()
                    .map(str::trim)
                    .filter(|icon| !icon.is_empty())
                {
                    mk.push_str(&format!(" /I {}", pdf_name(icon)));
                }
                if !mk.is_empty() {
                    dict.push_str(&format!(" /MK <<{mk} >>"));
                }
                dict.push_str(" >>");
                let widget_id = self.writer.placeholder();
                self.writer.set(widget_id, dict.into_bytes());
                widget_ids.push(widget_id);
                if let Some(annots) = page_annots.get_mut(page_index) {
                    annots.push(widget_id);
                }
            }

            let mut body = String::from("<<");
            if let Some(kind) = field
                .kind
                .as_deref()
                .map(str::trim)
                .filter(|kind| !kind.is_empty())
            {
                body.push_str(&format!(" /FT {}", pdf_name(kind)));
            }
            if !field.name.trim().is_empty() {
                body.push_str(&format!(" /T {}", pdf_text_string(field.name.trim())));
            }
            if field.flags != 0 {
                body.push_str(&format!(" /Ff {}", field.flags));
            }
            for (key, value) in [
                ("/TU", field.tooltip.as_deref()),
                ("/TM", field.mapping_name.as_deref()),
                ("/RV", field.rich_text.as_deref()),
                ("/DS", field.default_style.as_deref()),
                ("/DA", field.default_appearance.as_deref()),
            ] {
                if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
                    body.push_str(&format!(" {key} {}", pdf_text_string(value)));
                }
            }
            if field.default_appearance.is_none()
                && appearance_font.is_some()
                && matches!(
                    field.kind.as_deref().map(str::trim),
                    Some("Tx") | Some("Ch")
                )
            {
                body.push_str(" /DA (/Helv 12 Tf 0 g)");
            }
            for (key, value) in [
                ("/V", field.value.as_deref()),
                ("/DV", field.default_value.as_deref()),
            ] {
                if let Some(value) = value {
                    body.push_str(&format!(
                        " {key} {}",
                        pdf_form_value(field.kind.as_deref(), value)
                    ));
                }
            }
            if let Some(quadding) = field.quadding {
                body.push_str(&format!(" /Q {quadding}"));
            }
            if let Some(max_length) = field.max_length {
                body.push_str(&format!(" /MaxLen {max_length}"));
            }
            if !field.options.is_empty() {
                let options = field
                    .options
                    .iter()
                    .enumerate()
                    .map(|(index, display)| {
                        let export = field
                            .option_exports
                            .get(index)
                            .map(String::as_str)
                            .unwrap_or(display);
                        if export == display {
                            pdf_text_string(display)
                        } else {
                            format!("[{} {}]", pdf_text_string(export), pdf_text_string(display))
                        }
                    })
                    .collect::<Vec<_>>();
                body.push_str(&format!(" /Opt [{}]", options.join(" ")));
            }
            if !field.selected_indices.is_empty() {
                let indices = field
                    .selected_indices
                    .iter()
                    .map(i64::to_string)
                    .collect::<Vec<_>>();
                body.push_str(&format!(" /I [{}]", indices.join(" ")));
            }
            if !widget_ids.is_empty() {
                let kids = widget_ids
                    .iter()
                    .map(|id| format!("{id} 0 R"))
                    .collect::<Vec<_>>();
                body.push_str(&format!(" /Kids [{}]", kids.join(" ")));
            }
            body.push_str(" >>");
            self.writer.set(field_id, body.into_bytes());
            field_ids.push(field_id);
            field_by_name.insert(field.name.trim().to_owned(), field_id);
        }

        let have_appearance = appearance_count > 0 && !appearance_missing;
        let mut form = format!(
            "<< /Fields [{}]",
            field_ids
                .iter()
                .map(|id| format!("{id} 0 R"))
                .collect::<Vec<_>>()
                .join(" ")
        );
        if !have_appearance && (appearance_missing || self.acroform.need_appearances) {
            form.push_str(" /NeedAppearances true");
        }
        if let Some(font) = appearance_font {
            form.push_str(&format!(" /DR << /Font << /Helv {font} 0 R >> >>"));
        }
        if self.acroform.signature_flags != 0 {
            form.push_str(&format!(" /SigFlags {}", self.acroform.signature_flags));
        }
        let order = self
            .acroform
            .calculation_order
            .iter()
            .filter_map(|name| field_by_name.get(name.trim()))
            .map(|id| format!("{id} 0 R"))
            .collect::<Vec<_>>();
        if !order.is_empty() {
            form.push_str(&format!(" /CO [{}]", order.join(" ")));
        }
        form.push_str(" >>");
        Some(self.writer.add(form.into_bytes()))
    }

    /// Finishes the PDF and returns its bytes.
    pub fn finish(mut self) -> Result<Vec<u8>, PdfError> {
        self.subset_fonts()?;
        self.write_to_unicode()?;
        validate_outline(&self.outlines, self.pages.len())?;
        let pages_id = self.writer.placeholder();
        let mut page_ids = Vec::with_capacity(self.pages.len());
        for _ in &self.pages {
            page_ids.push(self.writer.placeholder());
        }

        // Link annotations reference page objects for internal destinations, so create them
        // after the page IDs are known and before the page dictionaries are written.
        let mut page_annots = Vec::with_capacity(self.pages.len());
        for (index, page) in self.pages.iter().enumerate() {
            let mut annots = Vec::new();
            for link in &page.links {
                if let Some(annotation) =
                    write_link_annotation(&mut self.writer, page, link, &page_ids)
                {
                    annots.push(annotation);
                }
            }
            for annotation in &page.annotations {
                if let Some(object) = write_annotation(
                    &mut self.writer,
                    page,
                    annotation,
                    page_ids[index],
                    &page_ids,
                ) {
                    annots.push(object);
                }
            }
            page_annots.push(annots);
        }

        // Form widgets are created from AcroForm metadata and replace native Widget
        // annotation elements collected from page content.
        let acroform_id = self.write_acroform(&page_ids, &mut page_annots);

        let mut kids = String::new();
        for (index, page) in self.pages.iter().enumerate() {
            let mut dict = format!(
                "<< /Type /Page /Parent {pages_id} 0 R /MediaBox [0 0 {} {}] /Contents {} 0 R /Resources << {} >>",
                number(page.width),
                number(page.height),
                page.content,
                page.resources
            );
            let annots = &page_annots[index];
            if !annots.is_empty() {
                dict.push_str(" /Annots [");
                for annotation in annots {
                    dict.push_str(&format!("{annotation} 0 R "));
                }
                dict.push(']');
            }
            dict.push_str(" >>");
            self.writer.set(page_ids[index], dict.into_bytes());
            kids.push_str(&format!("{} 0 R ", page_ids[index]));
        }
        self.writer.set(
            pages_id,
            format!(
                "<< /Type /Pages /Kids [{}] /Count {} >>",
                kids.trim_end(),
                self.pages.len()
            )
            .into_bytes(),
        );

        let outlines_id = if self.outlines.is_empty() {
            None
        } else {
            let tree = std::mem::take(&mut self.outlines);
            let root = self.writer.placeholder();
            let ids = self.allocate_outline_ids(&tree);
            let heights = self
                .pages
                .iter()
                .map(|page| page.height)
                .collect::<Vec<_>>();
            let (first, last, count) =
                self.write_outline_nodes(&tree, &ids, root, &page_ids, &heights);
            self.writer.set(
                root,
                format!("<< /Type /Outlines /First {first} 0 R /Last {last} 0 R /Count {count} >>")
                    .into_bytes(),
            );
            Some(root)
        };

        let mut attachment_entries = String::new();
        if !self.attachments.is_empty() {
            let mut attachments = std::mem::take(&mut self.attachments);
            attachments.sort_by(|left, right| {
                left.info
                    .name
                    .cmp(&right.info.name)
                    .then_with(|| left.info.id.cmp(&right.info.id))
            });
            let mut used_keys = HashSet::new();
            for attachment in &attachments {
                let display_name = &attachment.info.name;
                let mut tree_key = display_name.clone();
                let mut suffix = 1;
                while !used_keys.insert(tree_key.clone()) {
                    tree_key = format!("{display_name} ({suffix})");
                    suffix += 1;
                }
                let mut params = format!("<< /Size {}", attachment.bytes.len());
                if let Some(created) = attachment.info.created {
                    params.push_str(&format!(" /CreationDate ({})", pdf_date(created)));
                }
                params.push_str(" >>");
                let mut dict = format!("/Type /EmbeddedFile /Params {params}");
                if let Some(format) = attachment
                    .info
                    .format
                    .as_deref()
                    .map(str::trim)
                    .filter(|format| !format.is_empty())
                {
                    dict.push_str(&format!(" /Subtype {}", pdf_name(format)));
                }
                dict.push_str(" /Filter /FlateDecode");
                let stream = self.writer.stream(&dict, &deflate(&attachment.bytes)?);
                let name = pdf_text_string(display_name);
                let spec = self.writer.add(
                    format!(
                        "<< /Type /Filespec /F {name} /UF {name} /EF << /F {stream} 0 R >> /Params {params} >>"
                    )
                    .into_bytes(),
                );
                attachment_entries.push_str(&format!("{} {spec} 0 R ", pdf_text_string(&tree_key)));
            }
        }

        let mut label_entries = String::new();
        let mut in_label = false;
        for (index, page) in self.pages.iter().enumerate() {
            if let Some(label) = page.label.as_deref() {
                label_entries.push_str(&format!("{index} << /P {} >> ", pdf_text_string(label)));
                in_label = true;
            } else if in_label {
                label_entries.push_str(&format!("{index} << /S /D /St {} >> ", index + 1));
                in_label = false;
            }
        }

        let info_id = self.metadata_info();
        let mut catalog = format!("<< /Type /Catalog /Pages {pages_id} 0 R");
        if let Some(outlines) = outlines_id {
            catalog.push_str(&format!(" /Outlines {outlines} 0 R /PageMode /UseOutlines"));
        }
        if !self.ocg_order.is_empty() {
            let references = self
                .ocg_order
                .iter()
                .filter_map(|name| self.ocg_objects.get(name))
                .map(|id| format!("{id} 0 R"))
                .collect::<Vec<_>>();
            let all_references = references.join(" ");
            let mut on = Vec::new();
            let mut off = Vec::new();
            let mut locked = Vec::new();
            for name in &self.ocg_order {
                let Some(id) = self.ocg_objects.get(name) else {
                    continue;
                };
                let reference = format!("{id} 0 R");
                let group = self
                    .optional_content_groups
                    .iter()
                    .find(|group| group.name == *name);
                if group.is_none_or(|group| group.visible) {
                    on.push(reference.clone());
                } else {
                    off.push(reference.clone());
                }
                if group.is_some_and(|group| group.locked) {
                    locked.push(reference);
                }
            }
            let references_for = |names: &[String]| {
                names
                    .iter()
                    .filter_map(|name| self.ocg_objects.get(name))
                    .map(|id| format!("{id} 0 R"))
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let rbgroups_for = |groups: &[Vec<String>]| {
                groups
                    .iter()
                    .filter_map(|group| {
                        let count = group
                            .iter()
                            .filter(|name| self.ocg_objects.contains_key(*name))
                            .count();
                        let references = references_for(group);
                        (count >= 2).then(|| format!("[{references}]"))
                    })
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let mut default_config = format!(
                "/Name (Default) /Order [{all_references}] /ON [{}] /OFF [{}]",
                on.join(" "),
                off.join(" ")
            );
            if !locked.is_empty() {
                default_config.push_str(&format!(" /Locked [{}]", locked.join(" ")));
            }
            let rbgroups = rbgroups_for(&self.optional_content_properties.rbgroups);
            if !rbgroups.is_empty() {
                default_config.push_str(&format!(" /RBGroups [{rbgroups}]"));
            }
            if let Some(list_mode) = self
                .optional_content_properties
                .list_mode
                .as_deref()
                .map(str::trim)
                .filter(|mode| !mode.is_empty())
            {
                default_config.push_str(&format!(" /ListMode {}", pdf_name(list_mode)));
            }
            let mut configurations = Vec::new();
            for configuration in &self.optional_content_configurations {
                let mut body = String::new();
                if let Some(name) = configuration
                    .name
                    .as_deref()
                    .filter(|name| !name.is_empty())
                {
                    body.push_str(&format!(" /Name {}", pdf_text_string(name)));
                }
                if let Some(base_state) = configuration
                    .base_state
                    .as_deref()
                    .map(str::trim)
                    .filter(|state| !state.is_empty())
                {
                    body.push_str(&format!(" /BaseState {}", pdf_name(base_state)));
                }
                if !configuration.on.is_empty() {
                    body.push_str(&format!(" /ON [{}]", references_for(&configuration.on)));
                }
                if !configuration.off.is_empty() {
                    body.push_str(&format!(" /OFF [{}]", references_for(&configuration.off)));
                }
                if !configuration.order.is_empty() {
                    body.push_str(&format!(
                        " /Order [{}]",
                        references_for(&configuration.order)
                    ));
                }
                if !configuration.locked.is_empty() {
                    body.push_str(&format!(
                        " /Locked [{}]",
                        references_for(&configuration.locked)
                    ));
                }
                let rbgroups = rbgroups_for(&configuration.rbgroups);
                if !rbgroups.is_empty() {
                    body.push_str(&format!(" /RBGroups [{rbgroups}]"));
                }
                if let Some(list_mode) = configuration
                    .list_mode
                    .as_deref()
                    .map(str::trim)
                    .filter(|mode| !mode.is_empty())
                {
                    body.push_str(&format!(" /ListMode {}", pdf_name(list_mode)));
                }
                configurations.push(format!("<<{body} >>"));
            }
            let mut properties =
                format!(" /OCProperties << /OCGs [{all_references}] /D << {default_config} >>");
            if !configurations.is_empty() {
                properties.push_str(&format!(" /Configs [{}]", configurations.join(" ")));
            }
            properties.push_str(" >>");
            catalog.push_str(&properties);
        }
        if !attachment_entries.is_empty() {
            catalog.push_str(&format!(
                " /Names << /EmbeddedFiles << /Names [{}] >> >>",
                attachment_entries.trim_end()
            ));
        }
        if !label_entries.is_empty() {
            catalog.push_str(&format!(
                " /PageLabels << /Nums [{}] >>",
                label_entries.trim_end()
            ));
        }
        if let Some(language) = self
            .metadata
            .language
            .as_deref()
            .map(str::trim)
            .filter(|language| !language.is_empty())
        {
            catalog.push_str(&format!(" /Lang {}", pdf_text_string(language)));
        }
        let mut output_intents = Vec::new();
        for intent in &self.output_intents {
            let mut body = String::from("/Type /OutputIntent");
            if let Some(subtype) = intent
                .subtype
                .as_deref()
                .map(str::trim)
                .filter(|subtype| !subtype.is_empty())
            {
                body.push_str(&format!(" /S {}", pdf_name(subtype)));
            }
            let mut text = |key: &str, value: Option<&str>| {
                if let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) {
                    body.push_str(&format!(" {key} {}", pdf_text_string(value)));
                }
            };
            text(
                "/OutputConditionIdentifier",
                intent.output_condition_identifier.as_deref(),
            );
            text("/OutputCondition", intent.output_condition.as_deref());
            text("/RegistryName", intent.registry_name.as_deref());
            text("/Info", intent.info.as_deref());
            drop(text);
            if let Some(profile) = intent.profile.as_deref() {
                let components = icc_profile_components(profile);
                let dict = format!("/N {components} /Filter /FlateDecode");
                let object = self.writer.stream(&dict, &deflate(profile)?);
                body.push_str(&format!(" /DestOutputProfile {object} 0 R"));
            }
            output_intents.push(format!("<<{body} >>"));
        }
        if !output_intents.is_empty() {
            catalog.push_str(&format!(" /OutputIntents [{}]", output_intents.join(" ")));
        }
        if let Some(acroform) = acroform_id {
            catalog.push_str(&format!(" /AcroForm {acroform} 0 R"));
        }
        catalog.push_str(" >>");
        let catalog_id = self.writer.add(catalog.into_bytes());
        Ok(self.writer.finish(catalog_id, info_id))
    }

    /// Pre-allocates an object number for every node in the outline tree.
    fn allocate_outline_ids(&mut self, nodes: &[PdfOutline]) -> Vec<OutlineIds> {
        nodes
            .iter()
            .map(|node| OutlineIds {
                id: self.writer.placeholder(),
                children: self.allocate_outline_ids(&node.children),
            })
            .collect()
    }

    /// Recursively writes the outline nodes, returning (first item, last item, total visible children).
    fn write_outline_nodes(
        &mut self,
        nodes: &[PdfOutline],
        ids: &[OutlineIds],
        parent: u32,
        page_ids: &[u32],
        heights: &[f64],
    ) -> (u32, u32, usize) {
        let mut descendants = 0;
        for (index, node) in nodes.iter().enumerate() {
            let id = ids[index].id;
            let mut body = format!(
                "<< /Title {} /Parent {parent} 0 R",
                pdf_text_string(&node.title)
            );
            if index > 0 {
                body.push_str(&format!(" /Prev {} 0 R", ids[index - 1].id));
            }
            if let Some(next) = ids.get(index + 1) {
                body.push_str(&format!(" /Next {} 0 R", next.id));
            }
            if !node.children.is_empty() {
                let (first, last, count) = self.write_outline_nodes(
                    &node.children,
                    &ids[index].children,
                    id,
                    page_ids,
                    heights,
                );
                body.push_str(&format!(
                    " /First {first} 0 R /Last {last} 0 R /Count {count}"
                ));
                descendants += count + 1;
            }
            let page_id = page_ids.get(node.page).copied().unwrap_or(1);
            let height = heights.get(node.page).copied().unwrap_or(0.0);
            // The IR origin is at the top-left, while PDF's Y axis points up.
            let top = (height - node.point.y * MM_TO_PT).clamp(0.0, height.max(0.0));
            body.push_str(&format!(
                " /Dest [{page_id} 0 R /XYZ {} {} null] >>",
                number(node.point.x * MM_TO_PT),
                number(top)
            ));
            self.writer.set(id, body.into_bytes());
        }
        (ids[0].id, ids[ids.len() - 1].id, descendants)
    }

    fn subset_fonts(&mut self) -> Result<(), PdfError> {
        let tasks = self
            .font_cache
            .iter()
            .filter_map(|(id, resource)| {
                let file = resource.file?;
                let font = self.font_assets.get(id)?;
                let glyphs = self.font_glyphs.get(id)?;
                Some((file, Arc::clone(font), glyphs.clone()))
            })
            .collect::<Vec<_>>();
        for (file, font, glyphs) in tasks {
            if glyphs.is_empty() {
                continue;
            }
            let Some(data) = subset_truetype(font.data(), font.face_index(), &glyphs) else {
                continue;
            };
            let compressed = deflate(&data)?;
            self.writer.replace_stream(
                file,
                &format!("/Filter /FlateDecode /Length1 {}", data.len()),
                &compressed,
            );
        }
        Ok(())
    }

    fn write_to_unicode(&mut self) -> Result<(), PdfError> {
        let tasks = self
            .font_cache
            .iter()
            .filter_map(|(id, resource)| {
                if !resource.embedded {
                    return None;
                }
                let font = self.font_assets.get(id)?;
                let glyphs = self.font_glyphs.get(id)?;
                Some((resource.clone(), Arc::clone(font), glyphs.clone()))
            })
            .collect::<Vec<_>>();
        for (resource, font, glyphs) in tasks {
            let Some(cmap) = build_to_unicode(&font, &glyphs) else {
                continue;
            };
            let stream = self.writer.stream("", cmap.as_bytes());
            self.writer.set(
                resource.object,
                format!(
                    "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /Identity-H /DescendantFonts [{} 0 R] /ToUnicode {stream} 0 R >>",
                    resource.name, resource.cid
                )
                .into_bytes(),
            );
        }
        Ok(())
    }

    fn metadata_info(&mut self) -> Option<u32> {
        let entries = [
            ("Title", self.metadata.title.as_deref()),
            ("Author", self.metadata.author.as_deref()),
            ("Subject", self.metadata.subject.as_deref()),
            ("Keywords", self.metadata.keywords.as_deref()),
            ("Creator", self.metadata.creator.as_deref()),
            ("Producer", self.metadata.producer.as_deref()),
        ];
        let mut body = String::new();
        for (key, value) in entries {
            if let Some(value) = value.filter(|value| !value.is_empty()) {
                body.push_str(&format!(" /{key} {}", pdf_text_string(value)));
            }
        }
        if let Some(created) = self.metadata.created {
            body.push_str(&format!(" /CreationDate ({})", pdf_date(created)));
        }
        if let Some(modified) = self.metadata.modified {
            body.push_str(&format!(" /ModDate ({})", pdf_date(modified)));
        }
        if body.is_empty() {
            None
        } else {
            Some(self.writer.add(format!("<<{body} >>").into_bytes()))
        }
    }

    fn embed_ext_gstate(&mut self, alpha: u8) -> u32 {
        let value = number(f64::from(alpha) / 255.0);
        self.writer
            .add(format!("<< /Type /ExtGState /ca {value} /CA {value} >>").into_bytes())
    }

    fn ensure_ocg(&mut self, name: &str) -> u32 {
        if let Some(id) = self.ocg_objects.get(name) {
            return *id;
        }
        let mut object = format!("<< /Type /OCG /Name {}", pdf_text_string(name));
        if let Some(intents) = self.ocg_intents.get(name) {
            let intents = intents
                .iter()
                .map(|intent| intent.trim())
                .filter(|intent| !intent.is_empty())
                .map(pdf_name)
                .collect::<Vec<_>>();
            if !intents.is_empty() {
                object.push_str(&format!(" /Intent [{}]", intents.join(" ")));
            }
        }
        if let Some(usage) = self
            .ocg_usage
            .get(name)
            .and_then(optional_content_usage_entry)
        {
            object.push_str(&usage);
        }
        object.push_str(" >>");
        let id = self.writer.add(object.into_bytes());
        self.ocg_objects.insert(name.to_owned(), id);
        self.ocg_order.push(name.to_owned());
        id
    }

    fn ensure_ocg_membership(&mut self, groups: &[String], hidden: bool) -> u32 {
        let key = (groups.to_vec(), hidden);
        if let Some(id) = self.ocg_memberships.get(&key) {
            return *id;
        }
        let ids = groups
            .iter()
            .map(|name| self.ensure_ocg(name))
            .collect::<Vec<_>>();
        let references = ids
            .iter()
            .map(|id| format!("{id} 0 R"))
            .collect::<Vec<_>>()
            .join(" ");
        let policy = if hidden { "AllOff" } else { "AnyOn" };
        let id = self.writer.add(
            format!(
                "<< /Type /OCMD /OCGs [{}] /P /{policy} >>",
                references.trim_end()
            )
            .into_bytes(),
        );
        self.ocg_memberships.insert(key, id);
        id
    }

    fn embed_font(&mut self, font: &FontAsset, name: String) -> Result<FontResource, PdfError> {
        if self.options.text_mode == TextMode::Outline || !can_embed_font(font) {
            return Ok(FontResource {
                name,
                object: 0,
                embedded: false,
                file: None,
                cid: 0,
            });
        }
        let face = ttf_parser::Face::parse(font.data(), font.face_index())
            .map_err(|error| PdfError::Font(format!("font parsing failed: {error}")))?;
        let units = face.units_per_em();
        if units == 0 {
            return Ok(FontResource {
                name,
                object: 0,
                embedded: false,
                file: None,
                cid: 0,
            });
        }
        let scale = 1000.0 / f64::from(units);
        let file = self.writer.stream(
            &format!("/Filter /FlateDecode /Length1 {}", font.data().len()),
            &deflate(font.data())?,
        );
        let bbox = face.global_bounding_box();
        let descriptor = self.writer.add(
            format!(
                "<< /Type /FontDescriptor /FontName /{} /Flags 4 /FontBBox [{} {} {} {}] /ItalicAngle 0 /Ascent {} /Descent {} /CapHeight {} /StemV 80 /FontFile2 {file} 0 R >>",
                name,
                number(f64::from(bbox.x_min) * scale),
                number(f64::from(bbox.y_min) * scale),
                number(f64::from(bbox.x_max) * scale),
                number(f64::from(bbox.y_max) * scale),
                number(f64::from(face.ascender()) * scale),
                number(f64::from(face.descender()) * scale),
                number(f64::from(face.capital_height().unwrap_or(face.ascender())) * scale)
            )
            .into_bytes(),
        );
        let cid = self.writer.add(
            format!(
                "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {descriptor} 0 R /CIDToGIDMap /Identity /DW 1000 >>",
                name
            )
            .into_bytes(),
        );
        let object = self.writer.add(
            format!(
                "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /Identity-H /DescendantFonts [{cid} 0 R] >>",
                name
            )
            .into_bytes(),
        );
        Ok(FontResource {
            name,
            object,
            embedded: true,
            file: Some(file),
            cid,
        })
    }

    fn embed_gradient(&mut self, paint: &Paint) -> Result<ShadingResource, PdfError> {
        let (stops, mut coords, shading_type, extend_start, extend_end) = match paint {
            Paint::LinearGradient(gradient) => (
                &gradient.stops,
                format!(
                    "[{} {} {} {}]",
                    number(gradient.start.x),
                    number(gradient.start.y),
                    number(gradient.end.x),
                    number(gradient.end.y)
                ),
                2,
                gradient.extend_start,
                gradient.extend_end,
            ),
            Paint::RadialGradient(gradient) => (
                &gradient.stops,
                format!(
                    "[{} {} {} {} {} {}]",
                    number(gradient.start_center.x),
                    number(gradient.start_center.y),
                    number(gradient.start_radius),
                    number(gradient.end_center.x),
                    number(gradient.end_center.y),
                    number(gradient.end_radius)
                ),
                3,
                gradient.extend_start,
                gradient.extend_end,
            ),
            _ => {
                return Err(PdfError::Unsupported(
                    "a solid color has no Shading".to_owned(),
                ));
            }
        };
        if stops.len() < 2 {
            return Err(PdfError::Unsupported(
                "gradient has no color stops".to_owned(),
            ));
        }
        let (kind, colorspace) =
            self.shading_color_model(stops.iter().map(|stop| stop.color.clone()));
        let mut domain = String::new();
        let mut extend = format!("[{extend_start} {extend_end}]");
        let mut parameter_range = None;
        let function = if let Paint::RadialGradient(gradient) = paint
            && let Some(shading) = &gradient.shading
            && gradient.extend != GradientExtend::Pad
        {
            // OFD radial gradients may allow parameters outside [0, 1] and
            // repeat or reflect their colors. PDF's Extend entry can only pad
            // the endpoint colors, so normalize the allowed parameter interval
            // to [0, 1] and let the color function apply the cycle explicitly.
            let (low, high) = radial_parameter_bounds(shading);
            parameter_range = Some((low, high));
            extend = "[false false]".to_owned();
            domain = "/Domain [0 1]".to_owned();
            let mut channel_functions = Vec::with_capacity(kind.len());
            for channel in 0..kind.len() {
                let code = radial_channel_code(
                    stops,
                    gradient.extend,
                    shading.color_frequency,
                    low,
                    high,
                    &kind,
                    channel,
                );
                let dictionary = "/FunctionType 4 /Domain [0 1] /Range [0 1]";
                channel_functions.push(self.writer.stream(dictionary, code.as_bytes()));
            }
            let functions = channel_functions
                .iter()
                .map(|id| format!("{id} 0 R"))
                .collect::<Vec<_>>()
                .join(" ");
            format!("[{functions}]")
        } else {
            let mut functions = Vec::new();
            for pair in stops.windows(2) {
                let body = format!(
                    "<< /FunctionType 2 /Domain [0 1] /C0 [{}] /C1 [{}] /N 1 >>",
                    kind.values(pair[0].color.clone()),
                    kind.values(pair[1].color.clone())
                );
                functions.push(self.writer.add(body.into_bytes()));
            }
            if functions.len() == 1 {
                format!("{} 0 R", functions[0])
            } else {
                let bounds = stops[1..stops.len() - 1]
                    .iter()
                    .map(|stop| number(stop.offset.clamp(0.0, 1.0)))
                    .collect::<Vec<_>>()
                    .join(" ");
                let function_count = functions.len();
                let functions = functions
                    .iter()
                    .map(|id| format!("{id} 0 R"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let encode = std::iter::repeat_n("0 1", function_count)
                    .collect::<Vec<_>>()
                    .join(" ");
                let id = self.writer.add(
                    format!(
                        "<< /FunctionType 3 /Domain [0 1] /Functions [{functions}] /Bounds [{bounds}] /Encode [{encode}] >>"
                    )
                    .into_bytes(),
                );
                format!("{id} 0 R")
            }
        };
        if let Paint::RadialGradient(gradient) = paint {
            // The PDF shading itself can only describe circular contours. The
            // ellipse transform is applied as a CTM when the shading is
            // painted, so pre-transform the centers by its inverse and leave
            // the radii untouched. This keeps every contour centered on the
            // OFD centerline while the CTM turns it into an ellipse.
            let inverse = radial_ellipse_transform_for_paint(paint).and_then(Matrix::invert);
            coords = if let Some((low, high)) = parameter_range {
                radial_reparameterized_coords(gradient, low, high, inverse)
            } else {
                radial_coords(
                    gradient.start_center,
                    gradient.start_radius,
                    gradient.end_center,
                    gradient.end_radius,
                    inverse,
                )
            };
        }
        let name_index = self.writer.objects.len() + 1;
        let object = self.writer.add(
            format!(
                "<< /ShadingType {shading_type} /ColorSpace {colorspace} /Coords {coords} /Function {function} {domain} /Extend {extend} >>"
            )
            .into_bytes(),
        );
        Ok(ShadingResource {
            name: format!("Sh{name_index}"),
            object,
        })
    }

    fn embed_image(&mut self, image: &ImageAsset, name: String) -> Result<ImageResource, PdfError> {
        let format = if image.format == ImageFormat::Unknown {
            detect_format(&image.encoded).unwrap_or(ImageFormat::Unknown)
        } else {
            image.format
        };
        if image.effects.is_empty()
            && let Some(ccitt) = &image.ccitt
        {
            return self.embed_ccitt(image, ccitt, name);
        }
        if image.effects.is_empty()
            && let Some(raw) = &image.raw
            && let Some(colorspace) = self.pdf_image_color_space_body(&raw.color_space)
        {
            return self.embed_raw_image(image, raw, colorspace, name);
        }
        // A soft mask is written as a separate /SMask image so DCT, JPX, JBIG2 and
        // raw Flate images can remain pass-through even when they are masked. Only
        // 8-bit JPEGs can be embedded directly; 12/16-bit JPEGs decode to 8-bit.
        if format == ImageFormat::Jpeg
            && image.effects.is_empty()
            && jpeg_precision(&image.encoded).is_none_or(|precision| precision <= 8)
        {
            return self.embed_jpeg(image, name);
        }
        if format == ImageFormat::Jpeg2000 && image.effects.is_empty() {
            return self.embed_jpeg2000(image, name);
        }
        if format == ImageFormat::Jbig2 && image.effects.is_empty() {
            return self.embed_jbig2(image, name);
        }
        let mut decoded = decode_rgba(image, self.options.max_image_pixels)?;
        if !image.effects.is_empty() {
            apply_image_effects(&mut decoded.rgba, &image.effects);
        }
        let mut rgb = Vec::with_capacity(decoded.rgba.len() / 4 * 3);
        let mut alpha = Vec::with_capacity(decoded.rgba.len() / 4);
        let mut has_alpha = false;
        for pixel in decoded.rgba.as_chunks::<4>().0 {
            rgb.extend_from_slice(&pixel[..3]);
            alpha.push(pixel[3]);
            has_alpha |= pixel[3] != 255;
        }
        let mut dict = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /FlateDecode",
            decoded.width, decoded.height
        );
        if has_alpha {
            let mask = self.writer.stream(
                &format!(
                    "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode",
                    decoded.width, decoded.height
                ),
                &deflate(&alpha)?,
            );
            dict.push_str(&format!(" /SMask {mask} 0 R"));
        }
        let object = self.writer.stream(&dict, &deflate(&rgb)?);
        Ok(ImageResource {
            name,
            object,
            width: decoded.width,
            height: decoded.height,
        })
    }

    /// Raw CCITT fax data is embedded directly with CCITTFaxDecode.
    fn embed_ccitt(
        &mut self,
        image: &ImageAsset,
        ccitt: &CcittImage,
        name: String,
    ) -> Result<ImageResource, PdfError> {
        let mut dict = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 1 /Filter /CCITTFaxDecode /DecodeParms << /K {} /Columns {} /Rows {} /BlackIs1 {} /EndOfLine {} /EncodedByteAlign {} /EndOfBlock {} /DamagedRowsBeforeError {} >>",
            ccitt.columns,
            ccitt.rows,
            ccitt.k,
            ccitt.columns,
            ccitt.rows,
            ccitt.black_is_one,
            ccitt.end_of_line,
            ccitt.encoded_byte_align,
            ccitt.end_of_block,
            ccitt.damaged_rows_before_error
        );
        if ccitt.decode_inverted {
            dict.push_str(" /Decode [1 0]");
        }
        self.attach_soft_mask(&mut dict, image, ccitt.columns, ccitt.rows)?;
        let object = self.writer.stream(&dict, &ccitt.encoded);
        Ok(ImageResource {
            name,
            object,
            width: ccitt.columns,
            height: ccitt.rows,
        })
    }

    fn embed_raw_image(
        &mut self,
        image: &ImageAsset,
        raw: &RawImage,
        colorspace: String,
        name: String,
    ) -> Result<ImageResource, PdfError> {
        let width = image.pixel_width.max(1);
        let height = image.pixel_height.max(1);
        let mut dict = format!(
            "/Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace {colorspace} /BitsPerComponent {} /Filter /FlateDecode",
            raw.bits_per_component.clamp(1, 16)
        );
        if let Some(decode) = raw.decode.as_ref().filter(|decode| !decode.is_empty()) {
            let values = decode
                .iter()
                .map(|value| number(*value))
                .collect::<Vec<_>>()
                .join(" ");
            dict.push_str(&format!(" /Decode [{values}]"));
        }
        self.attach_soft_mask(&mut dict, image, width, height)?;
        let object = self.writer.stream(&dict, &deflate(&raw.samples)?);
        Ok(ImageResource {
            name,
            object,
            width,
            height,
        })
    }

    /// JPEG is embedded directly with DCTDecode, without re-encoding.
    fn embed_jpeg(&mut self, image: &ImageAsset, name: String) -> Result<ImageResource, PdfError> {
        let components = jpeg_components(&image.encoded).unwrap_or(3);
        let colorspace = match image
            .color_space
            .as_ref()
            .and_then(|space| self.pdf_image_color_space_body(space))
        {
            Some(colorspace) => colorspace,
            None => match components {
                1 => "/DeviceGray".to_owned(),
                4 => "/DeviceCMYK".to_owned(),
                _ => "/DeviceRGB".to_owned(),
            },
        };
        let mut dict = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {colorspace} /BitsPerComponent 8 /Filter /DCTDecode",
            image.pixel_width.max(1),
            image.pixel_height.max(1)
        );
        if components == 4 && jpeg_has_adobe_app14(&image.encoded) {
            dict.push_str(" /Decode [1 0 1 0 1 0 1 0]");
        }
        self.attach_soft_mask(
            &mut dict,
            image,
            image.pixel_width.max(1),
            image.pixel_height.max(1),
        )?;
        let object = self.writer.stream(&dict, &image.encoded);
        Ok(ImageResource {
            name,
            object,
            width: image.pixel_width.max(1),
            height: image.pixel_height.max(1),
        })
    }

    /// JBIG2 page data is embedded directly with JBIG2Decode.
    fn embed_jbig2(&mut self, image: &ImageAsset, name: String) -> Result<ImageResource, PdfError> {
        let colorspace = image
            .color_space
            .as_ref()
            .and_then(|space| self.pdf_image_color_space_body(space))
            .unwrap_or_else(|| "/DeviceGray".to_owned());
        let mut dict = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {colorspace} /BitsPerComponent 1 /Filter /JBIG2Decode",
            image.pixel_width.max(1),
            image.pixel_height.max(1)
        );
        self.attach_soft_mask(
            &mut dict,
            image,
            image.pixel_width.max(1),
            image.pixel_height.max(1),
        )?;
        let object = self.writer.stream(&dict, &image.encoded);
        Ok(ImageResource {
            name,
            object,
            width: image.pixel_width.max(1),
            height: image.pixel_height.max(1),
        })
    }

    /// JPEG 2000 data can be passed through with JPXDecode; the PDF viewer applies
    /// the JP2 colour space and component layout.
    fn embed_jpeg2000(
        &mut self,
        image: &ImageAsset,
        name: String,
    ) -> Result<ImageResource, PdfError> {
        let components = jpeg2000_components(&image.encoded).unwrap_or(3);
        let colorspace = match image
            .color_space
            .as_ref()
            .and_then(|space| self.pdf_image_color_space_body(space))
        {
            Some(colorspace) => colorspace,
            None => match components {
                1 => "/DeviceGray".to_owned(),
                4 => "/DeviceCMYK".to_owned(),
                _ => "/DeviceRGB".to_owned(),
            },
        };
        let mut dict = format!(
            "/Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace {colorspace} /BitsPerComponent 8 /Filter /JPXDecode",
            image.pixel_width.max(1),
            image.pixel_height.max(1)
        );
        self.attach_soft_mask(
            &mut dict,
            image,
            image.pixel_width.max(1),
            image.pixel_height.max(1),
        )?;
        let object = self.writer.stream(&dict, &image.encoded);
        Ok(ImageResource {
            name,
            object,
            width: image.pixel_width.max(1),
            height: image.pixel_height.max(1),
        })
    }

    fn attach_soft_mask(
        &mut self,
        dict: &mut String,
        image: &ImageAsset,
        width: u32,
        height: u32,
    ) -> Result<(), PdfError> {
        let Some(mask) = &image.mask else {
            return Ok(());
        };
        let gray = mask_grayscale(mask, width, height, self.options.max_image_pixels)?;
        let object = self.writer.stream(
            &format!(
                "/Type /XObject /Subtype /Image /Width {width} /Height {height} /ColorSpace /DeviceGray /BitsPerComponent 8 /Filter /FlateDecode"
            ),
            &deflate(&gray)?,
        );
        dict.push_str(&format!(" /SMask {object} 0 R"));
        Ok(())
    }

    fn pdf_tint_function(&mut self, tint: &SampledTint) -> Option<u32> {
        let inputs = tint.grid.len();
        let outputs = usize::from(tint.outputs);
        if inputs == 0 || outputs == 0 {
            return None;
        }
        let expected = tint
            .grid
            .iter()
            .try_fold(1usize, |total, &size| total.checked_mul(usize::from(size)))?
            .checked_mul(outputs)?;
        if expected != tint.samples.len() {
            return None;
        }
        let domain = std::iter::repeat_n("0 1", inputs)
            .collect::<Vec<_>>()
            .join(" ");
        let range = std::iter::repeat_n("0 1", outputs)
            .collect::<Vec<_>>()
            .join(" ");
        let size = tint
            .grid
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join(" ");
        let mut data = Vec::with_capacity(tint.samples.len() * 2);
        for sample in &tint.samples {
            data.extend_from_slice(&sample.to_be_bytes());
        }
        let dict = format!(
            "/FunctionType 0 /Domain [{domain}] /Range [{range}] /Size [{size}] /BitsPerSample 16 /Filter /FlateDecode"
        );
        Some(self.writer.stream(&dict, &deflate(&data).ok()?))
    }

    fn pdf_image_color_space_body(&mut self, space: &ImageColorSpace) -> Option<String> {
        match space {
            ImageColorSpace::Gray => Some("/DeviceGray".to_owned()),
            ImageColorSpace::Rgb => Some("/DeviceRGB".to_owned()),
            ImageColorSpace::Cmyk => Some("/DeviceCMYK".to_owned()),
            ImageColorSpace::Icc {
                profile,
                components,
            } => {
                if !(1..=4).contains(components) || profile.is_empty() {
                    return None;
                }
                let dict = format!("/N {components} /Filter /FlateDecode");
                let profile = self.writer.stream(&dict, &deflate(profile).ok()?);
                Some(format!("[/ICCBased {profile} 0 R]"))
            }
            ImageColorSpace::Indexed {
                base,
                hival,
                lookup,
            } => {
                let base = self.pdf_image_color_space_body(base)?;
                Some(format!(
                    "[/Indexed {base} {hival} <{}>]",
                    hex_string(lookup)
                ))
            }
            ImageColorSpace::Separation {
                name,
                alternate,
                tint,
            } => {
                let alternate = self.pdf_image_color_space_body(alternate)?;
                let function = self.pdf_tint_function(tint)?;
                Some(format!(
                    "[/Separation {} {alternate} {function} 0 R]",
                    pdf_name(name)
                ))
            }
            ImageColorSpace::DeviceN {
                names,
                alternate,
                tint,
            } => {
                let alternate = self.pdf_image_color_space_body(alternate)?;
                let function = self.pdf_tint_function(tint)?;
                let names = names
                    .iter()
                    .map(|name| pdf_name(name))
                    .collect::<Vec<_>>()
                    .join(" ");
                Some(format!("[/DeviceN [{names}] {alternate} {function} 0 R]"))
            }
            ImageColorSpace::Lab { white_point, range } => Some(format!(
                "[/Lab << /WhitePoint [{} {} {}] /Range [{} {} {} {}] >>]",
                number(white_point[0]),
                number(white_point[1]),
                number(white_point[2]),
                number(range[0]),
                number(range[1]),
                number(range[2]),
                number(range[3])
            )),
            ImageColorSpace::CalGray {
                white_point,
                black_point,
                gamma,
            } => {
                let black = black_point
                    .map(|point| {
                        format!(
                            " /BlackPoint [{} {} {}]",
                            number(point[0]),
                            number(point[1]),
                            number(point[2])
                        )
                    })
                    .unwrap_or_default();
                Some(format!(
                    "[/CalGray << /WhitePoint [{} {} {}]{black} /Gamma {} >>]",
                    number(white_point[0]),
                    number(white_point[1]),
                    number(white_point[2]),
                    number(*gamma)
                ))
            }
            ImageColorSpace::CalRgb {
                white_point,
                black_point,
                gamma,
                matrix,
            } => {
                let black = black_point
                    .map(|point| {
                        format!(
                            " /BlackPoint [{} {} {}]",
                            number(point[0]),
                            number(point[1]),
                            number(point[2])
                        )
                    })
                    .unwrap_or_default();
                Some(format!(
                    "[/CalRGB << /WhitePoint [{} {} {}]{black} /Gamma [{} {} {}] /Matrix [{} {} {} {} {} {} {} {} {}] >>]",
                    number(white_point[0]),
                    number(white_point[1]),
                    number(white_point[2]),
                    number(gamma[0]),
                    number(gamma[1]),
                    number(gamma[2]),
                    number(matrix[0]),
                    number(matrix[1]),
                    number(matrix[2]),
                    number(matrix[3]),
                    number(matrix[4]),
                    number(matrix[5]),
                    number(matrix[6]),
                    number(matrix[7]),
                    number(matrix[8])
                ))
            }
        }
    }

    fn shading_color_model(
        &mut self,
        colors: impl IntoIterator<Item = Rgba>,
    ) -> (PdfColorModel, String) {
        let model = PdfColorModel::common(colors);
        let space = match &model {
            PdfColorModel::Kind(kind) => Some(kind.space().to_owned()),
            PdfColorModel::ColorSpace(space) => self.pdf_color_space_body(space),
        };
        match space {
            Some(space) => (model, space),
            None => (
                PdfColorModel::Kind(PdfColorKind::Rgb),
                "/DeviceRGB".to_owned(),
            ),
        }
    }

    fn pdf_color_space_body(&mut self, space: &ColorSourceSpace) -> Option<String> {
        match space {
            ColorSourceSpace::Gray => Some("/DeviceGray".to_owned()),
            ColorSourceSpace::Rgb => Some("/DeviceRGB".to_owned()),
            ColorSourceSpace::Cmyk => Some("/DeviceCMYK".to_owned()),
            ColorSourceSpace::Icc {
                profile,
                components,
            } => {
                if !(1..=4).contains(components) || profile.is_empty() {
                    return None;
                }
                let dict = format!("/N {components} /Filter /FlateDecode");
                let profile = self.writer.stream(&dict, &deflate(profile).ok()?);
                Some(format!("[/ICCBased {profile} 0 R]"))
            }
            ColorSourceSpace::Separation {
                name,
                alternate,
                tint,
            } => {
                let alternate = self.pdf_color_space_body(alternate)?;
                let function = self.pdf_tint_function(tint)?;
                Some(format!(
                    "[/Separation {} {alternate} {function} 0 R]",
                    pdf_name(name)
                ))
            }
            ColorSourceSpace::DeviceN {
                names,
                alternate,
                tint,
            } => {
                let alternate = self.pdf_color_space_body(alternate)?;
                let function = self.pdf_tint_function(tint)?;
                let names = names
                    .iter()
                    .map(|name| pdf_name(name))
                    .collect::<Vec<_>>()
                    .join(" ");
                Some(format!("[/DeviceN [{names}] {alternate} {function} 0 R]"))
            }
        }
    }
}

/// Convenience backend for single-page PDFs.
#[derive(Debug, Default)]
pub struct PdfBackend {
    options: PdfOptions,
}

impl PdfBackend {
    /// Creates a backend with default options.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a backend with the given options.
    pub fn with_options(options: PdfOptions) -> Self {
        Self { options }
    }

    /// Writes a single scene out as a single-page PDF.
    pub fn render(&mut self, scene: &Scene) -> Result<Vec<u8>, PdfError> {
        let mut writer = Writer::new(self.options.clone());
        writer.add_scene(scene)?;
        writer.finish()
    }
}

#[derive(Clone)]
struct DecodedImage {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
}

/// Converts an image mask to an 8-bit gray soft mask at the base image size.
fn mask_grayscale(
    mask: &ImageAsset,
    width: u32,
    height: u32,
    max_pixels: u64,
) -> Result<Vec<u8>, PdfError> {
    let decoded = decode_rgba(mask, max_pixels)?;
    if decoded.width == 0 || decoded.height == 0 {
        return Err(PdfError::Image("image mask has zero size".to_owned()));
    }
    let mut gray = Vec::with_capacity(width as usize * height as usize);
    for y in 0..height {
        let (y0, y1) = resample_range(y, height, decoded.height);
        for x in 0..width {
            let (x0, x1) = resample_range(x, width, decoded.width);
            let mut sum = 0_u64;
            let mut count = 0_u64;
            for source_y in y0..y1 {
                for source_x in x0..x1 {
                    let index =
                        (source_y as usize * decoded.width as usize + source_x as usize) * 4;
                    sum += u64::from(decoded.rgba[index])
                        + u64::from(decoded.rgba[index + 1])
                        + u64::from(decoded.rgba[index + 2]);
                    count += 1;
                }
            }
            gray.push(if count == 0 {
                255
            } else {
                (sum / (count * 3)) as u8
            });
        }
    }
    Ok(gray)
}

fn resample_range(index: u32, destination_length: u32, source_length: u32) -> (u32, u32) {
    let start =
        (u64::from(index) * u64::from(source_length) / u64::from(destination_length)) as u32;
    let start = start.min(source_length - 1);
    let end =
        ((u64::from(index) + 1) * u64::from(source_length) / u64::from(destination_length)) as u32;
    (start, end.max(start + 1).min(source_length))
}

fn decode_rgba(image: &ImageAsset, max_pixels: u64) -> Result<DecodedImage, PdfError> {
    let format = if image.format == ImageFormat::Unknown {
        detect_format(&image.encoded).unwrap_or(ImageFormat::Unknown)
    } else {
        image.format
    };
    let mut decoded = match format {
        ImageFormat::Png => decode_png(&image.encoded, max_pixels)?,
        ImageFormat::Jpeg => decode_jpeg(&image.encoded, max_pixels)?,
        ImageFormat::Jpeg2000 => decode_jpeg2000(&image.encoded, max_pixels)?,
        ImageFormat::Gif => decode_gif(&image.encoded, max_pixels)?,
        ImageFormat::Jbig2 => decode_jbig2(&image.encoded)?,
        ImageFormat::Bmp => decode_bmp(&image.encoded)?,
        ImageFormat::Tiff => decode_tiff(&image.encoded, max_pixels)?,
        other => {
            return Err(PdfError::Unsupported(format!(
                "PDF image format: {other:?}"
            )));
        }
    };
    if let Some(mask) = &image.mask {
        let mask = decode_rgba(mask, max_pixels)?;
        apply_image_mask(
            &mut decoded.rgba,
            decoded.width,
            decoded.height,
            &mask.rgba,
            mask.width,
            mask.height,
        )
        .map_err(|error| PdfError::Image(format!("image mask unavailable: {error}")))?;
    }
    Ok(decoded)
}

/// Number of colour components declared by a JP2 image header.
fn jpeg2000_components(data: &[u8]) -> Option<u8> {
    let position = data.windows(4).position(|window| window == b"ihdr")?;
    let components = u16::from_be_bytes(data.get(position + 12..position + 14)?.try_into().ok()?);
    u8::try_from(components).ok().filter(|value| *value > 0)
}

/// Counts the number of JPEG sampling components.
fn jpeg_components(data: &[u8]) -> Option<u8> {
    let mut index = 2;
    if data.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = data[index + 1];
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            index += 2;
            continue;
        }
        let length = usize::from(u16::from_be_bytes([data[index + 2], data[index + 3]]));
        if length < 2 {
            return None;
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF)
            && index + 9 < data.len()
        {
            return Some(data[index + 9]);
        }
        index += 2 + length;
    }
    None
}

fn jpeg_has_adobe_app14(data: &[u8]) -> bool {
    let mut index = 2;
    if data.get(..2) != Some(&[0xFF, 0xD8][..]) {
        return false;
    }
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = data[index + 1];
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            index += 2;
            continue;
        }
        if marker == 0xDA || marker == 0xD9 {
            return false;
        }
        let length = usize::from(u16::from_be_bytes([data[index + 2], data[index + 3]]));
        if length < 2 {
            return false;
        }
        if marker == 0xEE
            && let Some(payload) = data.get(index + 4..index + 2 + length)
            && payload.starts_with(b"Adobe")
        {
            return true;
        }
        index += 2 + length;
    }
    false
}

fn jpeg_precision(data: &[u8]) -> Option<u32> {
    let mut index = 2;
    if data.get(..2)? != [0xFF, 0xD8] {
        return None;
    }
    while index + 4 <= data.len() {
        if data[index] != 0xFF {
            index += 1;
            continue;
        }
        let marker = data[index + 1];
        if marker == 0xD8 || marker == 0x01 || (0xD0..=0xD7).contains(&marker) {
            index += 2;
            continue;
        }
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        let length = usize::from(u16::from_be_bytes([data[index + 2], data[index + 3]]));
        if length < 2 {
            return None;
        }
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF)
            && index + 4 < data.len()
        {
            return Some(u32::from(data[index + 4]));
        }
        index += 2 + length;
    }
    None
}

fn decode_png(data: &[u8], max_pixels: u64) -> Result<DecodedImage, PdfError> {
    let mut decoder = png::Decoder::new(Cursor::new(data));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder
        .read_info()
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let header = reader.info();
    let pixels = u64::from(header.width) * u64::from(header.height);
    if pixels > max_pixels {
        return Err(PdfError::Image(
            "image pixel count exceeds the limit".to_owned(),
        ));
    }
    let size = reader
        .output_buffer_size()
        .ok_or_else(|| PdfError::Image("PNG output size unknown".to_owned()))?;
    let mut buffer = vec![0; size];
    let info = reader
        .next_frame(&mut buffer)
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let pixels = &buffer[..info.buffer_size()];
    let rgba = match info.color_type {
        png::ColorType::Rgba => pixels.to_vec(),
        png::ColorType::Rgb => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        png::ColorType::Grayscale => pixels
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        png::ColorType::GrayscaleAlpha => pixels
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        png::ColorType::Indexed => {
            return Err(PdfError::Image("PNG palette was not expanded".to_owned()));
        }
    };
    Ok(DecodedImage {
        width: info.width,
        height: info.height,
        rgba,
    })
}

fn decode_jpeg(data: &[u8], max_pixels: u64) -> Result<DecodedImage, PdfError> {
    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(data));
    decoder
        .read_info()
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let header = decoder
        .info()
        .ok_or_else(|| PdfError::Image("missing JPEG image info".to_owned()))?;
    let pixel_count = u64::from(header.width) * u64::from(header.height);
    if pixel_count > max_pixels {
        return Err(PdfError::Image(
            "image pixel count exceeds the limit".to_owned(),
        ));
    }
    let pixels = decoder
        .decode()
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let info = decoder
        .info()
        .ok_or_else(|| PdfError::Image("missing JPEG image info".to_owned()))?;
    let rgba = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => pixels
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        jpeg_decoder::PixelFormat::RGB24 => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        jpeg_decoder::PixelFormat::CMYK32 => pixels
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| {
                // jpeg-decoder normalizes Adobe and YCCK CMYK to ink values; convert
                // with the usual multiplicative black-channel reduction.
                let c = u16::from(pixel[0]);
                let m = u16::from(pixel[1]);
                let y = u16::from(pixel[2]);
                let k = u16::from(pixel[3]);
                [
                    ((255 - c) * (255 - k) / 255) as u8,
                    ((255 - m) * (255 - k) / 255) as u8,
                    ((255 - y) * (255 - k) / 255) as u8,
                    255,
                ]
            })
            .collect(),
        jpeg_decoder::PixelFormat::L16 => {
            let precision = jpeg_precision(data).unwrap_or(16);
            let max = ((1u64 << precision.clamp(1, 16)) - 1) as f64;
            pixels
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|pair| {
                    let sample = u16::from_ne_bytes([pair[0], pair[1]]);
                    let gray = ((f64::from(sample) / max) * 255.0).round() as u8;
                    [gray, gray, gray, 255]
                })
                .collect()
        }
    };
    Ok(DecodedImage {
        width: u32::from(info.width),
        height: u32::from(info.height),
        rgba,
    })
}

/// Decode the first frame of a GIF onto its logical screen.
fn decode_gif(data: &[u8], max_pixels: u64) -> Result<DecodedImage, PdfError> {
    let mut options = gif::DecodeOptions::new();
    options.set_color_output(gif::ColorOutput::RGBA);
    let mut decoder = options
        .read_info(Cursor::new(data))
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let width = u32::from(decoder.width());
    let height = u32::from(decoder.height());
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(PdfError::Image(
            "image pixel count exceeds the limit".to_owned(),
        ));
    }
    let frame = decoder
        .read_next_frame()
        .map_err(|error| PdfError::Image(error.to_string()))?
        .ok_or_else(|| PdfError::Image("the GIF has no frame".to_owned()))?;
    let canvas_width = width as usize;
    let canvas_height = height as usize;
    let mut rgba = vec![0_u8; canvas_width * canvas_height * 4];
    let left = usize::from(frame.left);
    let top = usize::from(frame.top);
    let frame_width = usize::from(frame.width);
    let frame_height = usize::from(frame.height);
    for y in 0..frame_height {
        let target_y = top + y;
        if target_y >= canvas_height {
            break;
        }
        for x in 0..frame_width {
            let target_x = left + x;
            if target_x >= canvas_width {
                break;
            }
            let source = (y * frame_width + x) * 4;
            let target = (target_y * canvas_width + target_x) * 4;
            rgba[target..target + 4].copy_from_slice(&frame.buffer[source..source + 4]);
        }
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

fn decode_jbig2(data: &[u8]) -> Result<DecodedImage, PdfError> {
    let pages = justbig2::decode(data)
        .or_else(|_| justbig2::decode_embedded(data))
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let page = pages
        .into_iter()
        .next()
        .ok_or_else(|| PdfError::Image("JBIG2 has no page".to_owned()))?;
    if page.width == 0 || page.height == 0 {
        return Err(PdfError::Image("invalid JBIG2 page size".to_owned()));
    }
    let mut rgba = Vec::with_capacity(page.width as usize * page.height as usize * 4);
    for y in 0..page.height {
        for x in 0..page.width {
            let value = if page.get_pixel(x, y) == 0 { 255 } else { 0 };
            rgba.extend_from_slice(&[value, value, value, 255]);
        }
    }
    Ok(DecodedImage {
        width: page.width,
        height: page.height,
        rgba,
    })
}

fn decode_bmp(data: &[u8]) -> Result<DecodedImage, PdfError> {
    let mut cursor = Cursor::new(data);
    let image =
        bmp::from_reader(&mut cursor).map_err(|error| PdfError::Image(error.to_string()))?;
    let width = image.get_width();
    let height = image.get_height();
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for y in 0..height {
        for x in 0..width {
            let pixel = image.get_pixel(x, y);
            rgba.extend_from_slice(&[pixel.r, pixel.g, pixel.b, 255]);
        }
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

fn decode_jpeg2000(data: &[u8], max_pixels: u64) -> Result<DecodedImage, PdfError> {
    let image = hayro_jpeg2000::Image::new(data, &hayro_jpeg2000::DecodeSettings::default())
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let width = image.width();
    let height = image.height();
    if width == 0 || height == 0 {
        return Err(PdfError::Image(
            "JPEG 2000 image has empty dimensions".to_owned(),
        ));
    }
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(PdfError::Image(
            "image pixel count exceeds the limit".to_owned(),
        ));
    }
    let channels = usize::from(image.color_space().num_channels());
    let has_alpha = image.has_alpha();
    let samples = {
        let mut context = hayro_jpeg2000::DecoderContext::default();
        image
            .decode(&mut context)
            .map_err(|error| PdfError::Image(error.to_string()))?
            .data_u8()
    };
    let rgba = jpeg2000_to_rgba(&samples, channels, has_alpha);
    if rgba.len() != width as usize * height as usize * 4 {
        return Err(PdfError::Image(
            "JPEG 2000 image has an unsupported channel layout".to_owned(),
        ));
    }
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

fn jpeg2000_to_rgba(samples: &[u8], channels: usize, has_alpha: bool) -> Vec<u8> {
    if channels == 0 || !samples.chunks_exact(channels).remainder().is_empty() {
        return Vec::new();
    }
    let color_channels = channels.saturating_sub(usize::from(has_alpha));
    let mut rgba = Vec::with_capacity(samples.len() / channels * 4);
    for pixel in samples.chunks_exact(channels) {
        let alpha = if has_alpha {
            pixel[color_channels]
        } else {
            255
        };
        let (red, green, blue) = match color_channels {
            1 => {
                let value = pixel[0];
                (value, value, value)
            }
            3 => (pixel[0], pixel[1], pixel[2]),
            4 => {
                let c = u16::from(pixel[0]);
                let m = u16::from(pixel[1]);
                let y = u16::from(pixel[2]);
                let k = u16::from(pixel[3]);
                (
                    ((255 - c) * (255 - k) / 255) as u8,
                    ((255 - m) * (255 - k) / 255) as u8,
                    ((255 - y) * (255 - k) / 255) as u8,
                )
            }
            _ => return Vec::new(),
        };
        rgba.extend_from_slice(&[red, green, blue, alpha]);
    }
    rgba
}

fn decode_tiff(data: &[u8], max_pixels: u64) -> Result<DecodedImage, PdfError> {
    let mut decoder = tiff::decoder::Decoder::new(Cursor::new(data))
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let (width, height) = decoder
        .dimensions()
        .map_err(|error| PdfError::Image(error.to_string()))?;
    if width == 0 || height == 0 {
        return Err(PdfError::Image("invalid TIFF size".to_owned()));
    }
    if u64::from(width) * u64::from(height) > max_pixels {
        return Err(PdfError::Image(
            "image pixel count exceeds the limit".to_owned(),
        ));
    }
    let color = decoder
        .colortype()
        .map_err(|error| PdfError::Image(error.to_string()))?;
    let bytes = match decoder
        .read_image()
        .map_err(|error| PdfError::Image(error.to_string()))?
    {
        tiff::decoder::DecodingResult::U8(bytes) => bytes,
        _ => {
            return Err(PdfError::Image("unsupported TIFF pixel depth".to_owned()));
        }
    };
    let rgba = match color {
        tiff::ColorType::Gray(8) => bytes
            .iter()
            .flat_map(|value| [*value, *value, *value, 255])
            .collect(),
        tiff::ColorType::GrayA(8) => bytes
            .as_chunks::<2>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[0], pixel[0], pixel[1]])
            .collect(),
        tiff::ColorType::RGB(8) => bytes
            .as_chunks::<3>()
            .0
            .iter()
            .flat_map(|pixel| [pixel[0], pixel[1], pixel[2], 255])
            .collect(),
        tiff::ColorType::RGBA(8) => bytes,
        tiff::ColorType::CMYK(8) => bytes
            .as_chunks::<4>()
            .0
            .iter()
            .flat_map(|pixel| {
                let c = u16::from(pixel[0]);
                let m = u16::from(pixel[1]);
                let y = u16::from(pixel[2]);
                let k = u16::from(pixel[3]);
                [
                    (255 - (c + k).min(255)) as u8,
                    (255 - (m + k).min(255)) as u8,
                    (255 - (y + k).min(255)) as u8,
                    255,
                ]
            })
            .collect(),
        _ => {
            return Err(PdfError::Image(format!(
                "unsupported TIFF color type: {color:?}"
            )));
        }
    };
    Ok(DecodedImage {
        width,
        height,
        rgba,
    })
}

fn detect_format(data: &[u8]) -> Option<ImageFormat> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some(ImageFormat::Png)
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some(ImageFormat::Jpeg)
    } else if data.starts_with(&[
        0x00, 0x00, 0x00, 0x0C, 0x6A, 0x50, 0x20, 0x20, 0x0D, 0x0A, 0x87, 0x0A,
    ]) || data.starts_with(&[0xFF, 0x4F, 0xFF, 0x51])
    {
        Some(ImageFormat::Jpeg2000)
    } else if data.starts_with(b"BM") {
        Some(ImageFormat::Bmp)
    } else if data.starts_with(&[0x97, b'J', b'B', b'2']) || data.first() == Some(&0x97) {
        Some(ImageFormat::Jbig2)
    } else if data.starts_with(&[0x49, 0x49, 0x2A, 0x00])
        || data.starts_with(&[0x4D, 0x4D, 0x00, 0x2A])
    {
        Some(ImageFormat::Tiff)
    } else {
        None
    }
}

fn collect_images(group: &Group, images: &mut HashMap<AssetId, Arc<ImageAsset>>) {
    collect_images_children(&group.children, images);
    if let Some(tiling) = &group.tiling {
        collect_images_children(&tiling.children, images);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_images_children(&pattern.children, images);
    }
    if let Some(mask) = &group.mask {
        collect_images(&mask.group, images);
    }
}

fn collect_images_children(children: &[Element], images: &mut HashMap<AssetId, Arc<ImageAsset>>) {
    for element in children {
        match element {
            Element::Group(group) => collect_images(group, images),
            Element::Image(image) => {
                images
                    .entry(image.image.id())
                    .or_insert_with(|| Arc::clone(&image.image));
            }
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_images(&annotation.appearance, images);
            }
            Element::OptionalContent(optional) => {
                collect_images_children(&optional.children, images);
            }
            Element::Path(_) | Element::Text(_) | Element::Annotation(_) => {}
            _ => {}
        }
    }
}

fn collect_fonts(
    group: &Group,
    fonts: &mut HashMap<AssetId, Arc<FontAsset>>,
    glyphs: &mut HashMap<AssetId, HashSet<u16>>,
) {
    collect_fonts_children(&group.children, fonts, glyphs);
    if let Some(tiling) = &group.tiling {
        collect_fonts_children(&tiling.children, fonts, glyphs);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_fonts_children(&pattern.children, fonts, glyphs);
    }
    if let Some(mask) = &group.mask {
        collect_fonts(&mask.group, fonts, glyphs);
    }
}

fn collect_fonts_children(
    children: &[Element],
    fonts: &mut HashMap<AssetId, Arc<FontAsset>>,
    glyphs: &mut HashMap<AssetId, HashSet<u16>>,
) {
    for element in children {
        match element {
            Element::Group(group) => collect_fonts(group, fonts, glyphs),
            Element::Text(text) => {
                let id = text.font.id();
                fonts.entry(id).or_insert_with(|| Arc::clone(&text.font));
                let used = glyphs.entry(id).or_default();
                used.extend(
                    text.run
                        .glyphs
                        .iter()
                        .filter_map(|glyph| u16::try_from(glyph.id).ok()),
                );
            }
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_fonts(&annotation.appearance, fonts, glyphs);
            }
            Element::OptionalContent(optional) => {
                collect_fonts_children(&optional.children, fonts, glyphs);
            }
            Element::Path(_) | Element::Image(_) | Element::Annotation(_) => {}
            _ => {}
        }
    }
}

fn collect_alphas(group: &Group, inherited: f32, alphas: &mut HashSet<u8>) {
    collect_alphas_group(group, inherited, false, alphas);
}

fn painted_as_pattern_or_mesh(group: &Group) -> bool {
    pattern_fill_tiling(group).is_some()
        || native_pattern_fill(group).is_some()
        || native_mesh_fill(group).is_some()
}

fn collect_alphas_group(group: &Group, inherited: f32, force_form: bool, alphas: &mut HashSet<u8>) {
    let opacity = group.opacity.clamp(0.0, 1.0);
    let direct_opacity = inherited * opacity;
    if pattern_fill_tiling(group).is_some() {
        insert_alpha(alphas, direct_opacity);
    }
    if let Some(pattern) = native_pattern_fill(group) {
        insert_alpha(alphas, direct_opacity * pattern.alpha.clamp(0.0, 1.0));
    }
    if let Some(mesh) = native_mesh_fill(group) {
        let mesh_opacity = direct_opacity * mesh.alpha.clamp(0.0, 1.0);
        if let Some(alpha) = mesh_uniform_alpha(mesh) {
            insert_alpha(alphas, mesh_opacity * f32::from(alpha) / 255.0);
        } else {
            insert_alpha(alphas, mesh_opacity);
        }
        if mesh.extend
            && let Some(back) = mesh.back_color.clone()
        {
            insert_alpha(alphas, mesh_opacity * f32::from(back.a) / 255.0);
        }
    }
    let needs_form = force_form
        || group.isolated
        || group.knockout
        || group.blend != BlendMode::Normal
        || group.mask.is_some()
        || opacity < 1.0;
    let form_painted = needs_form && !painted_as_pattern_or_mesh(group);
    if form_painted && opacity < 1.0 {
        insert_alpha(alphas, opacity);
    }
    let children_opacity = if form_painted {
        inherited
    } else {
        direct_opacity
    };
    collect_alphas_children(&group.children, children_opacity, alphas);
    if let Some(tiling) = &group.tiling {
        collect_alphas_children(&tiling.children, 1.0, alphas);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_alphas_children(&pattern.children, 1.0, alphas);
    }
    if let Some(mask) = &group.mask {
        collect_alphas_group(&mask.group, 1.0, true, alphas);
    }
}

fn collect_alphas_children(children: &[Element], opacity: f32, alphas: &mut HashSet<u8>) {
    for element in children {
        match element {
            Element::Group(group) => collect_alphas_group(group, opacity, false, alphas),
            Element::Path(path) => {
                if let Some(paint) = &path.fill {
                    insert_alpha(alphas, opacity * paint_alpha(paint));
                }
                if let Some(stroke) = &path.stroke {
                    insert_alpha(alphas, opacity * paint_alpha(&stroke.paint));
                }
            }
            Element::Text(text) => {
                if let Some(paint) = &text.fill {
                    insert_alpha(alphas, opacity * paint_alpha(paint));
                }
                if let Some(stroke) = &text.stroke {
                    insert_alpha(alphas, opacity * paint_alpha(&stroke.paint));
                }
            }
            Element::Image(image) => {
                insert_alpha(alphas, opacity * image.alpha);
            }
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_alphas(&annotation.appearance, opacity, alphas);
            }
            Element::OptionalContent(optional) => {
                collect_alphas_children(&optional.children, opacity, alphas);
            }
            _ => {}
        }
    }
}

fn collect_color_source_paint(paint: &Paint, spaces: &mut HashSet<ColorSourceSpace>) {
    if let Paint::Color(color) = paint
        && let Some(ColorSource::ColorSpace { space, .. }) = color.color_source_ref()
    {
        spaces.insert(space.clone());
    }
}

fn collect_color_sources(group: &Group, spaces: &mut HashSet<ColorSourceSpace>) {
    collect_color_sources_children(&group.children, spaces);
    if let Some(tiling) = &group.tiling {
        collect_color_sources_children(&tiling.children, spaces);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_color_sources_children(&pattern.children, spaces);
    }
    if let Some(mask) = &group.mask {
        collect_color_sources(&mask.group, spaces);
    }
}

fn collect_color_sources_children(children: &[Element], spaces: &mut HashSet<ColorSourceSpace>) {
    for element in children {
        match element {
            Element::Group(group) => collect_color_sources(group, spaces),
            Element::Path(path) => {
                if let Some(fill) = &path.fill {
                    collect_color_source_paint(fill, spaces);
                }
                if let Some(stroke) = &path.stroke {
                    collect_color_source_paint(&stroke.paint, spaces);
                }
            }
            Element::Text(text) => {
                if let Some(fill) = &text.fill {
                    collect_color_source_paint(fill, spaces);
                }
                if let Some(stroke) = &text.stroke {
                    collect_color_source_paint(&stroke.paint, spaces);
                }
            }
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_color_sources(&annotation.appearance, spaces);
            }
            Element::OptionalContent(optional) => {
                collect_color_sources_children(&optional.children, spaces);
            }
            _ => {}
        }
    }
}

fn collect_gradients(group: &Group, gradients: &mut HashMap<String, Paint>) {
    collect_gradients_children(&group.children, gradients);
    if let Some(tiling) = &group.tiling {
        collect_gradients_children(&tiling.children, gradients);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_gradients_children(&pattern.children, gradients);
    }
    if let Some(mask) = &group.mask {
        collect_gradients(&mask.group, gradients);
    }
}

fn collect_gradients_children(children: &[Element], gradients: &mut HashMap<String, Paint>) {
    for element in children {
        match element {
            Element::Group(group) => collect_gradients(group, gradients),
            Element::Path(path) => {
                if let Some(paint) = &path.fill
                    && matches!(paint, Paint::LinearGradient(_) | Paint::RadialGradient(_))
                {
                    gradients
                        .entry(format!("{paint:?}"))
                        .or_insert_with(|| paint.clone());
                }
            }
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_gradients(&annotation.appearance, gradients);
            }
            Element::OptionalContent(optional) => {
                collect_gradients_children(&optional.children, gradients);
            }
            Element::Image(_) | Element::Text(_) => {}
            _ => {}
        }
    }
}

/// Adds default metadata for optional-content groups present in the document
/// but missing from `groups`.
///
/// A group used by visible content defaults on; a group used only by hidden
/// content defaults off. This makes toggling such a hidden group show its
/// content instead of relying on an `/AllOff` membership dictionary.
fn infer_optional_content_groups(
    document: &FixedDocument,
    mut groups: Vec<OptionalContentGroupInfo>,
) -> Vec<OptionalContentGroupInfo> {
    let mut memberships = BTreeSet::new();
    let mut hidden_memberships = BTreeSet::new();
    let mut names = BTreeSet::new();
    for page in &document.pages {
        collect_optional_content_group(
            &page.content.root,
            &mut memberships,
            &mut hidden_memberships,
            &mut names,
        );
        for template in &page.templates {
            collect_optional_content_group(
                &template.scene.root,
                &mut memberships,
                &mut hidden_memberships,
                &mut names,
            );
        }
    }
    for template in &document.templates {
        collect_optional_content_group(
            &template.scene.root,
            &mut memberships,
            &mut hidden_memberships,
            &mut names,
        );
    }
    let visible_group_names: HashSet<&str> = memberships
        .iter()
        .flat_map(|groups| groups.iter().map(String::as_str))
        .collect();
    let hidden_group_names: HashSet<&str> = hidden_memberships
        .iter()
        .flat_map(|groups| groups.iter().map(String::as_str))
        .collect();
    let existing: HashSet<&str> = groups.iter().map(|group| group.name.as_str()).collect();
    let mut inferred_names = visible_group_names
        .union(&hidden_group_names)
        .copied()
        .filter(|name| !name.is_empty() && !existing.contains(name))
        .collect::<Vec<_>>();
    inferred_names.sort_unstable();
    for name in inferred_names {
        groups.push(OptionalContentGroupInfo {
            name: name.to_owned(),
            visible: visible_group_names.contains(name) || !hidden_group_names.contains(name),
            ..OptionalContentGroupInfo::default()
        });
    }
    groups
}

fn collect_optional_content_group(
    group: &Group,
    memberships: &mut BTreeSet<Vec<String>>,
    hidden_memberships: &mut BTreeSet<Vec<String>>,
    names: &mut BTreeSet<String>,
) {
    if let Some(tiling) = &group.tiling {
        collect_optional_content_children(&tiling.children, memberships, hidden_memberships, names);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_optional_content_children(
            &pattern.children,
            memberships,
            hidden_memberships,
            names,
        );
    }
    if let Some(mask) = &group.mask {
        collect_optional_content_group(&mask.group, memberships, hidden_memberships, names);
    }
    collect_optional_content_children(&group.children, memberships, hidden_memberships, names);
}

fn collect_optional_content_children(
    children: &[Element],
    memberships: &mut BTreeSet<Vec<String>>,
    hidden_memberships: &mut BTreeSet<Vec<String>>,
    names: &mut BTreeSet<String>,
) {
    for element in children {
        match element {
            Element::Group(group) => {
                collect_optional_content_group(group, memberships, hidden_memberships, names);
            }
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_optional_content_group(
                    &annotation.appearance,
                    memberships,
                    hidden_memberships,
                    names,
                );
            }
            Element::OptionalContent(optional) => {
                if !optional.groups.is_empty() {
                    if optional.visible {
                        memberships.insert(optional.groups.clone());
                    } else {
                        hidden_memberships.insert(optional.groups.clone());
                    }
                    names.extend(optional.groups.iter().cloned());
                }
                collect_optional_content_children(
                    &optional.children,
                    memberships,
                    hidden_memberships,
                    names,
                );
            }
            _ => {}
        }
    }
}

fn blend_mode_name(mode: BlendMode) -> Option<&'static str> {
    Some(match mode {
        BlendMode::Multiply => "Multiply",
        BlendMode::Screen => "Screen",
        BlendMode::Overlay => "Overlay",
        BlendMode::Darken => "Darken",
        BlendMode::Lighten => "Lighten",
        BlendMode::ColorDodge => "ColorDodge",
        BlendMode::ColorBurn => "ColorBurn",
        BlendMode::HardLight => "HardLight",
        BlendMode::SoftLight => "SoftLight",
        BlendMode::Difference => "Difference",
        BlendMode::Exclusion => "Exclusion",
        BlendMode::Hue => "Hue",
        BlendMode::Saturation => "Saturation",
        BlendMode::Color => "Color",
        BlendMode::Luminosity => "Luminosity",
        _ => return None,
    })
}

fn collect_blend_modes(group: &Group, modes: &mut HashSet<BlendMode>) {
    if group.blend != BlendMode::Normal {
        modes.insert(group.blend);
    }
    collect_blend_modes_children(&group.children, modes);
    if let Some(tiling) = &group.tiling {
        collect_blend_modes_children(&tiling.children, modes);
    }
    if let Some(pattern) = native_pattern(group) {
        collect_blend_modes_children(&pattern.children, modes);
    }
    if let Some(mask) = &group.mask {
        collect_blend_modes(&mask.group, modes);
    }
}

fn collect_blend_modes_children(children: &[Element], modes: &mut HashSet<BlendMode>) {
    for element in children {
        match element {
            Element::Group(group) => collect_blend_modes(group, modes),
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                collect_blend_modes(&annotation.appearance, modes);
            }
            Element::OptionalContent(optional) => {
                collect_blend_modes_children(&optional.children, modes);
            }
            _ => {}
        }
    }
}

fn collect_form_groups<'a>(root: &'a Group, output: &mut Vec<FormGroup<'a>>) {
    let mut visited = HashSet::new();
    collect_form_group(root, 1.0, false, &mut visited, output);
}

fn collect_form_group<'a>(
    group: &'a Group,
    inherited_opacity: f32,
    force: bool,
    visited: &mut HashSet<usize>,
    output: &mut Vec<FormGroup<'a>>,
) {
    if !visited.insert(group_key(group)) {
        return;
    }
    let opacity = group.opacity.clamp(0.0, 1.0);
    let needs_form = !painted_as_pattern_or_mesh(group)
        && (force
            || group.isolated
            || group.knockout
            || group.blend != BlendMode::Normal
            || group.mask.is_some()
            || opacity < 1.0);
    if needs_form {
        output.push(FormGroup {
            group,
            content_opacity: inherited_opacity,
            opacity,
            name: String::new(),
        });
    }
    // Opacity of a group that becomes a form is applied when the form is painted;
    // its content is rendered at the inherited opacity.
    let child_opacity = inherited_opacity;
    for element in &group.children {
        collect_form_group_element(element, child_opacity, visited, output);
    }
    if let Some(tiling) = &group.tiling {
        for element in &tiling.children {
            collect_form_group_element(element, 1.0, visited, output);
        }
    }
    if let Some(pattern) = native_pattern(group) {
        for element in &pattern.children {
            collect_form_group_element(element, 1.0, visited, output);
        }
    }
    if let Some(mask) = &group.mask {
        // The mask form invokes the mask group's own form so that the mask group's blend,
        // isolation and nested mask state are preserved.
        collect_form_group(&mask.group, 1.0, true, visited, output);
    }
}

fn collect_form_group_element<'a>(
    element: &'a Element,
    inherited_opacity: f32,
    visited: &mut HashSet<usize>,
    output: &mut Vec<FormGroup<'a>>,
) {
    match element {
        Element::Group(group) => {
            collect_form_group(group, inherited_opacity, false, visited, output);
        }
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            collect_form_group(
                &annotation.appearance,
                inherited_opacity,
                false,
                visited,
                output,
            );
        }
        Element::OptionalContent(optional) => {
            for child in &optional.children {
                collect_form_group_element(child, inherited_opacity, visited, output);
            }
        }
        _ => {}
    }
}

fn collect_masks<'a>(root: &'a Group, output: &mut Vec<MaskGroup<'a>>) {
    let mut visited = HashSet::new();
    collect_mask_group(root, &mut visited, output);
}

fn collect_mask_group<'a>(
    group: &'a Group,
    visited: &mut HashSet<usize>,
    output: &mut Vec<MaskGroup<'a>>,
) {
    if !visited.insert(group_key(group)) {
        return;
    }
    if let Some(mask) = &group.mask {
        output.push(MaskGroup {
            owner_key: group_key(group),
            owner_transform: group.transform,
            mask_group: &mask.group,
            mode: mask.mode,
            backdrop: mask.backdrop.clone(),
            transfer: mask.transfer.clone(),
            name: String::new(),
        });
        collect_mask_group(&mask.group, visited, output);
    }
    for element in &group.children {
        collect_mask_element(element, visited, output);
    }
    if let Some(tiling) = &group.tiling {
        for element in &tiling.children {
            collect_mask_element(element, visited, output);
        }
    }
    if let Some(pattern) = native_pattern(group) {
        for element in &pattern.children {
            collect_mask_element(element, visited, output);
        }
    }
}

fn collect_mask_element<'a>(
    element: &'a Element,
    visited: &mut HashSet<usize>,
    output: &mut Vec<MaskGroup<'a>>,
) {
    match element {
        Element::Group(group) => collect_mask_group(group, visited, output),
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            collect_mask_group(&annotation.appearance, visited, output);
        }
        Element::OptionalContent(optional) => {
            for child in &optional.children {
                collect_mask_element(child, visited, output);
            }
        }
        _ => {}
    }
}

fn collect_pattern_groups<'a>(root: &'a Group, output: &mut Vec<&'a Group>) {
    let mut visited = HashSet::new();
    collect_pattern_group(root, &mut visited, output);
}

fn collect_pattern_group<'a>(
    group: &'a Group,
    visited: &mut HashSet<usize>,
    output: &mut Vec<&'a Group>,
) {
    if !visited.insert(group_key(group)) {
        return;
    }
    if group.tiling.is_some() || native_pattern(group).is_some() {
        output.push(group);
    }
    for element in &group.children {
        collect_pattern_element(element, visited, output);
    }
    if let Some(tiling) = &group.tiling {
        for element in &tiling.children {
            collect_pattern_element(element, visited, output);
        }
    }
    if let Some(pattern) = native_pattern(group) {
        for element in &pattern.children {
            collect_pattern_element(element, visited, output);
        }
    }
    if let Some(mask) = &group.mask {
        collect_pattern_group(&mask.group, visited, output);
    }
}

fn collect_pattern_element<'a>(
    element: &'a Element,
    visited: &mut HashSet<usize>,
    output: &mut Vec<&'a Group>,
) {
    match element {
        Element::Group(group) => collect_pattern_group(group, visited, output),
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            collect_pattern_group(&annotation.appearance, visited, output);
        }
        Element::OptionalContent(optional) => {
            for child in &optional.children {
                collect_pattern_element(child, visited, output);
            }
        }
        _ => {}
    }
}

fn collect_mesh_groups<'a>(root: &'a Group, output: &mut Vec<&'a Group>) {
    let mut visited = HashSet::new();
    collect_mesh_group(root, &mut visited, output);
}

fn collect_mesh_group<'a>(
    group: &'a Group,
    visited: &mut HashSet<usize>,
    output: &mut Vec<&'a Group>,
) {
    if !visited.insert(group_key(group)) {
        return;
    }
    if native_mesh(group).is_some() {
        output.push(group);
    }
    for element in &group.children {
        collect_mesh_element(element, visited, output);
    }
    if let Some(tiling) = &group.tiling {
        for element in &tiling.children {
            collect_mesh_element(element, visited, output);
        }
    }
    if let Some(pattern) = native_pattern(group) {
        for element in &pattern.children {
            collect_mesh_element(element, visited, output);
        }
    }
    if let Some(mask) = &group.mask {
        collect_mesh_group(&mask.group, visited, output);
    }
}

fn collect_mesh_element<'a>(
    element: &'a Element,
    visited: &mut HashSet<usize>,
    output: &mut Vec<&'a Group>,
) {
    match element {
        Element::Group(group) => collect_mesh_group(group, visited, output),
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            collect_mesh_group(&annotation.appearance, visited, output);
        }
        Element::OptionalContent(optional) => {
            for child in &optional.children {
                collect_mesh_element(child, visited, output);
            }
        }
        _ => {}
    }
}

fn group_key(group: &Group) -> usize {
    std::ptr::from_ref(group) as usize
}

/// Returns the tiling child when a group is a clipped tiling-pattern fill.
///
/// The PDF reader represents a pattern-filled path as a clip group containing one
/// tiling group. Keeping that structure means the fill path is available for native
/// pattern output; other tiling groups remain content-only and are not treated as a
/// complete fill.
fn pattern_fill_tiling(group: &Group) -> Option<&Group> {
    if group.transform != Matrix::IDENTITY
        || group.isolated
        || group.knockout
        || group.blend != BlendMode::Normal
        || group.mask.is_some()
        || group.shadow.is_some()
        || group.tiling.is_some()
        || group.native_fill.is_some()
        || group.children.len() != 1
    {
        return None;
    }
    let Element::Group(tiling_group) = &group.children[0] else {
        return None;
    };
    (tiling_group.transform == Matrix::IDENTITY && tiling_group.tiling.is_some())
        .then_some(tiling_group)
}

/// Returns the painted region of a tiling-pattern fill.
///
/// Unclipped tiling groups derive their visible region from `paint_bounds` or the
/// scene size, matching the renderers' fallback.
fn tiling_pattern_clip(group: &Group) -> Option<Arc<ofdbox_folio_ir::Clip>> {
    if let Some(clip) = &group.clip {
        return Some(Arc::clone(clip));
    }
    let Element::Group(tiling_group) = group.children.first()? else {
        return None;
    };
    let tiling = tiling_group.tiling.as_ref()?;
    let bounds = match tiling.paint_bounds {
        Some(bounds) if bounds.width > 0.0 && bounds.height > 0.0 => bounds,
        _ => Rect::new(0.0, 0.0, tiling.scene_size.width, tiling.scene_size.height),
    };
    if bounds.width <= 0.0 || bounds.height <= 0.0 {
        return None;
    }
    Some(Arc::new(ofdbox_folio_ir::Clip {
        path: Arc::new(bounds.to_path()),
        rule: ofdbox_folio_ir::FillRule::NonZero,
    }))
}

fn native_pattern(group: &Group) -> Option<&PatternFill> {
    match group.native_fill.as_deref()? {
        NativeFill::Pattern(pattern) => Some(pattern),
        NativeFill::Mesh(_) => None,
    }
}

/// Returns the pattern when a group can be written as a native tiling pattern.
///
/// PDF tiling patterns tile by translation and use a pattern matrix in the current
/// user space. Object-relative OFD patterns anchor at the object origin; page-relative
/// patterns need an explicit origin offset to cancel the object boundary.
fn native_pattern_fill(group: &Group) -> Option<&PatternFill> {
    if group.transform != Matrix::IDENTITY
        || group.clip.is_none()
        || group.isolated
        || group.knockout
        || group.blend != BlendMode::Normal
        || group.mask.is_some()
        || group.shadow.is_some()
        || group.tiling.is_some()
    {
        return None;
    }
    let pattern = native_pattern(group)?;
    let x_step = pattern.x_step.unwrap_or(pattern.width);
    let y_step = pattern.y_step.unwrap_or(pattern.height);
    if !(pattern.width > 0.0
        && pattern.height > 0.0
        && x_step >= pattern.width
        && y_step >= pattern.height
        && pattern.width.is_finite()
        && pattern.height.is_finite()
        && x_step.is_finite()
        && y_step.is_finite())
    {
        return None;
    }
    if pattern
        .origin_offset
        .is_some_and(|origin| !origin.x.is_finite() || !origin.y.is_finite())
    {
        return None;
    }
    Some(pattern)
}

/// Returns the pattern BBox width/height and repeat step for the cell or reflected super-cell.
fn pattern_reflection_geometry(pattern: &PatternFill) -> (f64, f64, f64, f64) {
    let width = pattern.width;
    let height = pattern.height;
    let x_step = pattern.x_step.unwrap_or(width);
    let y_step = pattern.y_step.unwrap_or(height);
    match pattern.reflect {
        PatternReflect::Normal => (width, height, x_step, y_step),
        PatternReflect::Row => (width, y_step + height, x_step, 2.0 * y_step),
        PatternReflect::Column => (x_step + width, height, 2.0 * x_step, y_step),
        PatternReflect::RowAndColumn => {
            (x_step + width, y_step + height, 2.0 * x_step, 2.0 * y_step)
        }
    }
}

/// Returns the cells inside a reflected super-cell as `(x, y, mirror_x, mirror_y)`.
fn pattern_reflection_tiles(pattern: &PatternFill) -> Vec<(f64, f64, bool, bool)> {
    let x_step = pattern.x_step.unwrap_or(pattern.width);
    let y_step = pattern.y_step.unwrap_or(pattern.height);
    match pattern.reflect {
        PatternReflect::Normal => vec![(0.0, 0.0, false, false)],
        PatternReflect::Row => vec![(0.0, 0.0, false, false), (0.0, y_step, false, true)],
        PatternReflect::Column => vec![(0.0, 0.0, false, false), (x_step, 0.0, true, false)],
        PatternReflect::RowAndColumn => vec![
            (0.0, 0.0, false, false),
            (x_step, 0.0, true, false),
            (0.0, y_step, false, true),
            (x_step, y_step, true, true),
        ],
    }
}

fn native_mesh(group: &Group) -> Option<&MeshFill> {
    match group.native_fill.as_deref()? {
        NativeFill::Mesh(mesh) => Some(mesh),
        NativeFill::Pattern(_) => None,
    }
}

fn mesh_triangles(mesh: &MeshFill) -> Option<Vec<[usize; 3]>> {
    let count = mesh.points.len();
    if let Some(triangles) = &mesh.triangles {
        if triangles.is_empty() || triangles.iter().flatten().any(|index| *index >= count) {
            return None;
        }
        return Some(triangles.clone());
    }
    let mut triangles = Vec::new();
    if let Some(per_row) = mesh.vertices_per_row
        && per_row >= 2
        && count >= per_row.saturating_mul(2)
    {
        let rows = count / per_row;
        for row in 0..rows - 1 {
            for column in 0..per_row - 1 {
                let a = row * per_row + column;
                let b = a + 1;
                let c = a + per_row;
                let d = c + 1;
                triangles.push([a, b, d]);
                triangles.push([a, d, c]);
            }
        }
    } else {
        if count < 3 {
            return None;
        }
        for index in 1..count - 1 {
            triangles.push([0, index, index + 1]);
        }
    }
    (!triangles.is_empty()).then_some(triangles)
}

/// Returns the mesh when a group can be written as a native Gouraud shading.
///
/// Per-vertex alpha is encoded with a luminosity soft mask by the writer.
fn native_mesh_fill(group: &Group) -> Option<&MeshFill> {
    if group.transform != Matrix::IDENTITY
        || group.clip.is_none()
        || group.isolated
        || group.knockout
        || group.blend != BlendMode::Normal
        || group.mask.is_some()
        || group.shadow.is_some()
        || group.tiling.is_some()
    {
        return None;
    }
    let mesh = native_mesh(group)?;
    if !mesh.alpha.is_finite()
        || mesh.points.is_empty()
        || mesh
            .points
            .iter()
            .any(|point| !point.position.x.is_finite() || !point.position.y.is_finite())
    {
        return None;
    }
    mesh_triangles(mesh)?;
    Some(mesh)
}

fn mesh_uniform_alpha(mesh: &MeshFill) -> Option<u8> {
    let first = mesh.points.first()?.color.a;
    mesh.points
        .iter()
        .all(|point| point.color.a == first)
        .then_some(first)
}

fn mesh_shading_geometry(mesh: &MeshFill) -> Option<(Vec<[usize; 3]>, Rect)> {
    let triangles = mesh_triangles(mesh)?;
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for triangle in &triangles {
        for index in triangle {
            let point = mesh.points.get(*index)?;
            min_x = min_x.min(point.position.x);
            min_y = min_y.min(point.position.y);
            max_x = max_x.max(point.position.x);
            max_y = max_y.max(point.position.y);
        }
    }
    let width = max_x - min_x;
    let height = max_y - min_y;
    if !(width > 0.0 && height > 0.0 && width.is_finite() && height.is_finite()) {
        return None;
    }
    Some((triangles, Rect::new(min_x, min_y, width, height)))
}

fn push_mesh_vertex(data: &mut Vec<u8>, point: &MeshPoint, bounds: Rect) {
    let max_coordinate = f64::from(u32::MAX);
    let x = ((point.position.x - bounds.x) / bounds.width * max_coordinate)
        .round()
        .clamp(0.0, max_coordinate) as u32;
    let y = ((point.position.y - bounds.y) / bounds.height * max_coordinate)
        .round()
        .clamp(0.0, max_coordinate) as u32;
    data.push(0);
    data.extend_from_slice(&x.to_be_bytes());
    data.extend_from_slice(&y.to_be_bytes());
}

fn build_mesh_shading(
    mesh: &MeshFill,
    model: &PdfColorModel,
    color_space: &str,
) -> Option<(String, Vec<u8>)> {
    let (triangles, bounds) = mesh_shading_geometry(mesh)?;
    let mut data = Vec::new();
    for triangle in &triangles {
        for index in triangle {
            let point = mesh.points.get(*index)?;
            push_mesh_vertex(&mut data, point, bounds);
            for channel in 0..model.len() {
                let value = (model.component(&point.color, channel) * 255.0)
                    .round()
                    .clamp(0.0, 255.0) as u8;
                data.push(value);
            }
        }
    }
    let decode = format!(
        "{} {} {} {} {}",
        number(bounds.x),
        number(bounds.right()),
        number(bounds.y),
        number(bounds.bottom()),
        model.decode()
    );
    let dict = format!(
        "/ShadingType 4 /ColorSpace {color_space} /BitsPerCoordinate 32 /BitsPerComponent 8 /BitsPerFlag 8 /Decode [{decode}] /Filter /FlateDecode"
    );
    Some((dict, data))
}

fn build_mesh_alpha_shading(mesh: &MeshFill) -> Option<(String, Vec<u8>)> {
    let (triangles, bounds) = mesh_shading_geometry(mesh)?;
    let mut data = Vec::new();
    for triangle in &triangles {
        for index in triangle {
            let point = mesh.points.get(*index)?;
            push_mesh_vertex(&mut data, point, bounds);
            data.push(point.color.a);
        }
    }
    let dict = format!(
        "/ShadingType 4 /ColorSpace /DeviceGray /BitsPerCoordinate 32 /BitsPerComponent 8 /BitsPerFlag 8 /Decode [{} {} {} {} 0 1] /Filter /FlateDecode",
        number(bounds.x),
        number(bounds.right()),
        number(bounds.y),
        number(bounds.bottom()),
    );
    Some((dict, data))
}

fn transparency_group_entry(isolated: bool, knockout: bool) -> String {
    let mut entry = String::from("/Group << /S /Transparency /CS /DeviceRGB");
    if isolated {
        entry.push_str(" /I true");
    }
    if knockout {
        entry.push_str(" /K true");
    }
    entry.push_str(" >>");
    entry
}

fn element_bounds(element: &Element) -> Option<Rect> {
    match element {
        Element::Path(path) => {
            let mut bounds = path.path.bounds()?;
            if let Some(stroke) = &path.stroke {
                bounds = expand_rect(
                    bounds,
                    stroke.style.width * 0.5 * stroke.style.miter_limit.max(1.0),
                );
            }
            Some(path.transform.transform_rect(bounds))
        }
        Element::Text(text) => {
            let first = text.run.glyphs.first()?;
            let mut min_x = first.x;
            let mut max_x = first.x + first.advance;
            let mut baseline = first.y;
            for glyph in text.run.glyphs.iter().skip(1) {
                min_x = min_x.min(glyph.x);
                max_x = max_x.max(glyph.x + glyph.advance);
                baseline = baseline.max(glyph.y);
            }
            let height = text.font_size.max(0.1);
            let mut local = Rect::new(
                min_x,
                baseline - height,
                (max_x - min_x).max(0.1),
                height * 1.2,
            );
            if let Some(stroke) = &text.stroke {
                local = expand_rect(
                    local,
                    stroke.style.width * 0.5 * stroke.style.miter_limit.max(1.0),
                );
            }
            Some(text.transform.transform_rect(local))
        }
        Element::Image(image) => {
            if image.rect.width <= 0.0 || image.rect.height <= 0.0 {
                return None;
            }
            Some(image.transform.transform_rect(image.rect))
        }
        Element::Group(group) => group_element_bounds(group),
        Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
            let rect = annotation.info.rect;
            let appearance = group_bounds(&annotation.appearance.children)
                .map(|bounds| annotation.appearance.transform.transform_rect(bounds))
                .map(|bounds| Matrix::translate(rect.x, rect.y).transform_rect(bounds));
            Some(match appearance {
                Some(bounds) => union_rect(rect, bounds),
                None => rect,
            })
        }
        Element::OptionalContent(optional) => group_bounds(&optional.children),
        _ => None,
    }
}

fn group_element_bounds(group: &Group) -> Option<Rect> {
    group_bounds(&group.children).map(|bounds| group.transform.transform_rect(bounds))
}

fn group_bounds(children: &[Element]) -> Option<Rect> {
    children
        .iter()
        .filter_map(element_bounds)
        .reduce(union_rect)
}

fn union_rect(left: Rect, right: Rect) -> Rect {
    let x = left.x.min(right.x);
    let y = left.y.min(right.y);
    let right_edge = (left.x + left.width).max(right.x + right.width);
    let bottom_edge = (left.y + left.height).max(right.y + right.height);
    Rect::new(x, y, right_edge - x, bottom_edge - y)
}

fn expand_rect(rect: Rect, amount: f64) -> Rect {
    Rect::new(
        rect.x - amount,
        rect.y - amount,
        rect.width + amount * 2.0,
        rect.height + amount * 2.0,
    )
}

struct ContentResources<'a> {
    images: &'a HashMap<AssetId, ImageResource>,
    gradients: &'a HashMap<String, ShadingResource>,
    fonts: &'a HashMap<AssetId, FontResource>,
    alphas: &'a HashMap<u8, String>,
    blends: &'a HashMap<BlendMode, String>,
    optional_content: &'a HashMap<Vec<String>, String>,
    hidden_optional_content: &'a HashMap<Vec<String>, String>,
    forms: &'a HashMap<usize, FormUse>,
    patterns: &'a HashMap<usize, String>,
    mesh_shadings: &'a HashMap<usize, String>,
    mesh_masks: &'a HashMap<usize, String>,
    color_spaces: &'a HashMap<ColorSourceSpace, String>,
    native_annotations: &'a HashSet<usize>,
}

struct ContentBuilder<'a> {
    content: String,
    current: Point,
    start: Point,
    resources: &'a ContentResources<'a>,
}

impl<'a> ContentBuilder<'a> {
    fn new(resources: &'a ContentResources<'a>) -> Self {
        Self {
            content: String::new(),
            current: Point::default(),
            start: Point::default(),
            resources,
        }
    }

    fn raw(&mut self, text: &str) {
        self.content.push_str(text);
    }

    fn into_bytes(self) -> Vec<u8> {
        self.content.into_bytes()
    }

    fn group(&mut self, group: &Group, inherited: f32) {
        if let Some(tiling_group) = pattern_fill_tiling(group)
            && let Some(name) = self.resources.patterns.get(&group_key(tiling_group))
        {
            let opacity = inherited * group.opacity.clamp(0.0, 1.0);
            self.pattern_fill(group, name, opacity);
            return;
        }
        if let Some(pattern) = native_pattern_fill(group)
            && let Some(name) = self.resources.patterns.get(&group_key(group))
        {
            let opacity = inherited * group.opacity.clamp(0.0, 1.0) * pattern.alpha.clamp(0.0, 1.0);
            self.pattern_fill(group, name, opacity);
            return;
        }
        if let Some(mesh) = native_mesh_fill(group)
            && let Some(name) = self.resources.mesh_shadings.get(&group_key(group))
        {
            self.mesh_fill(group, mesh, name, inherited);
            return;
        }
        if let Some(form) = self.resources.forms.get(&group_key(group)) {
            self.form_invocation(form);
            return;
        }
        self.group_contents(group, inherited, true);
    }

    fn pattern_fill(&mut self, group: &Group, pattern: &str, opacity: f32) {
        let Some(clip) = tiling_pattern_clip(group) else {
            return;
        };
        self.raw("q\n");
        self.apply_alpha(opacity);
        self.raw("/Pattern cs\n");
        self.raw(&format!("/{pattern} scn\n"));
        self.path(&clip.path);
        match clip.rule {
            ofdbox_folio_ir::FillRule::NonZero => self.raw("f\n"),
            ofdbox_folio_ir::FillRule::EvenOdd => self.raw("f*\n"),
        }
        self.raw("Q\n");
    }

    fn mesh_fill(&mut self, group: &Group, mesh: &MeshFill, shading: &str, inherited: f32) {
        let Some(clip) = &group.clip else {
            return;
        };
        let opacity = inherited * group.opacity.clamp(0.0, 1.0) * mesh.alpha.clamp(0.0, 1.0);
        if mesh.extend
            && let Some(back) = mesh.back_color.clone()
        {
            self.raw("q\n");
            self.apply_alpha(opacity * f32::from(back.a) / 255.0);
            self.set_fill_color(back);
            self.path(&clip.path);
            match clip.rule {
                ofdbox_folio_ir::FillRule::NonZero => self.raw("f\n"),
                ofdbox_folio_ir::FillRule::EvenOdd => self.raw("f*\n"),
            }
            self.raw("Q\n");
        }
        let uniform_alpha = mesh_uniform_alpha(mesh);
        let point_alpha = uniform_alpha.map_or(1.0, |alpha| f32::from(alpha) / 255.0);
        self.raw("q\n");
        self.apply_alpha(opacity * point_alpha);
        if uniform_alpha.is_none()
            && let Some(mask) = self.resources.mesh_masks.get(&group_key(group))
        {
            self.raw(&format!("/{mask} gs\n"));
        }
        self.path(&clip.path);
        match clip.rule {
            ofdbox_folio_ir::FillRule::NonZero => self.raw("W n\n"),
            ofdbox_folio_ir::FillRule::EvenOdd => self.raw("W* n\n"),
        }
        self.raw(&format!("/{shading} sh\n"));
        self.raw("Q\n");
    }

    fn form_invocation(&mut self, form: &FormUse) {
        self.raw("q\n");
        if let Some(opacity) = form.opacity
            && let Some(name) = self.resources.alphas.get(&opacity)
        {
            self.raw(&format!("/{name} gs\n"));
        }
        if let Some(blend) = &form.blend {
            self.raw(&format!("/{blend} gs\n"));
        }
        if let Some(mask) = &form.mask {
            self.raw(&format!("/{mask} gs\n"));
        }
        self.raw(&format!("/{} Do\n", form.name));
        self.raw("Q\n");
    }

    fn group_contents(&mut self, group: &Group, inherited: f32, apply_blend: bool) {
        let opacity = inherited * group.opacity.clamp(0.0, 1.0);
        self.group_contents_at(group, opacity, apply_blend);
    }

    fn group_contents_at(&mut self, group: &Group, opacity: f32, apply_blend: bool) {
        self.raw("q\n");
        if apply_blend
            && group.blend != BlendMode::Normal
            && let Some(name) = self.resources.blends.get(&group.blend)
        {
            self.raw(&format!("/{name} gs\n"));
        }
        self.matrix(group.transform);
        if let Some(clip) = &group.clip {
            self.path(&clip.path);
            match clip.rule {
                ofdbox_folio_ir::FillRule::NonZero => self.raw("W n\n"),
                ofdbox_folio_ir::FillRule::EvenOdd => self.raw("W* n\n"),
            }
        }
        for child in &group.children {
            self.element(child, opacity);
        }
        self.raw("Q\n");
    }

    fn elements(&mut self, children: &[Element], opacity: f32) {
        for child in children {
            self.element(child, opacity);
        }
    }

    fn element(&mut self, child: &Element, opacity: f32) {
        match child {
            Element::Group(group) => self.group(group, opacity),
            Element::Path(path) => self.path_element(path, opacity),
            Element::Image(image) => self.image_element(image, opacity),
            Element::Text(text) => self.text_element(text, opacity),
            Element::Annotation(annotation) if annotation.info.is_visible_for_rendering() => {
                if !self
                    .resources
                    .native_annotations
                    .contains(&annotation_key(annotation))
                {
                    self.annotation(annotation, opacity);
                }
            }
            Element::OptionalContent(optional) => {
                self.optional_content(optional, opacity);
            }
            _ => {}
        }
    }

    fn optional_content(&mut self, optional: &OptionalContentElement, opacity: f32) {
        let resources = if optional.visible {
            self.resources.optional_content
        } else {
            self.resources.hidden_optional_content
        };
        if let Some(name) = resources.get(&optional.groups) {
            self.raw(&format!("/OC /{name} BDC\n"));
            self.elements(&optional.children, opacity);
            self.raw("EMC\n");
        } else if optional.visible {
            self.elements(&optional.children, opacity);
        }
    }

    fn annotation(&mut self, annotation: &AnnotationElement, opacity: f32) {
        self.raw("q\n");
        self.matrix(Matrix::translate(
            annotation.info.rect.x,
            annotation.info.rect.y,
        ));
        self.group(&annotation.appearance, opacity);
        self.raw("Q\n");
    }

    fn apply_alpha(&mut self, alpha: f32) {
        if let Some(name) = self.resources.alphas.get(&alpha_byte(alpha)).cloned() {
            self.raw(&format!("/{name} gs\n"));
        }
    }

    fn path_element(&mut self, element: &PathElement, opacity: f32) {
        let transformed = element.transform != Matrix::IDENTITY;
        if transformed {
            self.raw("q\n");
            self.matrix(element.transform);
        }
        if let Some(paint) = &element.fill {
            let alpha = opacity * paint_alpha(paint);
            self.raw("q\n");
            self.apply_alpha(alpha);
            if let Some(name) = self.gradient_name(paint) {
                self.path(&element.path);
                match element.rule {
                    ofdbox_folio_ir::FillRule::NonZero => self.raw("W n\n"),
                    ofdbox_folio_ir::FillRule::EvenOdd => self.raw("W* n\n"),
                }
                if let Some(transform) = radial_ellipse_transform_for_paint(paint) {
                    self.matrix(transform);
                }
                self.raw(&format!("/{name} sh\n"));
            } else if let Some(color) = solid_paint(paint) {
                self.path(&element.path);
                self.set_fill_color(color);
                match element.rule {
                    ofdbox_folio_ir::FillRule::NonZero => self.raw("f\n"),
                    ofdbox_folio_ir::FillRule::EvenOdd => self.raw("f*\n"),
                }
            }
            self.raw("Q\n");
        }
        if let Some(stroke) = &element.stroke
            && let Some(color) = solid_paint(&stroke.paint)
        {
            self.raw("q\n");
            self.apply_alpha(opacity * paint_alpha(&stroke.paint));
            self.path(&element.path);
            self.set_stroke_color(color);
            self.set_stroke_style(&stroke.style);
            self.raw("S\nQ\n");
        }
        if transformed {
            self.raw("Q\n");
        }
    }

    fn text_element(&mut self, element: &TextElement, opacity: f32) {
        if element.stroke.is_none()
            && let Some(resource) = self.resources.fonts.get(&element.font.id())
            && resource.embedded
            && let Some(color) = element.fill.as_ref().and_then(solid_paint)
        {
            let alpha = opacity * f32::from(color.a) / 255.0;
            self.embedded_text(element, resource, color, alpha);
            return;
        }
        self.outline_text(element, opacity);
    }

    fn embedded_text(
        &mut self,
        element: &TextElement,
        resource: &FontResource,
        color: Rgba,
        opacity: f32,
    ) {
        self.raw("q\n");
        self.apply_alpha(opacity);
        self.set_fill_color(color);
        self.raw("BT\n");
        self.raw(&format!(
            "/{} {} Tf\n",
            resource.name,
            number(element.font_size)
        ));
        for glyph in &element.run.glyphs {
            let Ok(glyph_id) = u16::try_from(glyph.id) else {
                continue;
            };
            let transform = Matrix::scale(1.0, -1.0)
                .then(Matrix::translate(glyph.x, glyph.y))
                .then(element.transform);
            self.raw(&format!(
                "{} {} {} {} {} {} Tm\n",
                matrix_number(transform.a),
                matrix_number(transform.b),
                matrix_number(transform.c),
                matrix_number(transform.d),
                matrix_number(transform.e),
                matrix_number(transform.f)
            ));
            self.raw(&format!("<{glyph_id:04X}> Tj\n"));
        }
        self.raw("ET\nQ\n");
    }

    fn outline_text(&mut self, element: &TextElement, opacity: f32) {
        let Ok(face) = ttf_parser::Face::parse(element.font.data(), element.font.face_index())
        else {
            return;
        };
        let units = face.units_per_em();
        if units == 0 {
            return;
        }
        let fill = element.fill.as_ref().and_then(solid_paint);
        let stroke = element
            .stroke
            .as_ref()
            .and_then(|stroke| solid_paint(&stroke.paint).map(|color| (color, &stroke.style)));
        if fill.is_none() && stroke.is_none() {
            return;
        }
        // Glyph paths stay in font units; this scale maps them to text-local
        // millimetres before the element transform, matching the renderer.
        let scale = element.font_size / f64::from(units);
        if !(scale.is_finite() && scale > 0.0) {
            return;
        }
        let mut glyphs = Vec::new();
        for glyph in &element.run.glyphs {
            let Ok(glyph_id) = u16::try_from(glyph.id) else {
                continue;
            };
            let mut builder = GlyphPathBuilder::default();
            if face
                .outline_glyph(ttf_parser::GlyphId(glyph_id), &mut builder)
                .is_none()
                || builder.path.is_empty()
            {
                continue;
            }
            let transform = Matrix::scale(scale, -scale)
                .then(Matrix::translate(glyph.x, glyph.y))
                .then(element.transform);
            glyphs.push((builder.path, transform));
        }
        if glyphs.is_empty() {
            return;
        }
        if let Some(color) = fill {
            self.raw("q\n");
            self.apply_alpha(opacity * f32::from(color.a) / 255.0);
            self.set_fill_color(color);
            for (path, transform) in &glyphs {
                self.raw("q\n");
                self.matrix(*transform);
                self.path(path);
                self.raw("f\nQ\n");
            }
            self.raw("Q\n");
        }
        if let Some((color, style)) = stroke {
            // PDF line width lives in current user space, which includes the
            // glyph-unit-to-millimetre scale here. The style width is expressed
            // in text-local millimetres, so compensate for that scale.
            let mut adjusted = style.clone();
            adjusted.width = style.width / scale;
            adjusted.dash_offset = style.dash_offset / scale;
            adjusted.dash = style.dash.iter().map(|value| value / scale).collect();
            self.raw("q\n");
            self.apply_alpha(opacity * f32::from(color.a) / 255.0);
            self.set_stroke_color(color);
            self.set_stroke_style(&adjusted);
            for (path, transform) in &glyphs {
                self.raw("q\n");
                self.matrix(*transform);
                self.path(path);
                self.raw("S\nQ\n");
            }
            self.raw("Q\n");
        }
    }

    fn gradient_name(&self, paint: &Paint) -> Option<String> {
        self.resources
            .gradients
            .get(&format!("{paint:?}"))
            .map(|resource| resource.name.clone())
    }

    fn image_element(&mut self, element: &ImageElement, opacity: f32) {
        let Some(resource) = self.resources.images.get(&element.image.id()) else {
            return;
        };
        self.raw("q\n");
        self.apply_alpha(opacity * element.alpha);
        let flip = Matrix::scale(1.0, -1.0).then(Matrix::translate(0.0, 1.0));
        let width = if element.rect.width > 0.0 {
            element.rect.width
        } else {
            f64::from(resource.width.max(1))
        };
        let height = if element.rect.height > 0.0 {
            element.rect.height
        } else {
            f64::from(resource.height.max(1))
        };
        let transform = flip
            .then(Matrix::scale(width, height))
            .then(Matrix::translate(element.rect.x, element.rect.y))
            .then(element.transform);
        self.matrix(transform);
        self.raw(&format!("/{} Do\nQ\n", resource.name));
    }

    fn set_fill_color(&mut self, color: Rgba) {
        if let Some(ColorSource::ColorSpace { values, space }) = color.color_source_ref()
            && let Some(name) = self.resources.color_spaces.get(space)
        {
            let values = values
                .iter()
                .take(space.components())
                .map(|value| number(f64::from(*value)))
                .collect::<Vec<_>>();
            if !values.is_empty() {
                self.raw(&format!("/{name} cs\n{} scn\n", values.join(" ")));
                return;
            }
        }
        let operator = match color.color_source() {
            Some(ColorSource::Gray(value)) => format!("{} g\n", number(f64::from(value))),
            Some(ColorSource::Rgb(values)) => format!(
                "{} {} {} rg\n",
                number(f64::from(values[0])),
                number(f64::from(values[1])),
                number(f64::from(values[2]))
            ),
            Some(ColorSource::Cmyk(values)) => format!(
                "{} {} {} {} k\n",
                number(f64::from(values[0])),
                number(f64::from(values[1])),
                number(f64::from(values[2])),
                number(f64::from(values[3]))
            ),
            Some(ColorSource::ColorSpace { .. }) | None => format!(
                "{} {} {} rg\n",
                rgb_number(color.r),
                rgb_number(color.g),
                rgb_number(color.b)
            ),
        };
        self.raw(&operator);
    }

    fn set_stroke_color(&mut self, color: Rgba) {
        if let Some(ColorSource::ColorSpace { values, space }) = color.color_source_ref()
            && let Some(name) = self.resources.color_spaces.get(space)
        {
            let values = values
                .iter()
                .take(space.components())
                .map(|value| number(f64::from(*value)))
                .collect::<Vec<_>>();
            if !values.is_empty() {
                self.raw(&format!("/{name} CS\n{} SCN\n", values.join(" ")));
                return;
            }
        }
        let operator = match color.color_source() {
            Some(ColorSource::Gray(value)) => format!("{} G\n", number(f64::from(value))),
            Some(ColorSource::Rgb(values)) => format!(
                "{} {} {} RG\n",
                number(f64::from(values[0])),
                number(f64::from(values[1])),
                number(f64::from(values[2]))
            ),
            Some(ColorSource::Cmyk(values)) => format!(
                "{} {} {} {} K\n",
                number(f64::from(values[0])),
                number(f64::from(values[1])),
                number(f64::from(values[2])),
                number(f64::from(values[3]))
            ),
            Some(ColorSource::ColorSpace { .. }) | None => format!(
                "{} {} {} RG\n",
                rgb_number(color.r),
                rgb_number(color.g),
                rgb_number(color.b)
            ),
        };
        self.raw(&operator);
    }

    fn set_stroke_style(&mut self, style: &StrokeStyle) {
        self.raw(&format!("{} w\n", number(style.width)));
        let cap = match style.cap {
            LineCap::Butt => 0,
            LineCap::Round => 1,
            LineCap::Square => 2,
        };
        let join = match style.join {
            LineJoin::Miter => 0,
            LineJoin::Round => 1,
            LineJoin::Bevel => 2,
        };
        self.raw(&format!(
            "{cap} J\n{join} j\n{} M\n",
            number(style.miter_limit)
        ));
        if style.dash.is_empty() {
            self.raw("[] 0 d\n");
        } else {
            let dashes = style
                .dash
                .iter()
                .map(|value| number(*value))
                .collect::<Vec<_>>()
                .join(" ");
            self.raw(&format!("[{dashes}] {} d\n", number(style.dash_offset)));
        }
    }

    fn matrix(&mut self, matrix: Matrix) {
        if matrix != Matrix::IDENTITY {
            self.raw(&format!(
                "{} {} {} {} {} {} cm\n",
                matrix_number(matrix.a),
                matrix_number(matrix.b),
                matrix_number(matrix.c),
                matrix_number(matrix.d),
                matrix_number(matrix.e),
                matrix_number(matrix.f)
            ));
        }
    }

    fn path(&mut self, path: &Path) {
        for segment in path.segments() {
            match *segment {
                PathSegment::MoveTo(point) => self.point("m", point),
                PathSegment::LineTo(point) => self.point("l", point),
                PathSegment::QuadTo(control, to) => {
                    let current = self.current;
                    let c1 = Point::new(
                        current.x + (control.x - current.x) * 2.0 / 3.0,
                        current.y + (control.y - current.y) * 2.0 / 3.0,
                    );
                    let c2 = Point::new(
                        to.x + (control.x - to.x) * 2.0 / 3.0,
                        to.y + (control.y - to.y) * 2.0 / 3.0,
                    );
                    self.curve(c1, c2, to);
                }
                PathSegment::CubicTo(control1, control2, to) => self.curve(control1, control2, to),
                PathSegment::ArcTo {
                    rx,
                    ry,
                    rotation,
                    large_arc,
                    sweep,
                    to,
                } => self.arc(rx, ry, rotation, large_arc, sweep, to),
                PathSegment::Close => {
                    self.raw("h\n");
                    self.current = self.start;
                }
                _ => {}
            }
        }
    }

    fn point(&mut self, op: &str, point: Point) {
        self.raw(&format!("{} {} {op}\n", number(point.x), number(point.y)));
        self.current = point;
        if op == "m" {
            self.start = point;
        }
    }

    fn curve(&mut self, control1: Point, control2: Point, to: Point) {
        self.raw(&format!(
            "{} {} {} {} {} {} c\n",
            number(control1.x),
            number(control1.y),
            number(control2.x),
            number(control2.y),
            number(to.x),
            number(to.y)
        ));
        self.current = to;
    }

    fn arc(&mut self, rx: f64, ry: f64, rotation: f64, large_arc: bool, sweep: bool, to: Point) {
        use kurbo::{Arc as KurboArc, SvgArc, Vec2};
        let arc = SvgArc {
            from: kurbo::Point::new(self.current.x, self.current.y),
            to: kurbo::Point::new(to.x, to.y),
            radii: Vec2::new(rx, ry),
            x_rotation: rotation,
            large_arc,
            sweep,
        };
        if let Some(arc) = KurboArc::from_svg_arc(&arc) {
            arc.to_cubic_beziers(0.1, |p1, p2, p3| {
                self.curve(
                    Point::new(p1.x, p1.y),
                    Point::new(p2.x, p2.y),
                    Point::new(p3.x, p3.y),
                );
            });
        } else {
            self.point("l", to);
        }
    }
}

#[derive(Default)]
struct GlyphPathBuilder {
    path: Path,
}

impl ttf_parser::OutlineBuilder for GlyphPathBuilder {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(Point::new(f64::from(x), f64::from(y)));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(Point::new(f64::from(x), f64::from(y)));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path.quadratic_to(
            Point::new(f64::from(x1), f64::from(y1)),
            Point::new(f64::from(x), f64::from(y)),
        );
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path.cubic_to(
            Point::new(f64::from(x1), f64::from(y1)),
            Point::new(f64::from(x2), f64::from(y2)),
            Point::new(f64::from(x), f64::from(y)),
        );
    }

    fn close(&mut self) {
        self.path.close();
    }
}

fn can_embed_font(font: &FontAsset) -> bool {
    if font.data().starts_with(b"ttcf") {
        return false;
    }
    let Ok(face) = ttf_parser::Face::parse(font.data(), font.face_index()) else {
        return false;
    };
    [b"head", b"hhea", b"hmtx", b"maxp", b"glyf", b"loca"]
        .iter()
        .all(|tag| {
            face.raw_face()
                .table(ttf_parser::Tag::from_bytes(tag))
                .is_some()
        })
}

fn solid_paint(paint: &Paint) -> Option<Rgba> {
    match paint {
        Paint::Color(color) => Some(color.clone()),
        _ => None,
    }
}

fn pdf_text_string(value: &str) -> String {
    if value.is_ascii() {
        let mut text = String::from("(");
        for ch in value.chars() {
            match ch {
                '(' => text.push_str("\\("),
                ')' => text.push_str("\\)"),
                '\\' => text.push_str("\\\\"),
                '\n' => text.push_str("\\n"),
                '\r' => text.push_str("\\r"),
                '\t' => text.push_str("\\t"),
                ch if ch.is_control() => text.push_str(&format!("\\{:03o}", ch as u32)),
                ch => text.push(ch),
            }
        }
        text.push(')');
        text
    } else {
        let mut text = String::from("<FEFF");
        for unit in value.encode_utf16() {
            text.push_str(&format!("{unit:04X}"));
        }
        text.push('>');
        text
    }
}

fn pdf_byte_string(bytes: &[u8]) -> String {
    let mut text = String::from("(");
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                text.push('\\');
                text.push(byte as char);
            }
            b'\n' => text.push_str("\\n"),
            b'\r' => text.push_str("\\r"),
            b'\t' => text.push_str("\\t"),
            0x20..=0x7e => text.push(byte as char),
            _ => text.push_str(&format!("\\{byte:03o}")),
        }
    }
    text.push(')');
    text
}

fn pdf_date(value: DateTime) -> String {
    let offset = value.utc_offset_minutes;
    let sign = if offset < 0 { '-' } else { '+' };
    let absolute = offset.unsigned_abs();
    format!(
        "D:{:04}{:02}{:02}{:02}{:02}{:02}{sign}{:02}'{:02}'",
        value.year,
        value.month,
        value.day,
        value.hour,
        value.minute,
        value.second,
        absolute / 60,
        absolute % 60,
    )
}

fn pdf_name(value: &str) -> String {
    let mut name = String::from("/");
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            name.push(char::from(byte));
        } else {
            name.push_str(&format!("#{byte:02X}"));
        }
    }
    name
}

struct FormWidgetAppearance {
    dict: String,
    state: Option<String>,
}

fn form_helvetica_font(writer: &mut PdfWriter, font: &mut Option<u32>) -> u32 {
    if let Some(id) = *font {
        return id;
    }
    let id = writer.add(
        b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_vec(),
    );
    *font = Some(id);
    id
}

fn form_appearance_stream(
    writer: &mut PdfWriter,
    width: f64,
    height: f64,
    content: &str,
    font: Option<u32>,
) -> u32 {
    let resources = font
        .map(|id| format!(" /Resources << /Font << /Helv {id} 0 R >> >>"))
        .unwrap_or_default();
    let dict = format!(
        "/Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 {} {}]{resources}",
        number(width),
        number(height)
    );
    writer.stream(&dict, content.as_bytes())
}

fn form_appearance_frame(widget: &FormFieldWidgetInfo, width: f64, height: f64) -> String {
    let mut content = String::new();
    if let Some(color) = widget.background_color.clone() {
        content.push_str(&format!(
            "q {} {} {} rg 0 0 {} {} re f Q\n",
            rgb_number(color.r),
            rgb_number(color.g),
            rgb_number(color.b),
            number(width),
            number(height)
        ));
    }
    if let Some(color) = widget.border_color.clone() {
        let inset = 0.5_f64.min(width / 4.0).min(height / 4.0);
        let inner_width = (width - 2.0 * inset).max(0.0);
        let inner_height = (height - 2.0 * inset).max(0.0);
        content.push_str(&format!(
            "q {} {} {} RG 1 w {} {} {} {} re S Q\n",
            rgb_number(color.r),
            rgb_number(color.g),
            rgb_number(color.b),
            number(inset),
            number(inset),
            number(inner_width),
            number(inner_height)
        ));
    }
    content
}

#[allow(clippy::too_many_arguments)]
fn form_text_appearance(
    writer: &mut PdfWriter,
    widget: &FormFieldWidgetInfo,
    width: f64,
    height: f64,
    text: &str,
    flags: i64,
    quadding: Option<i64>,
    font: &mut Option<u32>,
) -> Option<u32> {
    let password = flags & (1 << 13) != 0;
    let multiline = flags & (1 << 12) != 0;
    let source = if password {
        "*".repeat(text.chars().count())
    } else if multiline {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text.replace(['\r', '\n'], " ")
    };
    let margin = 2.0;
    let mut font_size = (height * 0.6).clamp(4.0, 12.0);
    let mut lines = if multiline {
        Vec::new()
    } else {
        vec![source.clone()]
    };
    if multiline {
        for _ in 0..8 {
            let max_chars = (((width - 2.0 * margin).max(font_size * 0.5) / (font_size * 0.5))
                .floor()
                .max(1.0)) as usize;
            lines.clear();
            for raw in source.split('\n') {
                lines.extend(wrap_form_line(raw, max_chars));
            }
            if lines.len() as f64 * font_size * 1.2 <= height - 2.0 * margin || font_size <= 4.0 {
                break;
            }
            font_size = (font_size * 0.85).max(4.0);
        }
    }
    let encoded = lines
        .iter()
        .map(|line| encode_winansi_checked(line))
        .collect::<Option<Vec<_>>>()?;
    let font_id = form_helvetica_font(writer, font);
    let line_height = font_size * 1.2;
    let base_y = if lines.len() == 1 {
        ((height - font_size) / 2.0).max(1.0)
    } else {
        height - margin - font_size * 0.8
    };
    let mut content = form_appearance_frame(widget, width, height);
    for (index, (line, bytes)) in lines.iter().zip(encoded.iter()).enumerate() {
        if line.is_empty() {
            continue;
        }
        let estimated = line.chars().count() as f64 * font_size * 0.5;
        let x = match quadding {
            Some(1) => ((width - estimated) / 2.0).max(margin),
            Some(2) => (width - estimated - margin).max(margin),
            _ => margin,
        };
        let y = base_y - index as f64 * line_height;
        if lines.len() > 1 && y < -font_size {
            break;
        }
        content.push_str(&format!(
            "BT /Helv {} Tf 0 g {} {} Td {} Tj ET\n",
            number(font_size),
            number(x),
            number(y),
            pdf_byte_string(bytes)
        ));
    }
    Some(form_appearance_stream(
        writer,
        width,
        height,
        &content,
        Some(font_id),
    ))
}

fn wrap_form_line(line: &str, max_chars: usize) -> Vec<String> {
    if line.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut current = String::new();
    for character in line.chars() {
        if current.chars().count() >= max_chars {
            lines.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
}

fn encode_winansi_checked(text: &str) -> Option<Vec<u8>> {
    use crate::glyph_names::{BaseEncoding, name_to_unicode};
    let mut bytes = Vec::with_capacity(text.len());
    for character in text.chars() {
        let code = (0..=255_u8).find(|code| {
            BaseEncoding::WinAnsi
                .glyph_name(*code)
                .and_then(name_to_unicode)
                == Some(character)
        })?;
        bytes.push(code);
    }
    Some(bytes)
}

#[allow(clippy::too_many_arguments)]
fn form_comb_appearance(
    writer: &mut PdfWriter,
    widget: &FormFieldWidgetInfo,
    width: f64,
    height: f64,
    text: &str,
    flags: i64,
    max_length: i64,
    font: &mut Option<u32>,
) -> Option<u32> {
    if max_length <= 0 {
        return None;
    }
    let cells = max_length as usize;
    let password = flags & (1 << 13) != 0;
    let source = if password {
        "*".repeat(text.chars().count())
    } else {
        text.replace(['\r', '\n'], " ")
    };
    let characters: Vec<char> = source.chars().take(cells).collect();
    let bytes = characters
        .iter()
        .map(|character| encode_winansi_checked(&character.to_string()))
        .collect::<Option<Vec<_>>>()?;
    let margin = 1.0;
    let cell_width = (width - 2.0 * margin) / cells as f64;
    if cell_width <= 0.0 {
        return None;
    }
    let font_size = (height * 0.55).min(cell_width * 1.2).clamp(4.0, 12.0);
    let font_id = form_helvetica_font(writer, font);
    let mut content = form_appearance_frame(widget, width, height);
    if cells > 1 {
        let (red, green, blue) = widget.border_color.as_ref().map_or_else(
            || ("0.7".to_owned(), "0.7".to_owned(), "0.7".to_owned()),
            |color| {
                (
                    rgb_number(color.r),
                    rgb_number(color.g),
                    rgb_number(color.b),
                )
            },
        );
        for cell in 1..cells {
            let x = margin + cell_width * cell as f64;
            content.push_str(&format!(
                "q {red} {green} {blue} RG 0.5 w {} {} m {} {} l S Q\n",
                number(x),
                number(margin),
                number(x),
                number(height - margin)
            ));
        }
    }
    for (index, bytes) in bytes.iter().enumerate() {
        if bytes.is_empty() {
            continue;
        }
        let x =
            margin + cell_width * index as f64 + ((cell_width - font_size * 0.5) / 2.0).max(0.0);
        let y = ((height - font_size) / 2.0).max(1.0);
        content.push_str(&format!(
            "BT /Helv {} Tf 0 g {} {} Td {} Tj ET\n",
            number(font_size),
            number(x),
            number(y),
            pdf_byte_string(bytes)
        ));
    }
    Some(form_appearance_stream(
        writer,
        width,
        height,
        &content,
        Some(font_id),
    ))
}

#[allow(clippy::too_many_arguments)]
fn form_list_appearance(
    writer: &mut PdfWriter,
    widget: &FormFieldWidgetInfo,
    width: f64,
    height: f64,
    options: &[String],
    selected: &[usize],
    font: &mut Option<u32>,
) -> Option<u32> {
    if options.is_empty() {
        return None;
    }
    let margin = 2.0;
    let available = (height - 2.0 * margin).max(1.0);
    let max_rows = (available / (4.0 * 1.2)).floor().max(1.0) as usize;
    let shown = options.len().min(max_rows);
    let offset = selected
        .first()
        .copied()
        .unwrap_or(0)
        .min(options.len().saturating_sub(shown));
    let row_height = available / shown as f64;
    let font_size = (row_height * 0.7).clamp(4.0, 12.0);
    let encoded = (offset..offset + shown)
        .map(|index| encode_winansi_checked(&options[index]))
        .collect::<Option<Vec<_>>>()?;
    let font_id = form_helvetica_font(writer, font);
    let mut content = form_appearance_frame(widget, width, height);
    for (row, bytes) in encoded.iter().enumerate() {
        let index = offset + row;
        let top = height - margin - row as f64 * row_height;
        if selected.contains(&index) {
            content.push_str(&format!(
                "q 0.72 0.82 1 rg {} {} {} {} re f Q\n",
                number(1.0),
                number(top - row_height),
                number((width - 2.0).max(0.0)),
                number(row_height)
            ));
        }
        let y = top - row_height + (row_height - font_size) / 2.0 + font_size * 0.2;
        content.push_str(&format!(
            "BT /Helv {} Tf 0 g {} {} Td {} Tj ET\n",
            number(font_size),
            number(margin),
            number(y),
            pdf_byte_string(bytes)
        ));
    }
    Some(form_appearance_stream(
        writer,
        width,
        height,
        &content,
        Some(font_id),
    ))
}

fn form_button_appearance(
    writer: &mut PdfWriter,
    widget: &FormFieldWidgetInfo,
    width: f64,
    height: f64,
    on: bool,
    radio: bool,
) -> u32 {
    let mut content = form_appearance_frame(widget, width, height);
    if on {
        if radio {
            let radius = (width.min(height) * 0.22).max(0.5);
            let cx = width / 2.0;
            let cy = height / 2.0;
            content.push_str(&format!(
                "q 0 g {} {} {} {} re f Q\n",
                number(cx - radius),
                number(cy - radius),
                number(radius * 2.0),
                number(radius * 2.0)
            ));
        } else {
            content.push_str(&format!(
                "q 0 G {} w {} {} m {} {} l {} {} l S Q\n",
                number((height * 0.08).clamp(0.75, 2.0)),
                number(width * 0.2),
                number(height * 0.45),
                number(width * 0.42),
                number(height * 0.2),
                number(width * 0.8),
                number(height * 0.75)
            ));
        }
    }
    form_appearance_stream(writer, width, height, &content, None)
}

fn form_choice_selected_indices(field: &FormFieldInfo) -> Vec<usize> {
    let mut selected = field
        .selected_indices
        .iter()
        .filter_map(|index| usize::try_from(*index).ok())
        .collect::<Vec<_>>();
    if selected.is_empty() {
        let value = field
            .value
            .as_deref()
            .or(field.default_value.as_deref())
            .unwrap_or_default();
        if let Some(index) = field
            .option_exports
            .iter()
            .position(|export| export == value)
            .or_else(|| field.options.iter().position(|option| option == value))
        {
            selected.push(index);
        }
    }
    selected
}

fn form_widget_appearance(
    writer: &mut PdfWriter,
    field: &FormFieldInfo,
    widget: &FormFieldWidgetInfo,
    width: f64,
    height: f64,
    font: &mut Option<u32>,
) -> Option<FormWidgetAppearance> {
    if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) {
        return None;
    }
    let kind = field.kind.as_deref().map(str::trim).unwrap_or_default();
    match kind {
        "Tx" => {
            let value = field
                .value
                .as_deref()
                .or(field.default_value.as_deref())
                .unwrap_or_default();
            if field.flags & (1 << 24) != 0
                && field.flags & (1 << 12) == 0
                && let Some(max_length) = field.max_length.filter(|length| *length > 0)
                && let Some(stream) = form_comb_appearance(
                    writer,
                    widget,
                    width,
                    height,
                    value,
                    field.flags,
                    max_length,
                    font,
                )
            {
                return Some(FormWidgetAppearance {
                    dict: format!("/AP << /N {stream} 0 R >>"),
                    state: None,
                });
            }
            let stream = form_text_appearance(
                writer,
                widget,
                width,
                height,
                value,
                field.flags,
                field.quadding,
                font,
            )?;
            Some(FormWidgetAppearance {
                dict: format!("/AP << /N {stream} 0 R >>"),
                state: None,
            })
        }
        "Ch" => {
            let selected_indices = form_choice_selected_indices(field);
            let multi_select = field.flags & (1 << 21) != 0;
            let list_box = field.flags & (1 << 17) == 0 || multi_select;
            if list_box
                && !field.options.is_empty()
                && let Some(stream) = form_list_appearance(
                    writer,
                    widget,
                    width,
                    height,
                    &field.options,
                    &selected_indices,
                    font,
                )
            {
                return Some(FormWidgetAppearance {
                    dict: format!("/AP << /N {stream} 0 R >>"),
                    state: None,
                });
            }
            let mut selected = Vec::new();
            for index in &field.selected_indices {
                let Ok(index) = usize::try_from(*index) else {
                    continue;
                };
                if let Some(option) = field
                    .options
                    .get(index)
                    .or_else(|| field.option_exports.get(index))
                {
                    selected.push(option.clone());
                }
            }
            let value = field
                .value
                .as_deref()
                .or(field.default_value.as_deref())
                .unwrap_or_default();
            if selected.is_empty() {
                let display = field
                    .option_exports
                    .iter()
                    .position(|export| export == value)
                    .and_then(|index| field.options.get(index))
                    .cloned()
                    .unwrap_or_else(|| value.to_owned());
                if !display.is_empty() {
                    selected.push(display);
                }
            }
            let text = selected.join(", ");
            let stream = form_text_appearance(
                writer,
                widget,
                width,
                height,
                &text,
                field.flags,
                field.quadding,
                font,
            )?;
            Some(FormWidgetAppearance {
                dict: format!("/AP << /N {stream} 0 R >>"),
                state: None,
            })
        }
        "Btn" => {
            if field.flags & (1 << 16) != 0 {
                let caption = widget
                    .caption
                    .as_deref()
                    .or(field.value.as_deref())
                    .unwrap_or_default();
                let stream = form_text_appearance(
                    writer,
                    widget,
                    width,
                    height,
                    caption,
                    field.flags,
                    Some(1),
                    font,
                )?;
                return Some(FormWidgetAppearance {
                    dict: format!("/AP << /N {stream} 0 R >>"),
                    state: None,
                });
            }
            let radio = field.flags & (1 << 15) != 0;
            let mut states: Vec<String> = field
                .option_exports
                .iter()
                .map(|state| state.trim().to_owned())
                .filter(|state| !state.is_empty() && state != "Off")
                .collect();
            if radio
                && states.is_empty()
                && let Some(state) = field
                    .value
                    .as_deref()
                    .map(str::trim)
                    .filter(|state| !state.is_empty() && *state != "Off")
            {
                states.push(state.to_owned());
            }
            if states.is_empty()
                && let Some(state) = widget
                    .appearance_state
                    .as_deref()
                    .map(str::trim)
                    .filter(|state| !state.is_empty() && *state != "Off")
            {
                states.push(state.to_owned());
            }
            if states.is_empty() {
                states.push("Yes".to_owned());
            }
            let off = form_button_appearance(writer, widget, width, height, false, radio);
            let on = form_button_appearance(writer, widget, width, height, true, radio);
            let mut entries = String::from(" /Off ");
            entries.push_str(&format!("{off} 0 R"));
            for state in &states {
                entries.push_str(&format!(" {} {on} 0 R", pdf_name(state)));
            }
            let state = widget
                .appearance_state
                .as_deref()
                .map(str::trim)
                .filter(|state| !state.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    field
                        .value
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| states.iter().any(|state| state == *value))
                        .map(str::to_owned)
                })
                .filter(|state| state == "Off" || states.iter().any(|candidate| candidate == state))
                .unwrap_or_else(|| "Off".to_owned());
            Some(FormWidgetAppearance {
                dict: format!("/AP << /N <<{entries} >> >>"),
                state: Some(state),
            })
        }
        _ => None,
    }
}

fn pdf_form_value(kind: Option<&str>, value: &str) -> String {
    if kind.map(str::trim) == Some("Btn") {
        let value = value.trim();
        if value.is_empty() {
            "null".to_owned()
        } else {
            pdf_name(value)
        }
    } else {
        pdf_text_string(value)
    }
}

fn optional_content_usage_value(value: &OptionalContentUsageValue) -> String {
    match value {
        OptionalContentUsageValue::Text(text) => pdf_text_string(text),
        OptionalContentUsageValue::Name(name) => pdf_name(name.trim()),
        OptionalContentUsageValue::Number(text) => text
            .parse::<f64>()
            .ok()
            .filter(|number| number.is_finite())
            .map(number)
            .unwrap_or_else(|| pdf_text_string(text)),
        OptionalContentUsageValue::Boolean(value) => {
            if *value { "true" } else { "false" }.to_owned()
        }
        OptionalContentUsageValue::Null => "null".to_owned(),
        OptionalContentUsageValue::Array(values) => {
            let values = values
                .iter()
                .map(optional_content_usage_value)
                .collect::<Vec<_>>()
                .join(" ");
            format!("[{values}]")
        }
        OptionalContentUsageValue::Dictionary(entries) => {
            let mut body = String::from("<<");
            for (key, value) in entries {
                body.push_str(&format!(
                    " {} {}",
                    pdf_name(key.trim()),
                    optional_content_usage_value(value)
                ));
            }
            body.push_str(" >>");
            body
        }
    }
}

fn optional_content_usage_entry(usage: &OptionalContentUsageInfo) -> Option<String> {
    let mut body = String::new();
    let creator = usage
        .creator
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let creator_subtype = usage
        .creator_subtype
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let creator_extra = usage
        .creator_extra
        .iter()
        .filter(|(key, _)| key != "Creator" && key != "Subtype")
        .collect::<Vec<_>>();
    if creator.is_some() || creator_subtype.is_some() || !creator_extra.is_empty() {
        body.push_str(" /CreatorInfo <<");
        if let Some(creator) = creator {
            body.push_str(&format!(" /Creator {}", pdf_text_string(creator)));
        }
        if let Some(subtype) = creator_subtype {
            body.push_str(&format!(" /Subtype {}", pdf_name(subtype)));
        }
        for (key, value) in creator_extra {
            let value = optional_content_usage_value(value);
            body.push_str(&format!(" {} {value}", pdf_name(key.trim())));
        }
        body.push_str(" >>");
    }
    if usage.zoom_min.is_some() || usage.zoom_max.is_some() {
        body.push_str(" /Zoom <<");
        if let Some(minimum) = usage.zoom_min.filter(|value| value.is_finite()) {
            body.push_str(&format!(" /min {}", number(minimum)));
        }
        if let Some(maximum) = usage.zoom_max.filter(|value| value.is_finite()) {
            body.push_str(&format!(" /max {}", number(maximum)));
        }
        body.push_str(" >>");
    }
    if let Some(language) = usage
        .language
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        body.push_str(&format!(
            " /Language << /Lang {}",
            pdf_text_string(language)
        ));
        if let Some(preferred) = usage
            .language_preferred
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty())
        {
            body.push_str(&format!(" /Preferred {}", pdf_name(preferred)));
        }
        body.push_str(" >>");
    }
    if let Some(state) = usage
        .export_state
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        body.push_str(&format!(" /Export << /ExportState {} >>", pdf_name(state)));
    }
    let print_subtype = usage
        .print_subtype
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let print_state = usage
        .print_state
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    if print_subtype.is_some() || print_state.is_some() {
        body.push_str(" /Print <<");
        if let Some(subtype) = print_subtype {
            body.push_str(&format!(" /Subtype {}", pdf_name(subtype)));
        }
        if let Some(state) = print_state {
            body.push_str(&format!(" /PrintState {}", pdf_name(state)));
        }
        body.push_str(" >>");
    }
    if let Some(state) = usage
        .view_state
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        body.push_str(&format!(" /View << /ViewState {} >>", pdf_name(state)));
    }
    let user_type = usage
        .user_type
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty());
    let user_names: Vec<&str> = usage
        .user_names
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    if let Some(user_type) = user_type
        && !user_names.is_empty()
    {
        let names = if user_names.len() == 1 {
            pdf_text_string(user_names[0])
        } else {
            format!(
                "[{}]",
                user_names
                    .iter()
                    .map(|name| pdf_text_string(name))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        };
        body.push_str(&format!(
            " /User << /Type {} /Name {} >>",
            pdf_name(user_type),
            names
        ));
    }
    if let Some(page_element) = usage
        .page_element
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty())
    {
        body.push_str(&format!(
            " /PageElement << /Subtype {} >>",
            pdf_name(page_element)
        ));
    }
    (!body.is_empty()).then(|| format!(" /Usage <<{body} >>"))
}

fn annotation_key(annotation: &AnnotationElement) -> usize {
    std::ptr::from_ref(annotation) as usize
}

/// Collects annotations that can become native PDF annotations.
///
/// Annotations nested under unclipped, draw-transparent affine groups are moved
/// to page coordinates and kept native; annotations under clipping, opacity,
/// blend, mask or other effect groups stay flattened into page content.
fn collect_native_annotations<'a>(
    element: &'a Element,
    transform: Matrix,
    output: &mut Vec<(usize, &'a AnnotationElement, Matrix)>,
) {
    match element {
        Element::Annotation(annotation) if native_annotation(annotation) => {
            let rect = annotation.info.rect;
            let placed = Matrix::translate(rect.x, rect.y).then(transform);
            let local = Rect::new(0.0, 0.0, rect.width, rect.height);
            let transformed = placed.transform_rect(local);
            if transformed.is_finite() && transformed.width > 0.0 && transformed.height > 0.0 {
                output.push((annotation_key(annotation), annotation, placed));
            }
        }
        Element::Group(group) if annotation_group_transform(group) => {
            let transform = group.transform.then(transform);
            for child in &group.children {
                collect_native_annotations(child, transform, output);
            }
        }
        _ => {}
    }
}

fn annotation_group_transform(group: &Group) -> bool {
    let transform = group.transform;
    [
        transform.a,
        transform.b,
        transform.c,
        transform.d,
        transform.e,
        transform.f,
    ]
    .iter()
    .all(|value| value.is_finite())
        && group.clip.is_none()
        && (group.opacity - 1.0).abs() <= 1.0e-6
        && group.blend == BlendMode::Normal
        && !group.isolated
        && !group.knockout
        && group.mask.is_none()
        && group.tiling.is_none()
        && group.native_fill.is_none()
        && group.shadow.is_none()
}

fn native_annotation(annotation: &AnnotationElement) -> bool {
    let info = &annotation.info;
    let rect = info.rect;
    !info.subtype.trim().is_empty()
        && rect.x.is_finite()
        && rect.y.is_finite()
        && rect.width.is_finite()
        && rect.height.is_finite()
        && rect.width > 0.0
        && rect.height > 0.0
}

fn write_annotation(
    writer: &mut PdfWriter,
    page: &PdfPage,
    annotation: &PdfAnnotation,
    page_id: u32,
    page_ids: &[u32],
) -> Option<u32> {
    let info = &annotation.element.info;
    let rect = info.rect;
    let x0 = rect.x * MM_TO_PT;
    let x1 = (rect.x + rect.width) * MM_TO_PT;
    let y0 = page.height - (rect.y + rect.height) * MM_TO_PT;
    let y1 = page.height - rect.y * MM_TO_PT;
    if ![x0, x1, y0, y1].iter().all(|value| value.is_finite()) {
        return None;
    }
    let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
    let (y0, y1) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
    let mut body = format!(
        "<< /Type /Annot /Subtype {} /Rect [{} {} {} {}] /F {} /P {page_id} 0 R",
        pdf_name(info.subtype.trim()),
        number(x0),
        number(y0),
        number(x1),
        number(y1),
        info.flags
    );
    if let Some(contents) = info.contents.as_deref().filter(|value| !value.is_empty()) {
        body.push_str(&format!(" /Contents {}", pdf_text_string(contents)));
    }
    if let Some(author) = info.author.as_deref().filter(|value| !value.is_empty()) {
        body.push_str(&format!(" /T {}", pdf_text_string(author)));
    }
    if let Some(name) = info.name.as_deref().filter(|value| !value.is_empty()) {
        body.push_str(&format!(" /NM {}", pdf_text_string(name)));
    }
    if let Some(state) = info
        .appearance_state
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        body.push_str(&format!(" /AS {}", pdf_name(state)));
    }
    if let Some(color) = info.color.clone() {
        body.push_str(" /C [");
        match color.color_source() {
            Some(ColorSource::Gray(value)) => {
                body.push_str(&number(f64::from(value)));
            }
            Some(ColorSource::Rgb(values)) => {
                body.push_str(&format!(
                    "{} {} {}",
                    number(f64::from(values[0])),
                    number(f64::from(values[1])),
                    number(f64::from(values[2]))
                ));
            }
            Some(ColorSource::Cmyk(values)) => {
                body.push_str(&format!(
                    "{} {} {} {}",
                    number(f64::from(values[0])),
                    number(f64::from(values[1])),
                    number(f64::from(values[2])),
                    number(f64::from(values[3]))
                ));
            }
            Some(ColorSource::ColorSpace { .. }) | None => {
                body.push_str(&format!(
                    "{} {} {}",
                    rgb_number(color.r),
                    rgb_number(color.g),
                    rgb_number(color.b)
                ));
            }
        }
        body.push(']');
    }
    if let Some(opacity) = info.opacity.filter(|value| value.is_finite()) {
        body.push_str(&format!(
            " /CA {}",
            number(f64::from(opacity.clamp(0.0, 1.0)))
        ));
    }
    if let Some(modified) = info.modified_at {
        body.push_str(&format!(" /M ({})", pdf_date(modified)));
    }
    if info.border_width.is_some() || !info.border_dash.is_empty() {
        let width = info.border_width.unwrap_or(1.0);
        if width.is_finite() {
            let mut border = format!(" /Border [0 0 {}", number(width));
            let dashes = info
                .border_dash
                .iter()
                .copied()
                .filter(|dash| dash.is_finite())
                .collect::<Vec<_>>();
            if !dashes.is_empty() {
                border.push_str(" [");
                for dash in dashes {
                    border.push_str(&format!(" {}", number(dash)));
                }
                border.push_str(" ]");
            }
            border.push(']');
            body.push_str(&border);
        }
    }
    if let Some(form) = annotation.appearance {
        body.push_str(&format!(" /AP << /N {form} 0 R >>"));
    }
    let parameters = if annotation.element.parameters.is_empty() {
        &annotation.element.info.parameters
    } else {
        &annotation.element.parameters
    };
    for (name, value) in parameters {
        let name = name.trim();
        if name.is_empty() || known_annotation_key(name) {
            continue;
        }
        body.push_str(&format!(
            " {} {}",
            pdf_name(name),
            annotation_action_value_string(value)
        ));
    }
    let mut main_action = None;
    let mut additional_actions = String::new();
    for action in &annotation.element.info.actions {
        let Some(dict) = annotation_action_dict(action, page_ids) else {
            continue;
        };
        let event = action.event.trim();
        if event.is_empty() {
            continue;
        }
        if event.eq_ignore_ascii_case("A") || event.eq_ignore_ascii_case("CLICK") {
            if main_action.is_none() {
                main_action = Some(dict);
            }
        } else {
            additional_actions.push_str(&format!(" {} {}", pdf_name(event), dict));
        }
    }
    if let Some(action) = main_action {
        body.push_str(&format!(" /A {action}"));
    }
    if !additional_actions.is_empty() {
        body.push_str(&format!(" /AA <<{additional_actions} >>"));
    }
    body.push_str(" >>");
    Some(writer.add(body.into_bytes()))
}

fn known_annotation_key(name: &str) -> bool {
    matches!(
        name,
        "A" | "AA"
            | "AP"
            | "AS"
            | "Border"
            | "CA"
            | "C"
            | "Contents"
            | "F"
            | "M"
            | "NM"
            | "OC"
            | "P"
            | "Rect"
            | "StructParent"
            | "Subtype"
            | "T"
            | "Type"
    )
}

fn annotation_action_dict(action: &AnnotationAction, page_ids: &[u32]) -> Option<String> {
    let mut body = String::new();
    let target = action.target.as_ref();
    let mut target_key = None;
    match target {
        Some(LinkTarget::Uri(uri)) => {
            body.push_str(&format!("/S /URI /URI {}", pdf_uri_string(uri)));
            target_key = Some("URI");
        }
        Some(LinkTarget::Page(index)) => {
            let page_id = page_ids.get(*index)?;
            body.push_str(&format!("/S /GoTo /D [{page_id} 0 R /Fit]"));
            target_key = Some("D");
        }
        Some(_) => {}
        None => {}
    }
    if target_key.is_none() {
        let kind = action.kind.trim();
        if kind.is_empty() {
            return None;
        }
        body.push_str(&format!("/S {}", pdf_name(kind)));
    }
    for (key, value) in &action.parameters {
        let key = key.trim();
        if key.is_empty() || key == "S" || target_key == Some(key) {
            continue;
        }
        body.push_str(&format!(
            " {} {}",
            pdf_name(key),
            annotation_action_value_string(value)
        ));
    }
    let next = action
        .next
        .iter()
        .filter_map(|next| annotation_action_dict(next, page_ids))
        .collect::<Vec<_>>();
    match next.as_slice() {
        [] => {}
        [only] => body.push_str(&format!(" /Next {only}")),
        many => body.push_str(&format!(" /Next [{}]", many.join(" "))),
    }
    Some(format!("<< {body} >>"))
}

fn annotation_action_value_string(value: &AnnotationActionValue) -> String {
    match value {
        AnnotationActionValue::Text(text) => pdf_text_string(text),
        AnnotationActionValue::Name(name) => pdf_name(name.trim()),
        AnnotationActionValue::Number(text) => text
            .parse::<f64>()
            .ok()
            .filter(|value| value.is_finite())
            .map(number)
            .unwrap_or_else(|| pdf_text_string(text)),
        AnnotationActionValue::Boolean(value) => {
            if *value {
                "true".to_owned()
            } else {
                "false".to_owned()
            }
        }
        AnnotationActionValue::Null => "null".to_owned(),
        AnnotationActionValue::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(annotation_action_value_string)
                .collect::<Vec<_>>()
                .join(" ")
        ),
        AnnotationActionValue::Dictionary(values) => {
            let mut body = String::new();
            for (key, value) in values {
                body.push_str(&format!(
                    " {} {}",
                    pdf_name(key.trim()),
                    annotation_action_value_string(value)
                ));
            }
            if body.is_empty() {
                "<< >>".to_owned()
            } else {
                format!("<<{body} >>")
            }
        }
    }
}

fn write_link_annotation(
    writer: &mut PdfWriter,
    page: &PdfPage,
    link: &LinkArea,
    page_ids: &[u32],
) -> Option<u32> {
    let target = match &link.target {
        LinkTarget::Uri(uri) => format!("/A << /S /URI /URI {} >>", pdf_uri_string(uri)),
        LinkTarget::Page(index) => {
            let page_id = page_ids.get(*index)?;
            format!("/Dest [{page_id} 0 R /Fit]")
        }
        LinkTarget::Anchor(_) => return None,
        _ => return None,
    };
    let x0 = link.rect.x * MM_TO_PT;
    let x1 = (link.rect.x + link.rect.width) * MM_TO_PT;
    let y0 = page.height - (link.rect.y + link.rect.height) * MM_TO_PT;
    let y1 = page.height - link.rect.y * MM_TO_PT;
    if ![x0, x1, y0, y1].iter().all(|value| value.is_finite()) {
        return None;
    }
    let (x0, x1) = if x0 <= x1 { (x0, x1) } else { (x1, x0) };
    let (y0, y1) = if y0 <= y1 { (y0, y1) } else { (y1, y0) };
    let body = format!(
        "<< /Type /Annot /Subtype /Link /Rect [{} {} {} {}] /Border [0 0 0] /F 4 {} >>",
        number(x0),
        number(y0),
        number(x1),
        number(y1),
        target
    );
    Some(writer.add(body.into_bytes()))
}

/// A PDF string containing an ASCII URI. Non-ASCII bytes are percent-encoded.
fn pdf_uri_string(value: &str) -> String {
    let mut text = String::from("(");
    for byte in value.bytes() {
        match byte {
            b'(' => text.push_str("\\("),
            b')' => text.push_str("\\)"),
            b'\\' => text.push_str("\\\\"),
            b' '..=b'~' => text.push(char::from(byte)),
            byte => text.push_str(&format!("%{byte:02X}")),
        }
    }
    text.push(')');
    text
}

fn paint_alpha(paint: &Paint) -> f32 {
    match paint {
        Paint::Color(color) => f32::from(color.a) / 255.0,
        _ => 1.0,
    }
}

fn alpha_byte(value: f32) -> u8 {
    (value.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn insert_alpha(alphas: &mut HashSet<u8>, value: f32) {
    let alpha = alpha_byte(value);
    if alpha < 255 {
        alphas.insert(alpha);
    }
}

struct PdfWriter {
    version: PdfVersion,
    objects: Vec<Vec<u8>>,
}

impl PdfWriter {
    fn new(version: PdfVersion) -> Self {
        Self {
            version,
            objects: Vec::new(),
        }
    }

    fn placeholder(&mut self) -> u32 {
        self.objects.push(Vec::new());
        self.objects.len() as u32
    }

    fn set(&mut self, id: u32, body: Vec<u8>) {
        if let Some(slot) = self.objects.get_mut(id as usize - 1) {
            *slot = body;
        }
    }

    fn add(&mut self, body: Vec<u8>) -> u32 {
        self.objects.push(body);
        self.objects.len() as u32
    }

    fn stream(&mut self, dict: &str, data: &[u8]) -> u32 {
        let mut body = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.add(body)
    }

    fn replace_stream(&mut self, id: u32, dict: &str, data: &[u8]) {
        let mut body = format!("<< /Length {} {dict} >>\nstream\n", data.len()).into_bytes();
        body.extend_from_slice(data);
        body.extend_from_slice(b"\nendstream");
        self.set(id, body);
    }

    fn finish(self, root: u32, info: Option<u32>) -> Vec<u8> {
        let mut output = self.version.header().to_vec();
        let mut offsets = Vec::with_capacity(self.objects.len());
        for (index, body) in self.objects.iter().enumerate() {
            offsets.push(output.len() as u64);
            output.extend_from_slice(format!("{} 0 obj\n", index + 1).as_bytes());
            output.extend_from_slice(body);
            output.extend_from_slice(b"\nendobj\n");
        }
        let xref = output.len() as u64;
        output.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", self.objects.len() + 1).as_bytes(),
        );
        for offset in offsets {
            output.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        let info = info
            .map(|info| format!(" /Info {info} 0 R"))
            .unwrap_or_default();
        output.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root {} 0 R{info} >>\nstartxref\n{xref}\n%%EOF\n",
                self.objects.len() + 1,
                root
            )
            .as_bytes(),
        );
        output
    }
}

fn build_to_unicode(font: &FontAsset, used: &HashSet<u16>) -> Option<String> {
    let face = ttf_parser::Face::parse(font.data(), font.face_index()).ok()?;
    let cmap = face.tables().cmap?;
    let mut mapping = HashMap::<u16, u32>::new();
    for subtable in cmap.subtables {
        if !subtable.is_unicode() {
            continue;
        }
        subtable.codepoints(|codepoint| {
            if (0xD800..=0xDFFF).contains(&codepoint) {
                return;
            }
            if let Some(glyph) = subtable.glyph_index(codepoint) {
                mapping.entry(glyph.0).or_insert(codepoint);
            }
        });
    }
    let mut entries = mapping
        .into_iter()
        .filter(|(glyph, _)| used.contains(glyph))
        .collect::<Vec<_>>();
    entries.sort_unstable_by_key(|entry| entry.0);
    if entries.is_empty() {
        return None;
    }
    let mut cmap = String::from(
        "/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n",
    );
    for chunk in entries.chunks(100) {
        cmap.push_str(&format!("{} beginbfchar\n", chunk.len()));
        for (glyph, codepoint) in chunk {
            cmap.push_str(&format!("<{glyph:04X}> <{}>\n", utf16_hex(*codepoint)));
        }
        cmap.push_str("endbfchar\n");
    }
    cmap.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    Some(cmap)
}

fn utf16_hex(codepoint: u32) -> String {
    if codepoint <= 0xFFFF {
        format!("{codepoint:04X}")
    } else {
        let value = codepoint - 0x10000;
        let high = 0xD800 + (value >> 10);
        let low = 0xDC00 + (value & 0x3FF);
        format!("{high:04X}{low:04X}")
    }
}

fn deflate(data: &[u8]) -> Result<Vec<u8>, PdfError> {
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder
        .write_all(data)
        .map_err(|error| PdfError::Image(error.to_string()))?;
    encoder
        .finish()
        .map_err(|error| PdfError::Image(error.to_string()))
}

const RADIAL_PARAMETER_LIMIT: f64 = 1.0e5;

/// OFD radial parameters can be unbounded when an extension side is enabled.
/// PDF shadings need a finite parameter interval; the visual support is bounded
/// by the page and clipping path, so a large finite limit is sufficient.
fn radial_parameter_bounds(shading: &RadialShading) -> (f64, f64) {
    let low = if shading.parameter_start.is_finite() {
        shading.parameter_start
    } else {
        -RADIAL_PARAMETER_LIMIT
    };
    let high = if shading.parameter_end.is_finite() {
        shading.parameter_end
    } else {
        RADIAL_PARAMETER_LIMIT
    };
    if high > low { (low, high) } else { (0.0, 1.0) }
}

fn radial_reparameterized_coords(
    gradient: &RadialGradient,
    low: f64,
    high: f64,
    inverse: Option<Matrix>,
) -> String {
    let dx = gradient.end_center.x - gradient.start_center.x;
    let dy = gradient.end_center.y - gradient.start_center.y;
    let dr = gradient.end_radius - gradient.start_radius;
    let start_center = Point::new(
        gradient.start_center.x + dx * low,
        gradient.start_center.y + dy * low,
    );
    let start_radius = gradient.start_radius + dr * low;
    let end_center = Point::new(
        gradient.start_center.x + dx * high,
        gradient.start_center.y + dy * high,
    );
    let end_radius = gradient.start_radius + dr * high;
    radial_coords(start_center, start_radius, end_center, end_radius, inverse)
}

fn radial_coords(
    start_center: Point,
    start_radius: f64,
    end_center: Point,
    end_radius: f64,
    inverse: Option<Matrix>,
) -> String {
    let start_center = inverse.map_or(start_center, |matrix| matrix.apply(start_center));
    let end_center = inverse.map_or(end_center, |matrix| matrix.apply(end_center));
    format!(
        "[{} {} {} {} {} {}]",
        number(start_center.x),
        number(start_center.y),
        number(start_radius.max(0.0)),
        number(end_center.x),
        number(end_center.y),
        number(end_radius.max(0.0))
    )
}

/// A Type 4 color function for one RGB channel. The input is normalized to
/// [0, 1] over the OFD parameter interval and the function applies the
/// repeat/reflect cycle before interpolating the gradient stops.
fn radial_channel_code(
    stops: &[GradientStop],
    extend: GradientExtend,
    frequency: f64,
    low: f64,
    high: f64,
    kind: &PdfColorModel,
    channel_index: usize,
) -> String {
    let frequency = if frequency.is_finite() && frequency > 0.0 {
        frequency
    } else {
        1.0
    };
    let mut code = String::from("{ ");
    if (high - low - 1.0).abs() > f64::EPSILON || low.abs() > f64::EPSILON {
        code.push_str(&format!("{} mul {} add ", number(high - low), number(low)));
    }
    match extend {
        GradientExtend::Pad => {
            code.push_str("dup 1 gt { pop 1 } { dup 0 lt { pop 0 } if } ifelse ");
        }
        GradientExtend::Repeat => {
            code.push_str(&format!("{} mul dup floor sub ", number(frequency)));
        }
        GradientExtend::Reflect => {
            code.push_str(&format!(
                "{} mul dup 2 div floor 2 mul sub 1 sub abs 1 exch sub ",
                number(frequency)
            ));
        }
    }
    append_radial_channel_code(&mut code, stops, kind, channel_index);
    code.push('}');
    code
}

fn append_radial_channel_code(
    code: &mut String,
    stops: &[GradientStop],
    kind: &PdfColorModel,
    channel_index: usize,
) {
    let Some(first) = stops.first() else {
        code.push_str("pop 0");
        return;
    };
    let value = |color: &Rgba| -> f64 { kind.component(color, channel_index) };
    code.push_str(&format!(
        "dup {} le {{ pop {} }} {{ ",
        number(first.offset),
        number(value(&first.color))
    ));
    for pair in stops.windows(2) {
        let left = &pair[0];
        let right = &pair[1];
        let left_value = value(&left.color);
        let right_value = value(&right.color);
        let span = right.offset - left.offset;
        code.push_str(&format!("dup {} le {{ ", number(right.offset)));
        if span.abs() <= f64::EPSILON {
            code.push_str(&format!("pop {} }} {{ ", number(left_value)));
        } else {
            let slope = (right_value - left_value) / span;
            code.push_str(&format!(
                "{} sub {} mul {} add }} {{ ",
                number(left.offset),
                number(slope),
                number(left_value)
            ));
        }
    }
    let last = stops.last().expect("stops is not empty");
    code.push_str(&format!("pop {}", number(value(&last.color))));
    for _ in 0..stops.len() - 1 {
        code.push_str(" } ifelse");
    }
    code.push_str(" } ifelse");
}

fn radial_ellipse_transform_for_paint(paint: &Paint) -> Option<Matrix> {
    let Paint::RadialGradient(gradient) = paint else {
        return None;
    };
    let eccentricity = gradient.eccentricity;
    if !(eccentricity.is_finite() && eccentricity > 1.0e-6) {
        return None;
    }
    let ratio = (1.0 - eccentricity.clamp(0.0, 0.999).powi(2))
        .max(1.0e-4)
        .sqrt();
    Some(Matrix::scale(1.0, ratio).then(Matrix::rotate(gradient.angle.to_radians())))
}

fn hex_string(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        text.push_str(&format!("{byte:02X}"));
    }
    text
}

fn number(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_owned();
    }
    let magnitude = value.abs();
    // Tiny transforms (EMF+ often uses scales around 1e-5) collapse a whole
    // shape to a point if they are rounded to the usual four decimals.
    let text = if magnitude > 0.0 && magnitude < 0.0001 {
        let decimals = ((-magnitude.log10()).ceil() as usize + 8).clamp(12, 16);
        format!("{value:.decimals$}")
    } else {
        format!("{value:.4}")
    };
    trim_number(text)
}

/// Matrix entries need relative precision: a transform scale around 0.007
/// rounded to four decimals shifts every point by about half a percent.
fn matrix_number(value: f64) -> String {
    if !value.is_finite() {
        return "0".to_owned();
    }
    let magnitude = value.abs();
    let decimals = if magnitude > 0.0 && magnitude < 1.0 {
        let leading = (-magnitude.log10()).ceil() as i32;
        (4 + leading.max(0)).clamp(4, 16) as usize
    } else {
        4
    };
    trim_number(format!("{value:.decimals$}"))
}

fn trim_number(mut text: String) -> String {
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" { "0".to_owned() } else { text }
}

fn rgb_number(value: u8) -> String {
    number(f64::from(value) / 255.0)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PdfColorKind {
    Gray,
    Rgb,
    Cmyk,
}

#[derive(Clone, Debug)]
enum PdfColorModel {
    Kind(PdfColorKind),
    ColorSpace(ColorSourceSpace),
}

impl PdfColorModel {
    fn common(colors: impl IntoIterator<Item = Rgba>) -> Self {
        let colors: Vec<Rgba> = colors.into_iter().collect();
        let space = colors
            .iter()
            .find_map(|color| match color.color_source_ref() {
                Some(ColorSource::ColorSpace { space, .. })
                    if !matches!(
                        space,
                        ColorSourceSpace::Gray | ColorSourceSpace::Rgb | ColorSourceSpace::Cmyk
                    ) =>
                {
                    Some(space.clone())
                }
                _ => None,
            });
        if let Some(space) = space
            && colors.iter().all(|color| {
                matches!(
                    color.color_source_ref(),
                    Some(ColorSource::ColorSpace { space: candidate, .. })
                        if candidate == &space
                )
            })
        {
            return Self::ColorSpace(space);
        }
        Self::Kind(PdfColorKind::common(colors))
    }

    fn len(&self) -> usize {
        match self {
            Self::Kind(kind) => kind.len(),
            Self::ColorSpace(space) => space.components(),
        }
    }

    fn component(&self, color: &Rgba, channel: usize) -> f64 {
        match self {
            Self::Kind(kind) => kind.component(color, channel),
            Self::ColorSpace(space) => match color.color_source_ref() {
                Some(ColorSource::ColorSpace {
                    values,
                    space: candidate,
                }) if candidate == space => values.get(channel).copied().map_or(0.0, f64::from),
                _ => 0.0,
            },
        }
    }

    fn values(&self, color: Rgba) -> String {
        (0..self.len())
            .map(|channel| number(self.component(&color, channel)))
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn decode(&self) -> String {
        std::iter::repeat_n("0 1", self.len())
            .collect::<Vec<_>>()
            .join(" ")
    }
}

impl PdfColorKind {
    fn common(colors: impl IntoIterator<Item = Rgba>) -> Self {
        let mut count = 0usize;
        let mut all_gray = true;
        let mut all_cmyk = true;
        for color in colors {
            count += 1;
            all_gray &= matches!(color.color_source(), Some(ColorSource::Gray(_)));
            all_cmyk &= matches!(color.color_source(), Some(ColorSource::Cmyk(_)));
        }
        if count > 0 && all_gray {
            Self::Gray
        } else if count > 0 && all_cmyk {
            Self::Cmyk
        } else {
            Self::Rgb
        }
    }

    fn len(self) -> usize {
        match self {
            Self::Gray => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
        }
    }

    fn space(self) -> &'static str {
        match self {
            Self::Gray => "/DeviceGray",
            Self::Rgb => "/DeviceRGB",
            Self::Cmyk => "/DeviceCMYK",
        }
    }

    fn component(self, color: &Rgba, channel: usize) -> f64 {
        match self {
            Self::Gray => match color.color_source_ref() {
                Some(ColorSource::Gray(value)) => f64::from(*value),
                _ => f64::from(color.r) / 255.0,
            },
            Self::Rgb => match color.color_source_ref() {
                Some(ColorSource::Rgb(values)) => f64::from(values[channel.min(2)]),
                _ => {
                    let channel = match channel {
                        0 => color.r,
                        1 => color.g,
                        _ => color.b,
                    };
                    f64::from(channel) / 255.0
                }
            },
            Self::Cmyk => match color.color_source_ref() {
                Some(ColorSource::Cmyk(values)) => f64::from(values[channel.min(3)]),
                _ => 0.0,
            },
        }
    }
}
