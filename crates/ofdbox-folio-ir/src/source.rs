//! Reader contracts.
//!
//! Format adapters implement [`DocumentSource`] and load individual pages on
//! demand; the facade layers page caching, search, and selection on top of it.
//! Nothing here contains any format parsing or I/O implementation.

use std::sync::Arc;

use crate::asset::AttachmentId;
use crate::fixed::{FixedDocument, OutlineItem, Page, PageInfo};
use crate::flow::{Attachment, LinkTarget};
use crate::geometry::Rect;
use crate::meta::{AttachmentInfo, DateTime, Metadata};
use crate::paint::Rgba;

/// Source document format.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SourceFormat {
    /// OFD.
    #[default]
    Ofd,
    /// PDF.
    Pdf,
    /// DOCX.
    Docx,
    /// PPTX.
    Pptx,
    /// Markdown.
    Markdown,
    /// LaTeX source.
    Latex,
}

/// Document-level information that can be obtained without loading page content.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DocumentInfo {
    /// Source format.
    pub format: SourceFormat,
    /// Metadata.
    pub metadata: Metadata,
    /// Page count.
    pub page_count: usize,
    /// Outline.
    pub outline: Vec<OutlineItem>,
    /// Attachment metadata.
    pub attachments: Vec<AttachmentInfo>,
    /// AcroForm field metadata.
    pub form_fields: Vec<FormFieldInfo>,
    /// Digital signature metadata.
    pub signatures: Vec<SignatureInfo>,
    /// Optional content group metadata with default visibility.
    pub optional_content_groups: Vec<OptionalContentGroupInfo>,
    /// Alternate optional content configurations (`/OCProperties /Configs`).
    pub optional_content_configurations: Vec<OptionalContentConfigurationInfo>,
    /// Default optional content configuration properties (`/OCProperties /D`).
    pub optional_content_properties: OptionalContentProperties,
    /// Metadata for page annotations.
    pub annotations: Vec<AnnotationInfo>,
    /// AcroForm document-level flags.
    pub acroform: AcroFormInfo,
    /// PDF output intent dictionaries (`/OutputIntents`).
    pub output_intents: Vec<OutputIntentInfo>,
}

/// Metadata for one PDF output intent dictionary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutputIntentInfo {
    /// Output intent subtype (`/S`), such as `GTS_PDFA1`.
    pub subtype: Option<String>,
    /// Output condition identifier (`/OutputConditionIdentifier`).
    pub output_condition_identifier: Option<String>,
    /// Human-readable output condition (`/OutputCondition`).
    pub output_condition: Option<String>,
    /// Registry name (`/RegistryName`).
    pub registry_name: Option<String>,
    /// Additional description (`/Info`).
    pub info: Option<String>,
    /// Decoded destination ICC profile (`/DestOutputProfile`), when present.
    pub profile: Option<Vec<u8>>,
}

/// Document-level AcroForm metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AcroFormInfo {
    /// Whether appearance streams need to be regenerated (`/NeedAppearances`).
    pub need_appearances: bool,
    /// Digital signature flags (`/SigFlags`).
    pub signature_flags: i64,
    /// Whether an XFA form packet is present (`/XFA`).
    pub has_xfa: bool,
    /// Field names in calculation order (`/CO`).
    pub calculation_order: Vec<String>,
    /// Number of embedded certificates in the document security store (`/DSS /Certs`).
    pub dss_certificates: usize,
    /// Number of embedded CRLs in the document security store (`/DSS /CRLs`).
    pub dss_crls: usize,
    /// Number of embedded OCSP responses in the document security store (`/DSS /OCSPs`).
    pub dss_ocsps: usize,
    /// Keys of per-signature VRI entries (`/DSS /VRI`).
    pub vri_keys: Vec<String>,
    /// Parsed per-signature VRI entries, sorted by key.
    pub dss_vri_entries: Vec<DssVriInfo>,
    /// Parsed summaries of certificates embedded in `/DSS /Certs`.
    pub dss_certificate_details: Vec<DssCertificateInfo>,
}

