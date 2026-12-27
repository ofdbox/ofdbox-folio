//! Writing Fixed IR out as an OFD package.
//!
//! Pages, graphic units, resources and the outline are first mapped to the structured model
//! objects of `ofdbox-core`, and core then handles XML serialization and ZIP packaging. The
//! output entry layout stays stable: `OFD.xml`, `Doc_0/Document.xml`,
//! `Doc_0/Pages/Page_{n}/Content.xml`, `Doc_0/Tpls/Tpl_{n}/Content.xml` (template pages),
//! `Doc_0/Annots/Annotations.xml` and `Doc_0/Annots/Page_{n}/Annotation.xml` (annotations),
//! `Doc_0/PublicRes.xml` (fonts) and `Doc_0/DocumentRes.xml` (images), with fonts and images
//! living under `Doc_0/Res/`. core fixes the ZIP timestamps and sorts entries by name, so
//! identical input produces identical bytes.
//!
//! Template layers keep their background/foreground order as OFD template pages and page
//! references. Nested template references are flattened into the referenced template's scene,
//! since the IR represents each template as one layer. Page annotations are written with their
//! metadata, parameters, local appearance and URI/Goto annotation actions; other action kinds are not preserved.
//!
//! Currently covers paths, text, images, basic resources and gradients; group clipping is
//! applied to children in page coordinates, while group opacity is written as an OFD
//! `CompositeObject` with its own alpha so overlapping children composite as a unit.
//! Group blend modes and soft masks are not represented by OFD.
//! Group shadows are baked as silhouettes of the group's contents shifted by the
//! shadow offset, since OFD has no blur; blurred shadows use a 3x3 set of translucent
//! silhouette layers approximating a Gaussian kernel, and the silhouettes keep the
//! group's clip and opacity.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use ofdbox_core::model::annotation::{
    Annot, AnnotationType, Appearance, PageAnnot, Parameter, Parameters,
};
use ofdbox_core::model::annotations::{Annotations, AnnotationsPage};
use ofdbox_core::model::definition::{
    Action, ActionEvent, ActionKind, Actions, ColorArray, DeltaArray, Dest, DestType, Goto,
    GotoKind, PageArea, StArray, StBox, StId, StLoc, StPos, StRefId, Uri,
};
use ofdbox_core::model::document::{
    Document, OutlineElem, Outlines, PageEntry, PageZOrder, TemplatePage,
};
use ofdbox_core::model::page::{
    AxialShd, Cap, CellContent, CgTransform, Clip, ClipArea, ClipContent, ClipPath, Clips, Color,
    ColorKind, CompositeContent, CompositeObject, GouraudPoint, GouraudShd, GraphicObject,
    GraphicUnit, ImageContent, ImageObject, Join, LaGouraudPoint, LaGouraudShd, Layer, LayerType,
    MapType, Page as OfdPage, PageBlock, PageContent, PathContent, PathObject, PathRule,
    Pattern as OfdPattern, PatternReflect as OfdPatternReflect, PatternRelativeTo, RadialShd,
    ShdSegment, Template, TemplateZOrder as OfdTemplateZOrder, TextCode, TextContent, TextObject,
};
use ofdbox_core::model::res::{
    Charset, CompositeGraphicUnit, CompositeGraphicUnits, Font, Fonts, MultiMedia, MultiMediaType,
    MultiMedias, Res,
};
use ofdbox_core::model::signature::{
    CheckMethod, Provider, Reference, References, Seal, Signature, SignedInfo, StampAnnot,
};
use ofdbox_core::model::signatures::{SignatureRef, SignatureType, Signatures};
use ofdbox_core::model_xml;
use ofdbox_core::store::{CreateOptions, ObjectContext, OfdFile, Storage, Stored};

use ofdbox_folio_ir::{
    AnnotationAction, AnnotationActionValue, AnnotationElement, AssetId, DateTime, Destination,
    Element, FillRule, FixedDocument, FontAsset, Glyph, GradientExtend, Group, ImageAsset,
    ImageElement, ImageFormat, LineCap, LineJoin, LinkTarget, Matrix, NativeFill, OutlineItem,
    Page, Paint, Path, PathElement, PathSegment, Point, Rect, Rgba, Scene, SignatureInfo,
    StrokeStyle, TemplateLayer, TemplateZOrder as IrTemplateZOrder, TextElement,
    extract_truetype_face, subset_truetype,
};
use ofdbox_folio_render::{CpuRenderer, RasterTarget};

use crate::OfdError;
use crate::image::encode_png;

/// Maximum nesting depth of the outline tree, so abnormal input cannot drag writing into deep recursion.
const MAX_OUTLINE_DEPTH: usize = 16;

/// OFD write options.
#[derive(Clone, Debug)]
pub struct OfdWriteOptions {
    /// Name of the generating tool.
    pub creator: String,
    /// Fixed document ID; when not provided it is generated from a digest of the page content.
    pub doc_id: Option<String>,
    /// Retained field: core always uses fixed ZIP timestamps when packaging, so this value no longer affects output.
    pub deterministic: bool,
    /// How groups with blend modes, soft masks, isolation or knockout are written.
    pub unsupported_group_policy: UnsupportedGroupPolicy,
}

/// Handling of group effects OFD cannot represent directly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum UnsupportedGroupPolicy {
    /// Use the existing approximations: blend modes and masks are dropped,
    /// isolation/knockout state is ignored, and opacity is written as a composite unit.
    #[default]
    Approximate,
    /// Rasterize an entire affected page through the CPU renderer at the given DPI
    /// and write it as one image. Pages containing annotations skip rasterization
    /// so their interactive metadata remains representable.
    Rasterize {
        /// Rendering resolution in pixels per inch.
        dpi: f64,
    },
}

impl Default for OfdWriteOptions {
    fn default() -> Self {
        Self {
            creator: "OFDBox Folio".to_owned(),
            doc_id: None,
            deterministic: true,
            unsupported_group_policy: UnsupportedGroupPolicy::default(),
        }
    }
}

/// Writes a FixedDocument out as an OFD package.
pub fn write_fixed(
    document: &FixedDocument,
    options: &OfdWriteOptions,
) -> Result<Vec<u8>, OfdError> {
    if document.pages.is_empty() {
        return Err(OfdError::InvalidStructure(
            "there are no pages to write".to_owned(),
        ));
    }

    // Old behavior: both the document-wide common area and each page area use the page size.
    let first_size = page_size(&document.pages[0]);
    let page_area = page_area_value(first_size);

    let rasterized;
    let document = match options.unsupported_group_policy {
        UnsupportedGroupPolicy::Rasterize { dpi } => {
            if !(dpi.is_finite() && dpi > 0.0) {
                return Err(OfdError::InvalidStructure(
                    "rasterization DPI must be positive and finite".to_owned(),
                ));
            }
            rasterized = rasterize_unsupported_pages(document, dpi)?;
            &rasterized
        }
        UnsupportedGroupPolicy::Approximate => document,
    };

    let mut state = State {
        next_id: 1,
        reserved: annotation_ids(document),
        fonts: HashMap::new(),
        font_entries: Vec::new(),
        font_glyphs: HashMap::new(),
        font_unmapped: HashSet::new(),
        images: HashMap::new(),
        image_entries: Vec::new(),
        composite_units: Vec::new(),
    };

    // Template pages are registered in the shared ID space and written to Tpls/Tpl_n.
    // Page-level template references keep their independent background/foreground order.
    let mut templates = Vec::new();
    let mut template_ids = HashMap::new();
    for template in document
        .templates
        .iter()
        .chain(document.pages.iter().flat_map(|page| page.templates.iter()))
    {
        if template_ids.contains_key(&template_key(template)) {
            continue;
        }
        let ofd_id = state.alloc();
        template_ids.insert(template_key(template), ofd_id);
        templates.push((ofd_id, Arc::clone(template)));
    }

    let mut built_templates = Vec::with_capacity(templates.len());
    for (ofd_id, template) in &templates {
        let model = build_page_model(
            &mut state,
            &template.scene.root,
            template.scene.size.width,
            template.scene.size.height,
            Vec::new(),
            None,
        );
        let bytes = model_xml::to_bytes(&model).map_err(|error| {
            OfdError::InvalidStructure(format!("failed to serialize template: {error}"))
        })?;
        built_templates.push(BuiltTemplate {
            id: *ofd_id,
            name: template.name.clone(),
            z_order: Some(ofd_page_z_order(template.z_order)),
            model,
            bytes,
        });
    }

    // Build all page models first: DocID needs the serialized page bytes, and core's package
    // creation requires the page area to be known up front.
    let mut built_pages = Vec::with_capacity(document.pages.len());
    for page in &document.pages {
        let page_id = state.alloc();
        let size = page_size(page);
        let templates = page
            .templates
            .iter()
            .map(|template| Template {
                template_id: StRefId::new(
                    template_ids
                        .get(&template_key(template))
                        .copied()
                        .unwrap_or_default(),
                ),
                z_order: ofd_template_z_order(template.z_order),
            })
            .collect();
        let model = build_page_model(
            &mut state,
            &page.content.root,
            size.width,
            size.height,
            templates,
            Some(page_area_value(size)),
        );
        let bytes = model_xml::to_bytes(&model).map_err(|error| {
            OfdError::InvalidStructure(format!("failed to serialize page: {error}"))
        })?;
        built_pages.push(BuiltPage {
            id: page_id,
            model,
            bytes,
        });
    }

    // Annotation metadata and appearances are written beside pages; page content already ignores
    // annotation elements. Annotation IDs that fit the shared ID space are kept when possible.
    let page_ids = built_pages.iter().map(|page| page.id).collect::<Vec<_>>();
    let mut used_annotation_ids = HashSet::new();
    let mut built_annotations = Vec::new();
    for (page_index, page) in document.pages.iter().enumerate() {
        let page_id = built_pages[page_index].id;
        let mut annotations = Vec::new();
        collect_annotations(&page.content.root, Matrix::IDENTITY, &mut annotations);
        if annotations.is_empty() {
            continue;
        }
        let mut models = Vec::with_capacity(annotations.len());
        for (annotation, parent) in annotations {
            let id = match annotation_id(annotation) {
                Some(id) if used_annotation_ids.insert(id) => id,
                _ => {
                    let id = state.alloc();
                    used_annotation_ids.insert(id);
                    id
                }
            };
            models.push(build_annotation(
                &mut state, annotation, parent, id, &page_ids,
            ));
        }
        let model = PageAnnot { annots: models };
        let bytes = model_xml::to_bytes(&model).map_err(|error| {
            OfdError::InvalidStructure(format!("failed to serialize annotations: {error}"))
        })?;
        built_annotations.push(BuiltAnnotationPage {
            page_index,
            page_id,
            model,
            bytes,
        });
    }

    // Global ID space: pages, layers, graphic units, fonts and image resources share it.
    let max_annotation_id = built_annotations
        .iter()
        .flat_map(|page| page.model.annots.iter().map(|annot| annot.id.0))
        .max()
        .unwrap_or(0);
    let max_unit_id = state.next_id.saturating_sub(1).max(max_annotation_id);
    let doc_id = options.doc_id.clone().unwrap_or_else(|| {
        content_id(
            &options.creator,
            &built_pages,
            &built_templates,
            &built_annotations,
        )
    });

    let file = OfdFile::create_with(CreateOptions {
        storage: Storage::Memory,
        doc_id: Some(doc_id.clone()),
        page_area: Some(page_area.clone()),
    })?;

    // OFD.xml: version is fixed at 1.0 (GB/T 33190-2016 / OFD.xsd), and metadata is written in.
    let mut ofd = file.ofd()?;
    ofd.data.version = "1.0".to_owned();
    if let Some(body) = ofd.data.doc_bodies.first_mut() {
        body.doc_info.doc_id = doc_id;
        body.doc_info.creator = Some(options.creator.clone());
    }
    ofd.save()?;

    let mut doc = file.document(0)?;
    doc.data.common_data.max_unit_id = StId::new(max_unit_id);
    doc.data.common_data.page_area = page_area;

    for (index, template) in built_templates.into_iter().enumerate() {
        let base_loc = StLoc::new(format!("Tpls/Tpl_{index}/Content.xml"));
        let location = doc.context().resolve(&base_loc)?;
        let template_context = ObjectContext::child(doc.context(), location.clone())?;
        Stored::new(template.model, template_context, location).save()?;
        doc.data.common_data.template_pages.push(TemplatePage {
            id: StId::new(template.id),
            name: template.name,
            z_order: template.z_order,
            base_loc,
        });
    }

    // Register pages manually: `add_page` starts at Page_1 and its page ID is not controllable,
    // so here we keep starting at Page_0.
    for (index, page) in built_pages.into_iter().enumerate() {
        let BuiltPage { id, model, .. } = page;
        let base_loc = StLoc::new(format!("Pages/Page_{index}/Content.xml"));
        let location = doc.context().resolve(&base_loc)?;
        let page_context = ObjectContext::child(doc.context(), location.clone())?;
        Stored::new(model, page_context, location).save()?;
        doc.data.pages.pages.push(PageEntry {
            id: id.to_string(),
            base_loc,
        });
    }

    if !built_annotations.is_empty() {
        let annotations_loc = StLoc::new("Annots/Annotations.xml");
        let annotations_location = doc.context().resolve(&annotations_loc)?;
        let annotations_context =
            ObjectContext::child(doc.context(), annotations_location.clone())?;
        let mut index_pages = Vec::with_capacity(built_annotations.len());
        for built in built_annotations {
            let file_loc = StLoc::new(format!("Page_{}/Annotation.xml", built.page_index));
            index_pages.push(AnnotationsPage {
                page_id: built.page_id.to_string(),
                file_loc: file_loc.clone(),
            });
            let location = annotations_context.resolve(&file_loc)?;
            let page_context = ObjectContext::child(&annotations_context, location.clone())?;
            Stored::new(built.model, page_context, location).save()?;
        }
        let annotations = Annotations { pages: index_pages };
        Stored::new(annotations, annotations_context, annotations_location).save()?;
        doc.data.annotations = Some(annotations_loc);
    }

    // Fonts: PublicRes.xml + Res/Font_{id}.{ext}.
    if !state.font_entries.is_empty() {
        let fonts = state
            .font_entries
            .iter()
            .map(|font| Font {
                id: StId::new(font.id),
                font_name: font.name.clone(),
                family_name: font.family.clone(),
                charset: Charset::Unicode,
                italic: false,
                bold: false,
                serif: false,
                fixed_width: false,
                font_file: (!font.bytes.is_empty()).then(|| StLoc::new(font.file.clone())),
            })
            .collect::<Vec<_>>();
        save_res(
            &doc,
            "PublicRes.xml",
            Res {
                base_loc: StLoc::new("Res"),
                fonts: Some(Fonts { fonts }),
                ..Default::default()
            },
        )?;
        doc.data.common_data.public_res = vec![StLoc::new("PublicRes.xml")];
        for font in &state.font_entries {
            if font.bytes.is_empty() {
                continue;
            }
            let subset = if state.font_unmapped.contains(&font.id) {
                None
            } else {
                state
                    .font_glyphs
                    .get(&font.id)
                    .and_then(|used| subset_truetype(&font.bytes, font.face_index, used))
            };
            // Even when a collection font cannot be subset, a single face is still extracted for
            // embedding: `FontFile` in OFD only accepts a single font, and stuffing a whole .ttc in
            // makes readers unable to find glyphs.
            let face = if subset.is_none() {
                extract_truetype_face(&font.bytes, font.face_index)
            } else {
                None
            };
            let bytes = subset
                .as_deref()
                .or(face.as_deref())
                .unwrap_or(font.bytes.as_ref());
            let location = doc
                .context()
                .resolve(&StLoc::new(format!("Res/{}", font.file)))?;
            doc.context().write_entry(&location, bytes.to_vec())?;
        }
    }

    // Images and composite group units: DocumentRes.xml + Res/Image_{id}.{ext}.
    if !state.image_entries.is_empty() || !state.composite_units.is_empty() {
        let multi_medias = (!state.image_entries.is_empty()).then(|| MultiMedias {
            multi_medias: state
                .image_entries
                .iter()
                .map(|image| MultiMedia {
                    id: StId::new(image.id),
                    media_type: MultiMediaType::Image,
                    format: Some(image_format_name(image.format).to_owned()),
                    media_file: StLoc::new(image.file.clone()),
                })
                .collect(),
        });
        let composite_graphic_units =
            (!state.composite_units.is_empty()).then(|| CompositeGraphicUnits {
                units: state.composite_units.clone(),
            });
        save_res(
            &doc,
            "DocumentRes.xml",
            Res {
                base_loc: StLoc::new("Res"),
                multi_medias,
                composite_graphic_units,
                ..Default::default()
            },
        )?;
        doc.data.common_data.document_res = vec![StLoc::new("DocumentRes.xml")];
        for image in &state.image_entries {
            let location = doc
                .context()
                .resolve(&StLoc::new(format!("Res/{}", image.file)))?;
            doc.context().write_entry(&location, image.bytes.to_vec())?;
        }
    }

    doc.data.outlines = build_outlines(&document.outline, &page_ids);
    let wrote_signatures = write_signatures(&doc, &document.signatures)?;
    doc.save()?;
    if wrote_signatures {
        let mut manifest = file.ofd()?;
        if let Some(body) = manifest.data.doc_bodies.first_mut() {
            body.signatures = Some(StLoc::new("/Doc_0/Signs/Signatures.xml"));
        }
        manifest.save()?;
    }

    Ok(file.to_bytes()?)
}

