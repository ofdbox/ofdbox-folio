//! Fixed-layout document model (Fixed IR).
//!
//! Fixed IR is an immutable, cacheable collection of pages. Coordinates are in
//! millimeters, with the origin at the top-left corner of the page, x pointing right
//! and y pointing down; rotation has already been applied to the content, and
//! `PageInfo` retains the original page information for export.
//!
//! `FixedDocument` is the complete result of layout or export; `Page` is the unit the
//! reader loads. Both use the same page content tree, but the reader does not build
//! all pages at once.

use std::collections::HashSet;
use std::sync::Arc;

use crate::asset::{AssetId, FontAsset, ImageAsset, ResourceStore, TemplateId};
use crate::flow::{Attachment, LinkTarget};
use crate::geometry::{Matrix, Point, Rect, Rotation, Size};
use crate::meta::{Metadata, Report};
use crate::paint::{BlendMode, FillRule, Paint, Rgba, Shadow, StrokePaint};
use crate::path::Path;
use crate::source::{
    AcroFormInfo, AnnotationActionValue, AnnotationInfo, DocumentInfo, FormFieldInfo,
    OptionalContentConfigurationInfo, OptionalContentGroupInfo, OptionalContentProperties,
    OutputIntentInfo, SignatureInfo,
};
use crate::text::{GlyphRun, TextLayer};

/// A complete fixed-layout document.
#[derive(Clone, Debug, PartialEq)]
pub struct FixedDocument {
    /// Document metadata.
    pub metadata: Metadata,
    /// Pages, in reading order.
    pub pages: Vec<Page>,
    /// Shared template layers.
    pub templates: Vec<Arc<TemplateLayer>>,
    /// Metadata for page annotations.
    pub annotations: Vec<AnnotationInfo>,
    /// Outline resolved to page numbers and coordinates.
    pub outline: Vec<OutlineItem>,
    /// Attachments.
    pub attachments: Vec<Attachment>,
    /// Font and image resources.
    pub resources: ResourceStore,
    /// Layout and degradation diagnostics.
    pub report: Report,
    /// Optional content group metadata, including default visibility and lock state.
    pub optional_content_groups: Vec<OptionalContentGroupInfo>,
    /// Alternate optional content configurations.
    pub optional_content_configurations: Vec<OptionalContentConfigurationInfo>,
    /// Default optional content configuration properties.
    pub optional_content_properties: OptionalContentProperties,
    /// PDF output intent metadata and destination ICC profiles.
    pub output_intents: Vec<OutputIntentInfo>,
    /// PDF AcroForm field metadata, including widget placement.
    pub form_fields: Vec<FormFieldInfo>,
    /// PDF AcroForm document-level flags.
    pub acroform: AcroFormInfo,
    /// OFD signature metadata and signed value payloads.
    pub signatures: Vec<SignatureInfo>,
    /// Engine version and font fingerprints.
    pub engine: EngineInfo,
}

impl Default for FixedDocument {
    fn default() -> Self {
        Self {
            metadata: Metadata::default(),
            pages: Vec::new(),
            templates: Vec::new(),
            annotations: Vec::new(),
            outline: Vec::new(),
            attachments: Vec::new(),
            resources: ResourceStore::new(),
            report: Report::new(),
            optional_content_groups: Vec::new(),
            optional_content_configurations: Vec::new(),
            optional_content_properties: OptionalContentProperties::default(),
            output_intents: Vec::new(),
            form_fields: Vec::new(),
            acroform: AcroFormInfo::default(),
            signatures: Vec::new(),
            engine: EngineInfo::default(),
        }
    }
}

impl FixedDocument {
    /// Copies optional-content metadata from document-level information.
    ///
    /// The group defaults, alternate configurations and default configuration
    /// properties are replaced with the source values; pages and other
    /// document metadata are left untouched.
    pub fn import_optional_content_metadata(&mut self, info: &DocumentInfo) {
        self.optional_content_groups = info.optional_content_groups.clone();
        self.optional_content_configurations = info.optional_content_configurations.clone();
        self.optional_content_properties = info.optional_content_properties.clone();
    }