/// Metadata for one signature validation information entry (`/DSS /VRI`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DssVriInfo {
    /// VRI dictionary key (the uppercase signature digest).
    pub key: String,
    /// Validation time string (`/TU`), when present.
    pub timestamp: Option<String>,
    /// Byte ranges of the referenced certificate (`/Cert`).
    pub certificate_ranges: Vec<(usize, usize)>,
    /// Byte ranges of the referenced CRL (`/CRL`).
    pub crl_ranges: Vec<(usize, usize)>,
    /// Byte ranges of the referenced OCSP response (`/OCSP`).
    pub ocsp_ranges: Vec<(usize, usize)>,
}

/// Metadata for one certificate in a document security store.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DssCertificateInfo {
    /// Subject common name, when present.
    pub subject_common_name: Option<String>,
    /// Issuer common name, when present.
    pub issuer_common_name: Option<String>,
    /// Serial number as uppercase hex.
    pub serial_number: Option<String>,
    /// Validity start, when present.
    pub not_before: Option<DateTime>,
    /// Validity end, when present.
    pub not_after: Option<DateTime>,
}

/// Metadata for one page annotation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AnnotationInfo {
    /// Zero-based page index when attached to a page.
    pub page: Option<usize>,
    /// Annotation subtype (`/Subtype`).
    pub subtype: String,
    /// Annotation rectangle in page coordinates.
    pub rect: Rect,
    /// Contents or text (`/Contents`).
    pub contents: Option<String>,
    /// Author or title (`/T`).
    pub author: Option<String>,
    /// Annotation name (`/NM`).
    pub name: Option<String>,
    /// Current appearance state (`/AS`).
    pub appearance_state: Option<String>,
    /// Annotation flags (`/F`).
    pub flags: i64,
    /// Whether the annotation has a normal appearance stream (`/AP /N`).
    pub has_appearance: bool,
    /// Annotation colour (`/C`) converted to RGB.
    pub color: Option<Rgba>,
    /// Constant annotation opacity (`/CA`), clamped to 0..=1.
    pub opacity: Option<f32>,
    /// Modification date (`/M`), when present.
    pub modified_at: Option<DateTime>,
    /// Border width from `/Border`, when present.
    pub border_width: Option<f64>,
    /// Border dash array from `/Border`, when present.
    pub border_dash: Vec<f64>,
    /// Additional-actions dictionary keys (`/AA`), sorted.
    pub additional_actions: Vec<String>,
    /// Annotation actions mapped to their click or additional-action events.
    ///
    /// The event is `A` for the main click action (PDF `/A`, OFD `CLICK`),
    /// otherwise the PDF `/AA` key or OFD action event string. Targets are
    /// mapped to [`LinkTarget`] when the source uses a URI or page destination.
    pub actions: Vec<AnnotationAction>,
    /// Format-specific annotation parameters, sorted by key.
    pub parameters: Vec<(String, AnnotationActionValue)>,
}

/// A PDF value preserved from an annotation action dictionary.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AnnotationActionValue {
    /// PDF text string.
    Text(String),
    /// PDF name.
    Name(String),
    /// PDF number formatted as text.
    Number(String),
    /// PDF boolean.
    Boolean(bool),
    /// PDF null.
    Null,
    /// PDF array.
    Array(Vec<AnnotationActionValue>),
    /// PDF dictionary, sorted by key.
    Dictionary(Vec<(String, AnnotationActionValue)>),
}

/// A mapped annotation action with its trigger event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnnotationAction {
    /// Trigger event: `A` for the main click action, or an `/AA`/OFD event key.
    pub event: String,
    /// Action kind, such as `URI`, `GoTo`, `JavaScript` or `Named` for PDF,
    /// or `Uri`/`Goto` for OFD.
    pub kind: String,
    /// Resolved URI or in-document page target for URI/GoTo actions.
    pub target: Option<LinkTarget>,
    /// Remaining scalar action parameters, sorted by key.
    pub parameters: Vec<(String, AnnotationActionValue)>,
    /// Chained actions from a PDF `/Next` entry.
    pub next: Vec<AnnotationAction>,
}

