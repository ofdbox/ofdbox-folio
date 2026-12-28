//! Writing Fixed IR out as a PPTX (OPC) package.
//!
//! Each Fixed IR page becomes one slide. Paths are written as DrawingML custom
//! geometry, text as text boxes, images as embedded media with their colour
//! effects and masks baked into alpha PNGs, and page links as transparent
//! hyperlink shapes. Transforms, fills, strokes and image alpha are preserved;
//! group clips, masks, blend modes, shadows and annotation appearances are
//! approximated or omitted and reported as downgrade diagnostics, while anchor
//! links are skipped. Pages containing unsupported group state can instead be
//! rasterized through [`PptxUnsupportedGroupPolicy::Rasterize`].
//!
//! The output uses fixed ZIP timestamps when [`PptxWriteOptions::deterministic`]
//! is set, so identical input produces identical bytes.

use std::collections::HashMap;
use std::fmt::Write as FmtWrite;
use std::io::{Cursor, Write as IoWrite};
use std::sync::Arc;

use kurbo::Vec2;
use ofdbox_folio_ir::{
    AssetId, BlendMode, Diagnostic, DiagnosticCode, Element, FillRule, FixedDocument, GradientStop,
    Group, ImageAsset, ImageEffect, ImageFormat, LineCap, LineJoin, LinearGradient, LinkTarget,
    Matrix, Paint, PathSegment, Point, RadialGradient, Rect, Report, Rgba, Size, StrokePaint,
    detect_image_format,
};
use ofdbox_folio_render::{CpuRenderer, RasterTarget, decode_image};

use crate::{PptxError, mm_to_emu};

const NS_A: &str = "http://schemas.openxmlformats.org/drawingml/2006/main";
const NS_P: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const NS_R: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const NS_REL: &str = "http://schemas.openxmlformats.org/package/2006/relationships";

const REL_OFFICE_DOCUMENT: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
const REL_SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";
const REL_IMAGE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";
const REL_HYPERLINK: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/hyperlink";
const REL_SLIDE_LAYOUT: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout";
const REL_SLIDE_MASTER: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster";
const REL_THEME: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme";
const REL_PRES_PROPS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/presProps";
const REL_VIEW_PROPS: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/viewProps";
const REL_TABLE_STYLES: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/tableStyles";
const REL_CORE: &str =
    "http://schemas.openxmlformats.org/package/2006/relationships/metadata/core-properties";
const REL_APP: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/extended-properties";

const SLIDE_MASTER_ID: i64 = 2_147_483_648;
const SLIDE_LAYOUT_ID: i64 = 2_147_483_649;
const MIN_SLIDE_EMU: i64 = 914_400;
const MAX_SLIDE_EMU: i64 = 51_206_400;
const DEFAULT_SLIDE_SIZE: Size = Size::new(338.666_666_666_666_7, 190.5);
const MAX_GROUP_DEPTH: u32 = 64;

/// PPTX write options.
#[derive(Clone, Debug)]
pub struct PptxWriteOptions {
    /// Name of the generating tool written to the core properties.
    pub creator: String,
    /// Use a fixed ZIP timestamp so identical input produces identical bytes.
    pub deterministic: bool,
    /// How pages containing group effects PowerPoint cannot represent are written.
    pub unsupported_group_policy: PptxUnsupportedGroupPolicy,
}

/// Handling of group or image effects PPTX cannot represent directly.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum PptxUnsupportedGroupPolicy {
    /// Flatten, approximate or omit unsupported state and report diagnostics.
    #[default]
    Approximate,
    /// Rasterize an affected page through the CPU renderer at the given DPI and
    /// write it as one image. Pages containing annotations stay on the
    /// approximation path so their metadata is not baked into pixels.
    Rasterize {
        /// Rendering resolution in pixels per inch.
        dpi: f64,
    },
}

impl Default for PptxWriteOptions {
    fn default() -> Self {
        Self {
            creator: "OFDBox Folio".to_owned(),
            deterministic: true,
            unsupported_group_policy: PptxUnsupportedGroupPolicy::default(),
        }
    }
}

/// Write a Fixed IR document as a PPTX package.
pub fn write_fixed(
    document: &FixedDocument,
    options: &PptxWriteOptions,
) -> Result<Vec<u8>, PptxError> {
    Ok(write_fixed_with_report(document, options)?.0)
}

/// Write a Fixed IR document and return the downgrade diagnostics.
///
/// The report records every approximation or omission made while writing, such
/// as a group clip that could not be represented, an unsupported image format,
/// or a page whose size differs from the first page.
pub fn write_fixed_with_report(
    document: &FixedDocument,
    options: &PptxWriteOptions,
) -> Result<(Vec<u8>, Report), PptxError> {
    let rasterized;
    let document = match options.unsupported_group_policy {
        PptxUnsupportedGroupPolicy::Rasterize { dpi } => {
            if !(dpi.is_finite() && dpi > 0.0) {
                return Err(PptxError::Structure(
                    "rasterization DPI must be positive and finite".to_owned(),
                ));
            }
            rasterized = rasterize_unsupported_pages(document, dpi)?;
            &rasterized
        }
        PptxUnsupportedGroupPolicy::Approximate => document,
    };
    Writer::new(document, options).run()
}

/// Write a Fixed IR document to a file.
pub fn write_fixed_path(
    document: &FixedDocument,
    path: impl AsRef<std::path::Path>,
    options: &PptxWriteOptions,
) -> Result<(), PptxError> {
    let bytes = write_fixed(document, options)?;
    std::fs::write(path, bytes).map_err(|error| PptxError::Io(error.to_string()))
}

#[derive(Default)]
struct Counts {
    page_size_mismatch: usize,
    group_clips: usize,
    group_masks: usize,
    group_blends: usize,
    group_opacity: usize,
    group_isolations: usize,
    group_knockouts: usize,
    group_tiling: usize,
    group_native_fills: usize,
    group_shadows: usize,
    group_depth: usize,
    evenodd_paths: usize,
    invisible_text: usize,
    annotations: usize,
    hidden_optional_content: usize,
    unsupported_elements: usize,
    unsupported_images: usize,
    image_masks: usize,
    degenerate_paths: usize,
    links: usize,
    attachments: usize,
    outline_items: usize,
}

struct MediaPart {
    file: String,
    bytes: Arc<[u8]>,
}

struct Relationship {
    id: u32,
    kind: &'static str,
    target: String,
    external: bool,
}

struct SlidePart {
    name: String,
    xml: String,
    rels: String,
}

struct SlideBuild {
    xml: String,
    relations: Vec<Relationship>,
    image_rels: HashMap<u64, u32>,
    next_rel: u32,
    next_id: u32,
}

impl SlideBuild {
    fn new() -> Self {
        Self {
            xml: String::new(),
            relations: Vec::new(),
            image_rels: HashMap::new(),
            next_rel: 1,
            next_id: 2,
        }
    }

    fn next_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn add_relation(&mut self, kind: &'static str, target: String) -> u32 {
        let id = self.next_rel;
        self.next_rel += 1;
        self.relations.push(Relationship {
            id,
            kind,
            target,
            external: false,
        });
        id
    }

    fn add_external_relation(&mut self, kind: &'static str, target: String) -> u32 {
        let id = self.next_rel;
        self.next_rel += 1;
        self.relations.push(Relationship {
            id,
            kind,
            target,
            external: true,
        });
        id
    }
}

struct Writer<'a> {
    document: &'a FixedDocument,
    options: &'a PptxWriteOptions,
    report: Report,
    slides: Vec<SlidePart>,
    media: Vec<MediaPart>,
    media_by_key: HashMap<u64, String>,
    next_media: usize,
    page_size: Size,
    counts: Counts,
}