/// Writes OFD signature metadata and signed value payloads from Fixed IR.
fn write_signatures(
    document: &Stored<Document>,
    signatures: &[SignatureInfo],
) -> Result<bool, OfdError> {
    let signatures: Vec<&SignatureInfo> = signatures
        .iter()
        .filter(|signature| signature_attribute(signature, "ofd.entry").is_some())
        .collect();
    if signatures.is_empty() {
        return Ok(false);
    }
    let index_location = document
        .context()
        .resolve(&StLoc::new("Signs/Signatures.xml"))?;
    let index_context = ObjectContext::child(document.context(), index_location.clone())?;
    let mut references = Vec::with_capacity(signatures.len());
    for (index, signature) in signatures.iter().enumerate() {
        let id = signature
            .name
            .clone()
            .unwrap_or_else(|| (index + 1).to_string());
        let base_loc = StLoc::new(format!("Sign_{index}/Signature.xml"));
        references.push(SignatureRef {
            id,
            signature_type: signature_type(signature_attribute(signature, "ofd.type")),
            base_loc: base_loc.clone(),
        });
        let signature_location = index_context.resolve(&base_loc)?;
        let signature_context = ObjectContext::child(&index_context, signature_location.clone())?;
        let value_location =
            index_context.resolve(&StLoc::new(format!("Sign_{index}/SignedValue.dat")))?;
        index_context.write_entry(&value_location, signature.contents.clone())?;
        let seal = if let Some(seal) = &signature.seal {
            let seal_location =
                index_context.resolve(&StLoc::new(format!("Sign_{index}/Seal.esl")))?;
            index_context.write_entry(&seal_location, seal.clone())?;
            Some(Seal {
                base_loc: StLoc::new("Seal.esl"),
            })
        } else {
            signature_attribute(signature, "ofd.seal_base_loc").map(|location| Seal {
                base_loc: StLoc::new(location),
            })
        };
        let signed_info = SignedInfo {
            provider: Provider {
                provider_name: signature_attribute(signature, "ofd.provider")
                    .unwrap_or_default()
                    .to_owned(),
                version: signature_attribute(signature, "ofd.provider.version").map(str::to_owned),
                company: signature_attribute(signature, "ofd.provider.company").map(str::to_owned),
                protocol_version: signature_attribute(signature, "ofd.provider.protocol_version")
                    .map(str::to_owned),
                extend_data: signature_attribute(signature, "ofd.provider.extend_data")
                    .map(str::to_owned),
            },
            signature_method: signature_attribute(signature, "ofd.signature_method")
                .map(str::to_owned),
            signature_date_time: signature.signed_at.clone(),
            references: References {
                references: signature_references(signature),
                check_method: check_method(signature_attribute(signature, "ofd.check_method")),
            },
            stamp_annots: signature_stamps(signature),
            seal,
        };
        let signature_model = Signature {
            signed_info,
            signed_value: StLoc::new(format!("/{}", value_location.as_str())),
        };
        Stored::new(signature_model, signature_context, signature_location).save()?;
    }
    let max_sign_id = references
        .iter()
        .filter_map(|reference| reference.id.parse::<u64>().ok())
        .max()
        .map(|id| id.to_string());
    let index_model = Signatures {
        max_sign_id,
        signatures: references,
    };
    Stored::new(index_model, index_context, index_location).save()?;
    Ok(true)
}

fn signature_attribute<'a>(signature: &'a SignatureInfo, name: &str) -> Option<&'a str> {
    signature
        .attributes
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn signature_type(value: Option<&str>) -> SignatureType {
    match value {
        Some("Sign") => SignatureType::Sign,
        Some("Seal") | None => SignatureType::Seal,
        Some(other) => SignatureType::Other(other.to_owned()),
    }
}

fn check_method(value: Option<&str>) -> CheckMethod {
    match value {
        Some("MD5") | None => CheckMethod::Md5,
        Some("SHA1") => CheckMethod::Sha1,
        Some(other) => CheckMethod::Other(other.to_owned()),
    }
}

fn signature_references(signature: &SignatureInfo) -> Vec<Reference> {
    let mut entries: BTreeMap<usize, (String, String)> = BTreeMap::new();
    for (key, value) in &signature.attributes {
        let Some(rest) = key.strip_prefix("ofd.reference.") else {
            continue;
        };
        let Some((index, field)) = rest.split_once('.') else {
            continue;
        };
        let Ok(index) = index.parse::<usize>() else {
            continue;
        };
        let entry = entries.entry(index).or_default();
        match field {
            "file_ref" => entry.0 = value.clone(),
            "check_value" => entry.1 = value.clone(),
            _ => {}
        }
    }
    entries
        .into_values()
        .map(|(file_ref, check_value)| Reference {
            file_ref: StLoc::new(file_ref),
            check_value,
        })
        .collect()
}

fn signature_stamps(signature: &SignatureInfo) -> Vec<StampAnnot> {
    let mut entries: BTreeMap<usize, (String, String, String, Option<String>)> = BTreeMap::new();
    for (key, value) in &signature.attributes {
        let Some(rest) = key.strip_prefix("ofd.stamp_annot.") else {
            continue;
        };
        let Some((index, field)) = rest.split_once('.') else {
            continue;
        };
        let Ok(index) = index.parse::<usize>() else {
            continue;
        };
        let entry = entries
            .entry(index)
            .or_insert_with(|| (String::new(), String::new(), String::new(), None));
        match field {
            "id" => entry.0 = value.clone(),
            "page_ref" => entry.1 = value.clone(),
            "boundary" => entry.2 = value.clone(),
            "clip" => entry.3 = Some(value.clone()),
            _ => {}
        }
    }
    entries
        .into_values()
        .map(|(id, page_ref, boundary, clip)| StampAnnot {
            id,
            page_ref,
            boundary: boundary.parse::<StBox>().unwrap_or_default(),
            clip: clip.and_then(|clip| clip.parse::<StBox>().ok()),
        })
        .collect()
}

/// Identity used to deduplicate template layers while writing.
///
/// Assigned IDs identify the same shared template across pages. Layers without an assigned ID
/// are kept distinct by allocation address, so they do not collapse into one template page.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum TemplateKey {
    Id(u64),
    Layer(usize),
}

fn template_key(template: &Arc<TemplateLayer>) -> TemplateKey {
    if template.id.get() == 0 {
        TemplateKey::Layer(Arc::as_ptr(template) as usize)
    } else {
        TemplateKey::Id(template.id.get())
    }
}

/// Largest annotation ID kept from the input. Leaving headroom avoids saturating the shared ID
/// allocator if a malformed document contains an ID near `u32::MAX`.
const MAX_PRESERVED_ANNOTATION_ID: u32 = u32::MAX - 1024;

fn annotation_ids(document: &FixedDocument) -> HashSet<u32> {
    let mut ids = HashSet::new();
    for page in &document.pages {
        collect_annotation_ids(&page.content.root, &mut ids);
    }
    ids
}

fn collect_annotation_ids(group: &Group, ids: &mut HashSet<u32>) {
    for element in &group.children {
        collect_annotation_id_element(element, ids);
    }
}

fn collect_annotation_id_element(element: &Element, ids: &mut HashSet<u32>) {
    match element {
        Element::Group(group) => collect_annotation_ids(group, ids),
        Element::Annotation(annotation) => {
            if let Some(id) = annotation_id(annotation) {
                ids.insert(id);
            }
        }
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                collect_annotation_id_element(child, ids);
            }
        }
        _ => {}
    }
}

fn annotation_id(annotation: &AnnotationElement) -> Option<u32> {
    annotation
        .info
        .name
        .as_deref()?
        .parse::<u32>()
        .ok()
        .filter(|id| *id > 0 && *id < MAX_PRESERVED_ANNOTATION_ID)
}

/// A page that has been built: model, serialized bytes and page ID.
struct BuiltPage {
    id: u32,
    model: OfdPage,
    bytes: Vec<u8>,
}

/// A template page that has been built: model, serialized bytes and template ID.
struct BuiltTemplate {
    id: u32,
    name: Option<String>,
    z_order: Option<PageZOrder>,
    model: OfdPage,
    bytes: Vec<u8>,
}

/// A page annotation file that has been built or collected.
struct BuiltAnnotationPage {
    page_index: usize,
    page_id: u32,
    model: PageAnnot,
    bytes: Vec<u8>,
}

fn ofd_page_z_order(z_order: IrTemplateZOrder) -> PageZOrder {
    match z_order {
        IrTemplateZOrder::Background => PageZOrder::Background,
        IrTemplateZOrder::Foreground => PageZOrder::Foreground,
    }
}

fn ofd_template_z_order(z_order: IrTemplateZOrder) -> OfdTemplateZOrder {
    match z_order {
        IrTemplateZOrder::Background => OfdTemplateZOrder::Background,
        IrTemplateZOrder::Foreground => OfdTemplateZOrder::Foreground,
    }
}

fn build_page_model(
    state: &mut State,
    root: &Group,
    width: f64,
    height: f64,
    templates: Vec<Template>,
    area: Option<PageArea>,
) -> OfdPage {
    let layer_id = state.alloc();
    let mut writer = PageWriter {
        state,
        objects: Vec::new(),
        page_width: width,
        page_height: height,
        clips: Vec::new(),
        opacity: 1.0,
        silhouette: None,
        shadow_shift: (0.0, 0.0),
    };
    writer.group(root, Matrix::IDENTITY);
    OfdPage {
        templates,
        page_res: Vec::new(),
        area,
        content: Some(PageContent {
            layers: vec![Layer {
                id: StId::new(layer_id),
                layer_type: LayerType::Body,
                draw_param: None,
                objects: writer.objects,
            }],
        }),
        actions: None,
    }
}

fn collect_annotations<'a>(
    group: &'a Group,
    parent: Matrix,
    output: &mut Vec<(&'a AnnotationElement, Matrix)>,
) {
    let transform = group.transform.then(parent);
    for element in &group.children {
        collect_annotation_element(element, transform, output);
    }
}

