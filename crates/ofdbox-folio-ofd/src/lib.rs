//! OFD adapter layer for OFDBox Folio.
//!
//! Parses OFD packages into Fixed IR pages, and writes Fixed IR out as OFD packages.
//! `ofdbox_core` types are not exposed publicly.
//!
//! Reading is built on `OfdFile` (container, decryption, entry access) plus folio's own lenient
//! parsing: first parse strictly against the typed model, and on failure normalize the XML and
//! try once more.

#![allow(clippy::too_many_lines)]

mod annotations;
mod attachments;
mod frontend;
mod image;
mod lenient;
mod outline;
mod package;
mod signatures;
mod writer;

use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::io::Cursor;
#[cfg(not(target_arch = "wasm32"))]
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use ofdbox_core::OfdPackage;
use ofdbox_core::model::definition::{StBox, StLoc};
use ofdbox_core::model::document::{Document, PageEntry};
use ofdbox_core::model::page::Page as PageModel;
use ofdbox_core::store::OfdFile;
use ofdbox_folio_ir::{
    AttachmentId, DocumentInfo, DocumentSource, FixedDocument, FontProvider, Metadata, Page,
    PageError, PageInfo, Rect, ResourceStore, Rotation, SignatureInfo, SourceFormat,
};

use crate::package::{Ctx, Loaded, PackageReader};

pub use frontend::{OfdReadOptions, UnsupportedPolicy};
pub use ofdbox_core::{
    ProtectScope, ProviderInfo, SignedValueProducer, SigningContext, SigningReport, SigningRequest,
    StampAppearance,
};
pub use ofdbox_crypto::Sm2SignedDataProducer;
pub use writer::{OfdWriteOptions, UnsupportedGroupPolicy, write_fixed};

/// Signs an existing OFD package with a caller-supplied signature producer.
///
/// This appends a new signature to the package using the same
/// [`SignedValueProducer`] contract as `ofdbox-core`: content files are hashed
/// according to `request`, `Signature.xml`/`Signatures.xml` are added, and a
/// producer such as [`Sm2SignedDataProducer`] creates `SignedValue.dat`.
pub fn sign_package(
    bytes: Vec<u8>,
    request: &SigningRequest<'_>,
    producer: &dyn SignedValueProducer,
) -> Result<Vec<u8>, OfdError> {
    sign_package_with_report(bytes, request, producer).map(|(bytes, _)| bytes)
}

/// Signs an existing OFD package and returns the signing report.
pub fn sign_package_with_report(
    bytes: Vec<u8>,
    request: &SigningRequest<'_>,
    producer: &dyn SignedValueProducer,
) -> Result<(Vec<u8>, SigningReport), OfdError> {
    let mut package = OfdPackage::from_bytes(bytes)?;
    let mut writer = Cursor::new(Vec::new());
    let report = package.sign_package(request, producer, &mut writer)?;
    Ok((writer.into_inner(), report))
}

/// Writes a [`FixedDocument`] and signs the resulting OFD package in one step.
pub fn write_signed_fixed(
    document: &FixedDocument,
    options: &OfdWriteOptions,
    request: &SigningRequest<'_>,
    producer: &dyn SignedValueProducer,
) -> Result<Vec<u8>, OfdError> {
    let bytes = write_fixed(document, options)?;
    sign_package(bytes, request, producer)
}

/// Lenient parsing mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LenientMode {
    /// Strict parsing only.
    Off,
    /// Fall back to lenient parsing when strict parsing fails (default).
    #[default]
    OnFailure,
    /// Normalize every entry before parsing it.
    Always,
}

/// A class of repair performed during lenient parsing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OfdRepair {
    /// Namespace prefix/URI normalization.
    Namespace,
    /// Injected a missing graphic unit/layer ID.
    InjectId,
    /// Injected a missing required attribute.
    InjectAttribute,
    /// Injected a missing required child element.
    InjectChild,
    /// Dropped a graphic unit that cannot be parsed (for example an image with no resource reference).
    DropObject,
    /// Cleaned up numeric separators.
    CleanNumber,
}