    /// Copies PDF output intent metadata from document-level information.
    pub fn import_output_intents(&mut self, info: &DocumentInfo) {
        self.output_intents = info.output_intents.clone();
    }

    /// Copies PDF AcroForm field metadata from document-level information.
    pub fn import_form_metadata(&mut self, info: &DocumentInfo) {
        self.form_fields = info.form_fields.clone();
        self.acroform = info.acroform.clone();
    }

    /// Copies OFD signature metadata from document-level information.
    pub fn import_signatures(&mut self, info: &DocumentInfo) {
        self.signatures = info.signatures.clone();
    }

    /// Populate the resource store from the fonts and images referenced by pages.
    ///
    /// Page elements carry shared `Arc` handles, so an asset with an assigned ID
    /// keeps that ID in the store. Assets without an ID are copied with a new ID.
    /// Page templates, page text layers, group masks and tiling-pattern children
    /// are included as well.
    pub fn collect_page_resources(&mut self) {
        let mut fonts: Vec<Arc<FontAsset>> = Vec::new();
        let mut images: Vec<Arc<ImageAsset>> = Vec::new();
        for page in &self.pages {
            collect_group_assets(&page.content.root, &mut fonts, &mut images);
            for template in &page.templates {
                collect_group_assets(&template.scene.root, &mut fonts, &mut images);
            }
            for item in &page.text.items {
                fonts.push(Arc::clone(&item.font));
            }
        }
        for template in &self.templates {
            collect_group_assets(&template.scene.root, &mut fonts, &mut images);
        }
        let mut seen_fonts = HashSet::new();
        for font in fonts {
            if seen_fonts.insert(Arc::as_ptr(&font) as usize) {
                self.resources.include_font(&font);
            }
        }
        let mut seen_images = HashSet::new();
        for image in images {
            if seen_images.insert(Arc::as_ptr(&image) as usize) {
                self.resources.include_image(&image);
            }
        }
    }

    /// Copy page-level template references into the document-level template list.
    ///
    /// Existing document templates keep their order; templates referenced only by
    /// pages are appended once by ID.
    pub fn collect_page_templates(&mut self) {
        let mut seen = HashSet::new();
        let mut templates = Vec::new();
        for template in &self.templates {
            if seen.insert(template.id) {
                templates.push(Arc::clone(template));
            }
        }
        for page in &self.pages {
            for template in &page.templates {
                if seen.insert(template.id) {
                    templates.push(Arc::clone(template));
                }
            }
        }
        self.templates = templates;
    }
}

fn collect_group_assets(
    group: &Group,
    fonts: &mut Vec<Arc<FontAsset>>,
    images: &mut Vec<Arc<ImageAsset>>,
) {
    for child in &group.children {
        collect_element_assets(child, fonts, images);
    }
    if let Some(mask) = &group.mask {
        collect_group_assets(&mask.group, fonts, images);
    }
    if let Some(tiling) = &group.tiling {
        for child in &tiling.children {
            collect_element_assets(child, fonts, images);
        }
    }
    if let Some(native) = &group.native_fill
        && let NativeFill::Pattern(pattern) = native.as_ref()
    {
        for child in &pattern.children {
            collect_element_assets(child, fonts, images);
        }
    }
}

fn collect_element_assets(
    element: &Element,
    fonts: &mut Vec<Arc<FontAsset>>,
    images: &mut Vec<Arc<ImageAsset>>,
) {
    match element {
        Element::Group(group) => collect_group_assets(group, fonts, images),
        Element::Text(text) => fonts.push(Arc::clone(&text.font)),
        Element::Image(image) => collect_image_assets(&image.image, images),
        Element::Annotation(annotation) => {
            collect_group_assets(&annotation.appearance, fonts, images);
        }
        Element::OptionalContent(optional) => {
            for child in &optional.children {
                collect_element_assets(child, fonts, images);
            }
        }
        _ => {}
    }
}