impl AnnotationInfo {
    /// Whether screen renderers should draw this annotation's appearance.
    ///
    /// The existing annotation flag bits mark invisible, hidden and no-view annotations.
    /// The print flag only controls printing and does not hide the annotation on screen.
    pub fn is_visible_for_rendering(&self) -> bool {
        self.flags & ((1 << 0) | (1 << 1) | (1 << 5)) == 0
    }
}

/// Document-default optional content configuration metadata.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptionalContentProperties {
    /// Groups whose visibility is mutually exclusive (`/RBGroups`), by name.
    pub rbgroups: Vec<Vec<String>>,
    /// Optional content list display mode (`/ListMode`).
    pub list_mode: Option<String>,
}

/// A PDF value preserved from an arbitrary creator-info entry.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OptionalContentUsageValue {
    /// PDF text string.
    Text(String),
    /// PDF name.
    Name(String),
    /// PDF number formatted as text.
    Number(String),
    /// PDF boolean.
    Boolean(bool),
    /// PDF null.
    Null,
    /// PDF array, in document order.
    Array(Vec<OptionalContentUsageValue>),
    /// PDF dictionary, sorted by key.
    Dictionary(Vec<(String, OptionalContentUsageValue)>),
}

/// One optional-content usage dictionary (`/Usage`).
///
/// Each entry corresponds to the common entry of the same PDF name; fields are
/// `None`/empty when the source omitted that usage entry.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OptionalContentUsageInfo {
    /// Application that created the group (`/CreatorInfo /Creator`).
    pub creator: Option<String>,
    /// Content kind in the creator dictionary (`/CreatorInfo /Subtype`).
    pub creator_subtype: Option<String>,
    /// Additional entries from `/CreatorInfo` that are not `Creator` or
    /// `Subtype`, sorted by key. Values may be scalars, arrays or dictionaries.
    pub creator_extra: Vec<(String, OptionalContentUsageValue)>,
    /// Minimum recommended zoom at which the group is on (`/Zoom /min`).
    pub zoom_min: Option<f64>,
    /// Maximum recommended zoom at which the group is on (`/Zoom /max`).
    pub zoom_max: Option<f64>,
    /// Preferred language tag (`/Language /Lang`).
    pub language: Option<String>,
    /// Language preference state (`/Language /Preferred`, `ON` or `OFF`).
    pub language_preferred: Option<String>,
    /// State when exporting to a format without optional content
    /// (`/Export /ExportState`).
    pub export_state: Option<String>,
    /// Content kind for printing (`/Print /Subtype`).
    pub print_subtype: Option<String>,
    /// State when printing (`/Print /PrintState`).
    pub print_state: Option<String>,
    /// State when the document is first viewed (`/View /ViewState`).
    pub view_state: Option<String>,
    /// User kind (`/User /Type`: `Ind`, `Ttl` or `Org`).
    pub user_type: Option<String>,
    /// One or more user names (`/User /Name`).
    pub user_names: Vec<String>,
    /// Page-element kind (`/PageElement /Subtype`).
    pub page_element: Option<String>,
}

/// Metadata for one optional content group.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct OptionalContentGroupInfo {
    /// Display name (`/Name`).
    pub name: String,
    /// Visibility under the default configuration.
    pub visible: bool,
    /// Whether the group is locked (`/OCProperties /Locked`).
    pub locked: bool,
    /// Usage intents (`/Intent`), such as `View` and `Design`.
    pub intents: Vec<String>,
    /// Usage dictionary metadata (`/Usage`).
    pub usage: OptionalContentUsageInfo,
}