fn collect_annotation_element<'a>(
    element: &'a Element,
    parent: Matrix,
    output: &mut Vec<(&'a AnnotationElement, Matrix)>,
) {
    match element {
        Element::Group(group) => collect_annotations(group, parent, output),
        Element::Annotation(annotation) => output.push((annotation, parent)),
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                collect_annotation_element(child, parent, output);
            }
        }
        _ => {}
    }
}

fn build_annotation(
    state: &mut State,
    annotation: &AnnotationElement,
    parent: Matrix,
    id: u32,
    page_ids: &[u32],
) -> Annot {
    let rect = parent.transform_rect(annotation.info.rect);
    let base = Matrix::translate(-rect.x, -rect.y)
        .then(parent)
        .then(Matrix::translate(
            annotation.info.rect.x,
            annotation.info.rect.y,
        ));
    let mut objects =
        annotation_appearance_objects(state, &annotation.appearance, rect.width, rect.height, base);
    if !annotation.info.actions.is_empty() && objects.is_empty() {
        objects.push(action_carrier_object(state));
    }
    if let Some(actions) = ofd_actions(&annotation.info.actions, page_ids)
        && let Some(unit) = first_graphic_unit_mut(&mut objects)
    {
        unit.actions = Some(actions);
    }
    let parameters = (!annotation.parameters.is_empty()).then(|| Parameters {
        parameters: annotation
            .parameters
            .iter()
            .filter_map(|(name, value)| {
                annotation_parameter_text(value).map(|value| Parameter {
                    name: name.clone(),
                    value,
                })
            })
            .collect(),
    });
    let flags = annotation.info.flags;
    Annot {
        id: StId::new(id),
        annot_type: annotation_type(&annotation.info.subtype),
        creator: annotation.info.author.clone().unwrap_or_default(),
        last_mod_date: annotation_date(annotation.info.modified_at),
        visible: flags & (1 << 0) == 0 && flags & (1 << 1) == 0,
        subtype: annotation.info.appearance_state.clone(),
        print: flags & (1 << 2) != 0,
        no_zoom: flags & (1 << 3) != 0,
        no_rotate: flags & (1 << 4) != 0,
        read_only: flags & (1 << 6) != 0,
        remark: annotation.info.contents.clone(),
        parameters,
        appearance: Appearance {
            boundary: Some(st_box(rect)),
            page_block: PageBlock { objects },
        },
    }
}

fn action_carrier_object(state: &mut State) -> GraphicObject {
    let id = state.alloc();
    GraphicObject::Path(PathObject {
        id: StId::new(id),
        content: PathContent {
            graphic: GraphicUnit {
                boundary: StBox::new(0.0, 0.0, 0.0, 0.0),
                ..GraphicUnit::default()
            },
            stroke_color: None,
            fill_color: None,
            abbreviated_data: String::new(),
            stroke: false,
            fill: false,
            rule: PathRule::NonZero,
        },
    })
}

fn first_graphic_unit_mut(objects: &mut [GraphicObject]) -> Option<&mut GraphicUnit> {
    for object in objects {
        match object {
            GraphicObject::Text(object) => return Some(&mut object.content.graphic),
            GraphicObject::Path(object) => return Some(&mut object.content.graphic),
            GraphicObject::Image(object) => return Some(&mut object.content.graphic),
            GraphicObject::Composite(object) => return Some(&mut object.content.graphic),
            GraphicObject::PageBlock(block) => {
                if let Some(unit) = first_graphic_unit_mut(&mut block.block.objects) {
                    return Some(unit);
                }
            }
        }
    }
    None
}

fn ofd_actions(actions: &[AnnotationAction], page_ids: &[u32]) -> Option<Actions> {
    let mut mapped = Vec::new();
    for action in actions {
        let Some(target) = action.target.as_ref() else {
            continue;
        };
        let kind = match target {
            LinkTarget::Page(index) => {
                let page_id = *page_ids.get(*index)?;
                ActionKind::Goto(Goto {
                    kind: GotoKind::Dest(Dest {
                        dest_type: DestType::Fit,
                        page_id: StRefId::new(page_id),
                        left: None,
                        top: None,
                        right: None,
                        bottom: None,
                        zoom: None,
                    }),
                })
            }
            LinkTarget::Uri(uri) if !uri.trim().is_empty() => ActionKind::Uri(Uri {
                uri: uri.clone(),
                base: None,
                target: None,
            }),
            _ => continue,
        };
        let event = match action.event.trim().to_ascii_uppercase().as_str() {
            "A" | "CLICK" => ActionEvent::Click,
            "DO" => ActionEvent::Do,
            "PO" => ActionEvent::Po,
            other => ActionEvent::Other(other.to_owned()),
        };
        mapped.push(Action {
            event,
            region: None,
            kind,
        });
    }
    (!mapped.is_empty()).then_some(Actions { actions: mapped })
}

fn annotation_parameter_text(value: &AnnotationActionValue) -> Option<String> {
    match value {
        AnnotationActionValue::Text(text)
        | AnnotationActionValue::Name(text)
        | AnnotationActionValue::Number(text) => Some(text.clone()),
        AnnotationActionValue::Boolean(value) => Some(value.to_string()),
        AnnotationActionValue::Null
        | AnnotationActionValue::Array(_)
        | AnnotationActionValue::Dictionary(_) => None,
    }
}

fn annotation_type(subtype: &str) -> AnnotationType {
    subtype
        .parse()
        .unwrap_or_else(|_| AnnotationType::Other(subtype.to_owned()))
}

fn annotation_date(value: Option<DateTime>) -> String {
    let Some(value) = value else {
        return String::new();
    };
    if value.hour == 0 && value.minute == 0 && value.second == 0 {
        format!("{:04}-{:02}-{:02}", value.year, value.month, value.day)
    } else {
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            value.year, value.month, value.day, value.hour, value.minute, value.second
        )
    }
}

fn annotation_appearance_objects(
    state: &mut State,
    appearance: &Group,
    width: f64,
    height: f64,
    parent: Matrix,
) -> Vec<GraphicObject> {
    let mut writer = PageWriter {
        state,
        objects: Vec::new(),
        page_width: width.max(0.0),
        page_height: height.max(0.0),
        clips: Vec::new(),
        opacity: 1.0,
        silhouette: None,
        shadow_shift: (0.0, 0.0),
    };
    writer.group(appearance, parent);
    writer.objects
}

struct State {
    next_id: u32,
    /// Annotation IDs kept from the input so metadata round-trips without collisions.
    reserved: HashSet<u32>,
    fonts: HashMap<u64, u32>,
    font_entries: Vec<FontEntry>,
    /// Glyph IDs used per font, used to subset when writing out.
    font_glyphs: HashMap<u32, HashSet<u16>>,
    /// Fonts that only received a `TextCode` and no glyph IDs: the used characters cannot be
    /// determined, so the whole font must be embedded.
    font_unmapped: HashSet<u32>,
    images: HashMap<u64, u32>,
    image_entries: Vec<ImageEntry>,
    composite_units: Vec<CompositeGraphicUnit>,
}

impl State {
    fn alloc(&mut self) -> u32 {
        while self.reserved.contains(&self.next_id) {
            self.next_id = self.next_id.saturating_add(1);
        }
        let id = self.next_id;
        self.next_id = self.next_id.saturating_add(1);
        id
    }
}

struct FontEntry {
    id: u32,
    name: String,
    family: Option<String>,
    file: String,
    bytes: Arc<[u8]>,
    face_index: u32,
}

struct ImageEntry {
    id: u32,
    format: ImageFormat,
    file: String,
    bytes: Arc<[u8]>,
}

struct ClipSpec {
    path: Arc<Path>,
    world: Matrix,
}

struct PageWriter<'a> {
    state: &'a mut State,
    objects: Vec<GraphicObject>,
    page_width: f64,
    page_height: f64,
    clips: Vec<ClipSpec>,
    opacity: f32,
    /// Shadow silhouette colour while a group shadow is being written,
    /// multiplied by the current opacity; `None` outside a shadow.
    silhouette: Option<Rgba>,
    /// Page-space offset of the shadow silhouette being written.
    shadow_shift: (f64, f64),
}