impl<'a> Writer<'a> {
    fn new(document: &'a FixedDocument, options: &'a PptxWriteOptions) -> Self {
        Self {
            document,
            options,
            report: Report::new(),
            slides: Vec::new(),
            media: Vec::new(),
            media_by_key: HashMap::new(),
            next_media: 0,
            page_size: DEFAULT_SLIDE_SIZE,
            counts: Counts::default(),
        }
    }

    fn run(mut self) -> Result<(Vec<u8>, Report), PptxError> {
        let requested = self
            .document
            .pages
            .first()
            .map(|page| page.content.size)
            .unwrap_or(DEFAULT_SLIDE_SIZE);
        self.page_size = clamp_slide_size(requested, &mut self.report);
        for (index, page) in self.document.pages.iter().enumerate() {
            if !same_size(page.content.size, requested) {
                self.counts.page_size_mismatch += 1;
            }
            let scene = page.composed_scene();
            let mut slide = SlideBuild::new();
            slide.add_relation(
                REL_SLIDE_LAYOUT,
                "../slideLayouts/slideLayout1.xml".to_owned(),
            );
            slide.xml.push_str(&format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
                 <p:sld xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\" xmlns:p=\"{NS_P}\" showMasterSp=\"1\">\
                 <p:cSld name=\"\"><p:spTree>{SP_TREE_ROOT}"
            ));
            self.count_group(&scene.root);
            let root_alpha = scene.root.opacity.clamp(0.0, 1.0);
            self.draw_elements(
                &mut slide,
                &scene.root.children,
                scene.root.transform,
                root_alpha,
                0,
            );
            self.draw_links(&mut slide, page);
            slide.xml.push_str(
                "</p:spTree></p:cSld><p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sld>",
            );
            self.slides.push(SlidePart {
                name: format!("ppt/slides/slide{}.xml", index + 1),
                xml: slide.xml,
                rels: relationships_xml(&slide.relations),
            });
        }
        self.counts.attachments = self.document.attachments.len();
        self.counts.outline_items = count_outline(&self.document.outline);
        self.add_report();
        let bytes = self.package()?;
        let report = std::mem::take(&mut self.report);
        Ok((bytes, report))
    }

    fn count_group(&mut self, group: &Group) {
        if group.clip.is_some() {
            self.counts.group_clips += 1;
        }
        if group.mask.is_some() {
            self.counts.group_masks += 1;
        }
        if group.blend != BlendMode::Normal {
            self.counts.group_blends += 1;
        }
        if group.opacity < 0.999_999 {
            self.counts.group_opacity += 1;
        }
        if group.isolated {
            self.counts.group_isolations += 1;
        }
        if group.knockout {
            self.counts.group_knockouts += 1;
        }
        if group.tiling.is_some() {
            self.counts.group_tiling += 1;
        }
        if group.native_fill.is_some() {
            self.counts.group_native_fills += 1;
        }
        if group.shadow.is_some() {
            self.counts.group_shadows += 1;
        }
    }

    fn draw_links(&mut self, slide: &mut SlideBuild, page: &ofdbox_folio_ir::Page) {
        for link in &page.links {
            let rect = &link.rect;
            if !rect.width.is_finite()
                || !rect.height.is_finite()
                || !rect.x.is_finite()
                || !rect.y.is_finite()
                || rect.width <= 0.0
                || rect.height <= 0.0
            {
                self.counts.links += 1;
                continue;
            }
            let (relation, action) = match &link.target {
                LinkTarget::Uri(uri) if !uri.trim().is_empty() => (
                    slide.add_external_relation(REL_HYPERLINK, uri.clone()),
                    None,
                ),
                LinkTarget::Uri(_) => {
                    self.counts.links += 1;
                    continue;
                }
                LinkTarget::Page(target) if *target < self.document.pages.len() => (
                    slide.add_relation(REL_SLIDE, format!("slide{}.xml", target + 1)),
                    Some("ppaction://hlinksldjump"),
                ),
                _ => {
                    self.counts.links += 1;
                    continue;
                }
            };
            let id = slide.next_id();
            let action = action
                .map(|action| format!(" action=\"{action}\""))
                .unwrap_or_default();
            let _ = write!(
                slide.xml,
                "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"Link {id}\">\
                 <a:hlinkClick r:id=\"rId{relation}\"{action}/></p:cNvPr><p:cNvSpPr/><p:nvPr/>\
                 </p:nvSpPr><p:spPr><a:xfrm><a:off x=\"{}\" y=\"{}\"/>\
                 <a:ext cx=\"{}\" cy=\"{}\"/></a:xfrm><a:prstGeom prst=\"rect\"><a:avLst/>\
                 </a:prstGeom><a:noFill/><a:ln><a:noFill/></a:ln></p:spPr></p:sp>",
                mm_to_emu(rect.x),
                mm_to_emu(rect.y),
                mm_to_emu(rect.width),
                mm_to_emu(rect.height),
            );
        }
    }

    fn draw_elements(
        &mut self,
        slide: &mut SlideBuild,
        elements: &[Element],
        parent: Matrix,
        alpha: f32,
        depth: u32,
    ) {
        if depth > MAX_GROUP_DEPTH {
            self.counts.group_depth += 1;
            return;
        }
        for element in elements {
            match element {
                Element::Group(group) => {
                    self.count_group(group);
                    let transform = group.transform.then(parent);
                    let next_alpha = alpha * group.opacity.clamp(0.0, 1.0);
                    self.draw_elements(slide, &group.children, transform, next_alpha, depth + 1);
                }
                Element::Path(path) => self.draw_path(slide, path, parent, alpha),
                Element::Text(text) => self.draw_text(slide, text, parent, alpha),
                Element::Image(image) => self.draw_image(slide, image, parent, alpha),
                Element::Annotation(_) => self.counts.annotations += 1,
                Element::OptionalContent(optional) => {
                    if optional.visible {
                        self.draw_elements(slide, &optional.children, parent, alpha, depth + 1);
                    } else {
                        self.counts.hidden_optional_content += 1;
                    }
                }
                _ => self.counts.unsupported_elements += 1,
            }
        }
    }

    fn draw_path(
        &mut self,
        slide: &mut SlideBuild,
        path: &ofdbox_folio_ir::PathElement,
        parent: Matrix,
        alpha: f32,
    ) {
        if path.fill.is_none() && path.stroke.is_none() {
            return;
        }
        let transform = path.transform.then(parent);
        let page_path = path.path.transformed(transform);
        let Some(bounds) = page_path.bounds() else {
            self.counts.degenerate_paths += 1;
            return;
        };
        if !bounds.is_finite() {
            self.counts.degenerate_paths += 1;
            return;
        }
        let Some(commands) = geometry_commands(&page_path, bounds) else {
            self.counts.degenerate_paths += 1;
            return;
        };
        if path.rule == FillRule::EvenOdd && path.fill.is_some() {
            self.counts.evenodd_paths += 1;
        }
        let has_fill = path.fill.is_some();
        let has_stroke = path.stroke.is_some();
        let fill_xml = match &path.fill {
            Some(paint) => paint_fill_xml(paint, alpha, transform, bounds),
            None => "<a:noFill/>".to_owned(),
        };
        let line_xml = match &path.stroke {
            Some(stroke) => line_xml(stroke, alpha, transform, bounds),
            None => "<a:ln><a:noFill/></a:ln>".to_owned(),
        };
        let id = slide.next_id();
        let width = mm_to_emu(bounds.width).max(1);
        let height = mm_to_emu(bounds.height).max(1);
        let mut xml = String::new();
        let _ = write!(
            xml,
            "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"Shape {id}\"/>\
             <p:cNvSpPr/><p:nvPr/></p:nvSpPr><p:spPr>\
             <a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{width}\" cy=\"{height}\"/></a:xfrm>\
             <a:custGeom><a:avLst/><a:gdLst/><a:ahLst/><a:cxnLst/>\
             <a:rect l=\"l\" t=\"t\" r=\"r\" b=\"b\"/><a:pathLst>\
             <a:path w=\"{width}\" h=\"{height}\" fill=\"{}\" stroke=\"{}\">\
             {commands}</a:path></a:pathLst></a:custGeom>{fill_xml}{line_xml}</p:spPr></p:sp>",
            mm_to_emu(bounds.x),
            mm_to_emu(bounds.y),
            if has_fill { "norm" } else { "none" },
            if has_stroke { "true" } else { "false" },
        );
        slide.xml.push_str(&xml);
    }

    fn draw_text(
        &mut self,
        slide: &mut SlideBuild,
        text: &ofdbox_folio_ir::TextElement,
        parent: Matrix,
        alpha: f32,
    ) {
        if text.run.text.is_empty() && text.run.glyphs.is_empty() {
            return;
        }
        if text.fill.is_none() && text.stroke.is_none() {
            self.counts.invisible_text += 1;
            return;
        }
        let transform = text.transform.then(parent);
        let Some(local) = text_local_bounds(text) else {
            self.counts.degenerate_paths += 1;
            return;
        };
        let bounds = transform.transform_rect(local);
        if !bounds.is_finite() || bounds.width <= 1.0e-9 || bounds.height <= 1.0e-9 {
            self.counts.degenerate_paths += 1;
            return;
        }
        let scale = matrix_scale(transform);
        let font_size_mm = text.font_size * scale;
        if !font_size_mm.is_finite() || font_size_mm <= 0.0 {
            self.counts.degenerate_paths += 1;
            return;
        }
        let size = (font_size_mm * 72.0 / 25.4 * 100.0).round().max(100.0) as i64;
        let font = text
            .font
            .family
            .clone()
            .or_else(|| text.font.postscript_name.clone())
            .or_else(|| text.font.font_name.clone())
            .unwrap_or_else(|| "Arial".to_owned());
        let font = escape(&font);
        let fill_xml = match &text.fill {
            Some(paint) => paint_fill_xml(paint, alpha, transform, bounds),
            None => "<a:noFill/>".to_owned(),
        };
        let stroke_xml = text
            .stroke
            .as_ref()
            .map(|stroke| line_xml(stroke, alpha, transform, bounds))
            .unwrap_or_default();
        let paragraphs = paragraphs_xml(&text.run.text, size, &fill_xml, &stroke_xml, &font);
        let id = slide.next_id();
        let width = mm_to_emu(bounds.width).max(1);
        let height = mm_to_emu(bounds.height).max(1);
        let mut xml = String::new();
        let _ = write!(
            xml,
            "<p:sp><p:nvSpPr><p:cNvPr id=\"{id}\" name=\"TextBox {id}\"/>\
             <p:cNvSpPr txBox=\"1\"/><p:nvPr/></p:nvSpPr><p:spPr>\
             <a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{width}\" cy=\"{height}\"/></a:xfrm>\
             <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:noFill/><a:ln><a:noFill/></a:ln>\
             </p:spPr><p:txBody><a:bodyPr wrap=\"none\" lIns=\"0\" tIns=\"0\" rIns=\"0\" bIns=\"0\" anchor=\"t\"/>\
             <a:lstStyle/>{paragraphs}</p:txBody></p:sp>",
            mm_to_emu(bounds.x),
            mm_to_emu(bounds.y),
        );
        slide.xml.push_str(&xml);
    }

    fn draw_image(
        &mut self,
        slide: &mut SlideBuild,
        image: &ofdbox_folio_ir::ImageElement,
        parent: Matrix,
        alpha: f32,
    ) {
        let transform = image.transform.then(parent);
        let bounds = transform.transform_rect(image.rect);
        if !bounds.is_finite() || bounds.width <= 1.0e-9 || bounds.height <= 1.0e-9 {
            self.counts.degenerate_paths += 1;
            return;
        }
        let Some(rel) = self.image_relationship(slide, &image.image) else {
            return;
        };
        let image_alpha = (alpha * image.alpha.clamp(0.0, 1.0)).clamp(0.0, 1.0);
        let id = slide.next_id();
        let width = mm_to_emu(bounds.width).max(1);
        let height = mm_to_emu(bounds.height).max(1);
        let alpha_attr = if image_alpha < 0.999_999 {
            format!(
                "<a:alphaModFix amt=\"{}\"/>",
                (image_alpha * 100_000.0).round() as u32
            )
        } else {
            String::new()
        };
        let effects = image_effects_xml(&image.image.effects);
        let blip = if alpha_attr.is_empty() && effects.is_empty() {
            format!("<a:blip r:embed=\"rId{rel}\"/>")
        } else {
            format!("<a:blip r:embed=\"rId{rel}\">{alpha_attr}{effects}</a:blip>")
        };
        let mut xml = String::new();
        let _ = write!(
            xml,
            "<p:pic><p:nvPicPr><p:cNvPr id=\"{id}\" name=\"Picture {id}\"/>\
             <p:cNvPicPr/><p:nvPr/></p:nvPicPr><p:blipFill>{blip}\
             <a:stretch><a:fillRect/></a:stretch></p:blipFill><p:spPr>\
             <a:xfrm><a:off x=\"{}\" y=\"{}\"/><a:ext cx=\"{width}\" cy=\"{height}\"/></a:xfrm>\
             <a:prstGeom prst=\"rect\"><a:avLst/></a:prstGeom><a:ln><a:noFill/></a:ln>\
             </p:spPr></p:pic>",
            mm_to_emu(bounds.x),
            mm_to_emu(bounds.y),
        );
        slide.xml.push_str(&xml);
    }

    fn image_relationship(&mut self, slide: &mut SlideBuild, asset: &ImageAsset) -> Option<u32> {
        let key = media_key(asset);
        if let Some(id) = slide.image_rels.get(&key) {
            return Some(*id);
        }
        let file = if let Some(file) = self.media_by_key.get(&key) {
            file.clone()
        } else {
            let original_format = if asset.format == ImageFormat::Unknown {
                detect_image_format(&asset.encoded).unwrap_or(ImageFormat::Unknown)
            } else {
                asset.format
            };
            let (format, bytes) = if asset.mask.is_some() {
                match compose_masked_png(asset) {
                    Some(bytes) => (ImageFormat::Png, Arc::from(bytes)),
                    None => {
                        self.counts.image_masks += 1;
                        (original_format, Arc::clone(&asset.encoded))
                    }
                }
            } else {
                (original_format, Arc::clone(&asset.encoded))
            };
            let Some((extension, _)) = image_extension(format) else {
                self.counts.unsupported_images += 1;
                return None;
            };
            let file = format!("image{}.{}", self.next_media + 1, extension);
            self.next_media += 1;
            self.media_by_key.insert(key, file.clone());
            self.media.push(MediaPart {
                file: file.clone(),
                bytes,
            });
            file
        };
        let id = slide.add_relation(REL_IMAGE, format!("../media/{file}"));
        slide.image_rels.insert(key, id);
        Some(id)
    }

    fn package(&self) -> Result<Vec<u8>, PptxError> {
        let mut buffer = Cursor::new(Vec::new());
        let mut options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        if self.options.deterministic {
            options = options.last_modified_time(zip::DateTime::default());
        }
        let mut zip = zip::ZipWriter::new(&mut buffer);
        write_entry(
            &mut zip,
            "[Content_Types].xml",
            self.content_types_xml().as_bytes(),
            options,
        )?;
        write_entry(&mut zip, "_rels/.rels", root_rels().as_bytes(), options)?;
        write_entry(
            &mut zip,
            "ppt/presentation.xml",
            self.presentation_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/_rels/presentation.xml.rels",
            self.presentation_rels_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/slideMasters/slideMaster1.xml",
            slide_master_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/slideMasters/_rels/slideMaster1.xml.rels",
            slide_master_rels().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/slideLayouts/slideLayout1.xml",
            slide_layout_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/slideLayouts/_rels/slideLayout1.xml.rels",
            slide_layout_rels().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/theme/theme1.xml",
            theme_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/presProps.xml",
            pres_props_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/viewProps.xml",
            view_props_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "ppt/tableStyles.xml",
            table_styles_xml().as_bytes(),
            options,
        )?;
        for slide in &self.slides {
            write_entry(&mut zip, &slide.name, slide.xml.as_bytes(), options)?;
            let rels_name = format!(
                "ppt/slides/_rels/{}.rels",
                slide.name.rsplit('/').next().unwrap_or("slide.xml")
            );
            write_entry(&mut zip, &rels_name, slide.rels.as_bytes(), options)?;
        }
        for media in &self.media {
            write_entry(
                &mut zip,
                &format!("ppt/media/{}", media.file),
                &media.bytes,
                options,
            )?;
        }
        write_entry(
            &mut zip,
            "docProps/core.xml",
            self.core_xml().as_bytes(),
            options,
        )?;
        write_entry(
            &mut zip,
            "docProps/app.xml",
            self.app_xml().as_bytes(),
            options,
        )?;
        zip.finish()
            .map_err(|error| PptxError::Io(error.to_string()))?;
        Ok(buffer.into_inner())
    }

    fn content_types_xml(&self) -> String {
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
             <Types xmlns=\"http://schemas.openxmlformats.org/package/2006/content-types\">\
             <Default Extension=\"rels\" ContentType=\"application/vnd.openxmlformats-package.relationships+xml\"/>\
             <Default Extension=\"xml\" ContentType=\"application/xml\"/>",
        );
        for (extension, content_type) in [
            ("png", "image/png"),
            ("jpg", "image/jpeg"),
            ("jpeg", "image/jpeg"),
            ("gif", "image/gif"),
            ("bmp", "image/bmp"),
            ("tiff", "image/tiff"),
        ] {
            let _ = write!(
                xml,
                "<Default Extension=\"{extension}\" ContentType=\"{content_type}\"/>"
            );
        }
        for (part, content_type) in [
            (
                "/ppt/presentation.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
            ),
            (
                "/ppt/slideMasters/slideMaster1.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.slideMaster+xml",
            ),
            (
                "/ppt/slideLayouts/slideLayout1.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.slideLayout+xml",
            ),
            (
                "/ppt/theme/theme1.xml",
                "application/vnd.openxmlformats-officedocument.theme+xml",
            ),
            (
                "/ppt/presProps.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.presProps+xml",
            ),
            (
                "/ppt/viewProps.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.viewProps+xml",
            ),
            (
                "/ppt/tableStyles.xml",
                "application/vnd.openxmlformats-officedocument.presentationml.tableStyles+xml",
            ),
            (
                "/docProps/core.xml",
                "application/vnd.openxmlformats-package.core-properties+xml",
            ),
            (
                "/docProps/app.xml",
                "application/vnd.openxmlformats-officedocument.extended-properties+xml",
            ),
        ] {
            let _ = write!(
                xml,
                "<Override PartName=\"{part}\" ContentType=\"{content_type}\"/>"
            );
        }
        for index in 0..self.slides.len() {
            let _ = write!(
                xml,
                "<Override PartName=\"/ppt/slides/slide{}.xml\" ContentType=\"application/vnd.openxmlformats-officedocument.presentationml.slide+xml\"/>",
                index + 1
            );
        }
        xml.push_str("</Types>");
        xml
    }

    fn presentation_xml(&self) -> String {
        let mut slides = String::new();
        for index in 0..self.slides.len() {
            let _ = write!(
                slides,
                "<p:sldId id=\"{}\" r:id=\"rId{}\"/>",
                256 + index,
                index + 2
            );
        }
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
             <p:presentation xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\" xmlns:p=\"{NS_P}\">\
             <p:sldMasterIdLst><p:sldMasterId id=\"{SLIDE_MASTER_ID}\" r:id=\"rId1\"/></p:sldMasterIdLst>\
             <p:sldIdLst>{slides}</p:sldIdLst>\
             <p:sldSz cx=\"{}\" cy=\"{}\"/>\
             <p:notesSz cx=\"6858000\" cy=\"9144000\"/></p:presentation>",
            mm_to_emu(self.page_size.width),
            mm_to_emu(self.page_size.height)
        )
    }

    fn presentation_rels_xml(&self) -> String {
        let mut relations = String::new();
        push_relationship(
            &mut relations,
            1,
            REL_SLIDE_MASTER,
            "slideMasters/slideMaster1.xml",
            false,
        );
        for index in 0..self.slides.len() {
            push_relationship(
                &mut relations,
                (index as u32) + 2,
                REL_SLIDE,
                &format!("slides/slide{}.xml", index + 1),
                false,
            );
        }
        let next = self.slides.len() as u32 + 2;
        for (offset, (kind, target)) in [
            (REL_THEME, "theme/theme1.xml"),
            (REL_PRES_PROPS, "presProps.xml"),
            (REL_VIEW_PROPS, "viewProps.xml"),
            (REL_TABLE_STYLES, "tableStyles.xml"),
        ]
        .into_iter()
        .enumerate()
        {
            push_relationship(&mut relations, next + offset as u32, kind, target, false);
        }
        relationships_document(&relations)
    }

    fn core_xml(&self) -> String {
        let metadata = &self.document.metadata;
        let creator = metadata
            .author
            .clone()
            .or_else(|| metadata.creator.clone())
            .unwrap_or_else(|| self.options.creator.clone());
        let mut xml = String::from(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
             <cp:coreProperties xmlns:cp=\"http://schemas.openxmlformats.org/package/2006/metadata/core-properties\" \
             xmlns:dc=\"http://purl.org/dc/elements/1.1/\" \
             xmlns:dcterms=\"http://purl.org/dc/terms/\" \
             xmlns:dcmitype=\"http://purl.org/dc/dcmitype/\" \
             xmlns:xsi=\"http://www.w3.org/2001/XMLSchema-instance\">",
        );
        if let Some(title) = &metadata.title {
            let _ = write!(xml, "<dc:title>{}</dc:title>", escape(title));
        }
        let _ = write!(xml, "<dc:creator>{}</dc:creator>", escape(&creator));
        if let Some(subject) = &metadata.subject {
            let _ = write!(xml, "<dc:subject>{}</dc:subject>", escape(subject));
        }
        if !metadata.keywords.is_empty() {
            let _ = write!(
                xml,
                "<cp:keywords>{}</cp:keywords>",
                escape(&metadata.keywords.join(", "))
            );
        }
        let _ = write!(
            xml,
            "<cp:lastModifiedBy>{}</cp:lastModifiedBy>",
            escape(&self.options.creator)
        );
        xml.push_str("</cp:coreProperties>");
        xml
    }

    fn app_xml(&self) -> String {
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
             <Properties xmlns=\"http://schemas.openxmlformats.org/officeDocument/2006/extended-properties\" \
             xmlns:vt=\"http://schemas.openxmlformats.org/officeDocument/2006/docPropsVTypes\">\
             <Application>OFDBox Folio</Application><Slides>{}</Slides></Properties>",
            self.slides.len()
        )
    }

    fn add_report(&mut self) {
        let mut push = |count: usize, code: DiagnosticCode, message: String| {
            if count > 0 {
                self.report.push(Diagnostic::warning(code, message));
            }
        };
        let counts = &self.counts;
        push(
            counts.page_size_mismatch,
            DiagnosticCode::Geometry,
            format!(
                "{} page(s) differ in size from the first page; every slide uses the first page's size",
                counts.page_size_mismatch
            ),
        );
        push(
            counts.group_clips,
            DiagnosticCode::Unsupported,
            format!(
                "{} group clip(s) were not written; their children were flattened",
                counts.group_clips
            ),
        );
        push(
            counts.group_masks,
            DiagnosticCode::Unsupported,
            format!(
                "{} group soft mask(s) were not written; their children were flattened",
                counts.group_masks
            ),
        );
        push(
            counts.group_blends,
            DiagnosticCode::Unsupported,
            format!(
                "{} group blend mode(s) were approximated as normal blending",
                counts.group_blends
            ),
        );
        push(
            counts.group_opacity,
            DiagnosticCode::Approximation,
            format!(
                "{} group opacity value(s) were applied to child paint alpha instead of an isolated group",
                counts.group_opacity
            ),
        );
        push(
            counts.group_isolations,
            DiagnosticCode::Unsupported,
            format!(
                "{} isolated group(s) were flattened",
                counts.group_isolations
            ),
        );
        push(
            counts.group_knockouts,
            DiagnosticCode::Unsupported,
            format!(
                "{} knockout group(s) were flattened",
                counts.group_knockouts
            ),
        );
        push(
            counts.group_tiling,
            DiagnosticCode::Unsupported,
            format!(
                "{} tiling group(s) were written from their approximation children",
                counts.group_tiling
            ),
        );
        push(
            counts.group_native_fills,
            DiagnosticCode::Unsupported,
            format!(
                "{} native pattern or mesh fill(s) were written from their approximation children",
                counts.group_native_fills
            ),
        );
        push(
            counts.group_shadows,
            DiagnosticCode::Unsupported,
            format!("{} group shadow(s) were not written", counts.group_shadows),
        );
        push(
            counts.group_depth,
            DiagnosticCode::LimitExceeded,
            format!(
                "{} nested group(s) exceeded the depth limit and were skipped",
                counts.group_depth
            ),
        );
        push(
            counts.evenodd_paths,
            DiagnosticCode::Approximation,
            format!(
                "{} even-odd filled path(s) were written with DrawingML's nonzero fill rule",
                counts.evenodd_paths
            ),
        );
        push(
            counts.invisible_text,
            DiagnosticCode::Unsupported,
            format!(
                "{} text element(s) had neither fill nor stroke and were skipped",
                counts.invisible_text
            ),
        );
        push(
            counts.annotations,
            DiagnosticCode::Unsupported,
            format!(
                "{} annotation appearance(s) were skipped",
                counts.annotations
            ),
        );
        push(
            counts.hidden_optional_content,
            DiagnosticCode::Unsupported,
            format!(
                "{} hidden optional-content subtree(s) were skipped",
                counts.hidden_optional_content
            ),
        );
        push(
            counts.unsupported_elements,
            DiagnosticCode::Unsupported,
            format!(
                "{} unknown Fixed IR element(s) were skipped",
                counts.unsupported_elements
            ),
        );
        push(
            counts.unsupported_images,
            DiagnosticCode::Image,
            format!(
                "{} image(s) use a format that cannot be embedded in a PPTX and were skipped",
                counts.unsupported_images
            ),
        );
        push(
            counts.image_masks,
            DiagnosticCode::Image,
            format!(
                "{} image mask(s) could not be composed and were not written; the unmasked image was embedded",
                counts.image_masks
            ),
        );
        push(
            counts.degenerate_paths,
            DiagnosticCode::Geometry,
            format!(
                "{} path(s) or text run(s) had degenerate geometry and were skipped",
                counts.degenerate_paths
            ),
        );
        push(
            counts.links,
            DiagnosticCode::Unsupported,
            format!("{} page link(s) were not written", counts.links),
        );
        push(
            counts.attachments,
            DiagnosticCode::Unsupported,
            format!("{} attachment(s) were not written", counts.attachments),
        );
        push(
            counts.outline_items,
            DiagnosticCode::Unsupported,
            format!("{} outline item(s) were not written", counts.outline_items),
        );
    }
}