/// Metadata for one named optional content configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OptionalContentConfigurationInfo {
    /// Configuration name (`/Name`).
    pub name: Option<String>,
    /// Default state (`/BaseState`).
    pub base_state: Option<String>,
    /// Groups explicitly turned on, by name.
    pub on: Vec<String>,
    /// Groups explicitly turned off, by name.
    pub off: Vec<String>,
    /// Flattened `/Order` display order, by group name.
    pub order: Vec<String>,
    /// Groups locked in this configuration (`/Locked`), by name.
    pub locked: Vec<String>,
    /// Group sets whose visibility is mutually exclusive in this configuration
    /// (`/RBGroups`), by name.
    pub rbgroups: Vec<Vec<String>>,
    /// Optional content list display mode (`/ListMode`) for this configuration.
    pub list_mode: Option<String>,
}

/// Metadata for one AcroForm field.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FormFieldInfo {
    /// Fully qualified field name.
    pub name: String,
    /// PDF field type (`Tx`, `Btn`, `Ch` or `Sig`).
    pub kind: Option<String>,
    /// Textual value when the field carries a scalar value.
    pub value: Option<String>,
    /// Raw field flags (`/Ff`).
    pub flags: i64,
    /// Tooltip text (`/TU`).
    pub tooltip: Option<String>,
    /// Mapping name export key (`/TM`).
    pub mapping_name: Option<String>,
    /// Rich text value (`/RV`).
    pub rich_text: Option<String>,
    /// Rich text default style (`/DS`).
    pub default_style: Option<String>,
    /// Choice options (`/Opt`), using the display value for export/display pairs.
    pub options: Vec<String>,
    /// Choice option export values, parallel to `options`.
    pub option_exports: Vec<String>,
    /// Default field value (`/DV`).
    pub default_value: Option<String>,
    /// Selected choice indices (`/I`).
    pub selected_indices: Vec<i64>,
    /// Default appearance string (`/DA`).
    pub default_appearance: Option<String>,
    /// Quadding/alignment (`/Q`).
    pub quadding: Option<i64>,
    /// Maximum text field length (`/MaxLen`).
    pub max_length: Option<i64>,
    /// Additional-actions dictionary keys (`/AA`), sorted.
    pub additional_actions: Vec<String>,
    /// Widget annotations attached to the field.
    pub widgets: Vec<FormFieldWidgetInfo>,
}

/// Metadata for a form field's widget annotation placement.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FormFieldWidgetInfo {
    /// Zero-based page index when the widget is attached to a page.
    pub page: Option<usize>,
    /// Widget rectangle in page coordinates.
    pub rect: Rect,
    /// Current appearance state (`/AS`).
    pub appearance_state: Option<String>,
    /// Widget rotation in degrees (`/MK /R`).
    pub rotation: i64,
    /// Widget background color (`/MK /BG`), when present.
    pub background_color: Option<Rgba>,
    /// Widget border color (`/MK /BC`), when present.
    pub border_color: Option<Rgba>,
    /// Widget caption text (`/MK /CA`), when present.
    pub caption: Option<String>,
    /// Widget icon name (`/MK /I`), when present.
    pub icon: Option<String>,
    /// Annotation flags (`/F`).
    pub flags: Option<i64>,
}