fn collect_image_assets(image: &Arc<ImageAsset>, images: &mut Vec<Arc<ImageAsset>>) {
    images.push(Arc::clone(image));
    if let Some(mask) = &image.mask {
        collect_image_assets(mask, images);
    }
}

/// The fixed-layout content of a single page.
#[derive(Clone, Debug, PartialEq)]
pub struct Page {
    /// Page information.
    pub info: PageInfo,
    /// Page content tree.
    pub content: Scene,
    /// Text layer in logical reading order.
    pub text: TextLayer,
    /// Background and foreground template layers.
    pub templates: Vec<Arc<TemplateLayer>>,
    /// Link areas.
    pub links: Vec<LinkArea>,
}

impl Page {
    /// Create an empty page.
    pub fn new(info: PageInfo, content: Scene) -> Self {
        Self {
            info,
            content,
            text: TextLayer::default(),
            templates: Vec::new(),
            links: Vec::new(),
        }
    }

    /// The page display size: the crop box size after rotation is applied.
    pub fn display_size(&self) -> Size {
        self.info.display_size()
    }

    /// Hit-test a text position.
    pub fn hit_test(&self, point: Point) -> Option<crate::text::TextPosition> {
        crate::text::hit_test(&self.text, point)
    }

    /// Hit-test a link area.
    pub fn link_at(&self, point: Point) -> Option<&LinkArea> {
        self.links.iter().find(|link| link.rect.contains(point))
    }

    /// Build the fully layered scene for rendering.
    ///
    /// Background templates are drawn first, then the page content, then
    /// foreground templates. Template transforms and group attributes are
    /// preserved by wrapping each template scene's root group.
    pub fn composed_scene(&self) -> Scene {
        if self.templates.is_empty() {
            return self.content.clone();
        }
        let mut children = Vec::new();
        for template in &self.templates {
            if template.z_order == TemplateZOrder::Background {
                children.push(Element::Group(template.scene.root.clone()));
            }
        }
        children.push(Element::Group(self.content.root.clone()));
        for template in &self.templates {
            if template.z_order == TemplateZOrder::Foreground {
                children.push(Element::Group(template.scene.root.clone()));
            }
        }
        Scene {
            size: self.content.size,
            root: Group {
                children,
                ..Group::default()
            },
            diagnostics: self.content.diagnostics.clone(),
        }
    }

    /// Roughly estimate the number of bytes the page structure occupies, for the reader's cache budget.
    ///
    /// Font and image bytes are document-level shared resources and are not counted
    /// toward the per-page cost; the payload shared between text runs and the
    /// `TextLayer` is counted only once.
    pub fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + scene_bytes(&self.content)
            + text_layer_bytes(&self.text)
            + self.links.len() * std::mem::size_of::<LinkArea>()
            + self
                .templates
                .iter()
                .map(|template| template.estimated_bytes())
                .sum::<usize>()
    }

    /// Validate the basic consistency of page geometry and text mapping.
    pub fn validate(&self) -> Result<(), ValidationError> {
        if !self.info.media_box.is_finite() || !self.info.crop_box.is_finite() {
            return Err(ValidationError::NonFiniteGeometry);
        }
        if !self.content.size.is_valid() || self.content.size.is_empty() {
            return Err(ValidationError::InvalidPageSize);
        }
        for item in &self.text.items {
            if !item.transform.is_finite() || !item.bbox.is_finite() {
                return Err(ValidationError::NonFiniteGeometry);
            }
            let char_count = item.run.text.chars().count();
            for cluster in &item.run.clusters {
                if cluster.text_start > cluster.text_end
                    || cluster.glyph_start > cluster.glyph_end
                    || cluster.text_end as usize > char_count
                    || cluster.glyph_end as usize > item.run.glyphs.len()
                {
                    return Err(ValidationError::InvalidTextCluster);
                }
            }
        }
        Ok(())
    }
}

/// Page information.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PageInfo {
    /// Original media box.
    pub media_box: Rect,
    /// Crop box, which determines the display area.
    pub crop_box: Rect,
    /// Original page rotation.
    pub rotation: Rotation,
    /// Page label; `None` means use the physical page number.
    pub label: Option<String>,
}