impl PageWriter<'_> {
    fn group(&mut self, group: &Group, parent: Matrix) {
        let transform = group.transform.then(parent);
        if let Some(native) = &group.native_fill
            && let Some(clip) = &group.clip
            && self.silhouette.is_none()
            && group.shadow.is_none()
            && let Some(color) = self.native_color(native, self.opacity * group.opacity)
        {
            self.native_path(&clip.path, clip.rule, transform, color);
            return;
        }
        let clipped = group.clip.is_some();
        if let Some(clip) = &group.clip {
            self.clips.push(ClipSpec {
                path: Arc::clone(&clip.path),
                world: transform,
            });
        }
        let previous_opacity = self.opacity;
        let group_opacity = group.opacity.clamp(0.0, 1.0);
        if group_opacity < 1.0 && self.silhouette.is_none() {
            let composite_opacity = previous_opacity * group_opacity;
            let saved_objects = std::mem::take(&mut self.objects);
            self.opacity = 1.0;
            self.group_content(group, transform);
            self.opacity = previous_opacity;
            let objects = std::mem::replace(&mut self.objects, saved_objects);
            if !objects.is_empty() {
                let unit_id = self.state.alloc();
                self.state.composite_units.push(CompositeGraphicUnit {
                    id: StId::new(unit_id),
                    thumbnail: None,
                    substitution: None,
                    content: PageBlock { objects },
                    width: self.page_width,
                    height: self.page_height,
                });
                let object_id = self.state.alloc();
                let mut common = self.common(Matrix::IDENTITY);
                common.alpha = (composite_opacity * 255.0).round().clamp(0.0, 255.0) as i32;
                self.objects.push(GraphicObject::Composite(CompositeObject {
                    id: StId::new(object_id),
                    content: CompositeContent {
                        graphic: common,
                        resource_id: StRefId::new(unit_id),
                    },
                }));
            }
            if clipped {
                self.clips.pop();
            }
            return;
        }
        self.opacity = previous_opacity * group_opacity;
        self.group_content(group, transform);
        self.opacity = previous_opacity;
        if clipped {
            self.clips.pop();
        }
    }

    fn group_content(&mut self, group: &Group, transform: Matrix) {
        // A group's shadow is the silhouette of everything below it, shifted
        // by the shadow offset and painted beneath the content. OFD has no
        // blur, so a blurred shadow is approximated with a 3x3 Gaussian-like
        // set of translucent silhouette layers. `Shadow.offset` and the blur
        // radius are in the group's local space; the accumulated transform
        // puts them in page space.
        if self.silhouette.is_none()
            && let Some(shadow) = &group.shadow
        {
            let previous_shift = self.shadow_shift;
            let base_shift = (
                transform.a * shadow.offset.0 + transform.c * shadow.offset.1,
                transform.b * shadow.offset.0 + transform.d * shadow.offset.1,
            );
            let determinant = transform.a * transform.d - transform.b * transform.c;
            let sigma = shadow.blur.max(0.0) * determinant.abs().sqrt();
            if sigma > 1.0e-6 {
                const WEIGHTS: [f64; 3] = [0.25, 0.5, 0.25];
                for (row, wy) in WEIGHTS.iter().enumerate() {
                    for (column, wx) in WEIGHTS.iter().enumerate() {
                        let mut color = shadow.color.clone();
                        color.a = (f32::from(shadow.color.a) * (wx * wy) as f32)
                            .round()
                            .clamp(0.0, 255.0) as u8;
                        if color.a == 0 {
                            continue;
                        }
                        self.shadow_shift = (
                            base_shift.0 + (column as f64 - 1.0) * sigma,
                            base_shift.1 + (row as f64 - 1.0) * sigma,
                        );
                        self.silhouette = Some(color);
                        self.children(group, transform);
                    }
                }
            } else {
                self.shadow_shift = base_shift;
                self.silhouette = Some(shadow.color.clone());
                self.children(group, transform);
            }
            self.silhouette = None;
            self.shadow_shift = previous_shift;
        }
        self.children(group, transform);
    }

    fn native_color(&mut self, native: &NativeFill, opacity: f32) -> Option<Color> {
        match native {
            NativeFill::Pattern(pattern) => {
                let objects = self.pattern_cell_objects(&pattern.children);
                Some(Color {
                    kind: ColorKind::Pattern(OfdPattern {
                        cell_content: CellContent {
                            thumbnail: None,
                            objects,
                        },
                        width: pattern.width,
                        height: pattern.height,
                        x_step: pattern.x_step,
                        y_step: pattern.y_step,
                        reflect_method: match pattern.reflect {
                            ofdbox_folio_ir::PatternReflect::Normal => OfdPatternReflect::Normal,
                            ofdbox_folio_ir::PatternReflect::Row => OfdPatternReflect::Row,
                            ofdbox_folio_ir::PatternReflect::Column => OfdPatternReflect::Column,
                            ofdbox_folio_ir::PatternReflect::RowAndColumn => {
                                OfdPatternReflect::RowAndColumn
                            }
                        },
                        relative_to: if pattern.relative_to_page {
                            PatternRelativeTo::Page
                        } else {
                            PatternRelativeTo::Object
                        },
                        ctm: pattern.transform.map(matrix_array),
                    }),
                    alpha: color_alpha(255, opacity * pattern.alpha),
                    ..Default::default()
                })
            }
            NativeFill::Mesh(mesh) => {
                if mesh.triangles.is_some() {
                    // OFD GouraudShd points do not preserve explicit triangle lists; fall
                    // back to the approximation children instead of dropping content.
                    return None;
                }
                let color =
                    |point: &ofdbox_folio_ir::MeshPoint| solid_color(point.color.clone(), 1.0);
                let back_color = mesh
                    .back_color
                    .clone()
                    .map(|value| Box::new(solid_color(value, 1.0)));
                let alpha = color_alpha(255, opacity * mesh.alpha);
                Some(if let Some(vertices_per_row) = mesh.vertices_per_row {
                    let vertices_per_row = i32::try_from(vertices_per_row).ok()?;
                    if vertices_per_row <= 0 {
                        return None;
                    }
                    Color {
                        kind: ColorKind::LaGouraudShd(LaGouraudShd {
                            points: mesh
                                .points
                                .iter()
                                .map(|point| LaGouraudPoint {
                                    x: Some(point.position.x),
                                    y: Some(point.position.y),
                                    color: color(point),
                                })
                                .collect(),
                            back_color,
                            vertices_per_row,
                            extend: Some(i32::from(mesh.extend)),
                        }),
                        alpha,
                        ..Default::default()
                    }
                } else {
                    Color {
                        kind: ColorKind::GouraudShd(GouraudShd {
                            points: mesh
                                .points
                                .iter()
                                .map(|point| GouraudPoint {
                                    x: point.position.x,
                                    y: point.position.y,
                                    edge_flag: Some(1),
                                    color: color(point),
                                })
                                .collect(),
                            back_color,
                            extend: Some(i32::from(mesh.extend)),
                        }),
                        alpha,
                        ..Default::default()
                    }
                })
            }
        }
    }

    fn pattern_cell_objects(&mut self, children: &[Element]) -> Vec<GraphicObject> {
        let saved_objects = std::mem::take(&mut self.objects);
        let saved_clips = std::mem::take(&mut self.clips);
        let saved_opacity = self.opacity;
        let saved_silhouette = self.silhouette.take();
        let saved_shift = self.shadow_shift;
        self.opacity = 1.0;
        self.shadow_shift = (0.0, 0.0);
        let cell = Group {
            children: children.to_vec(),
            ..Group::default()
        };
        self.children(&cell, Matrix::IDENTITY);
        let objects = std::mem::replace(&mut self.objects, saved_objects);
        self.clips = saved_clips;
        self.opacity = saved_opacity;
        self.silhouette = saved_silhouette;
        self.shadow_shift = saved_shift;
        objects
    }

    fn native_path(&mut self, path: &Path, rule: FillRule, transform: Matrix, color: Color) {
        if path.is_empty() {
            return;
        }
        let id = self.state.alloc();
        self.objects.push(GraphicObject::Path(PathObject {
            id: StId::new(id),
            content: PathContent {
                graphic: self.common(transform),
                stroke_color: None,
                fill_color: Some(color),
                abbreviated_data: path_data(path),
                stroke: false,
                fill: true,
                rule: if rule == FillRule::EvenOdd {
                    PathRule::EvenOdd
                } else {
                    PathRule::NonZero
                },
            },
        }));
    }

    fn children(&mut self, group: &Group, transform: Matrix) {
        for element in &group.children {
            self.element(element, transform);
        }
    }

    fn element(&mut self, element: &Element, transform: Matrix) {
        match element {
            Element::Group(child) => self.group(child, transform),
            Element::Path(path) => self.path(path, transform),
            Element::Text(text) => self.text(text, transform),
            Element::Image(image) => self.image(image, transform),
            // OFD has no optional-content representation, so optional content is flattened into
            // ordinary page objects. OFD annotations are written by the annotation pass instead.
            Element::OptionalContent(optional) if optional.visible => {
                for child in &optional.children {
                    self.element(child, transform);
                }
            }
            Element::Annotation(_) => {}
            _ => {}
        }
    }

    /// The page transform of a leaf; during a shadow pass the leaf is shifted
    /// by the shadow offset.
    fn leaf_transform(&self, transform: Matrix) -> Matrix {
        if self.silhouette.is_some() {
            transform.then(Matrix::translate(self.shadow_shift.0, self.shadow_shift.1))
        } else {
            transform
        }
    }

    /// Common graphic unit attributes: page boundary, CTM and the current clips.
    fn common(&self, transform: Matrix) -> GraphicUnit {
        GraphicUnit {
            boundary: StBox::new(0.0, 0.0, self.page_width, self.page_height),
            ctm: Some(matrix_array(transform)),
            clips: self.clips_value(),
            ..Default::default()
        }
    }

    /// OFD clipping areas live in object space and are not scaled by the object CTM; when writing
    /// out they are given directly in page coordinates.
    fn clips_value(&self) -> Option<Clips> {
        self.clips_value_for(None)
    }

    /// Emit clips, optionally dropping those that contain the whole image. Some
    /// readers (notably WPS) drop an image when it carries a clip that covers the
    /// entire picture, even though clipping to it is a no-op.
    fn clips_value_for(&self, object_bounds: Option<Rect>) -> Option<Clips> {
        if self.clips.is_empty() {
            return None;
        }
        let clips = self
            .clips
            .iter()
            .filter(|clip| {
                let Some(object_bounds) = object_bounds else {
                    return true;
                };
                let path = transform_path(&clip.path, clip.world);
                let Some(bounds) = path.bounds() else {
                    return true;
                };
                const TOLERANCE: f64 = 0.01;
                let contains = bounds.x <= object_bounds.x + TOLERANCE
                    && bounds.y <= object_bounds.y + TOLERANCE
                    && bounds.x + bounds.width >= object_bounds.x + object_bounds.width - TOLERANCE
                    && bounds.y + bounds.height
                        >= object_bounds.y + object_bounds.height - TOLERANCE;
                !(contains && is_axis_aligned_rectangle(&path, bounds))
            })
            .map(|clip| {
                let path = transform_path(&clip.path, clip.world);
                let boundary = path
                    .bounds()
                    .unwrap_or_else(|| Rect::new(0.0, 0.0, self.page_width, self.page_height));
                // Clip path data is relative to the clip's own boundary, so shift
                // the page-space outline by the boundary origin.
                let relative = transform_path(&path, Matrix::translate(-boundary.x, -boundary.y));
                Clip {
                    areas: vec![ClipArea {
                        draw_param: None,
                        ctm: None,
                        content: ClipContent::Path(ClipPath {
                            content: PathContent {
                                graphic: GraphicUnit {
                                    boundary: st_box(boundary),
                                    ..Default::default()
                                },
                                abbreviated_data: path_data(&relative),
                                ..Default::default()
                            },
                        }),
                    }],
                }
            })
            .collect::<Vec<_>>();
        (!clips.is_empty()).then_some(Clips { clips })
    }

    fn path(&mut self, element: &PathElement, parent: Matrix) {
        if element.path.is_empty() {
            return;
        }
        let transform = self.leaf_transform(element.transform.then(parent));
        let id = self.state.alloc();
        let mut common = self.common(transform);
        let mut stroke_color = None;
        let mut fill_color = None;
        if let Some(shadow) = self.silhouette.clone() {
            let paint = Paint::Color(shadow);
            if element.fill.is_some() {
                fill_color = Some(color_value(&paint, self.opacity));
            }
            if let Some(stroke) = &element.stroke {
                stroke_color = Some(color_value(&paint, self.opacity));
                apply_stroke(&mut common, &stroke.style);
            }
        } else {
            if let Some(fill) = &element.fill {
                fill_color = Some(color_value(fill, self.opacity));
            }
            if let Some(stroke) = &element.stroke {
                stroke_color = Some(color_value(&stroke.paint, self.opacity));
                apply_stroke(&mut common, &stroke.style);
            }
        }
        self.objects.push(GraphicObject::Path(PathObject {
            id: StId::new(id),
            content: PathContent {
                graphic: common,
                stroke_color,
                fill_color,
                abbreviated_data: path_data(&element.path),
                stroke: element.stroke.is_some(),
                fill: element.fill.is_some(),
                rule: if element.rule == FillRule::EvenOdd {
                    PathRule::EvenOdd
                } else {
                    PathRule::NonZero
                },
            },
        }));
    }

    fn text(&mut self, element: &TextElement, parent: Matrix) {
        let run = &element.run;
        if run.text.is_empty() {
            return;
        }
        let font_id = self.font(&element.font);
        // Record the glyphs actually used so they can be subset on demand when writing out; fonts
        // that only have a TextCode and no glyph IDs cannot have their characters determined, and
        // are marked for full embedding.
        if run.glyphs.is_empty() {
            self.state.font_unmapped.insert(font_id);
        } else {
            let used = self.state.font_glyphs.entry(font_id).or_default();
            // TrueType glyph IDs are 16 bits, so an out-of-range ID cannot occur in a font.
            used.extend(
                run.glyphs
                    .iter()
                    .filter_map(|glyph| u16::try_from(glyph.id).ok()),
            );
        }
        let transform = self.leaf_transform(element.transform.then(parent));
        let id = self.state.alloc();
        let mut common = self.common(transform);
        let mut stroke_color = None;
        let mut fill_color = None;
        let mut draw_fill = element.fill.is_some();
        let mut draw_stroke = element.stroke.is_some();
        if let Some(shadow) = self.silhouette.clone() {
            // A shadow of text fills every glyph with the shadow colour.
            let paint = Paint::Color(shadow);
            fill_color = Some(color_value(&paint, self.opacity));
            draw_fill = true;
            if let Some(stroke) = &element.stroke {
                stroke_color = Some(color_value(&paint, self.opacity));
                apply_stroke(&mut common, &stroke.style);
                draw_stroke = true;
            }
        } else {
            if let Some(fill) = &element.fill {
                fill_color = Some(color_value(fill, self.opacity));
            }
            if let Some(stroke) = &element.stroke {
                stroke_color = Some(color_value(&stroke.paint, self.opacity));
                apply_stroke(&mut common, &stroke.style);
            }
        }
        let mut cg_transforms = Vec::new();
        if !run.glyphs.is_empty() {
            let glyphs = run
                .glyphs
                .iter()
                .map(|glyph| glyph.id.to_string())
                .collect::<Vec<_>>()
                .join(" ");
            cg_transforms.push(CgTransform {
                code_position: 0,
                code_count: i32::try_from(run.char_count()).unwrap_or(i32::MAX),
                glyph_count: i32::try_from(run.glyphs.len()).unwrap_or(i32::MAX),
                glyphs: Some(glyphs),
            });
        }
        let first = run.glyphs.first().copied().unwrap_or_default();
        // Recover the advance directly from the local-coordinate differences of adjacent glyphs to
        // avoid bias from font metrics or HScale; DeltaX/DeltaY are the offset "after this glyph",
        // with a trailing 0 for the last glyph.
        let deltas_x = position_deltas(&run.glyphs, |glyph| glyph.x);
        let deltas_y = position_deltas(&run.glyphs, |glyph| glyph.y);
        let text_code = TextCode {
            x: Some(first.x),
            y: Some(first.y),
            delta_x: Some(DeltaArray::new(deltas_x)),
            delta_y: deltas_y
                .iter()
                .any(|delta| delta.abs() > 1e-6)
                .then(|| DeltaArray::new(deltas_y)),
            text: run.text.clone(),
        };
        self.objects.push(GraphicObject::Text(TextObject {
            id: StId::new(id),
            content: TextContent {
                graphic: common,
                font: StRefId::new(font_id),
                size: element.font_size,
                stroke: draw_stroke,
                fill: draw_fill,
                fill_color,
                stroke_color,
                cg_transforms,
                text_codes: vec![text_code],
                ..Default::default()
            },
        }));
    }

    fn image(&mut self, element: &ImageElement, parent: Matrix) {
        let width = if element.rect.width > 0.0 {
            element.rect.width
        } else {
            f64::from(element.image.pixel_width.max(1))
        };
        let height = if element.rect.height > 0.0 {
            element.rect.height
        } else {
            f64::from(element.image.pixel_height.max(1))
        };
        let translate = Matrix::translate(element.rect.x, element.rect.y);
        let ctm = Matrix::scale(width, height)
            .then(translate)
            .then(element.transform)
            .then(parent);
        let image_bounds = element.transform.then(parent).transform_rect(Rect::new(
            element.rect.x,
            element.rect.y,
            width,
            height,
        ));
        if let Some(shadow) = self.silhouette.clone() {
            // The shadow of a picture is the silhouette of its rectangle.
            let id = self.state.alloc();
            let mut path = Path::new();
            path.move_to(Point::new(0.0, 0.0));
            path.line_to(Point::new(1.0, 0.0));
            path.line_to(Point::new(1.0, 1.0));
            path.line_to(Point::new(0.0, 1.0));
            path.close();
            let color = color_value(
                &Paint::Color(shadow),
                self.opacity * element.alpha.clamp(0.0, 1.0),
            );
            self.objects.push(GraphicObject::Path(PathObject {
                id: StId::new(id),
                content: PathContent {
                    graphic: self.common(self.leaf_transform(ctm)),
                    stroke_color: None,
                    fill_color: Some(color),
                    abbreviated_data: path_data(&path),
                    stroke: false,
                    fill: true,
                    rule: PathRule::NonZero,
                },
            }));
            return;
        }
        let id = self.state.alloc();
        let (resource, mask) = self.image_resource(&element.image);
        let alpha = (element.alpha.clamp(0.0, 1.0) * self.opacity).clamp(0.0, 1.0);
        let mut common = self.common(ctm);
        common.clips = self.clips_value_for(Some(image_bounds));
        common.alpha = (alpha * 255.0).round().clamp(0.0, 255.0) as i32;
        self.objects.push(GraphicObject::Image(ImageObject {
            id: StId::new(id),
            content: ImageContent {
                graphic: common,
                resource_id: StRefId::new(resource),
                substitution: None,
                image_mask: mask.map(StRefId::new),
                border: None,
            },
        }));
    }

    fn font(&mut self, font: &Arc<FontAsset>) -> u32 {
        let key = font.id().get();
        if let Some(id) = self.state.fonts.get(&key) {
            return *id;
        }
        let id = self.state.alloc();
        let name = font
            .font_name
            .clone()
            .or_else(|| font.family.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| format!("Font{id}"));
        let family = font
            .family
            .clone()
            .or_else(|| font.font_name.clone())
            .filter(|name| !name.is_empty());
        let extension = font_extension(&font.data);
        let file = format!("Font_{id}.{extension}");
        self.state.fonts.insert(key, id);
        self.state.font_entries.push(FontEntry {
            id,
            name,
            family,
            file,
            bytes: Arc::clone(&font.data),
            face_index: font.face_index,
        });
        id
    }

    fn image_resource(&mut self, image: &Arc<ImageAsset>) -> (u32, Option<u32>) {
        let id = self.image_id(image);
        let mask = image.mask.as_ref().map(|mask| self.image_id(mask));
        (id, mask)
    }

    fn image_id(&mut self, image: &Arc<ImageAsset>) -> u32 {
        let key = image.id().get();
        if let Some(id) = self.state.images.get(&key) {
            return *id;
        }
        let id = self.state.alloc();
        // OFD cannot carry DrawingML blip effects and its BMP decoder only
        // reads 1/4/8/24-bit files, so those assets are baked into a PNG.
        let (format, bytes) =
            crate::image::bake(image).unwrap_or_else(|| (image.format, Arc::clone(&image.encoded)));
        let extension = image_extension(format);
        let file = format!("Image_{id}.{extension}");
        self.state.images.insert(key, id);
        self.state.image_entries.push(ImageEntry {
            id,
            format,
            file,
            bytes,
        });
        id
    }
}