/// Metadata for one digital signature dictionary.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignatureInfo {
    /// Signer or signature field name, when present.
    pub name: Option<String>,
    /// Signature handler filter.
    pub filter: Option<String>,
    /// Signature sub-filter.
    pub sub_filter: Option<String>,
    /// Signing time string (`M`).
    pub signed_at: Option<String>,
    /// Parsed signing time (`M`) as a PDF date.
    pub signed_at_datetime: Option<DateTime>,
    /// Byte range covered by the signature (`/ByteRange`).
    pub byte_range: Option<[i64; 4]>,
    /// Length of the raw signature contents in bytes.
    pub contents_bytes: usize,
    /// Raw signature contents from `/Contents`.
    pub contents: Vec<u8>,
    /// Raw OFD seal file bytes referenced by `SignedInfo/Seal`, when readable.
    pub seal: Option<Vec<u8>>,
    /// Whether the CMS detached `messageDigest` matches the `/ByteRange` bytes.
    /// `None` means the signature uses an unsupported or malformed CMS encoding.
    pub digest_matches: Option<bool>,
    /// Common name from the first signer certificate, when present.
    pub signer_common_name: Option<String>,
    /// Common name from the first signer certificate's issuer, when present.
    pub signer_issuer_common_name: Option<String>,
    /// Serial number of the first signer certificate as uppercase hex, when present.
    pub signer_serial_number: Option<String>,
    /// Validity start (`notBefore`) of the first signer certificate, when present.
    pub signer_not_before: Option<DateTime>,
    /// Validity end (`notAfter`) of the first signer certificate, when present.
    pub signer_not_after: Option<DateTime>,
    /// Signature algorithm OID of the first signer certificate, when present.
    pub signer_signature_algorithm: Option<String>,
    /// Subject public-key algorithm OID of the first signer certificate, when present.
    pub signer_public_key_algorithm: Option<String>,
    /// Signing time from the CMS signed `signingTime` attribute, when present.
    pub cms_signing_time: Option<DateTime>,
    /// Signature algorithm OID from the CMS SignerInfo, when present.
    pub cms_signature_algorithm: Option<String>,
    /// Whether the CMS RSA PKCS#1 v1.5 signature over signedAttrs verifies against
    /// the matched signer certificate public key.
    pub cms_signature_valid: Option<bool>,
    /// Whether the embedded signer certificate chain verifies to a self-signed root
    /// using RSA PKCS#1 v1.5 signatures.
    pub signer_chain_valid: Option<bool>,
    /// Common names of the matched embedded certificate chain, signer first.
    pub signer_chain_subjects: Vec<String>,
    /// Whether a matching embedded DSS CRL is valid and does not revoke the signer.
    /// `None` means no applicable CRL was supplied.
    pub signer_crl_valid: Option<bool>,
    /// Whether a matching embedded DSS OCSP response reports the signer as good.
    /// `None` means no applicable response was supplied or the status is unknown.
    pub signer_ocsp_valid: Option<bool>,
    /// Reason for signing (`/Reason`).
    pub reason: Option<String>,
    /// Signing location (`/Location`).
    pub location: Option<String>,
    /// Signer contact information (`/ContactInfo`).
    pub contact_info: Option<String>,
    /// Whether the `/ByteRange` covers the whole file except the signature gap.
    pub covers_whole_file: bool,
    /// DocMDP permission level (`/Reference` TransformMethod `DocMDP`, `/P`).
    pub doc_mdp_permission: Option<i64>,
    /// FieldMDP transform parameters (`/Reference` TransformMethod `FieldMDP`).
    pub field_mdp: Option<FieldMdpInfo>,
    /// Format-specific signature attributes, in document order.
    ///
    /// PDF signatures leave this empty. OFD signatures expose the attributes that do not
    /// have format-neutral fields, such as the signature type, provider, references, stamp
    /// annotations and signed-value location. Keys are namespaced (for example
    /// `ofd.provider`).
    pub attributes: Vec<(String, String)>,
}

/// Field-level signature transform parameters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FieldMdpInfo {
    /// `/Action` (`All`, `Include` or `Exclude`).
    pub action: Option<String>,
    /// Field names from `/Fields`.
    pub fields: Vec<String>,
}

/// Size limits for untrusted input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Limits {
    /// Maximum page count.
    pub max_pages: usize,
    /// Maximum bytes of content per page.
    pub max_page_bytes: usize,
    /// Upper bound on total decompressed bytes for the document.
    pub max_total_bytes: u64,
    /// Maximum pixel count for a single image.
    pub max_image_pixels: u64,
    /// Maximum recursion depth for XML/object parsing.
    pub max_recursion_depth: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_pages: 100_000,
            max_page_bytes: 64 * 1024 * 1024,
            max_total_bytes: 4 * 1024 * 1024 * 1024,
            max_image_pixels: 64 * 1024 * 1024,
            max_recursion_depth: 64,
        }
    }
}