fn count_outline(items: &[ofdbox_folio_ir::OutlineItem]) -> usize {
    items
        .iter()
        .map(|item| 1 + count_outline(&item.children))
        .sum()
}

fn slide_rels_xml(relations: &[Relationship]) -> String {
    relationships_document(&relationships_body(relations))
}

fn relationships_xml(relations: &[Relationship]) -> String {
    slide_rels_xml(relations)
}

fn relationships_document(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <Relationships xmlns=\"{NS_REL}\">{body}</Relationships>"
    )
}

fn relationships_body(relations: &[Relationship]) -> String {
    let mut body = String::new();
    for relation in relations {
        push_relationship(
            &mut body,
            relation.id,
            relation.kind,
            &relation.target,
            relation.external,
        );
    }
    body
}

fn push_relationship(out: &mut String, id: u32, kind: &str, target: &str, external: bool) {
    let mode = if external {
        " TargetMode=\"External\""
    } else {
        ""
    };
    let _ = write!(
        out,
        "<Relationship Id=\"rId{id}\" Type=\"{}\" Target=\"{}\"{mode}/>",
        escape(kind),
        escape(target)
    );
}

fn root_rels() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <Relationships xmlns=\"{NS_REL}\">\
         <Relationship Id=\"rId1\" Type=\"{}\" Target=\"ppt/presentation.xml\"/>\
         <Relationship Id=\"rId2\" Type=\"{}\" Target=\"docProps/core.xml\"/>\
         <Relationship Id=\"rId3\" Type=\"{}\" Target=\"docProps/app.xml\"/>\
         </Relationships>",
        escape(REL_OFFICE_DOCUMENT),
        escape(REL_CORE),
        escape(REL_APP)
    )
}