/// Rasterizes pages containing group effects OFD cannot model.
fn rasterize_unsupported_pages(
    document: &FixedDocument,
    dpi: f64,
) -> Result<FixedDocument, OfdError> {
    let mut document = document.clone();
    for (index, page) in document.pages.iter_mut().enumerate() {
        let composed = page.composed_scene();
        if !group_has_unsupported_effects(&composed.root) {
            continue;
        }
        // Rasterization would bake annotation appearances into pixels and hide
        // their metadata, so keep those pages on the approximation path.
        if group_has_annotations(&composed.root) {
            continue;
        }
        let mut target = RasterTarget::from_size(composed.size, dpi)
            .map_err(|error| OfdError::Image(format!("rasterization failed: {error}")))?;
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&composed, &mut target)
            .map_err(|error| OfdError::Image(format!("rasterization failed: {error}")))?;
        let width = u32::from(target.width());
        let height = u32::from(target.height());
        let png = encode_png(width, height, target.data())
            .ok_or_else(|| OfdError::Image("rasterization PNG encoding failed".to_owned()))?;
        let image = Arc::new(
            ImageAsset::new(ImageFormat::Png, Arc::from(png), width, height)
                .with_id(AssetId::new((1u64 << 62) | index as u64)),
        );
        page.content = Scene {
            size: composed.size,
            root: Group {
                children: vec![Element::Image(ImageElement {
                    image,
                    rect: Rect::new(0.0, 0.0, composed.size.width, composed.size.height),
                    transform: Matrix::IDENTITY,
                    alpha: 1.0,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        };
        page.templates.clear();
        page.text = Default::default();
    }
    Ok(document)
}

fn group_has_unsupported_effects(group: &Group) -> bool {
    group.blend != ofdbox_folio_ir::BlendMode::Normal
        || group.mask.is_some()
        || group.isolated
        || group.knockout
        || group.children.iter().any(element_has_unsupported_effects)
}

fn element_has_unsupported_effects(element: &Element) -> bool {
    match element {
        Element::Group(group) => group_has_unsupported_effects(group),
        Element::OptionalContent(optional) => optional
            .children
            .iter()
            .any(element_has_unsupported_effects),
        _ => false,
    }
}

fn group_has_annotations(group: &Group) -> bool {
    group.children.iter().any(element_has_annotations)
}

fn element_has_annotations(element: &Element) -> bool {
    match element {
        Element::Annotation(_) => true,
        Element::Group(group) => group_has_annotations(group),
        Element::OptionalContent(optional) => optional.children.iter().any(element_has_annotations),
        _ => false,
    }
}

/// Writes `PublicRes.xml` / `DocumentRes.xml` through the document context.
fn save_res(
    doc: &Stored<ofdbox_core::model::document::Document>,
    name: &str,
    res: Res,
) -> Result<(), OfdError> {
    let location = doc.context().resolve(&StLoc::new(name))?;
    let context = ObjectContext::child(doc.context(), location.clone())?;
    Stored::new(res, context, location).save()?;
    Ok(())
}

/// Builds `Outlines`; returns `None` when there is no outline, so that serialization produces no node.
fn build_outlines(items: &[OutlineItem], page_ids: &[u32]) -> Option<Outlines> {
    if items.is_empty() {
        return None;
    }
    let first_page = page_ids.first().copied().unwrap_or(1);
    Some(Outlines {
        outline_elems: push_outline(items, page_ids, first_page, 0),
    })
}

fn push_outline(
    items: &[OutlineItem],
    page_ids: &[u32],
    first_page: u32,
    depth: usize,
) -> Vec<OutlineElem> {
    if depth >= MAX_OUTLINE_DEPTH {
        return Vec::new();
    }
    items
        .iter()
        .map(|item| {
            let page_id = page_ids
                .get(item.destination.page)
                .copied()
                .unwrap_or(first_page);
            OutlineElem {
                title: item.title.clone(),
                count: None,
                expanded: true,
                actions: Some(Actions {
                    actions: vec![Action {
                        event: ActionEvent::Do,
                        region: None,
                        kind: ActionKind::Goto(Goto {
                            kind: GotoKind::Dest(dest_value(page_id, item.destination)),
                        }),
                    }],
                }),
                children: push_outline(&item.children, page_ids, first_page, depth + 1),
            }
        })
        .collect()
}

/// Destination area: `Fit` for a whole page, `XYZ` when coordinates are given.
fn dest_value(page_id: u32, destination: Destination) -> Dest {
    let Point { x, y } = destination.point;
    if x.abs() < 1e-6 && y.abs() < 1e-6 {
        Dest {
            dest_type: DestType::Fit,
            page_id: StRefId::new(page_id),
            ..Default::default()
        }
    } else {
        Dest {
            dest_type: DestType::Xyz,
            page_id: StRefId::new(page_id),
            left: Some(x),
            top: Some(y),
            ..Default::default()
        }
    }
}

fn page_size(page: &Page) -> ofdbox_folio_ir::Size {
    let size = page.content.size;
    if size.width > 0.0 && size.height > 0.0 {
        size
    } else {
        ofdbox_folio_ir::Size::new(page.info.crop_box.width, page.info.crop_box.height)
    }
}

fn page_area_value(size: ofdbox_folio_ir::Size) -> PageArea {
    PageArea {
        physical_box: StBox::new(0.0, 0.0, size.width, size.height),
        ..Default::default()
    }
}

fn st_box(rect: Rect) -> StBox {
    StBox::new(rect.x, rect.y, rect.width, rect.height)
}

fn matrix_array(matrix: Matrix) -> StArray {
    StArray::new(vec![
        matrix.a, matrix.b, matrix.c, matrix.d, matrix.e, matrix.f,
    ])
}

fn st_pos(point: Point) -> StPos {
    StPos {
        x: point.x,
        y: point.y,
    }
}

fn apply_stroke(common: &mut GraphicUnit, style: &StrokeStyle) {
    common.line_width = style.width;
    common.cap = match style.cap {
        LineCap::Butt => Cap::Butt,
        LineCap::Round => Cap::Round,
        LineCap::Square => Cap::Square,
    };
    common.join = match style.join {
        LineJoin::Miter => Join::Miter,
        LineJoin::Round => Join::Round,
        LineJoin::Bevel => Join::Bevel,
    };
    common.miter_limit = style.miter_limit;
    if !style.dash.is_empty() {
        common.dash_pattern = Some(StArray::new(style.dash.clone()));
        common.dash_offset = style.dash_offset;
    }
}

fn path_data(path: &Path) -> String {
    let mut output = String::new();
    for segment in path.segments() {
        match segment {
            PathSegment::MoveTo(point) => {
                output.push_str(&format!("M {} {} ", number(point.x), number(point.y)));
            }
            PathSegment::LineTo(point) => {
                output.push_str(&format!("L {} {} ", number(point.x), number(point.y)));
            }
            PathSegment::QuadTo(control, to) => {
                output.push_str(&format!(
                    "Q {} {} {} {} ",
                    number(control.x),
                    number(control.y),
                    number(to.x),
                    number(to.y)
                ));
            }
            PathSegment::CubicTo(control1, control2, to) => {
                output.push_str(&format!(
                    "B {} {} {} {} {} {} ",
                    number(control1.x),
                    number(control1.y),
                    number(control2.x),
                    number(control2.y),
                    number(to.x),
                    number(to.y)
                ));
            }
            PathSegment::ArcTo {
                rx,
                ry,
                rotation,
                large_arc,
                sweep,
                to,
            } => {
                output.push_str(&format!(
                    "A {} {} {} {} {} {} {} ",
                    number(*rx),
                    number(*ry),
                    number(rotation.to_degrees()),
                    u8::from(*large_arc),
                    u8::from(*sweep),
                    number(to.x),
                    number(to.y)
                ));
            }
            PathSegment::Close => output.push_str("C "),
            _ => {}
        }
    }
    output.trim_end().to_owned()
}

/// Maps an IR paint to an OFD color; solid colors and axial/radial gradients both land in `Color`.
fn color_value(paint: &Paint, opacity: f32) -> Color {
    match paint {
        Paint::Color(color) => solid_color(color.clone(), opacity),
        Paint::LinearGradient(gradient) => {
            if gradient.stops.len() < 2 {
                return solid_color(
                    gradient
                        .stops
                        .first()
                        .map(|stop| stop.color.clone())
                        .unwrap_or(Rgba::BLACK),
                    opacity,
                );
            }
            let (map_type, map_unit, extend) = gradient_map(
                gradient.extend,
                gradient.extend_start,
                gradient.extend_end,
                distance(gradient.start, gradient.end),
            );
            Color {
                kind: ColorKind::AxialShd(AxialShd {
                    segments: shd_segments(&gradient.stops, opacity),
                    map_type,
                    map_unit,
                    extend,
                    start_point: st_pos(gradient.start),
                    end_point: st_pos(gradient.end),
                }),
                ..Default::default()
            }
        }
        Paint::RadialGradient(gradient) => {
            if gradient.stops.len() < 2 {
                return solid_color(
                    gradient
                        .stops
                        .first()
                        .map(|stop| stop.color.clone())
                        .unwrap_or(Rgba::BLACK),
                    opacity,
                );
            }
            let (map_type, map_unit, extend) = gradient_map(
                gradient.extend,
                gradient.extend_start,
                gradient.extend_end,
                distance(gradient.start_center, gradient.end_center),
            );
            Color {
                kind: ColorKind::RadialShd(RadialShd {
                    segments: shd_segments(&gradient.stops, opacity),
                    map_type,
                    map_unit,
                    eccentricity: gradient.eccentricity,
                    angle: gradient.angle,
                    start_point: st_pos(gradient.start_center),
                    start_radius: gradient.start_radius,
                    end_point: st_pos(gradient.end_center),
                    end_radius: gradient.end_radius,
                    extend,
                }),
                ..Default::default()
            }
        }
        _ => solid_color(Rgba::BLACK, opacity),
    }
}

fn solid_color(color: Rgba, opacity: f32) -> Color {
    Color {
        // core's ColorArray uses u32 components, accommodating channel values above 255 such as grayscale/CMYK.
        value: Some(ColorArray::new(vec![
            u32::from(color.r),
            u32::from(color.g),
            u32::from(color.b),
        ])),
        alpha: color_alpha(color.a, opacity),
        ..Default::default()
    }
}

fn color_alpha(alpha: u8, opacity: f32) -> i32 {
    (f32::from(alpha) * opacity).round().clamp(0.0, 255.0) as i32
}

fn shd_segments(stops: &[ofdbox_folio_ir::GradientStop], opacity: f32) -> Vec<ShdSegment> {
    stops
        .iter()
        .map(|stop| ShdSegment {
            position: Some(stop.offset.clamp(0.0, 1.0)),
            color: solid_color(stop.color.clone(), opacity),
        })
        .collect()
}

/// Map an IR gradient back to OFD `MapType` and `Extend` flags.
fn gradient_map(
    extend: GradientExtend,
    extend_start: bool,
    extend_end: bool,
    map_unit: f64,
) -> (MapType, Option<f64>, i32) {
    let map_type = match extend {
        GradientExtend::Pad => MapType::Direct,
        GradientExtend::Repeat => MapType::Repeat,
        GradientExtend::Reflect => MapType::Reflect,
    };
    let map_unit = (extend != GradientExtend::Pad).then_some(map_unit);
    let extend = (if extend_start { 1 } else { 0 }) | (if extend_end { 2 } else { 0 });
    (map_type, map_unit, extend)
}

fn distance(a: Point, b: Point) -> f64 {
    (b.x - a.x).hypot(b.y - a.y)
}

fn position_deltas(glyphs: &[Glyph], position: impl Fn(&Glyph) -> f64) -> Vec<f64> {
    let mut deltas = Vec::with_capacity(glyphs.len());
    for pair in glyphs.windows(2) {
        deltas.push(position(&pair[1]) - position(&pair[0]));
    }
    deltas.push(0.0);
    deltas
}

fn transform_path(path: &Path, matrix: Matrix) -> Path {
    let mut output = Path::new();
    let scale_x = matrix.a.hypot(matrix.b);
    let scale_y = matrix.c.hypot(matrix.d);
    let rotation = matrix.b.atan2(matrix.a);
    let determinant = matrix.a * matrix.d - matrix.b * matrix.c;
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(point) => output.move_to(matrix.transform_point(point)),
            PathSegment::LineTo(point) => output.line_to(matrix.transform_point(point)),
            PathSegment::QuadTo(control, to) => {
                output.quadratic_to(matrix.transform_point(control), matrix.transform_point(to));
            }
            PathSegment::CubicTo(control_a, control_b, to) => output.cubic_to(
                matrix.transform_point(control_a),
                matrix.transform_point(control_b),
                matrix.transform_point(to),
            ),
            PathSegment::ArcTo {
                rx,
                ry,
                rotation: arc_rotation,
                large_arc,
                sweep,
                to,
            } => output.arc_to(
                (rx * scale_x).abs(),
                (ry * scale_y).abs(),
                arc_rotation + rotation,
                large_arc,
                if determinant < 0.0 { !sweep } else { sweep },
                matrix.transform_point(to),
            ),
            PathSegment::Close => output.close(),
            _ => {}
        }
    }
    output
}

fn number(value: f64) -> String {
    let mut text = format!("{value:.4}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text == "-0" { "0".to_owned() } else { text }
}

/// Content-digest DocID: FNV-1a over the generating tool name and the serialized page XML.
fn content_id(
    creator: &str,
    pages: &[BuiltPage],
    templates: &[BuiltTemplate],
    annotations: &[BuiltAnnotationPage],
) -> String {
    let mut hash = 0xcbf29ce484222325u64;
    for byte in creator
        .bytes()
        .chain(pages.iter().flat_map(|page| page.bytes.iter().copied()))
        .chain(
            templates
                .iter()
                .flat_map(|template| template.bytes.iter().copied()),
        )
        .chain(
            annotations
                .iter()
                .flat_map(|annotation| annotation.bytes.iter().copied()),
        )
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016X}")
}

fn font_extension(data: &[u8]) -> &'static str {
    if data.starts_with(b"OTTO") {
        "otf"
    } else if data.starts_with(b"ttcf") {
        "ttc"
    } else {
        "ttf"
    }
}