/// Page-level errors. A failure on one page should not abort the whole document.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum PageError {
    /// Page index out of bounds.
    #[error("page index out of bounds: {0}")]
    NotFound(usize),
    /// Failed to parse the page.
    #[error("failed to parse page: {0}")]
    Decode(String),
    /// The page contains an unsupported feature.
    #[error("unsupported page feature: {0}")]
    Unsupported(String),
    /// A size limit was exceeded.
    #[error("limit exceeded: {0}")]
    LimitExceeded(String),
    /// Failed to read underlying data.
    #[error("read failed: {0}")]
    Io(String),
}

/// Errors when opening or indexing a document.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum DocumentError {
    /// The document format could not be recognized.
    #[error("unsupported document format")]
    UnsupportedFormat,
    /// The document structure is corrupt.
    #[error("corrupt document: {0}")]
    Corrupt(String),
    /// The document is encrypted and requires a password.
    #[error("document is encrypted and requires a password")]
    PasswordRequired,
    /// Failed to read underlying data.
    #[error("read failed: {0}")]
    Io(String),
    /// A page-level error.
    #[error(transparent)]
    Page(#[from] PageError),
}

/// A document source that provides fixed-layout pages on demand.
///
/// `Send` is currently not required: the package reader in `ofdbox-core` does not
/// yet declare `Send`, and the reader is used within a single thread; the bound
/// can be tightened later.
pub trait DocumentSource {
    /// Document-level information.
    fn info(&self) -> &DocumentInfo;

    /// Page information, without loading page content.
    fn page_info(&self, index: usize) -> Result<PageInfo, PageError>;

    /// Load a single page's content.
    fn load_page(&mut self, index: usize) -> Result<Page, PageError>;

    /// Read attachment bytes.
    fn load_attachment(&mut self, id: AttachmentId) -> Result<std::sync::Arc<[u8]>, PageError>;

    /// Font names declared by the document; returns an empty list if unsupported.
    fn font_names(&mut self) -> Result<Vec<String>, PageError> {
        Ok(Vec::new())
    }

    /// Clear the source's internal caches; called by the reader after fonts or policies change.
    fn clear_caches(&mut self) {}

    /// Copies this source's optional-content metadata into `document`.
    ///
    /// This is a convenience for callers that build a [`FixedDocument`] from a
    /// source (for example while converting a PDF) and want its OCG group
    /// defaults, alternate configurations and properties to travel with it.
    fn import_optional_content_metadata(&self, document: &mut FixedDocument) {
        document.import_optional_content_metadata(self.info());
    }

    /// Copies this source's PDF output intents into `document`.
    fn import_output_intents(&self, document: &mut FixedDocument) {
        document.import_output_intents(self.info());
    }

    /// Copies this source's AcroForm field metadata into `document`.
    fn import_form_metadata(&self, document: &mut FixedDocument) {
        document.import_form_metadata(self.info());
    }

    /// Copies this source's signature metadata into `document`.
    fn import_signatures(&self, document: &mut FixedDocument) {
        document.import_signatures(self.info());
    }

    /// Loads the complete document into a [`FixedDocument`].
    ///
    /// Copies all document-level metadata this source exposes, loads every page and
    /// reads the bytes of every attachment. Page content itself is loaded on demand by
    /// [`load_page`](Self::load_page); this helper is intended for conversions that
    /// need the whole document in memory. The returned document's shared font/image
    /// store is populated from the loaded pages and templates, and page templates are
    /// copied into the document-level template list.
    fn load_fixed_document(&mut self) -> Result<FixedDocument, PageError> {
        let info = self.info().clone();
        let mut document = FixedDocument {
            metadata: info.metadata.clone(),
            pages: Vec::with_capacity(info.page_count),
            outline: info.outline.clone(),
            attachments: Vec::with_capacity(info.attachments.len()),
            form_fields: info.form_fields.clone(),
            acroform: info.acroform.clone(),
            signatures: info.signatures.clone(),
            optional_content_groups: info.optional_content_groups.clone(),
            optional_content_configurations: info.optional_content_configurations.clone(),
            optional_content_properties: info.optional_content_properties.clone(),
            output_intents: info.output_intents.clone(),
            annotations: info.annotations.clone(),
            ..FixedDocument::default()
        };
        for index in 0..info.page_count {
            document.pages.push(self.load_page(index)?);
        }
        for attachment in info.attachments {
            let bytes = self.load_attachment(attachment.id)?;
            document.attachments.push(Attachment {
                info: attachment,
                bytes,
            });
        }
        document.collect_page_resources();
        document.collect_page_templates();
        Ok(document)
    }
}