const SP_TREE_ROOT: &str = "<p:nvGrpSpPr><p:cNvPr id=\"1\" name=\"\"/><p:cNvGrpSpPr/><p:nvPr/></p:nvGrpSpPr><p:grpSpPr><a:xfrm><a:off x=\"0\" y=\"0\"/><a:ext cx=\"0\" cy=\"0\"/><a:chOff x=\"0\" y=\"0\"/><a:chExt cx=\"0\" cy=\"0\"/></a:xfrm></p:grpSpPr>";

fn slide_master_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <p:sldMaster xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\" xmlns:p=\"{NS_P}\">\
         <p:cSld><p:bg><p:bgPr><a:solidFill><a:srgbClr val=\"FFFFFF\"/></a:solidFill><a:effectLst/></p:bgPr></p:bg>\
         <p:spTree>{SP_TREE_ROOT}</p:spTree></p:cSld>\
         <p:clrMap bg1=\"lt1\" tx1=\"dk1\" bg2=\"lt2\" tx2=\"dk2\" accent1=\"accent1\" accent2=\"accent2\" \
         accent3=\"accent3\" accent4=\"accent4\" accent5=\"accent5\" accent6=\"accent6\" hlink=\"hlink\" folHlink=\"folHlink\"/>\
         <p:sldLayoutIdLst><p:sldLayoutId id=\"{SLIDE_LAYOUT_ID}\" r:id=\"rId1\"/></p:sldLayoutIdLst>\
         <p:txStyles>\
         <p:titleStyle><a:lvl1pPr algn=\"l\"><a:defRPr sz=\"4400\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill></a:defRPr></a:lvl1pPr></p:titleStyle>\
         <p:bodyStyle><a:lvl1pPr algn=\"l\"><a:defRPr sz=\"3200\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill></a:defRPr></a:lvl1pPr></p:bodyStyle>\
         <p:otherStyle><a:lvl1pPr algn=\"l\"><a:defRPr sz=\"1800\"><a:solidFill><a:schemeClr val=\"tx1\"/></a:solidFill></a:defRPr></a:lvl1pPr></p:otherStyle>\
         </p:txStyles></p:sldMaster>"
    )
}