impl PageInfo {
    /// The display size after applying the rotation.
    pub fn display_size(&self) -> Size {
        self.rotation
            .apply_to_size(Size::new(self.crop_box.width, self.crop_box.height))
    }
}

/// The page content tree.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene {
    /// Page display size.
    pub size: Size,
    /// Root group.
    pub root: Group,
    /// Diagnostics produced while building this page.
    pub diagnostics: Vec<crate::meta::Diagnostic>,
}

/// A group with a transform, clip, and opacity.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    /// Transform from the group local space to the parent space.
    pub transform: Matrix,
    /// Optional clipping region.
    pub clip: Option<Arc<Clip>>,
    /// Group opacity.
    pub opacity: f32,
    /// Blend mode applied when compositing the group onto its backdrop.
    pub blend: BlendMode,
    /// Whether the group is composited in isolation from its backdrop.
    pub isolated: bool,
    /// Optional soft mask applied when compositing the group.
    pub mask: Option<Arc<SoftMask>>,
    /// Whether each top-level element composites against the group's initial backdrop.
    pub knockout: bool,
    /// Optional tiling pattern whose cells are expanded against the device pixel grid.
    pub tiling: Option<Arc<TilingElement>>,
    /// Optional native pattern or mesh fill preserved for writers that support
    /// it; renderers keep using the group's approximation children.
    pub native_fill: Option<Arc<NativeFill>>,
    /// Child elements.
    pub children: Vec<Element>,
    /// Outer shadow cast by everything in the group.
    pub shadow: Option<Shadow>,
}

impl Group {
    /// Create an empty group.
    pub fn new(transform: Matrix) -> Self {
        Self {
            transform,
            clip: None,
            opacity: 1.0,
            blend: BlendMode::Normal,
            isolated: false,
            mask: None,
            knockout: false,
            tiling: None,
            native_fill: None,
            children: Vec::new(),
            shadow: None,
        }
    }
}

impl Default for Group {
    fn default() -> Self {
        Self::new(Matrix::IDENTITY)
    }
}

/// How a soft mask group's rendered pixels are converted to mask coverage.
#[derive(Clone, Copy, Debug, Default, Hash, PartialEq, Eq)]
pub enum SoftMaskMode {
    /// Use the rendered group's alpha channel.
    #[default]
    Alpha,
    /// Use the rendered group's luminance against a black backdrop.
    Luminosity,
}

/// A soft mask group in the masked group's local coordinate space.
#[derive(Clone, Debug, PartialEq)]
pub struct SoftMask {
    /// Group whose rendered alpha or luminance provides mask coverage.
    pub group: Arc<Group>,
    /// Conversion applied to the rendered group.
    pub mode: SoftMaskMode,
    /// Opaque backdrop colour for a luminosity mask; `None` means black.
    pub backdrop: Option<Rgba>,
    /// Optional 256-entry lookup table applied to derived mask values; `None` means identity.
    pub transfer: Option<Vec<u8>>,
}

/// A PatternType 1 tiling pattern cell and its replication parameters.
#[derive(Clone, Debug, PartialEq)]
pub struct TilingElement {
    /// Pattern cell content in pattern space.
    pub children: Vec<Element>,
    /// Transform from pattern space to page space.
    pub transform: Matrix,
    /// Pattern bounding box in pattern space, used to limit cell expansion.
    pub bbox: Option<Rect>,
    /// Clipping region for one pattern cell in pattern space.
    pub bbox_clip: Option<Arc<Clip>>,
    /// Horizontal cell spacing in pattern space.
    pub cell_width: f64,
    /// Vertical cell spacing in pattern space.
    pub cell_height: f64,
    /// PDF `/TilingType` value (`1`, `2` or `3`).
    pub tiling_type: u8,
    /// Whether pattern cells form an isolated transparency group.
    pub isolated: bool,
    /// Page-space bounds of the painted area, if known.
    pub paint_bounds: Option<Rect>,
    /// Page scene size used to derive the visible region when bounds are unknown.
    pub scene_size: Size,
}