/// A [`DocumentSource`] backed by an already laid-out [`FixedDocument`].
///
/// This bridges the layout output back into the reader stack, so a document
/// produced from DOCX (or any other Flow IR input) can use the same page cache,
/// selection, search and hit-testing APIs as native OFD/PDF readers.
pub struct FixedDocumentSource {
    document: FixedDocument,
    info: DocumentInfo,
}

impl FixedDocumentSource {
    /// Wrap a laid-out document and record its source format.
    pub fn new(mut document: FixedDocument, format: SourceFormat) -> Self {
        document.collect_page_resources();
        document.collect_page_templates();
        let info = DocumentInfo {
            format,
            metadata: document.metadata.clone(),
            page_count: document.pages.len(),
            outline: document.outline.clone(),
            attachments: document
                .attachments
                .iter()
                .map(|attachment| attachment.info.clone())
                .collect(),
            form_fields: document.form_fields.clone(),
            signatures: document.signatures.clone(),
            optional_content_groups: document.optional_content_groups.clone(),
            optional_content_configurations: document.optional_content_configurations.clone(),
            optional_content_properties: document.optional_content_properties.clone(),
            annotations: document.annotations.clone(),
            acroform: document.acroform.clone(),
            output_intents: document.output_intents.clone(),
        };
        Self { document, info }
    }

    /// Borrow the underlying fixed document.
    pub fn document(&self) -> &FixedDocument {
        &self.document
    }

    /// Consume the source and return the fixed document.
    pub fn into_inner(self) -> FixedDocument {
        self.document
    }
}

impl DocumentSource for FixedDocumentSource {
    fn info(&self) -> &DocumentInfo {
        &self.info
    }

    fn page_info(&self, index: usize) -> Result<PageInfo, PageError> {
        self.document
            .pages
            .get(index)
            .map(|page| page.info.clone())
            .ok_or(PageError::NotFound(index))
    }

    fn load_page(&mut self, index: usize) -> Result<Page, PageError> {
        self.document
            .pages
            .get(index)
            .cloned()
            .ok_or(PageError::NotFound(index))
    }

    fn load_attachment(&mut self, id: AttachmentId) -> Result<Arc<[u8]>, PageError> {
        self.document
            .attachments
            .iter()
            .find(|attachment| attachment.info.id == id)
            .map(|attachment| Arc::clone(&attachment.bytes))
            .ok_or_else(|| PageError::Decode(format!("attachment {} not found", id.get())))
    }

    fn font_names(&mut self) -> Result<Vec<String>, PageError> {
        let mut names: Vec<String> = Vec::new();
        for font in self.document.resources.fonts() {
            for name in [font.font_name.as_deref(), font.family.as_deref()]
                .into_iter()
                .flatten()
            {
                let name = name.trim();
                if !name.is_empty() && !names.iter().any(|known| known == name) {
                    names.push(name.to_owned());
                }
            }
        }
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AcroFormInfo, DocumentError, DocumentSource, FixedDocumentSource, FormFieldInfo, Limits,
        OptionalContentConfigurationInfo, OptionalContentGroupInfo, OutputIntentInfo, PageError,
        SourceFormat,
    };