fn slide_master_rels() -> String {
    relationships_document(&format!(
        "<Relationship Id=\"rId1\" Type=\"{}\" Target=\"../slideLayouts/slideLayout1.xml\"/>\
         <Relationship Id=\"rId2\" Type=\"{}\" Target=\"../theme/theme1.xml\"/>",
        escape(REL_SLIDE_LAYOUT),
        escape(REL_THEME)
    ))
}

fn slide_layout_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <p:sldLayout xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\" xmlns:p=\"{NS_P}\" type=\"blank\" preserve=\"1\">\
         <p:cSld name=\"Blank\"><p:spTree>{SP_TREE_ROOT}</p:spTree></p:cSld>\
         <p:clrMapOvr><a:masterClrMapping/></p:clrMapOvr></p:sldLayout>"
    )
}

fn slide_layout_rels() -> String {
    relationships_document(&format!(
        "<Relationship Id=\"rId1\" Type=\"{}\" Target=\"../slideMasters/slideMaster1.xml\"/>",
        escape(REL_SLIDE_MASTER)
    ))
}

fn pres_props_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <p:presentationPr xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\" xmlns:p=\"{NS_P}\"/>"
    )
}

fn view_props_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <p:viewPr xmlns:a=\"{NS_A}\" xmlns:r=\"{NS_R}\" xmlns:p=\"{NS_P}\"/>"
    )
}