/// A native tiling pattern preserved for output formats that support one.
#[derive(Clone, Debug, PartialEq)]
pub struct PatternFill {
    /// Cell content in pattern space.
    pub children: Vec<Element>,
    /// Cell width in pattern space.
    pub width: f64,
    /// Cell height in pattern space.
    pub height: f64,
    /// Horizontal step; defaults to the cell width.
    pub x_step: Option<f64>,
    /// Vertical step; defaults to the cell height.
    pub y_step: Option<f64>,
    /// Reflection mode.
    pub reflect: PatternReflect,
    /// Whether the pattern origin is relative to the page.
    pub relative_to_page: bool,
    /// Optional pattern-space origin offset in the anchor object's local coordinates.
    ///
    /// Page-relative patterns store the negative object boundary offset here so writers
    /// can anchor the tile grid to page coordinates. Without it, page-relative patterns
    /// fall back to their approximation children when written to PDF.
    pub origin_offset: Option<Point>,
    /// Optional pattern-to-object transform.
    pub transform: Option<Matrix>,
    /// Fill alpha applied to the pattern as a whole.
    pub alpha: f32,
}

/// Reflection mode of a native tiling pattern.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PatternReflect {
    /// Repeat without reflection.
    #[default]
    Normal,
    /// Reflect alternating rows.
    Row,
    /// Reflect alternating columns.
    Column,
    /// Reflect rows and columns.
    RowAndColumn,
}

/// One colored vertex of a mesh fill.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshPoint {
    /// Vertex position.
    pub position: Point,
    /// Vertex color, including any original alpha.
    pub color: Rgba,
}

/// A native Gouraud or lattice-Gouraud mesh preserved for output formats that
/// support one.
#[derive(Clone, Debug, PartialEq)]
pub struct MeshFill {
    /// Mesh vertices.
    pub points: Vec<MeshPoint>,
    /// Explicit triangle vertex indices into [`Self::points`].
    ///
    /// When present, these triangles define the mesh instead of
    /// [`Self::vertices_per_row`] or the ribbon triangulation.
    pub triangles: Option<Vec<[usize; 3]>>,
    /// Row width for a lattice-Gouraud mesh; `None` for a triangle ribbon.
    pub vertices_per_row: Option<usize>,
    /// Optional background color for the extended region.
    pub back_color: Option<Rgba>,
    /// Whether the mesh background should be extended.
    pub extend: bool,
    /// Outer alpha applied by the fill color.
    pub alpha: f32,
}

/// Native pattern or mesh fill preserved alongside a vector approximation.
#[derive(Clone, Debug, PartialEq)]
pub enum NativeFill {
    /// Tiling pattern.
    Pattern(PatternFill),
    /// Gouraud or lattice-Gouraud mesh.
    Mesh(MeshFill),
}

/// A clipping path.
#[derive(Clone, Debug, PartialEq)]
pub struct Clip {
    /// Clipping path.
    pub path: Arc<Path>,
    /// Fill rule.
    pub rule: FillRule,
}

/// A page element.
#[derive(Clone, Debug, PartialEq)]
#[non_exhaustive]
pub enum Element {
    /// A child group.
    Group(Group),
    /// A path.
    Path(PathElement),
    /// Text.
    Text(TextElement),
    /// An image.
    Image(ImageElement),
    /// An annotation and its appearance.
    Annotation(AnnotationElement),
    /// Content controlled by optional content groups.
    OptionalContent(OptionalContentElement),
}

/// An annotation and the appearance that draws it.
///
/// The appearance is in annotation-local coordinates and is positioned by
/// `info.rect`, whose origin is the annotation's top-left corner in the parent
/// coordinate system. Annotation metadata is kept separately from the page
/// content so it can be inspected and written back without flattening.
#[derive(Clone, Debug, PartialEq)]
pub struct AnnotationElement {
    /// Annotation metadata.
    pub info: AnnotationInfo,
    /// Appearance drawing, in annotation-local coordinates.
    pub appearance: Group,
    /// Format-neutral annotation parameters, sorted by key.
    pub parameters: Vec<(String, AnnotationActionValue)>,
}