/// Whether a clip outline is a four-corner axis-aligned rectangle. Only that
/// simple shape is safe to recognize as a redundant whole-image clip.
fn is_axis_aligned_rectangle(path: &Path, bounds: Rect) -> bool {
    let mut corners = Vec::new();
    for segment in path.segments() {
        match segment {
            ofdbox_folio_ir::PathSegment::MoveTo(point)
            | ofdbox_folio_ir::PathSegment::LineTo(point) => corners.push(*point),
            ofdbox_folio_ir::PathSegment::Close => {}
            _ => return false,
        }
    }
    let expected = [
        Point::new(bounds.x, bounds.y),
        Point::new(bounds.x + bounds.width, bounds.y),
        Point::new(bounds.x + bounds.width, bounds.y + bounds.height),
        Point::new(bounds.x, bounds.y + bounds.height),
    ];
    const EPSILON: f64 = 0.001;
    expected.iter().all(|corner| {
        corners.iter().any(|point| {
            (point.x - corner.x).abs() <= EPSILON && (point.y - corner.y).abs() <= EPSILON
        })
    })
}

fn image_extension(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "png",
        ImageFormat::Jpeg => "jpg",
        ImageFormat::Jpeg2000 => "jp2",
        ImageFormat::Bmp => "bmp",
        ImageFormat::Tiff => "tif",
        ImageFormat::Gif => "gif",
        ImageFormat::Jbig2 => "jb2",
        ImageFormat::Ccitt => "ccitt",
        _ => "bin",
    }
}

fn image_format_name(format: ImageFormat) -> &'static str {
    match format {
        ImageFormat::Png => "PNG",
        ImageFormat::Jpeg => "JPEG",
        ImageFormat::Jpeg2000 => "JP2",
        ImageFormat::Bmp => "BMP",
        ImageFormat::Tiff => "TIFF",
        ImageFormat::Gif => "GIF",
        ImageFormat::Jbig2 => "JBIG2",
        ImageFormat::Ccitt => "CCITT",
        _ => "UNKNOWN",
    }
}

#[cfg(test)]
mod tests {
    use super::{OfdWriteOptions, UnsupportedGroupPolicy, write_fixed};
    use crate::{OfdDocument, OfdReadOptions};
    use ofdbox_core::model::definition::{StBox, StId};
    use ofdbox_core::model::page::{ColorKind, GraphicObject, MapType, Page as OfdPage};
    use ofdbox_core::model::res::Res;
    use ofdbox_core::model_xml;
    use ofdbox_folio_ir::{
        AnnotationAction, AnnotationActionValue, AnnotationElement, AnnotationInfo, BlendMode,
        Clip, Cluster, DateTime, Destination, DocumentSource, Element, FillRule, FixedDocument,
        FontAsset, Glyph, GlyphRun, GradientExtend, GradientStop, Group, ImageAsset, ImageElement,
        ImageFormat, LinearGradient, LinkTarget, Matrix, MeshFill, MeshPoint, NativeFill,
        OptionalContentElement, OutlineItem, Page, PageInfo, Paint, Path, PathElement, PatternFill,
        PatternReflect, Point, Rect, Rgba, Rotation, Scene, Shadow, Size, TemplateId,
        TemplateLayer, TemplateZOrder, TextElement,
    };
    use std::io::{Cursor, Read};
    use std::sync::Arc;

    fn sample_page() -> Page {
        let mut path = Path::new();
        path.move_to(Point::new(10.0, 10.0));
        path.line_to(Point::new(90.0, 10.0));
        path.line_to(Point::new(90.0, 90.0));
        path.line_to(Point::new(10.0, 90.0));
        path.close();
        Page::new(
            PageInfo {
                media_box: Rect::new(0.0, 0.0, 100.0, 100.0),
                crop_box: Rect::new(0.0, 0.0, 100.0, 100.0),
                rotation: Rotation::None,
                label: None,
            },
            Scene {
                size: Size::new(100.0, 100.0),
                root: Group {
                    children: vec![Element::Path(PathElement {
                        path: Arc::new(path),
                        transform: Matrix::IDENTITY,
                        fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                        stroke: None,
                        rule: FillRule::NonZero,
                    })],
                    ..Group::default()
                },
                diagnostics: Vec::new(),
            },
        )
    }

    fn text_page(font: Arc<FontAsset>, run: Arc<GlyphRun>) -> Page {
        let mut page = sample_page();
        page.content.root.children.clear();
        page.content.root.children.push(Element::Text(TextElement {
            font,
            font_size: 3.0,
            transform: Matrix::IDENTITY,
            run,
            fill: Some(Paint::Color(Rgba::BLACK)),
            stroke: None,
        }));
        page
    }