fn table_styles_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <a:tblStyleLst xmlns:a=\"{NS_A}\" def=\"{{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}}\"/>"
    )
}

fn theme_xml() -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\
         <a:theme xmlns:a=\"{NS_A}\" name=\"OFDBox Folio\"><a:themeElements>\
         <a:clrScheme name=\"Office\">\
         <a:dk1><a:sysClr val=\"windowText\" lastClr=\"000000\"/></a:dk1>\
         <a:lt1><a:sysClr val=\"window\" lastClr=\"FFFFFF\"/></a:lt1>\
         <a:dk2><a:srgbClr val=\"44546A\"/></a:dk2><a:lt2><a:srgbClr val=\"E7E6E6\"/></a:lt2>\
         <a:accent1><a:srgbClr val=\"4472C4\"/></a:accent1><a:accent2><a:srgbClr val=\"ED7D31\"/></a:accent2>\
         <a:accent3><a:srgbClr val=\"A5A5A5\"/></a:accent3><a:accent4><a:srgbClr val=\"FFC000\"/></a:accent4>\
         <a:accent5><a:srgbClr val=\"5B9BD5\"/></a:accent5><a:accent6><a:srgbClr val=\"70AD47\"/></a:accent6>\
         <a:hlink><a:srgbClr val=\"0563C1\"/></a:hlink><a:folHlink><a:srgbClr val=\"954F72\"/></a:folHlink>\
         </a:clrScheme>\
         <a:fontScheme name=\"Office\"><a:majorFont><a:latin typeface=\"Calibri Light\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:majorFont>\
         <a:minorFont><a:latin typeface=\"Calibri\"/><a:ea typeface=\"\"/><a:cs typeface=\"\"/></a:minorFont></a:fontScheme>\
         <a:fmtScheme name=\"Office\">\
         <a:fillStyleLst><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:fillStyleLst>\
         <a:lnStyleLst><a:ln w=\"6350\" cap=\"flat\" cmpd=\"sng\" algn=\"ctr\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:prstDash val=\"solid\"/><a:miter lim=\"800000\"/></a:ln>\
         <a:ln w=\"12700\" cap=\"flat\" cmpd=\"sng\" algn=\"ctr\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:prstDash val=\"solid\"/><a:miter lim=\"800000\"/></a:ln>\
         <a:ln w=\"19050\" cap=\"flat\" cmpd=\"sng\" algn=\"ctr\"><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:prstDash val=\"solid\"/><a:miter lim=\"800000\"/></a:ln></a:lnStyleLst>\
         <a:effectStyleLst><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle><a:effectStyle><a:effectLst/></a:effectStyle></a:effectStyleLst>\
         <a:bgFillStyleLst><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill><a:solidFill><a:schemeClr val=\"phClr\"/></a:solidFill></a:bgFillStyleLst>\
         </a:fmtScheme></a:themeElements></a:theme>"
    )
}

fn write_entry(
    zip: &mut zip::ZipWriter<&mut Cursor<Vec<u8>>>,
    name: &str,
    bytes: &[u8],
    options: zip::write::SimpleFileOptions,
) -> Result<(), PptxError> {
    zip.start_file(name, options)
        .map_err(|error| PptxError::Io(error.to_string()))?;
    zip.write_all(bytes)
        .map_err(|error| PptxError::Io(error.to_string()))
}

fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for character in text.chars() {
        if character < ' ' && !matches!(character, '\t' | '\n' | '\r') {
            continue;
        }
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(character),
        }
    }
    out
}

fn same_size(left: Size, right: Size) -> bool {
    (left.width - right.width).abs() <= 1.0e-6 && (left.height - right.height).abs() <= 1.0e-6
}

fn clamp_slide_size(requested: Size, report: &mut Report) -> Size {
    let width = requested.width;
    let height = requested.height;
    let (width, height) = if width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0
    {
        (width, height)
    } else {
        report.push(Diagnostic::warning(
            DiagnosticCode::Geometry,
            "the first page has no valid size; the 16:9 default slide size was used",
        ));
        return DEFAULT_SLIDE_SIZE;
    };
    let cx = mm_to_emu(width);
    let cy = mm_to_emu(height);
    let clamped_x = cx.clamp(MIN_SLIDE_EMU, MAX_SLIDE_EMU);
    let clamped_y = cy.clamp(MIN_SLIDE_EMU, MAX_SLIDE_EMU);
    if clamped_x != cx || clamped_y != cy {
        report.push(Diagnostic::warning(
            DiagnosticCode::Geometry,
            format!(
                "the slide size {cx}x{cy} EMU is outside PowerPoint's 1in..56in range; clamped to {clamped_x}x{clamped_y} EMU"
            ),
        ));
    }
    Size::new(clamped_x as f64 / 36_000.0, clamped_y as f64 / 36_000.0)
}

fn matrix_scale(matrix: Matrix) -> f64 {
    (matrix.a * matrix.d - matrix.b * matrix.c).abs().sqrt()
}

fn media_key(asset: &ImageAsset) -> u64 {
    let id = asset.id().get();
    if id != 0 {
        id
    } else {
        asset as *const ImageAsset as usize as u64
    }
}

fn image_extension(format: ImageFormat) -> Option<(&'static str, &'static str)> {
    match format {
        ImageFormat::Png => Some(("png", "image/png")),
        ImageFormat::Jpeg => Some(("jpg", "image/jpeg")),
        ImageFormat::Gif => Some(("gif", "image/gif")),
        ImageFormat::Bmp => Some(("bmp", "image/bmp")),
        ImageFormat::Tiff => Some(("tiff", "image/tiff")),
        ImageFormat::Jpeg2000 | ImageFormat::Jbig2 | ImageFormat::Ccitt | ImageFormat::Unknown => {
            None
        }
        _ => None,
    }
}