/// Content associated with optional content groups.
#[derive(Clone, Debug, PartialEq)]
pub struct OptionalContentElement {
    /// Display names of the optional content groups that control this content.
    pub groups: Vec<String>,
    /// Whether the content is visible under the source's default configuration.
    pub visible: bool,
    /// Content controlled by the groups.
    pub children: Vec<Element>,
}

/// A path element.
#[derive(Clone, Debug, PartialEq)]
pub struct PathElement {
    /// Path.
    pub path: Arc<Path>,
    /// Transform from the element local space to the parent space.
    pub transform: Matrix,
    /// Fill paint.
    pub fill: Option<Paint>,
    /// Stroke.
    pub stroke: Option<StrokePaint>,
    /// Fill rule.
    pub rule: FillRule,
}

/// A text element.
#[derive(Clone, Debug, PartialEq)]
pub struct TextElement {
    /// Font resource.
    pub font: Arc<FontAsset>,
    /// Font size, in millimeters.
    pub font_size: f64,
    /// Transform from the text local space to the parent space.
    pub transform: Matrix,
    /// Positioned glyphs and character mapping.
    pub run: Arc<GlyphRun>,
    /// Fill paint.
    pub fill: Option<Paint>,
    /// Stroke.
    pub stroke: Option<StrokePaint>,
}

/// An image element.
#[derive(Clone, Debug, PartialEq)]
pub struct ImageElement {
    /// Image resource.
    pub image: Arc<ImageAsset>,
    /// Rectangle in image local space.
    pub rect: Rect,
    /// Transform from the image local space to the parent space.
    pub transform: Matrix,
    /// Image opacity, ranging from 0.0 to 1.0.
    pub alpha: f32,
}

/// A shared template layer.
#[derive(Clone, Debug, PartialEq)]
pub struct TemplateLayer {
    /// Template identifier.
    pub id: TemplateId,
    /// Template name.
    pub name: Option<String>,
    /// Drawing level.
    pub z_order: TemplateZOrder,
    /// Template content.
    pub scene: Scene,
}

/// The drawing level of a template.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum TemplateZOrder {
    /// Drawn below the page content.
    #[default]
    Background,
    /// Drawn above the page content.
    Foreground,
}

/// A link area.
#[derive(Clone, Debug, PartialEq)]
pub struct LinkArea {
    /// Clickable rectangle.
    pub rect: Rect,
    /// Link target.
    pub target: LinkTarget,
}

/// An outline item.
#[derive(Clone, Debug, PartialEq)]
pub struct OutlineItem {
    /// Title.
    pub title: String,
    /// Jump destination.
    pub destination: Destination,
    /// Child items.
    pub children: Vec<OutlineItem>,
}

/// A jump destination.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Destination {
    /// Page index.
    pub page: usize,
    /// Page coordinates.
    pub point: Point,
}

/// Engine version and input fingerprints.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EngineInfo {
    /// Layout engine version.
    pub layout_version: &'static str,
    /// Fingerprints of the font content that participated in layout.
    pub font_fingerprints: Vec<FontFingerprint>,
}

impl Default for EngineInfo {
    fn default() -> Self {
        Self {
            layout_version: env!("CARGO_PKG_VERSION"),
            font_fingerprints: Vec::new(),
        }
    }
}

/// A font content fingerprint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct FontFingerprint {
    /// Resource identifier.
    pub asset: AssetId,
    /// Content hash of the font bytes.
    pub content_hash: [u8; 32],
}

/// A page validation error.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ValidationError {
    /// Invalid page size.
    #[error("invalid page size")]
    InvalidPageSize,
    /// Coordinates contain non-finite values.
    #[error("geometry data contains non-finite values")]
    NonFiniteGeometry,
    /// Text cluster mapping is out of bounds or reversed.
    #[error("text cluster mapping is out of bounds or reversed")]
    InvalidTextCluster,
}

impl TemplateLayer {
    /// Roughly estimate the number of bytes the template structure occupies.
    pub fn estimated_bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + self.name.as_ref().map_or(0, String::len)
            + scene_bytes(&self.scene)
    }
}