    #[test]
    fn reads_committed_template_fixture() {
        let bytes = include_bytes!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/template.ofd"
        ))
        .to_vec();
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open fixture");
        let page = reader.load_page(0).expect("load page");
        assert_eq!(page.templates.len(), 2);
        assert_eq!(page.templates[0].name.as_deref(), Some("Background"));
        assert_eq!(page.templates[0].z_order, TemplateZOrder::Background);
        assert_eq!(page.templates[1].name.as_deref(), Some("Watermark"));
        assert_eq!(page.templates[1].z_order, TemplateZOrder::Foreground);
        assert!(!page.templates[0].scene.root.children.is_empty());
        assert!(!page.templates[1].scene.root.children.is_empty());
    }

    #[test]
    fn writes_and_reads_template_layers() {
        let background = Arc::new(TemplateLayer {
            id: TemplateId::new(7),
            name: Some("Background".to_owned()),
            z_order: TemplateZOrder::Background,
            scene: sample_page().content,
        });
        let foreground = Arc::new(TemplateLayer {
            id: TemplateId::new(8),
            name: Some("Watermark".to_owned()),
            z_order: TemplateZOrder::Foreground,
            scene: sample_page().content,
        });
        let mut page = sample_page();
        page.templates.push(Arc::clone(&background));
        page.templates.push(Arc::clone(&foreground));
        let mut document = FixedDocument::default();
        document.pages.push(page);
        document.templates.push(background);
        document.templates.push(foreground);

        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open template OFD");
        let page = reader.load_page(0).expect("load page");
        assert_eq!(page.templates.len(), 2);
        assert_eq!(page.templates[0].name.as_deref(), Some("Background"));
        assert_eq!(page.templates[0].z_order, TemplateZOrder::Background);
        assert_eq!(page.templates[1].name.as_deref(), Some("Watermark"));
        assert_eq!(page.templates[1].z_order, TemplateZOrder::Foreground);
        assert!(!page.templates[0].scene.root.children.is_empty());
        assert!(!page.templates[1].scene.root.children.is_empty());
        assert_eq!(page.content.root.children.len(), 1);
    }

    fn has_native_fill(element: &Element) -> bool {
        match element {
            Element::Group(group) => {
                group.native_fill.is_some() || group.children.iter().any(has_native_fill)
            }
            _ => false,
        }
    }

    #[test]
    fn writes_native_pattern_and_mesh_fills() {
        let mut shape = Path::new();
        shape.move_to(Point::new(10.0, 10.0));
        shape.line_to(Point::new(90.0, 10.0));
        shape.line_to(Point::new(90.0, 90.0));
        shape.line_to(Point::new(10.0, 90.0));
        shape.close();
        let shape = Arc::new(shape);
        let mut cell = Path::new();
        cell.move_to(Point::new(0.0, 0.0));
        cell.line_to(Point::new(10.0, 0.0));
        cell.line_to(Point::new(10.0, 10.0));
        cell.line_to(Point::new(0.0, 10.0));
        cell.close();
        let cell = Element::Path(PathElement {
            path: Arc::new(cell),
            transform: Matrix::IDENTITY,
            fill: Some(Paint::Color(Rgba::from_rgb(10, 20, 30))),
            stroke: None,
            rule: FillRule::NonZero,
        });
        let pattern_page = Page::new(
            sample_page().info,
            Scene {
                size: Size::new(100.0, 100.0),
                root: Group {
                    children: vec![Element::Group(Group {
                        clip: Some(Arc::new(Clip {
                            path: Arc::clone(&shape),
                            rule: FillRule::NonZero,
                        })),
                        native_fill: Some(Arc::new(NativeFill::Pattern(PatternFill {
                            children: vec![cell],
                            width: 10.0,
                            height: 10.0,
                            x_step: Some(10.0),
                            y_step: Some(10.0),
                            reflect: PatternReflect::Normal,
                            relative_to_page: false,
                            origin_offset: None,
                            transform: None,
                            alpha: 1.0,
                        }))),
                        ..Group::default()
                    })],
                    ..Group::default()
                },
                diagnostics: Vec::new(),
            },
        );
        let mut document = FixedDocument::default();
        document.pages.push(pattern_page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write pattern");
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(content.contains("Pattern"), "{content}");
        assert!(content.contains("CellContent"), "{content}");
        let mut reader = OfdDocument::open_bytes(bytes.clone(), OfdReadOptions::default())
            .expect("read pattern");
        let page = reader.load_page(0).expect("pattern page");
        assert!(has_native_fill(&Element::Group(page.content.root)));

        let mesh_page = Page::new(
            sample_page().info,
            Scene {
                size: Size::new(100.0, 100.0),
                root: Group {
                    children: vec![Element::Group(Group {
                        clip: Some(Arc::new(Clip {
                            path: shape,
                            rule: FillRule::NonZero,
                        })),
                        native_fill: Some(Arc::new(NativeFill::Mesh(MeshFill {
                            points: vec![
                                MeshPoint {
                                    position: Point::new(10.0, 10.0),
                                    color: Rgba::from_rgb(255, 0, 0),
                                },
                                MeshPoint {
                                    position: Point::new(90.0, 10.0),
                                    color: Rgba::from_rgb(0, 255, 0),
                                },
                                MeshPoint {
                                    position: Point::new(10.0, 90.0),
                                    color: Rgba::from_rgb(0, 0, 255),
                                },
                            ],
                            triangles: None,
                            vertices_per_row: None,
                            back_color: None,
                            extend: false,
                            alpha: 1.0,
                        }))),
                        ..Group::default()
                    })],
                    ..Group::default()
                },
                diagnostics: Vec::new(),
            },
        );
        let mut document = FixedDocument::default();
        document.pages.push(mesh_page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write mesh");
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(content.contains("GouraudShd"), "{content}");
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("read mesh");
        let page = reader.load_page(0).expect("mesh page");
        assert!(has_native_fill(&Element::Group(page.content.root)));
    }

    #[test]
    fn explicit_triangle_mesh_falls_back_to_approximation_children() {
        let mut shape = Path::new();
        shape.move_to(Point::new(10.0, 10.0));
        shape.line_to(Point::new(90.0, 10.0));
        shape.line_to(Point::new(90.0, 90.0));
        shape.line_to(Point::new(10.0, 90.0));
        shape.close();
        let shape = Arc::new(shape);
        let mesh_page = Page::new(
            sample_page().info,
            Scene {
                size: Size::new(100.0, 100.0),
                root: Group {
                    children: vec![Element::Group(Group {
                        clip: Some(Arc::new(Clip {
                            path: Arc::clone(&shape),
                            rule: FillRule::NonZero,
                        })),
                        native_fill: Some(Arc::new(NativeFill::Mesh(MeshFill {
                            points: vec![
                                MeshPoint {
                                    position: Point::new(10.0, 10.0),
                                    color: Rgba::from_rgb(255, 0, 0),
                                },
                                MeshPoint {
                                    position: Point::new(90.0, 10.0),
                                    color: Rgba::from_rgb(0, 255, 0),
                                },
                                MeshPoint {
                                    position: Point::new(90.0, 90.0),
                                    color: Rgba::from_rgb(0, 0, 255),
                                },
                                MeshPoint {
                                    position: Point::new(10.0, 90.0),
                                    color: Rgba::from_rgb(255, 255, 0),
                                },
                            ],
                            triangles: Some(vec![[1, 2, 3], [1, 3, 0]]),
                            vertices_per_row: None,
                            back_color: None,
                            extend: false,
                            alpha: 1.0,
                        }))),
                        children: vec![Element::Path(PathElement {
                            path: Arc::clone(&shape),
                            transform: Matrix::IDENTITY,
                            fill: Some(Paint::Color(Rgba::from_rgb(0, 128, 0))),
                            stroke: None,
                            rule: FillRule::NonZero,
                        })],
                        ..Group::default()
                    })],
                    ..Group::default()
                },
                diagnostics: Vec::new(),
            },
        );
        let mut document = FixedDocument::default();
        document.pages.push(mesh_page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write mesh");
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(!content.contains("GouraudShd"), "{content}");
        assert!(content.contains("PathObject"), "{content}");
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("read mesh");
        let page = reader.load_page(0).expect("mesh page");
        assert!(!page.content.root.children.is_empty());
        assert!(!has_native_fill(&Element::Group(page.content.root)));
    }

    #[test]
    fn writes_group_opacity_as_a_composite_unit() {
        let mut page = sample_page();
        let children = std::mem::take(&mut page.content.root.children);
        page.content.root.children = vec![Element::Group(Group {
            opacity: 0.5,
            children,
            ..Group::default()
        })];
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let names = entry_names(&bytes);
        assert!(names.iter().any(|name| name == "Doc_0/DocumentRes.xml"));
        let resources = read_entry(&bytes, "Doc_0/DocumentRes.xml");
        assert!(resources.contains("CompositeGraphicUnit"));
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(content.contains("CompositeObject"));
        assert!(content.contains("Alpha=\"128\""), "{content}");
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("read composite");
        assert_eq!(reader.page_count(), 1);
        let page = reader.load_page(0).expect("load composite page");
        fn visit(group: &Group, found_opacity: &mut bool, path_alphas: &mut Vec<u8>) {
            if (group.opacity - 0.5).abs() < 0.01 {
                *found_opacity = true;
            }
            for child in &group.children {
                match child {
                    Element::Group(child) => visit(child, found_opacity, path_alphas),
                    Element::Path(path) => {
                        if let Some(Paint::Color(color)) = &path.fill {
                            path_alphas.push(color.a);
                        }
                    }
                    _ => {}
                }
            }
        }
        let mut found_opacity = false;
        let mut path_alphas = Vec::new();
        visit(&page.content.root, &mut found_opacity, &mut path_alphas);
        assert!(found_opacity);
        assert!(!path_alphas.is_empty());
        assert!(path_alphas.iter().all(|alpha| *alpha == 255));
    }

    #[test]
    fn writes_readable_and_deterministic_package() {
        let mut document = FixedDocument::default();
        document.pages.push(sample_page());
        let options = OfdWriteOptions::default();
        let first = write_fixed(&document, &options).expect("write");
        let second = write_fixed(&document, &options).expect("write again");
        assert_eq!(first, second);

        // The entry layout and page indexing preserve the old behavior: starting at Page_0, with fixed resource file names.
        let names = entry_names(&first);
        for name in [
            "OFD.xml",
            "Doc_0/Document.xml",
            "Doc_0/Pages/Page_0/Content.xml",
        ] {
            assert!(
                names.iter().any(|entry| entry == name),
                "missing {name}: {names:?}"
            );
        }

        let document_xml = read_entry(&first, "Doc_0/Document.xml");
        let document: ofdbox_core::model::document::Document =
            model_xml::from_str(&document_xml).expect("parse document");
        // Page ID=1, layer ID=2, path ID=3.
        assert_eq!(document.common_data.max_unit_id, StId::new(3));
        assert_eq!(
            document.common_data.page_area.physical_box,
            StBox::new(0.0, 0.0, 100.0, 100.0)
        );
        assert_eq!(document.pages.pages.len(), 1);
        assert_eq!(
            document.pages.pages[0].base_loc.as_str(),
            "Pages/Page_0/Content.xml"
        );
        assert!(document.common_data.public_res.is_empty());
        assert!(document.common_data.document_res.is_empty());

        let mut reader =
            OfdDocument::open_bytes(first, OfdReadOptions::default()).expect("open generated");
        assert_eq!(reader.page_count(), 1);
        let page = reader.load_page(0).expect("load page");
        assert_eq!(page.content.size, Size::new(100.0, 100.0));
        assert!(reader.info().outline.is_empty());
    }

    #[test]
    fn round_trips_outline() {
        let mut document = FixedDocument::default();
        document.pages.push(sample_page());
        document.pages.push(sample_page());
        document.outline.push(OutlineItem {
            title: "扉页".to_owned(),
            destination: Destination {
                page: 0,
                point: Point::new(0.0, 0.0),
            },
            children: Vec::new(),
        });
        document.outline.push(OutlineItem {
            title: "正文 & 附录".to_owned(),
            destination: Destination {
                page: 1,
                point: Point::new(12.5, 34.0),
            },
            children: vec![OutlineItem {
                title: "第一节".to_owned(),
                destination: Destination {
                    page: 1,
                    point: Point::new(0.0, 0.0),
                },
                children: Vec::new(),
            }],
        });

        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let reader = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open");
        let outline = &reader.info().outline;
        assert_eq!(outline.len(), 2);
        assert_eq!(outline[0].title, "扉页");
        assert_eq!(outline[0].destination.page, 0);
        assert_eq!(outline[1].title, "正文 & 附录");
        assert_eq!(outline[1].destination.page, 1);
        assert!((outline[1].destination.point.x - 12.5).abs() < 1e-6);
        assert!((outline[1].destination.point.y - 34.0).abs() < 1e-6);
        assert_eq!(outline[1].children.len(), 1);
        assert_eq!(outline[1].children[0].title, "第一节");
    }

    #[test]
    fn keeps_font_names_and_default_text_flags() {
        let font = Arc::new(
            FontAsset::new(Arc::from(&b""[..]), 0)
                .with_font_name("SimSun")
                .with_family("SimSun"),
        );
        let run = Arc::new(GlyphRun::new(
            "A".to_owned(),
            vec![Glyph {
                id: 1,
                x: 0.0,
                y: 0.0,
                advance: 2.0,
            }],
            vec![Cluster {
                text_start: 0,
                text_end: 1,
                glyph_start: 0,
                glyph_end: 1,
            }],
        ));
        let mut document = FixedDocument::default();
        document.pages.push(text_page(font, run));
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");

        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        // TextObject's Fill/Stroke equal the defaults, so they are omitted on serialization; the
        // semantics are unchanged when read back.
        assert!(!content.contains("Stroke="), "{content}");
        assert!(!content.contains("Fill="), "{content}");
        assert!(content.contains("DeltaX="), "{content}");

        let page: OfdPage = model_xml::from_str(&content).expect("parse page");
        let layer = page
            .content
            .as_ref()
            .expect("content")
            .layers
            .first()
            .expect("layer");
        let text = layer
            .objects
            .iter()
            .find_map(|object| match object {
                GraphicObject::Text(text) => Some(text),
                _ => None,
            })
            .expect("text object");
        assert!(text.content.fill);
        assert!(!text.content.stroke);
        assert_eq!(text.content.size, 3.0);
        assert!(
            text.content.font.0 >= 1,
            "font resource ID must be non-default: {}",
            text.content.font.0
        );
        assert_eq!(text.content.text_codes[0].text, "A");
        assert!(text.content.text_codes[0].delta_x.is_some());
        assert_eq!(text.content.cg_transforms[0].glyphs.as_deref(), Some("1"));

        let resources = read_entry(&bytes, "Doc_0/PublicRes.xml");
        assert!(resources.contains("FontName=\"SimSun\""));
        assert!(resources.contains("FamilyName=\"SimSun\""));
        assert!(!resources.contains("FontFile"));
        let res: Res = model_xml::from_str(&resources).expect("parse res");
        let font = res
            .fonts
            .as_ref()
            .and_then(|fonts| fonts.fonts.first())
            .expect("font");
        assert_eq!(font.font_name, "SimSun");
        assert_eq!(font.family_name.as_deref(), Some("SimSun"));
        assert!(font.font_file.is_none());
    }

    #[test]
    fn writes_gradients_images_and_clips_semantically() {
        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(0.0, 0.0));
        clip_path.line_to(Point::new(50.0, 0.0));
        clip_path.line_to(Point::new(50.0, 50.0));
        clip_path.line_to(Point::new(0.0, 50.0));
        clip_path.close();
        let mut shape = Path::new();
        shape.move_to(Point::new(5.0, 5.0));
        shape.line_to(Point::new(95.0, 5.0));
        shape.line_to(Point::new(95.0, 95.0));
        shape.close();
        let image = Arc::new(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(&[0x89, b'P', b'N', b'G'][..]),
            2,
            2,
        ));
        let mut page = sample_page();
        page.content.root = Group {
            clip: Some(Arc::new(ofdbox_folio_ir::Clip {
                path: Arc::new(clip_path),
                rule: FillRule::NonZero,
            })),
            children: vec![
                Element::Path(PathElement {
                    path: Arc::new(shape),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::LinearGradient(LinearGradient {
                        start: Point::new(0.0, 0.0),
                        end: Point::new(100.0, 0.0),
                        stops: vec![
                            GradientStop {
                                offset: 0.0,
                                color: Rgba::from_rgb(255, 0, 0),
                            },
                            GradientStop {
                                offset: 1.0,
                                color: Rgba::from_rgb(0, 0, 255),
                            },
                        ],
                        extend: GradientExtend::Pad,
                        extend_start: true,
                        extend_end: true,
                    })),
                    stroke: None,
                    rule: FillRule::NonZero,
                }),
                Element::Image(ImageElement {
                    image,
                    rect: Rect::new(10.0, 10.0, 20.0, 20.0),
                    transform: Matrix::IDENTITY,
                    alpha: 0.5,
                }),
            ],
            ..Group::default()
        };
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");

        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(content.contains("AxialShd"), "{content}");
        assert!(content.contains("Extend=\"3\""), "{content}");
        assert!(content.contains("Clips"), "{content}");
        assert!(content.contains("ImageObject"), "{content}");
        assert!(content.contains("Alpha=\"128\""), "{content}");

        let page: OfdPage = model_xml::from_str(&content).expect("parse page");
        let objects = &page.content.as_ref().expect("content").layers[0].objects;
        let GraphicObject::Path(path) = &objects[0] else {
            panic!("the first graphic unit should be a path");
        };
        assert!(
            path.content.graphic.clips.is_some(),
            "clipping area was lost"
        );
        let Some(ColorKind::AxialShd(shd)) =
            path.content.fill_color.as_ref().map(|color| &color.kind)
        else {
            panic!("axial gradient was lost: {:?}", path.content.fill_color);
        };
        assert_eq!(shd.segments.len(), 2);
        assert_eq!(shd.map_type, MapType::Direct);
        assert_eq!(shd.extend, 3);
        let GraphicObject::Image(image) = &objects[1] else {
            panic!("the second graphic unit should be an image");
        };
        assert_eq!(image.content.graphic.alpha, 128);
        assert!(
            image.content.graphic.clips.is_none(),
            "a clip that contains the whole image must be omitted for reader compatibility"
        );
        assert!(
            image.content.resource_id.0 >= 1,
            "image resource ID must be non-default"
        );

        let resources = read_entry(&bytes, "Doc_0/DocumentRes.xml");
        assert!(resources.contains("Format=\"PNG\""), "{resources}");
        assert!(resources.contains("MediaFile"), "{resources}");
        let res: Res = model_xml::from_str(&resources).expect("parse res");
        let media = res.multi_medias.as_ref().expect("multimedias");
        assert_eq!(media.multi_medias.len(), 1);
        assert!(
            media.multi_medias[0]
                .media_file
                .as_str()
                .starts_with("Image_")
        );
        assert!(
            entry_names(&bytes)
                .iter()
                .any(|name| name.starts_with("Doc_0/Res/Image_")),
            "missing image entry"
        );
    }

    #[test]
    fn rasterizes_unsupported_group_effects_when_requested() {
        let mut page = sample_page();
        let children = std::mem::take(&mut page.content.root.children);
        page.content.root.children.push(Element::Group(Group {
            blend: BlendMode::Multiply,
            children,
            ..Group::default()
        }));
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let default_bytes =
            write_fixed(&document, &OfdWriteOptions::default()).expect("default write");
        let default_content = read_entry(&default_bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(default_content.contains("PathObject"), "{default_content}");
        assert!(
            !default_content.contains("ImageObject"),
            "{default_content}"
        );

        let options = OfdWriteOptions {
            unsupported_group_policy: UnsupportedGroupPolicy::Rasterize { dpi: 96.0 },
            ..OfdWriteOptions::default()
        };
        let bytes = write_fixed(&document, &options).expect("rasterized write");
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        let parsed: OfdPage = model_xml::from_str(&content).expect("parse page");
        let objects = &parsed.content.as_ref().expect("content").layers[0].objects;
        assert_eq!(objects.len(), 1, "{content}");
        let GraphicObject::Image(image) = &objects[0] else {
            panic!("the rasterized page should be an image: {content}");
        };
        assert!(image.content.resource_id.0 > 0);
        assert_eq!(image.content.graphic.boundary.to_string(), "0 0 100 100");
    }

    #[test]
    fn a_group_shadow_is_baked_as_a_shifted_silhouette() {
        let mut shape = Path::new();
        shape.move_to(Point::new(10.0, 10.0));
        shape.line_to(Point::new(90.0, 10.0));
        shape.line_to(Point::new(90.0, 90.0));
        shape.line_to(Point::new(10.0, 90.0));
        shape.close();
        let mut page = sample_page();
        page.content.root = Group {
            shadow: Some(Shadow {
                color: Rgba::new(0, 0, 0, 128),
                offset: (2.0, 3.0),
                blur: 1.0,
            }),
            children: vec![Element::Path(PathElement {
                path: Arc::new(shape),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                stroke: None,
                rule: FillRule::NonZero,
            })],
            ..Group::default()
        };
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        let parsed: OfdPage = model_xml::from_str(&content).expect("parse page");
        let objects = &parsed.content.as_ref().expect("content").layers[0].objects;
        assert_eq!(objects.len(), 10, "{content}");
        let GraphicObject::Path(shadow) = &objects[4] else {
            panic!("the centre shadow should be a path");
        };
        let GraphicObject::Path(normal) = &objects[9] else {
            panic!("the content should follow its shadows");
        };
        let shadow_ctm = &shadow.content.graphic.ctm.as_ref().expect("ctm").0;
        assert_eq!(shadow_ctm, &vec![1.0, 0.0, 0.0, 1.0, 2.0, 3.0]);
        let normal_ctm = &normal.content.graphic.ctm.as_ref().expect("ctm").0;
        assert_eq!(normal_ctm, &vec![1.0, 0.0, 0.0, 1.0, 0.0, 0.0]);
        let shadow_fill = shadow.content.fill_color.as_ref().expect("shadow fill");
        assert_eq!(shadow_fill.alpha, 32);
        assert_eq!(shadow_fill.value.as_ref().expect("rgb").0, vec![0, 0, 0]);
        let normal_fill = normal.content.fill_color.as_ref().expect("fill");
        assert_eq!(normal_fill.alpha, 255);
        assert_eq!(normal_fill.value.as_ref().expect("rgb").0, vec![255, 0, 0]);
    }

    #[test]
    fn embeds_only_used_glyphs_of_subsettable_font() {
        let path = if cfg!(windows) {
            "C:/Windows/Fonts/arial.ttf"
        } else {
            "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
        };
        let Ok(raw) = std::fs::read(path) else {
            return;
        };
        let font = Arc::new(FontAsset::new(Arc::from(&raw[..]), 0).with_font_name("Arial"));
        let run = Arc::new(GlyphRun::new(
            "AB".to_owned(),
            vec![
                Glyph {
                    id: 36,
                    x: 0.0,
                    y: 0.0,
                    advance: 2.0,
                },
                Glyph {
                    id: 37,
                    x: 2.0,
                    y: 0.0,
                    advance: 2.0,
                },
            ],
            vec![Cluster {
                text_start: 0,
                text_end: 2,
                glyph_start: 0,
                glyph_end: 2,
            }],
        ));
        let mut document = FixedDocument::default();
        document.pages.push(text_page(font, run));
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");

        let mut archive = zip::ZipArchive::new(Cursor::new(&bytes)).expect("zip");
        let index = (0..archive.len())
            .find(|index| {
                archive
                    .by_index(*index)
                    .ok()
                    .and_then(|entry| entry.name().ok().map(|name| name.into_owned()))
                    .is_some_and(|name| name.starts_with("Doc_0/Res/Font_"))
            })
            .expect("embedded font");
        let mut subset = Vec::new();
        archive
            .by_index(index)
            .expect("font entry")
            .read_to_end(&mut subset)
            .expect("read");
        assert!(
            subset.len() * 2 < raw.len(),
            "subset is {} bytes, original font is {} bytes",
            subset.len(),
            raw.len()
        );
        // Glyph order is unchanged: the glyph table still keeps the original glyph count, so text
        // referencing the original GIDs remains valid.
        let glyphs = u16::from_be_bytes([subset[4], subset[5]]);
        assert!(glyphs > 0);
    }

    #[test]
    fn a_clip_path_is_written_relative_to_its_boundary() {
        let mut clip_path = Path::new();
        clip_path.move_to(Point::new(10.0, 20.0));
        clip_path.line_to(Point::new(40.0, 20.0));
        clip_path.line_to(Point::new(40.0, 60.0));
        clip_path.line_to(Point::new(10.0, 60.0));
        clip_path.close();
        let mut shape = Path::new();
        shape.move_to(Point::new(0.0, 0.0));
        shape.line_to(Point::new(50.0, 0.0));
        shape.line_to(Point::new(50.0, 100.0));
        shape.close();
        let mut page = sample_page();
        page.content.root = Group {
            clip: Some(Arc::new(ofdbox_folio_ir::Clip {
                path: Arc::new(clip_path),
                rule: FillRule::NonZero,
            })),
            children: vec![Element::Path(PathElement {
                path: Arc::new(shape),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(Rgba::from_rgb(255, 0, 0))),
                stroke: None,
                rule: FillRule::NonZero,
            })],
            ..Group::default()
        };
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");

        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        let page: OfdPage = model_xml::from_str(&content).expect("parse page");
        let GraphicObject::Path(path) =
            &page.content.as_ref().expect("content").layers[0].objects[0]
        else {
            panic!("expected a path");
        };
        let clips = path.content.graphic.clips.as_ref().expect("clipping area");
        let ofdbox_core::model::page::ClipContent::Path(clip) = &clips.clips[0].areas[0].content
        else {
            panic!("expected a path clip");
        };
        let data = clip.content.abbreviated_data.as_str();
        assert!(data.starts_with("M 0 0 "), "{data}");
        let boundary = clip.content.graphic.boundary;
        assert!((boundary.x - 10.0).abs() < 1e-6, "{boundary:?}");
        assert!((boundary.y - 20.0).abs() < 1e-6, "{boundary:?}");
    }

    #[test]
    fn writes_and_reads_annotation_metadata_and_appearance() {
        let mut page = sample_page();
        let mut appearance_path = Path::new();
        appearance_path.move_to(Point::new(0.0, 0.0));
        appearance_path.line_to(Point::new(30.0, 0.0));
        appearance_path.line_to(Point::new(30.0, 40.0));
        appearance_path.line_to(Point::new(0.0, 40.0));
        appearance_path.close();
        let appearance = Group {
            children: vec![Element::Path(PathElement {
                path: Arc::new(appearance_path),
                transform: Matrix::IDENTITY,
                fill: Some(Paint::Color(Rgba::from_rgb(0, 0, 255))),
                stroke: None,
                rule: FillRule::NonZero,
            })],
            ..Group::default()
        };
        page.content
            .root
            .children
            .push(Element::Annotation(AnnotationElement {
                info: AnnotationInfo {
                    page: Some(0),
                    subtype: "Stamp".to_owned(),
                    rect: Rect::new(10.0, 20.0, 30.0, 40.0),
                    contents: Some("hello".to_owned()),
                    author: Some("Test".to_owned()),
                    name: Some("42".to_owned()),
                    appearance_state: Some("SignatureInFile".to_owned()),
                    flags: (1 << 2) | (1 << 6),
                    has_appearance: true,
                    modified_at: Some(DateTime {
                        year: 2023,
                        month: 6,
                        day: 24,
                        hour: 16,
                        minute: 32,
                        second: 3,
                        utc_offset_minutes: 0,
                    }),
                    actions: vec![
                        AnnotationAction {
                            event: "A".to_owned(),
                            kind: "Uri".to_owned(),
                            target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                            parameters: Vec::new(),
                            next: Vec::new(),
                        },
                        AnnotationAction {
                            event: "DO".to_owned(),
                            kind: "Goto".to_owned(),
                            target: Some(LinkTarget::Page(0)),
                            parameters: Vec::new(),
                            next: Vec::new(),
                        },
                    ],
                    ..AnnotationInfo::default()
                },
                appearance,
                parameters: vec![(
                    "Author".to_owned(),
                    AnnotationActionValue::Text("root".to_owned()),
                )],
            }));

        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let names = entry_names(&bytes);
        assert!(
            names
                .iter()
                .any(|name| name == "Doc_0/Annots/Annotations.xml")
        );
        assert!(
            names
                .iter()
                .any(|name| name == "Doc_0/Annots/Page_0/Annotation.xml")
        );

        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open annotations");
        assert_eq!(reader.info().annotations.len(), 1);
        let info = &reader.info().annotations[0];
        assert_eq!(info.page, Some(0));
        assert_eq!(info.subtype, "Stamp");
        assert_eq!(info.rect, Rect::new(10.0, 20.0, 30.0, 40.0));
        assert_eq!(info.contents.as_deref(), Some("hello"));
        assert_eq!(info.author.as_deref(), Some("Test"));
        assert_eq!(info.name.as_deref(), Some("42"));
        assert_eq!(info.appearance_state.as_deref(), Some("SignatureInFile"));
        assert_eq!(info.flags, (1 << 2) | (1 << 6));
        assert!(info.has_appearance);
        assert_eq!(
            info.modified_at,
            Some(DateTime {
                year: 2023,
                month: 6,
                day: 24,
                hour: 16,
                minute: 32,
                second: 3,
                utc_offset_minutes: 0,
            })
        );
        assert!(info.parameters.iter().any(|(name, value)| {
            name == "Author" && *value == AnnotationActionValue::Text("root".to_owned())
        }));
        assert_eq!(
            info.actions,
            vec![
                AnnotationAction {
                    event: "A".to_owned(),
                    kind: "Uri".to_owned(),
                    target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                    parameters: Vec::new(),
                    next: Vec::new(),
                },
                AnnotationAction {
                    event: "DO".to_owned(),
                    kind: "Goto".to_owned(),
                    target: Some(LinkTarget::Page(0)),
                    parameters: Vec::new(),
                    next: Vec::new(),
                },
            ]
        );

        let page = reader.load_page(0).expect("load page");
        let annotation = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::Annotation(annotation) => Some(annotation),
                _ => None,
            })
            .expect("annotation element");
        assert_eq!(annotation.info.name.as_deref(), Some("42"));
        assert_eq!(annotation.info.actions.len(), 2);
        assert_eq!(
            annotation.parameters,
            vec![(
                "Author".to_owned(),
                AnnotationActionValue::Text("root".to_owned())
            )]
        );
        assert_eq!(annotation.appearance.children.len(), 1);
    }

    #[test]
    fn writes_and_reads_annotation_without_appearance() {
        let mut page = sample_page();
        page.content
            .root
            .children
            .push(Element::Annotation(AnnotationElement {
                info: AnnotationInfo {
                    name: Some("7".to_owned()),
                    page: Some(0),
                    subtype: "Link".to_owned(),
                    rect: Rect::new(50.0, 60.0, 10.0, 5.0),
                    flags: (1 << 2) | (1 << 6),
                    ..AnnotationInfo::default()
                },
                appearance: Group::default(),
                parameters: Vec::new(),
            }));
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open annotations");
        assert_eq!(reader.info().annotations.len(), 1);
        let info = &reader.info().annotations[0];
        assert_eq!(info.name.as_deref(), Some("7"));
        assert_eq!(info.subtype, "Link");
        assert!(!info.has_appearance);
        let page = reader.load_page(0).expect("load page");
        let annotation = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::Annotation(annotation) => Some(annotation),
                _ => None,
            })
            .expect("annotation element");
        assert!(annotation.appearance.children.is_empty());
    }

    #[test]
    fn writes_and_reads_action_only_annotation() {
        let mut page = sample_page();
        page.content
            .root
            .children
            .push(Element::Annotation(AnnotationElement {
                info: AnnotationInfo {
                    name: Some("8".to_owned()),
                    page: Some(0),
                    subtype: "Link".to_owned(),
                    rect: Rect::new(50.0, 60.0, 10.0, 5.0),
                    actions: vec![AnnotationAction {
                        event: "A".to_owned(),
                        kind: "Uri".to_owned(),
                        target: Some(LinkTarget::Uri("https://example.test".to_owned())),
                        parameters: Vec::new(),
                        next: Vec::new(),
                    }],
                    ..AnnotationInfo::default()
                },
                appearance: Group::default(),
                parameters: Vec::new(),
            }));
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let mut reader =
            OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open annotations");
        assert_eq!(reader.info().annotations.len(), 1);
        assert_eq!(reader.info().annotations[0].actions.len(), 1);
        assert_eq!(
            reader.info().annotations[0].actions[0].target,
            Some(LinkTarget::Uri("https://example.test".to_owned()))
        );
        let page = reader.load_page(0).expect("load page");
        let annotation = page
            .content
            .root
            .children
            .iter()
            .find_map(|element| match element {
                Element::Annotation(annotation) => Some(annotation),
                _ => None,
            })
            .expect("annotation element");
        assert_eq!(annotation.info.actions.len(), 1);
    }

    #[test]
    fn flattens_optional_content_in_ofd_output() {
        let mut page = sample_page();
        let children = std::mem::take(&mut page.content.root.children);
        page.content
            .root
            .children
            .push(Element::OptionalContent(OptionalContentElement {
                groups: vec!["Layer".to_owned()],
                visible: true,
                children,
            }));
        let mut document = FixedDocument::default();
        document.pages.push(page);
        let bytes = write_fixed(&document, &OfdWriteOptions::default()).expect("write");
        let content = read_entry(&bytes, "Doc_0/Pages/Page_0/Content.xml");
        assert!(content.contains("PathObject"));
    }

    fn entry_names(bytes: &[u8]) -> Vec<String> {
        let archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
        archive
            .file_names()
            .map(|name| name.expect("entry name").into_owned())
            .collect()
    }

    fn read_entry(bytes: &[u8], name: &str) -> String {
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("zip");
        let mut file = archive.by_name(name).expect("entry");
        let mut text = String::new();
        file.read_to_string(&mut text).expect("read");
        text
    }
}