fn text_local_bounds(text: &ofdbox_folio_ir::TextElement) -> Option<Rect> {
    let font_size = text.font_size;
    if !font_size.is_finite() || font_size <= 0.0 {
        return None;
    }
    if text.run.glyphs.is_empty() {
        if text.run.text.is_empty() {
            return None;
        }
        return Some(Rect::new(
            0.0,
            -font_size,
            (text.run.text.chars().count() as f64 * font_size * 0.6).max(font_size),
            font_size * 1.2,
        ));
    }
    let mut min_x = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for glyph in &text.run.glyphs {
        if !glyph.x.is_finite() || !glyph.y.is_finite() || !glyph.advance.is_finite() {
            continue;
        }
        min_x = min_x.min(glyph.x);
        max_x = max_x.max(glyph.x + glyph.advance.max(0.0));
        min_y = min_y.min(glyph.y);
        max_y = max_y.max(glyph.y);
    }
    if !min_x.is_finite() {
        return None;
    }
    let top = min_y - font_size;
    let bottom = max_y + font_size * 0.25;
    Some(Rect::new(
        min_x,
        top,
        (max_x - min_x).max(font_size * 0.5),
        (bottom - top).max(font_size),
    ))
}

fn paragraphs_xml(text: &str, size: i64, fill_xml: &str, stroke_xml: &str, font: &str) -> String {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let mut xml = String::new();
    for paragraph in normalized.split('\n') {
        xml.push_str("<a:p>");
        if !paragraph.is_empty() {
            let mut run_properties = format!("<a:rPr lang=\"en-US\" sz=\"{size}\" dirty=\"0\">");
            run_properties.push_str(stroke_xml);
            run_properties.push_str(fill_xml);
            let _ = write!(
                run_properties,
                "<a:latin typeface=\"{font}\"/><a:ea typeface=\"{font}\"/></a:rPr>"
            );
            xml.push_str("<a:r>");
            xml.push_str(&run_properties);
            let _ = write!(
                xml,
                "<a:t xml:space=\"preserve\">{}</a:t></a:r>",
                escape(paragraph)
            );
        }
        let _ = write!(xml, "<a:endParaRPr lang=\"en-US\" sz=\"{size}\"/></a:p>");
    }
    xml
}

fn paint_fill_xml(paint: &Paint, alpha: f32, transform: Matrix, bounds: Rect) -> String {
    match paint {
        Paint::Color(color) => format!("<a:solidFill>{}</a:solidFill>", color_xml(color, alpha)),
        Paint::LinearGradient(gradient) => linear_gradient_fill(gradient, alpha, transform, bounds),
        Paint::RadialGradient(gradient) => radial_gradient_fill(gradient, alpha),
        _ => "<a:noFill/>".to_owned(),
    }
}

fn gradient_stops_xml(stops: &[GradientStop], alpha: f32) -> String {
    let mut xml = String::from("<a:gsLst>");
    for stop in stops {
        let position = (stop.offset.clamp(0.0, 1.0) * 100_000.0).round() as u32;
        let _ = write!(
            xml,
            "<a:gs pos=\"{position}\">{}</a:gs>",
            color_xml(&stop.color, alpha)
        );
    }
    xml.push_str("</a:gsLst>");
    xml
}

fn linear_gradient_fill(
    gradient: &LinearGradient,
    alpha: f32,
    transform: Matrix,
    bounds: Rect,
) -> String {
    if gradient.stops.is_empty() {
        return "<a:noFill/>".to_owned();
    }
    let start = transform.transform_point(gradient.start);
    let end = transform.transform_point(gradient.end);
    let angle = (end.y - start.y).atan2(end.x - start.x) * 180.0 / std::f64::consts::PI;
    let angle = (angle.rem_euclid(360.0) * 60_000.0).round() as i64;
    let _ = bounds;
    format!(
        "<a:gradFill rotWithShape=\"1\">{}<a:lin ang=\"{angle}\" scaled=\"1\"/></a:gradFill>",
        gradient_stops_xml(&gradient.stops, alpha)
    )
}

fn radial_gradient_fill(gradient: &RadialGradient, alpha: f32) -> String {
    if gradient.stops.is_empty() {
        return "<a:noFill/>".to_owned();
    }
    format!(
        "<a:gradFill rotWithShape=\"1\">{}<a:path path=\"circle\"><a:fillToRect l=\"50000\" t=\"50000\" r=\"50000\" b=\"50000\"/></a:path></a:gradFill>",
        gradient_stops_xml(&gradient.stops, alpha)
    )
}

fn line_xml(stroke: &StrokePaint, alpha: f32, transform: Matrix, bounds: Rect) -> String {
    let scale = matrix_scale(transform);
    let width = mm_to_emu(stroke.style.width * scale).max(1);
    let cap = match stroke.style.cap {
        LineCap::Round => "rnd",
        LineCap::Square => "sq",
        _ => "flat",
    };
    let mut xml = format!("<a:ln w=\"{width}\" cap=\"{cap}\">");
    xml.push_str(&paint_fill_xml(&stroke.paint, alpha, transform, bounds));
    if stroke.style.dash.is_empty() {
        xml.push_str("<a:prstDash val=\"solid\"/>");
    } else {
        xml.push_str("<a:prstDash val=\"dash\"/>");
    }
    match stroke.style.join {
        LineJoin::Round => xml.push_str("<a:round/>"),
        LineJoin::Bevel => xml.push_str("<a:bevel/>"),
        _ => {
            let limit = (stroke.style.miter_limit.max(1.0) * 100_000.0).round() as i64;
            let _ = write!(xml, "<a:miter lim=\"{limit}\"/>");
        }
    }
    xml.push_str("</a:ln>");
    xml
}

fn color_xml(color: &Rgba, factor: f32) -> String {
    let mut xml = format!(
        "<a:srgbClr val=\"{:02X}{:02X}{:02X}\">",
        color.r, color.g, color.b
    );
    let alpha = (color.a as f32 / 255.0 * factor).clamp(0.0, 1.0);
    if alpha < 0.999_999 {
        let _ = write!(
            xml,
            "<a:alpha val=\"{}\"/>",
            (alpha * 100_000.0).round() as u32
        );
    }
    xml.push_str("</a:srgbClr>");
    xml
}

fn compose_masked_png(asset: &ImageAsset) -> Option<Vec<u8>> {
    const MAX_DECODED_IMAGE_PIXELS: u64 = 100_000_000;
    let mask = asset.mask.as_ref()?;
    let format = if asset.format == ImageFormat::Unknown {
        detect_image_format(&asset.encoded)?
    } else {
        asset.format
    };
    let mask_format = if mask.format == ImageFormat::Unknown {
        detect_image_format(&mask.encoded)?
    } else {
        mask.format
    };
    let mut image = decode_image(format, &asset.encoded, MAX_DECODED_IMAGE_PIXELS).ok()?;
    let mask = decode_image(mask_format, &mask.encoded, MAX_DECODED_IMAGE_PIXELS).ok()?;
    image.apply_mask(&mask).ok()?;
    encode_png(image.width, image.height, &image.rgba)
}