fn scene_bytes(scene: &Scene) -> usize {
    std::mem::size_of::<Scene>()
        + group_bytes(&scene.root)
        + scene
            .diagnostics
            .iter()
            .map(|diagnostic| diagnostic.message.len() + 32)
            .sum::<usize>()
}

fn group_bytes(group: &Group) -> usize {
    let clip = group.clip.as_ref().map_or(0, |clip| path_bytes(&clip.path));
    clip + group.children.iter().map(element_bytes).sum::<usize>()
}

fn element_bytes(element: &Element) -> usize {
    match element {
        Element::Group(group) => std::mem::size_of::<Group>() + group_bytes(group),
        Element::Path(path) => std::mem::size_of::<PathElement>() + path_bytes(&path.path),
        Element::Text(text) => {
            std::mem::size_of::<TextElement>()
                + text.run.text.len()
                + text.run.glyphs.len() * std::mem::size_of::<crate::text::Glyph>()
                + text.run.clusters.len() * std::mem::size_of::<crate::text::Cluster>()
        }
        Element::Image(_) => std::mem::size_of::<ImageElement>(),
        Element::Annotation(annotation) => {
            std::mem::size_of::<AnnotationElement>()
                + group_bytes(&annotation.appearance)
                + annotation
                    .parameters
                    .iter()
                    .map(|(name, value)| name.len() + annotation_value_bytes(value))
                    .sum::<usize>()
        }
        Element::OptionalContent(optional) => {
            std::mem::size_of::<OptionalContentElement>()
                + optional.groups.iter().map(String::len).sum::<usize>()
                + optional.children.iter().map(element_bytes).sum::<usize>()
        }
    }
}

fn annotation_value_bytes(value: &AnnotationActionValue) -> usize {
    match value {
        AnnotationActionValue::Text(text)
        | AnnotationActionValue::Name(text)
        | AnnotationActionValue::Number(text) => text.len(),
        AnnotationActionValue::Boolean(_) | AnnotationActionValue::Null => 1,
        AnnotationActionValue::Array(values) => values.iter().map(annotation_value_bytes).sum(),
        AnnotationActionValue::Dictionary(entries) => entries
            .iter()
            .map(|(key, value)| key.len() + annotation_value_bytes(value))
            .sum(),
    }
}

fn path_bytes(path: &Path) -> usize {
    std::mem::size_of_val(path.segments())
}

fn text_layer_bytes(layer: &TextLayer) -> usize {
    std::mem::size_of::<TextLayer>()
        + layer.items.len() * std::mem::size_of::<crate::text::TextItem>()
        + layer.lines.len() * std::mem::size_of::<crate::text::TextLine>()
}

#[cfg(test)]
mod tests {
    use super::{Page, PageInfo, Scene, ValidationError};
    use crate::geometry::{Rect, Rotation, Size};

    #[test]
    fn empty_page_is_valid() {
        let page = Page::new(
            PageInfo {
                media_box: Rect::new(0.0, 0.0, 210.0, 297.0),
                crop_box: Rect::new(0.0, 0.0, 210.0, 297.0),
                rotation: Rotation::None,
                label: None,
            },
            Scene {
                size: Size::new(210.0, 297.0),
                ..Scene::default()
            },
        );
        assert!(page.validate().is_ok());
        assert_eq!(page.display_size(), Size::new(210.0, 297.0));
        assert!(page.estimated_bytes() > 0);
    }

    #[test]
    fn invalid_size_is_rejected() {
        let page = Page::new(PageInfo::default(), Scene::default());
        assert_eq!(page.validate(), Err(ValidationError::InvalidPageSize));
    }

    #[test]
    fn link_and_hit_test_are_empty_by_default() {
        let page = Page::new(PageInfo::default(), Scene::default());
        assert!(
            page.link_at(crate::geometry::Point::new(0.0, 0.0))
                .is_none()
        );
        assert!(
            page.hit_test(crate::geometry::Point::new(0.0, 0.0))
                .is_none()
        );
    }
}