    #[test]
    fn fixed_source_exposes_optional_content_metadata() {
        let mut document = crate::fixed::FixedDocument::default();
        document
            .optional_content_groups
            .push(OptionalContentGroupInfo {
                name: "Layer".to_owned(),
                visible: false,
                ..OptionalContentGroupInfo::default()
            });
        document
            .optional_content_configurations
            .push(OptionalContentConfigurationInfo {
                name: Some("Default".to_owned()),
                ..OptionalContentConfigurationInfo::default()
            });
        document.optional_content_properties.list_mode = Some("AllPages".to_owned());
        let source = FixedDocumentSource::new(document, SourceFormat::Pdf);
        assert_eq!(source.info().optional_content_groups.len(), 1);
        assert_eq!(source.info().optional_content_groups[0].name, "Layer");
        assert!(!source.info().optional_content_groups[0].visible);
        assert_eq!(source.info().optional_content_configurations.len(), 1);
        assert_eq!(
            source
                .info()
                .optional_content_properties
                .list_mode
                .as_deref(),
            Some("AllPages")
        );
        let mut target = crate::fixed::FixedDocument::default();
        source.import_optional_content_metadata(&mut target);
        assert_eq!(
            target.optional_content_groups,
            source.info().optional_content_groups
        );
        assert_eq!(
            target.optional_content_configurations,
            source.info().optional_content_configurations
        );
        assert_eq!(
            target.optional_content_properties,
            source.info().optional_content_properties
        );
    }

    #[test]
    fn fixed_source_preserves_annotation_metadata_through_conversion() {
        let mut document = crate::fixed::FixedDocument::default();
        document.annotations.push(crate::source::AnnotationInfo {
            subtype: "Square".to_owned(),
            contents: Some("converted".to_owned()),
            ..crate::source::AnnotationInfo::default()
        });
        let mut source = FixedDocumentSource::new(document, SourceFormat::Pdf);
        assert_eq!(source.info().annotations.len(), 1);
        assert_eq!(source.info().annotations[0].subtype, "Square");
        let converted = source.load_fixed_document().expect("fixed document");
        assert_eq!(converted.annotations, source.info().annotations);
    }

    #[test]
    fn fixed_source_imports_output_intents() {
        let mut document = crate::fixed::FixedDocument::default();
        document.output_intents.push(OutputIntentInfo {
            subtype: Some("GTS_PDFA1".to_owned()),
            output_condition_identifier: Some("FOGRA39".to_owned()),
            profile: Some(vec![1, 2, 3, 4]),
            ..OutputIntentInfo::default()
        });
        let source = FixedDocumentSource::new(document, SourceFormat::Pdf);
        assert_eq!(source.info().output_intents.len(), 1);
        assert_eq!(
            source.info().output_intents[0]
                .output_condition_identifier
                .as_deref(),
            Some("FOGRA39")
        );
        let mut target = crate::fixed::FixedDocument::default();
        source.import_output_intents(&mut target);
        assert_eq!(target.output_intents, source.info().output_intents);
    }

    #[test]
    fn fixed_source_imports_form_metadata() {
        let mut document = crate::fixed::FixedDocument::default();
        document.form_fields.push(FormFieldInfo {
            name: "name".to_owned(),
            kind: Some("Tx".to_owned()),
            value: Some("Alice".to_owned()),
            ..FormFieldInfo::default()
        });
        document.acroform = AcroFormInfo {
            need_appearances: true,
            ..AcroFormInfo::default()
        };
        let source = FixedDocumentSource::new(document, SourceFormat::Pdf);
        assert_eq!(source.info().form_fields.len(), 1);
        assert_eq!(source.info().form_fields[0].name, "name");
        assert!(source.info().acroform.need_appearances);
        let mut target = crate::fixed::FixedDocument::default();
        source.import_form_metadata(&mut target);
        assert_eq!(target.form_fields, source.info().form_fields);
        assert_eq!(target.acroform, source.info().acroform);
    }

    #[test]
    fn limits_have_bounded_defaults() {
        let limits = Limits::default();
        assert!(limits.max_pages > 0);
        assert!(limits.max_page_bytes > 0);
        assert!(limits.max_recursion_depth > 0);
    }

    #[test]
    fn default_format_is_ofd() {
        assert_eq!(SourceFormat::default(), SourceFormat::Ofd);
    }

    #[test]
    fn errors_are_page_scoped() {
        let error = DocumentError::from(PageError::NotFound(3));
        assert!(matches!(error, DocumentError::Page(PageError::NotFound(3))));
    }
}