fn rasterize_unsupported_pages(
    document: &FixedDocument,
    dpi: f64,
) -> Result<FixedDocument, PptxError> {
    let mut document = document.clone();
    for (index, page) in document.pages.iter_mut().enumerate() {
        let composed = page.composed_scene();
        if !group_has_unsupported_effects(&composed.root) || group_has_annotations(&composed.root) {
            continue;
        }
        let mut target = RasterTarget::from_size(composed.size, dpi)
            .map_err(|error| PptxError::Image(format!("rasterization failed: {error}")))?;
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&composed, &mut target)
            .map_err(|error| PptxError::Image(format!("rasterization failed: {error}")))?;
        let width = u32::from(target.width());
        let height = u32::from(target.height());
        let png = encode_png(width, height, target.data())
            .ok_or_else(|| PptxError::Image("rasterization PNG encoding failed".to_owned()))?;
        let image = Arc::new(
            ImageAsset::new(ImageFormat::Png, Arc::from(png), width, height)
                .with_id(AssetId::new((1u64 << 62) | index as u64)),
        );
        page.content = ofdbox_folio_ir::Scene {
            size: composed.size,
            root: Group {
                children: vec![Element::Image(ofdbox_folio_ir::ImageElement {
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
    group.clip.is_some()
        || group.mask.is_some()
        || group.blend != BlendMode::Normal
        || group.isolated
        || group.knockout
        || group.tiling.is_some()
        || group.native_fill.is_some()
        || group.shadow.is_some()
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

fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Option<Vec<u8>> {
    let opaque = rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255);
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(if opaque {
            png::ColorType::Rgb
        } else {
            png::ColorType::Rgba
        });
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().ok()?;
        if opaque {
            let rgb = rgba
                .as_chunks::<4>()
                .0
                .iter()
                .flat_map(|pixel| [pixel[0], pixel[1], pixel[2]])
                .collect::<Vec<u8>>();
            writer.write_image_data(&rgb).ok()?;
        } else {
            writer.write_image_data(rgba).ok()?;
        }
    }
    Some(png)
}

fn image_effects_xml(effects: &[ImageEffect]) -> String {
    let mut xml = String::new();
    for effect in effects {
        match effect {
            ImageEffect::Duotone { dark, light } => {
                xml.push_str("<a:duotone>");
                xml.push_str(&color_xml(dark, 1.0));
                xml.push_str(&color_xml(light, 1.0));
                xml.push_str("</a:duotone>");
            }
            ImageEffect::Luminance {
                brightness,
                contrast,
            } => {
                let brightness = (brightness.clamp(-1.0, 1.0) * 100_000.0).round() as i64;
                let contrast = (contrast.clamp(-1.0, 1.0) * 100_000.0).round() as i64;
                let _ = write!(
                    xml,
                    "<a:lum bright=\"{brightness}\" contrast=\"{contrast}\"/>"
                );
            }
            ImageEffect::Grayscale => xml.push_str("<a:grayscl/>"),
            ImageEffect::Threshold { threshold } => {
                let threshold = (threshold.clamp(0.0, 1.0) * 100_000.0).round() as u32;
                let _ = write!(xml, "<a:biLevel thresh=\"{threshold}\"/>");
            }
        }
    }
    xml
}

fn geometry_commands(path: &ofdbox_folio_ir::Path, bounds: Rect) -> Option<String> {
    if path.is_empty() {
        return None;
    }
    let mut xml = String::new();
    let mut current = Point::new(0.0, 0.0);
    let mut subpath_start = current;
    let mut started = false;
    let mut drew = false;
    let point = |p: Point| -> String {
        format!(
            "<a:pt x=\"{}\" y=\"{}\"/>",
            mm_to_emu(p.x - bounds.x),
            mm_to_emu(p.y - bounds.y)
        )
    };
    let ensure_start = |xml: &mut String, started: &mut bool, current: Point| {
        if !*started {
            let _ = write!(
                xml,
                "<a:moveTo><a:pt x=\"{}\" y=\"{}\"/></a:moveTo>",
                mm_to_emu(current.x - bounds.x),
                mm_to_emu(current.y - bounds.y)
            );
            *started = true;
        }
    };
    for segment in path.segments() {
        match *segment {
            PathSegment::MoveTo(to) => {
                let _ = write!(xml, "<a:moveTo>{}</a:moveTo>", point(to));
                current = to;
                subpath_start = to;
                started = true;
            }
            PathSegment::LineTo(to) => {
                ensure_start(&mut xml, &mut started, current);
                let _ = write!(xml, "<a:lnTo>{}</a:lnTo>", point(to));
                current = to;
                drew = true;
            }
            PathSegment::QuadTo(control, to) => {
                ensure_start(&mut xml, &mut started, current);
                let c1 = Point::new(
                    current.x + 2.0 / 3.0 * (control.x - current.x),
                    current.y + 2.0 / 3.0 * (control.y - current.y),
                );
                let c2 = Point::new(
                    to.x + 2.0 / 3.0 * (control.x - to.x),
                    to.y + 2.0 / 3.0 * (control.y - to.y),
                );
                let _ = write!(
                    xml,
                    "<a:cubicBezTo>{}{}{}</a:cubicBezTo>",
                    point(c1),
                    point(c2),
                    point(to)
                );
                current = to;
                drew = true;
            }
            PathSegment::CubicTo(first, second, to) => {
                ensure_start(&mut xml, &mut started, current);
                let _ = write!(
                    xml,
                    "<a:cubicBezTo>{}{}{}</a:cubicBezTo>",
                    point(first),
                    point(second),
                    point(to)
                );
                current = to;
                drew = true;
            }
            PathSegment::ArcTo {
                rx,
                ry,
                rotation,
                large_arc,
                sweep,
                to,
            } => {
                ensure_start(&mut xml, &mut started, current);
                let arc = kurbo::SvgArc {
                    from: kurbo::Point::new(current.x, current.y),
                    to: kurbo::Point::new(to.x, to.y),
                    radii: Vec2::new(rx, ry),
                    x_rotation: rotation,
                    large_arc,
                    sweep,
                };
                if let Some(arc) = kurbo::Arc::from_svg_arc(&arc) {
                    arc.to_cubic_beziers(0.1, |p1, p2, p3| {
                        let _ = write!(
                            xml,
                            "<a:cubicBezTo>{}{}{}</a:cubicBezTo>",
                            point(Point::new(p1.x, p1.y)),
                            point(Point::new(p2.x, p2.y)),
                            point(Point::new(p3.x, p3.y))
                        );
                    });
                } else {
                    let _ = write!(xml, "<a:lnTo>{}</a:lnTo>", point(to));
                }
                current = to;
                drew = true;
            }
            PathSegment::Close => {
                let _ = xml.write_str("<a:close/>");
                current = subpath_start;
                drew = true;
            }
            _ => {}
        }
    }
    drew.then_some(xml)
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read};

    use super::{PptxWriteOptions, write_fixed};

    #[test]
    fn generated_xml_parts_are_well_formed() {
        let bytes = write_fixed(
            &ofdbox_folio_ir::FixedDocument::default(),
            &PptxWriteOptions::default(),
        )
        .expect("write");
        let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).expect("archive");
        let mut checked = 0;
        for index in 0..archive.len() {
            let mut file = archive.by_index(index).expect("part");
            let name = file.name().expect("part name").into_owned();
            if !(name.ends_with(".xml") || name.ends_with(".rels")) {
                continue;
            }
            let mut text = String::new();
            file.read_to_string(&mut text).expect("utf8 XML");
            let mut reader = quick_xml::Reader::from_str(&text);
            loop {
                match reader.read_event() {
                    Ok(quick_xml::events::Event::Eof) => break,
                    Ok(_) => {}
                    Err(error) => panic!("{name} is not well-formed XML: {error}"),
                }
            }
            checked += 1;
        }
        assert!(checked >= 10, "expected the package XML parts");
    }
}