/// A single lenient-parsing diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfdDiagnostic {
    /// Entry where the repair happened.
    pub entry: String,
    /// Kind of repair.
    pub repair: OfdRepair,
    /// Developer-facing description.
    pub detail: String,
}

/// Probes whether the bytes are an OFD package.
///
/// Reuses the ZIP reader of `ofdbox-core`, so it tolerates leading bytes, an empty EOCD, and
/// other non-standard packaging commonly seen in real files; pages are not parsed.
pub fn probe(bytes: &[u8]) -> bool {
    OfdPackage::probe(bytes).unwrap_or(false)
}

/// OFD adapter layer error.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum OfdError {
    /// OFD structure could not be read or parsed.
    #[error(transparent)]
    Core(#[from] ofdbox_core::OfdError),
    /// Document structure is not as expected.
    #[error("OFD structure error: {0}")]
    InvalidStructure(String),
    /// A package entry is missing.
    #[error("missing package entry: {0}")]
    MissingEntry(String),
    /// Feature not supported by the current implementation.
    #[error("unsupported OFD feature: {0}")]
    Unsupported(String),
    /// A resource is missing.
    #[error("missing resource: {0}")]
    MissingResource(String),
    /// Image processing failed.
    #[error("image processing failed: {0}")]
    Image(String),
    /// Font processing failed.
    #[error("font processing failed: {0}")]
    Font(String),
    /// I/O error.
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

impl From<OfdError> for PageError {
    fn from(error: OfdError) -> Self {
        match error {
            OfdError::Unsupported(message) => Self::Unsupported(message),
            OfdError::MissingEntry(message) | OfdError::MissingResource(message) => {
                Self::Decode(message)
            }
            other => Self::Decode(other.to_string()),
        }
    }
}

/// OFD document source.
pub struct OfdDocument {
    reader: Rc<PackageReader>,
    document: Loaded<Document>,
    pages: Vec<PageEntry>,
    info: DocumentInfo,
    store: ResourceStore,
    attachments: attachments::OfdAttachments,
    font_cache: HashMap<String, Option<frontend::ResolvedFont>>,
    font_provider: Option<Box<dyn FontProvider>>,
    page_infos: RefCell<Vec<Option<PageInfo>>>,
    options: OfdReadOptions,
}

impl OfdDocument {
    /// Opens an OFD from in-memory bytes.
    pub fn open_bytes(bytes: Vec<u8>, options: OfdReadOptions) -> Result<Self, OfdError> {
        Self::open_bytes_with_fonts(bytes, options, None)
    }

    /// Opens an OFD from in-memory bytes and injects a source for missing fonts.
    pub fn open_bytes_with_fonts(
        bytes: Vec<u8>,
        options: OfdReadOptions,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, OfdError> {
        let file = OfdFile::open_bytes(bytes)?;
        let reader = PackageReader::open(file, &options)?;
        let root = Ctx::root(Rc::clone(&reader));
        let ofd = reader.parse_ofd("OFD.xml")?;
        let signature_index = ofd
            .doc_bodies
            .first()
            .and_then(|body| body.signatures.clone());
        let doc_root = ofd
            .doc_bodies
            .first()
            .map(|body| body.doc_root.clone())
            .ok_or_else(|| OfdError::InvalidStructure("OFD.xml has no DocBody".to_owned()))?;
        let document_entry = root.resolve(&doc_root)?;
        let document_data = reader.parse_document(document_entry.as_str())?;
        let document = Loaded::new(
            document_data,
            Ctx::child(Rc::clone(&reader), &document_entry),
            document_entry,
        );
        let signatures = signatures::read(&root, signature_index.as_ref());
        Self::from_document(reader, document, signatures, options, font_provider)
    }

    /// Opens an OFD from a file.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path(path: impl AsRef<Path>, options: OfdReadOptions) -> Result<Self, OfdError> {
        Self::open_path_with_fonts(path, options, None)
    }

    /// Opens an OFD from a file and injects a source for missing fonts.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path_with_fonts(
        path: impl AsRef<Path>,
        options: OfdReadOptions,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, OfdError> {
        let bytes = std::fs::read(path)?;
        Self::open_bytes_with_fonts(bytes, options, font_provider)
    }

    fn from_document(
        reader: Rc<PackageReader>,
        document: Loaded<Document>,
        signatures: Vec<SignatureInfo>,
        options: OfdReadOptions,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, OfdError> {
        let pages = document.data.pages.pages.clone();
        let page_count = pages.len();
        let attachments = attachments::read(document.context(), &document.data);
        let annotations = annotations::read(&document, &pages);
        let info = DocumentInfo {
            format: SourceFormat::Ofd,
            metadata: Metadata::default(),
            page_count: pages.len(),
            outline: outline::build_outline(&document.data, &pages),
            attachments: attachments.info.clone(),
            form_fields: Vec::new(),
            signatures,
            optional_content_groups: Vec::new(),
            optional_content_configurations: Vec::new(),
            optional_content_properties: ofdbox_folio_ir::OptionalContentProperties::default(),
            annotations,
            acroform: ofdbox_folio_ir::AcroFormInfo::default(),
            output_intents: Vec::new(),
        };
        Ok(Self {
            reader,
            document,
            pages,
            info,
            attachments,
            store: ResourceStore::new(),
            font_cache: HashMap::new(),
            font_provider,
            page_infos: RefCell::new(vec![None; page_count]),
            options,
        })
    }

    /// Number of pages.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Resource store.
    pub fn resources(&self) -> &ResourceStore {
        &self.store
    }

    /// Lenient repairs performed while reading (including those of pages already loaded).
    pub fn diagnostics(&self) -> Vec<OfdDiagnostic> {
        self.reader.diagnostics()
    }

    /// Page size: page Area → template page Area → document PageArea.
    fn page_physical_box(&self, page: &PageEntry) -> Result<Rect, PageError> {
        // Fast path: page sizes are read for every page while opening (document layout needs
        // all of them), and a full typed parse of a multi-megabyte page XML just for the
        // `PhysicalBox` is expensive (newspaper pages are 0.5-2 MB of XML). Scan the raw
        // entry instead and only fall back to the typed parse when the page inherits its
        // area from a template or the document defaults.
        if let Some(physical) = self.raw_page_physical_box(&page.base_loc) {
            let physical = stbox_rect(physical);
            if physical.width > 0.0 && physical.height > 0.0 {
                return Ok(physical);
            }
        }
        let loaded = self
            .document
            .context()
            .load_page(&page.base_loc)
            .map_err(|error| PageError::Decode(error.to_string()))?;
        let physical = loaded
            .data
            .area
            .as_ref()
            .map(|area| area.physical_box)
            .or_else(|| self.template_physical_box(&loaded))
            .unwrap_or(self.document.data.common_data.page_area.physical_box);
        let physical = stbox_rect(physical);
        if physical.width > 0.0 && physical.height > 0.0 {
            Ok(physical)
        } else {
            Ok(Rect::new(0.0, 0.0, 210.0, 297.0))
        }
    }

    /// Scans the raw page XML for the first `PhysicalBox` element value.
    ///
    /// Only the standard child-element form is accepted
    /// (`<ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox>`), matching the typed model, so the
    /// fast path cannot disagree with a later page parse. When the value is missing or
    /// unusable the caller falls back to the typed parser, which also resolves template and
    /// document-level defaults.
    fn raw_page_physical_box(&self, location: &StLoc) -> Option<StBox> {
        let bytes = self.document.context().read_entry(location).ok()?;
        let text = std::str::from_utf8(&bytes).ok()?;
        const NAME: &str = "PhysicalBox";
        let mut from = 0usize;
        while let Some(offset) = text[from..].find(NAME) {
            let at = from + offset + NAME.len();
            from = at;
            let rest = text[at..].trim_start();
            // Attribute form is not part of the typed model; leave it to the parser.
            let Some(rest) = rest.strip_prefix('>') else {
                continue;
            };
            let Some(end) = rest.find('<') else {
                continue;
            };
            let value = &rest[..end];
            let mut parts = value.split_whitespace();
            let (Some(x), Some(y), Some(width), Some(height)) = (
                parts.next().and_then(|part| part.parse::<f64>().ok()),
                parts.next().and_then(|part| part.parse::<f64>().ok()),
                parts.next().and_then(|part| part.parse::<f64>().ok()),
                parts.next().and_then(|part| part.parse::<f64>().ok()),
            ) else {
                continue;
            };
            if [x, y, width, height].iter().all(|value| value.is_finite()) {
                return Some(StBox::new(x, y, width, height));
            }
        }
        None
    }

    /// Size of the first Area declared in a template page referenced by the page.
    fn template_physical_box(&self, page: &Loaded<PageModel>) -> Option<StBox> {
        for reference in &page.data.templates {
            let Some(template) = self
                .document
                .data
                .common_data
                .template_pages
                .iter()
                .find(|template| template.id.0 == reference.template_id.0)
            else {
                continue;
            };
            let Ok(loaded) = self.document.context().load_page(&template.base_loc) else {
                continue;
            };
            if let Some(area) = &loaded.data.area {
                return Some(area.physical_box);
            }
        }
        None
    }
}

impl DocumentSource for OfdDocument {
    fn info(&self) -> &DocumentInfo {
        &self.info
    }

    fn page_info(&self, index: usize) -> Result<PageInfo, PageError> {
        if let Some(info) = self.page_infos.borrow().get(index).cloned().flatten() {
            return Ok(info);
        }
        let page = self.pages.get(index).ok_or(PageError::NotFound(index))?;
        let physical = self.page_physical_box(page)?;
        let info = PageInfo {
            media_box: physical,
            crop_box: physical,
            rotation: Rotation::None,
            label: None,
        };
        if let Some(slot) = self.page_infos.borrow_mut().get_mut(index) {
            *slot = Some(info.clone());
        }
        Ok(info)
    }

    fn load_page(&mut self, index: usize) -> Result<Page, PageError> {
        let entry = self
            .pages
            .get(index)
            .ok_or(PageError::NotFound(index))?
            .clone();
        let loaded = self
            .document
            .context()
            .load_page(&entry.base_loc)
            .map_err(|error| PageError::Decode(error.to_string()))?
            .with_id(entry.id.clone());
        let mut page = frontend::build_page(
            &self.document,
            &loaded,
            index,
            &self.options,
            &mut self.store,
            &mut self.font_cache,
            &mut self.font_provider,
        )
        .map_err(PageError::from)?;
        page.text.page = index;
        Ok(page)
    }

    fn load_attachment(&mut self, id: AttachmentId) -> Result<Arc<[u8]>, PageError> {
        attachments::load(&self.attachments, id).map_err(PageError::from)
    }

    fn font_names(&mut self) -> Result<Vec<String>, PageError> {
        let mut names = BTreeSet::new();
        let common = &self.document.data.common_data;
        for location in common.public_res.iter().chain(common.document_res.iter()) {
            let Ok(res) = self.document.context().load_res(location) else {
                continue;
            };
            let Some(fonts) = res.data.fonts.as_ref() else {
                continue;
            };
            for font in &fonts.fonts {
                for name in [Some(font.font_name.as_str()), font.family_name.as_deref()]
                    .into_iter()
                    .flatten()
                {
                    let name = name.trim();
                    if !name.is_empty() {
                        names.insert(name.to_owned());
                    }
                }
            }
        }
        Ok(names.into_iter().collect())
    }

    fn clear_caches(&mut self) {
        self.font_cache.clear();
        if let Ok(mut infos) = self.page_infos.try_borrow_mut() {
            infos.fill(None);
        }
    }
}

/// `StBox` to a Fixed IR rectangle (origin always at the top-left corner).
fn stbox_rect(value: StBox) -> Rect {
    Rect::new(0.0, 0.0, value.width, value.height)
}

#[cfg(test)]
mod tests {
    use super::{OfdDocument, OfdReadOptions, stbox_rect};
    use ofdbox_core::model::definition::StBox;
    use ofdbox_folio_ir::{DocumentSource, Element, Rect};
    use std::io::{Cursor, Write};

    fn minimal_ofd() -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let entries = [
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>test</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>3</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#,
            ),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Area><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:Area>
  <ofd:Content>
    <ofd:Layer ID="2">
      <ofd:PathObject ID="3" Boundary="10 10 20 20" Fill="true" Stroke="false">
        <ofd:FillColor Value="255 0 0"/>
        <ofd:AbbreviatedData>M 10 10 L 30 10 L 30 30 L 10 30 C</ofd:AbbreviatedData>
      </ofd:PathObject>
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#,
            ),
        ];
        for (name, content) in entries {
            zip.start_file(name, options).expect("zip entry");
            zip.write_all(content.as_bytes()).expect("zip write");
        }
        zip.finish().expect("zip finish").into_inner()
    }

    fn count_elements(children: &[Element]) -> usize {
        children
            .iter()
            .map(|element| match element {
                Element::Group(group) => 1 + count_elements(&group.children),
                _ => 1,
            })
            .sum()
    }

    /// An OFD with one page whose `Content.xml` is supplied by the test.
    fn ofd_with_page(page: &str) -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let entries = [
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>size</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>3</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#,
            ),
            ("Doc_0/Pages/Page_0/Content.xml", page),
        ];
        for (name, content) in entries {
            zip.start_file(name, options).expect("zip entry");
            zip.write_all(content.as_bytes()).expect("zip write");
        }
        zip.finish().expect("zip finish").into_inner()
    }

    #[test]
    fn page_info_reads_declared_size_without_full_page_parse() {
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Area><ofd:PhysicalBox>0 0 50 60</ofd:PhysicalBox></ofd:Area>
  <ofd:Content><ofd:Layer ID="2"/></ofd:Content>
</ofd:Page>"#;
        let mut document =
            OfdDocument::open_bytes(ofd_with_page(page), OfdReadOptions::default()).expect("open");
        let info = document.page_info(0).expect("info");
        assert_eq!(info.media_box, Rect::new(0.0, 0.0, 50.0, 60.0));
        let page = document.load_page(0).expect("page");
        let size = page.display_size();
        assert_eq!((size.width, size.height), (50.0, 60.0));
    }

    #[test]
    fn page_info_reads_default_namespace_size() {
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<Page xmlns="http://www.ofdspec.org/2016">
  <Area><PhysicalBox>0 0 70 80</PhysicalBox></Area>
  <Content><Layer ID="2"/></Content>
</Page>"#;
        let mut document =
            OfdDocument::open_bytes(ofd_with_page(page), OfdReadOptions::default()).expect("open");
        let info = document.page_info(0).expect("info");
        assert_eq!(info.media_box, Rect::new(0.0, 0.0, 70.0, 80.0));
        let page = document.load_page(0).expect("page");
        let size = page.display_size();
        assert_eq!((size.width, size.height), (70.0, 80.0));
    }

    #[test]
    fn page_info_falls_back_to_document_area() {
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content><ofd:Layer ID="2"/></ofd:Content>
</ofd:Page>"#;
        let document =
            OfdDocument::open_bytes(ofd_with_page(page), OfdReadOptions::default()).expect("open");
        let info = document.page_info(0).expect("info");
        assert_eq!(info.media_box, Rect::new(0.0, 0.0, 100.0, 100.0));
    }

    #[test]
    fn converts_physical_box() {
        assert_eq!(
            stbox_rect(StBox::new(0.0, 0.0, 210.0, 297.0)),
            Rect::new(0.0, 0.0, 210.0, 297.0)
        );
    }

    #[test]
    fn reads_minimal_ofd_package() {
        let mut document =
            OfdDocument::open_bytes(minimal_ofd(), OfdReadOptions::default()).expect("open");
        assert_eq!(document.info().page_count, 1);
        let info = document.page_info(0).expect("info");
        assert_eq!(info.media_box, Rect::new(0.0, 0.0, 100.0, 100.0));
        let page = document.load_page(0).expect("page");
        assert_eq!(page.content.size.width, 100.0);
        assert!(count_elements(&page.content.root.children) >= 2);
    }

    /// A two-page OFD with a two-level outline.
    fn ofd_with_outline() -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let page = r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Area><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:Area>
  <ofd:Content><ofd:Layer ID="2"/></ofd:Content>
</ofd:Page>"#;
        let entries = [
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>outline</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>9</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages>
    <ofd:Page ID="101" BaseLoc="Pages/Page_0/Content.xml"/>
    <ofd:Page ID="629" BaseLoc="Pages/Page_1/Content.xml"/>
  </ofd:Pages>
  <ofd:Outlines>
    <ofd:OutlineElem Title="扉页">
      <ofd:Actions><ofd:Action Event="DO"><ofd:Goto><ofd:Dest Type="Fit" PageID="101"/></ofd:Goto></ofd:Action></ofd:Actions>
    </ofd:OutlineElem>
    <ofd:OutlineElem Title="正文">
      <ofd:Actions><ofd:Action Event="DO"><ofd:Goto><ofd:Dest Type="XYZ" PageID="629" Left="12.5" Top="34"/></ofd:Goto></ofd:Action></ofd:Actions>
      <ofd:OutlineElem Title="第一节">
        <ofd:Actions><ofd:Action Event="DO"><ofd:Goto><ofd:Dest Type="Fit" PageID="629"/></ofd:Goto></ofd:Action></ofd:Actions>
      </ofd:OutlineElem>
    </ofd:OutlineElem>
  </ofd:Outlines>
</ofd:Document>"#,
            ),
            ("Doc_0/Pages/Page_0/Content.xml", page),
            ("Doc_0/Pages/Page_1/Content.xml", page),
        ];
        for (name, content) in entries {
            zip.start_file(name, options).expect("zip entry");
            zip.write_all(content.as_bytes()).expect("zip write");
        }
        zip.finish().expect("zip finish").into_inner()
    }

    #[test]
    fn reads_outline_with_nesting() {
        let document =
            OfdDocument::open_bytes(ofd_with_outline(), OfdReadOptions::default()).expect("open");
        let outline = &document.info().outline;
        assert_eq!(outline.len(), 2, "top-level nodes: {outline:?}");
        assert_eq!(outline[0].title, "扉页");
        assert_eq!(outline[0].destination.page, 0);
        assert!(outline[0].children.is_empty());

        let body = &outline[1];
        assert_eq!(body.title, "正文");
        assert_eq!(body.destination.page, 1);
        assert!((body.destination.point.x - 12.5).abs() < 1e-6);
        assert!((body.destination.point.y - 34.0).abs() < 1e-6);
        assert_eq!(body.children.len(), 1);
        assert_eq!(body.children[0].title, "第一节");
        assert_eq!(body.children[0].destination.page, 1);
    }

    #[test]
    fn outline_is_empty_without_outlines() {
        let document =
            OfdDocument::open_bytes(minimal_ofd(), OfdReadOptions::default()).expect("open");
        assert!(document.info().outline.is_empty());
    }

    /// An OFD with a single attachment.
    fn ofd_with_attachment() -> Vec<u8> {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let entries: [(&str, &[u8]); 5] = [
            (
                "OFD.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>attach</ofd:DocID><ofd:Creator>test</ofd:Creator></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
            ),
            (
                "Doc_0/Document.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData>
    <ofd:MaxUnitID>3</ofd:MaxUnitID>
    <ofd:PageArea><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:PageArea>
  </ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
  <ofd:Attachments>Attachments/Attachments.xml</ofd:Attachments>
</ofd:Document>"#,
            ),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Area><ofd:PhysicalBox>0 0 100 100</ofd:PhysicalBox></ofd:Area>
  <ofd:Content><ofd:Layer ID="2"/></ofd:Content>
</ofd:Page>"#,
            ),
            (
                "Doc_0/Attachments/Attachments.xml",
                br#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Attachments xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Attachment ID="1" Name="note.txt" Format="txt" Size="5">
    <ofd:FileLoc>note.txt</ofd:FileLoc>
  </ofd:Attachment>
</ofd:Attachments>"#,
            ),
            ("Doc_0/Attachments/note.txt", b"hello"),
        ];
        for (name, content) in entries {
            zip.start_file(name, options).expect("zip entry");
            zip.write_all(content).expect("zip write");
        }
        zip.finish().expect("zip finish").into_inner()
    }

    #[test]
    fn reads_attachment_list_and_bytes() {
        let mut document =
            OfdDocument::open_bytes(ofd_with_attachment(), OfdReadOptions::default())
                .expect("open");
        let attachments = &document.info().attachments;
        assert_eq!(attachments.len(), 1, "attachments: {attachments:?}");
        assert_eq!(attachments[0].name, "note.txt");
        assert_eq!(attachments[0].format.as_deref(), Some("txt"));
        assert_eq!(attachments[0].size, 5);

        let bytes = document
            .load_attachment(attachments[0].id)
            .expect("load attachment");
        assert_eq!(&bytes[..], b"hello");
    }

    #[test]
    fn attachments_are_empty_without_declaration() {
        let document =
            OfdDocument::open_bytes(minimal_ofd(), OfdReadOptions::default()).expect("open");
        assert!(document.info().attachments.is_empty());
    }

    #[test]
    fn lenient_mode_repairs_missing_required_fields() {
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        let entries = [
            (
                "OFD.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:OFD xmlns:ofd="http://www.ofdspec.org/2016" Version="1.0" DocType="OFD">
  <ofd:DocBody>
    <ofd:DocInfo><ofd:DocID>lenient</ofd:DocID></ofd:DocInfo>
    <ofd:DocRoot>Doc_0/Document.xml</ofd:DocRoot>
  </ofd:DocBody>
</ofd:OFD>"#,
            ),
            (
                "Doc_0/Document.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Document xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:CommonData><ofd:MaxUnitID>3</ofd:MaxUnitID></ofd:CommonData>
  <ofd:Pages><ofd:Page ID="1" BaseLoc="Pages/Page_0/Content.xml"/></ofd:Pages>
</ofd:Document>"#,
            ),
            (
                "Doc_0/Pages/Page_0/Content.xml",
                r#"<?xml version="1.0" encoding="UTF-8"?>
<ofd:Page xmlns:ofd="http://www.ofdspec.org/2016">
  <ofd:Content>
    <ofd:Layer>
      <ofd:PathObject Boundary="0 0 10 10">
        <ofd:AbbreviatedData>M 0 0 L 10 10 C</ofd:AbbreviatedData>
      </ofd:PathObject>
    </ofd:Layer>
  </ofd:Content>
</ofd:Page>"#,
            ),
        ];
        for (name, content) in entries {
            zip.start_file(name, options).expect("zip entry");
            zip.write_all(content.as_bytes()).expect("zip write");
        }
        let bytes = zip.finish().expect("zip finish").into_inner();
        let mut document = OfdDocument::open_bytes(bytes, OfdReadOptions::default()).expect("open");
        let page = document.load_page(0).expect("page");
        assert_eq!(page.content.size.width, 210.0);
        assert!(!document.diagnostics().is_empty());
    }
}
