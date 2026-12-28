//! Default feature-gated `hayro-syntax` PDF source.
//!
//! The lazy page content interpreter converts PDF operators into Fixed IR: paths and
//! line styles, text, images, Form XObjects, nested clipping, shadings, patterns,
//! blend modes, soft masks, knockout transparency groups, annotations, form appearances,
//! AcroForm value fallback and optional content.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use hayro_syntax::Filter;
use hayro_syntax::Pdf;
use hayro_syntax::content::UntypedIter;
use hayro_syntax::object::{Array, Dict, Name, Object, ObjectIdentifier, Stream};
use hayro_syntax::page::Page;
use hayro_syntax::page::Resources;
use hayro_syntax::page::Rotation as HayroRotation;
use hayro_syntax::{DecryptionError, LoadPdfError};
use ofdbox_folio_ir::{
    AssetId, AttachmentId, BlendMode, CcittImage, Clip, Cluster, ColorSource, ColorSourceSpace,
    DateTime, Diagnostic, DiagnosticCode, DocumentInfo, DocumentSource, DssCertificateInfo,
    Element, FillRule, FixedDocument, FontAsset, FontProvider, FontRequest, Glyph, GlyphRun,
    GradientExtend, GradientStop, Group, ImageAsset, ImageColorSpace as IrImageColorSpace,
    ImageElement, ImageFormat, LineCap, LineJoin, LinearGradient, LinkArea, LinkTarget, Matrix,
    MeshFill, MeshPoint, Metadata, NativeFill, OptionalContentElement, Page as FixedPage,
    PageError, PageInfo, Paint, Path, PathElement, Point, RadialGradient, RawImage, Rect, Rgba,
    Rotation, SampledTint, Scene, Severity, SignatureInfo, Size, SoftMask, SoftMaskMode,
    SourceFormat, StrokePaint, StrokeStyle, TextElement, TilingElement,
};

use ttf_parser::Face;

use crate::error::PdfError;

self_cell::self_cell!(
    struct FaceCell {
        owner: Arc<[u8]>,
        #[covariant]
        dependent: Face,
    }
);

const PT_TO_MM: f64 = 25.4 / 72.0;

fn rotation_of(rotation: HayroRotation) -> Rotation {
    match rotation {
        HayroRotation::None => Rotation::None,
        HayroRotation::Horizontal => Rotation::Cw90,
        HayroRotation::Flipped => Rotation::Cw180,
        HayroRotation::FlippedHorizontal => Rotation::Cw270,
    }
}

/// A PDF source backed by hayro-syntax.
pub struct HayroPdfDocument {
    pdf: Pdf,
    info: DocumentInfo,
    attachment_streams: Vec<(AttachmentId, ObjectIdentifier)>,
    hidden_ocgs: Arc<HashSet<ObjectIdentifier>>,
    output_intent: Option<Arc<ColorSpace>>,
    default_hidden_ocgs: Arc<HashSet<ObjectIdentifier>>,
    ocg_config_hidden: HashMap<String, Arc<HashSet<ObjectIdentifier>>>,
    ocg_ids: HashMap<String, ObjectIdentifier>,
    next_asset_id: Cell<u64>,
    font_cache: FontCache,
    font_provider: Option<Box<dyn FontProvider>>,
    dss_chain_certificates: Vec<ParsedCertificate>,
}

type FontCache = RefCell<HashMap<(u32, i32, bool), Arc<LoadedFont>>>;

fn to_folio_datetime(value: &hayro_syntax::object::DateTime) -> DateTime {
    let offset = i16::from(value.utc_offset_hour) * 60
        + if value.utc_offset_hour < 0 {
            -i16::from(value.utc_offset_minute)
        } else {
            i16::from(value.utc_offset_minute)
        };
    DateTime {
        year: i32::from(value.year),
        month: value.month,
        day: value.day,
        hour: value.hour,
        minute: value.minute,
        second: value.second,
        utc_offset_minutes: offset,
    }
}

fn xml_unescape(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
}

fn xmp_element_texts(xmp: &str, tag: &str) -> Vec<String> {
    let mut texts = Vec::new();
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut rest = xmp;
    while let Some(start) = rest.find(&open) {
        let after = &rest[start + open.len()..];
        let Some(gt) = after.find('>') else {
            break;
        };
        if after[..gt].ends_with('/') {
            rest = &after[gt + 1..];
            continue;
        }
        let body_start = &after[gt + 1..];
        let Some(end) = body_start.find(&close) else {
            break;
        };
        let body = &body_start[..end];
        let mut inner = Vec::new();
        let mut inner_rest = body;
        while let Some(li_start) = inner_rest.find("<rdf:li") {
            let li_after = &inner_rest[li_start + 7..];
            let Some(li_gt) = li_after.find('>') else {
                break;
            };
            let li_body = &li_after[li_gt + 1..];
            let Some(li_end) = li_body.find("</rdf:li>") else {
                break;
            };
            let value = xml_unescape(li_body[..li_end].trim());
            if !value.is_empty() {
                inner.push(value);
            }
            inner_rest = &li_body[li_end + 9..];
        }
        if inner.is_empty() {
            let value = xml_unescape(body.trim());
            if !value.is_empty() {
                texts.push(value);
            }
        } else {
            texts.extend(inner);
        }
        rest = &body_start[end + close.len()..];
    }
    if texts.is_empty() {
        for quote in ['"', '\''] {
            let pattern = format!("{tag}={quote}");
            if let Some(start) = xmp.find(&pattern) {
                let after = &xmp[start + pattern.len()..];
                if let Some(end) = after.find(quote) {
                    let value = xml_unescape(&after[..end]);
                    if !value.is_empty() {
                        texts.push(value);
                    }
                }
            }
        }
    }
    texts
}

fn xmp_first(xmp: &str, tag: &str) -> Option<String> {
    xmp_element_texts(xmp, tag).into_iter().next()
}

fn parse_xmp_date(text: &str) -> Option<DateTime> {
    let text = text.trim();
    if text.len() < 19 {
        return None;
    }
    if text.as_bytes().get(4) != Some(&b'-')
        || text.as_bytes().get(7) != Some(&b'-')
        || !matches!(text.as_bytes().get(10), Some(b'T' | b't' | b' '))
        || text.as_bytes().get(13) != Some(&b':')
        || text.as_bytes().get(16) != Some(&b':')
    {
        return None;
    }
    let year: i32 = text.get(0..4)?.parse().ok()?;
    let month: u8 = text.get(5..7)?.parse().ok()?;
    let day: u8 = text.get(8..10)?.parse().ok()?;
    let hour: u8 = text.get(11..13)?.parse().ok()?;
    let minute: u8 = text.get(14..16)?.parse().ok()?;
    let second: u8 = text.get(17..19)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut utc_offset_minutes = 0_i16;
    let remainder = &text[19..];
    if let Some(sign) = remainder.strip_prefix(['+', '-'])
        && sign.len() >= 5
        && sign.as_bytes().get(2) == Some(&b':')
    {
        let hours: i16 = sign.get(0..2)?.parse().ok()?;
        let minutes: i16 = sign.get(3..5)?.parse().ok()?;
        let offset = hours * 60 + minutes;
        utc_offset_minutes = if remainder.starts_with('+') {
            offset
        } else {
            -offset
        };
    }
    Some(DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        utc_offset_minutes,
    })
}

fn apply_xmp_metadata(metadata: &mut Metadata, xmp: &[u8]) {
    let Ok(xmp) = std::str::from_utf8(xmp) else {
        return;
    };
    if metadata.title.is_none() {
        metadata.title = xmp_first(xmp, "dc:title");
    }
    if metadata.author.is_none() {
        let creators = xmp_element_texts(xmp, "dc:creator");
        if !creators.is_empty() {
            metadata.author = Some(creators.join(", "));
        }
    }
    if metadata.subject.is_none() {
        metadata.subject = xmp_first(xmp, "dc:description");
    }
    if metadata.creator.is_none() {
        metadata.creator = xmp_first(xmp, "xmp:CreatorTool");
    }
    if metadata.keywords.is_empty() {
        let subjects = xmp_element_texts(xmp, "dc:subject");
        if !subjects.is_empty() {
            metadata.keywords = subjects;
        } else if let Some(keywords) = xmp_first(xmp, "pdf:Keywords") {
            metadata.keywords = keywords
                .split([';', ','])
                .map(str::trim)
                .filter(|keyword| !keyword.is_empty())
                .map(str::to_owned)
                .collect();
        }
    }
    if metadata.created.is_none() {
        metadata.created = xmp_first(xmp, "xmp:CreateDate")
            .as_deref()
            .and_then(parse_xmp_date);
    }
    if metadata.modified.is_none() {
        metadata.modified = xmp_first(xmp, "xmp:ModifyDate")
            .as_deref()
            .and_then(parse_xmp_date);
    }
    if metadata.language.is_none() {
        metadata.language = xmp_first(xmp, "dc:language");
    }
}

fn pdf_metadata(pdf: &Pdf) -> Metadata {
    let metadata = pdf.metadata();
    let text = |value: &Option<Box<[u8]>>| {
        value
            .as_deref()
            .map(crate::decode_pdf_string)
            .filter(|text| !text.is_empty())
    };
    Metadata {
        title: text(&metadata.title),
        author: text(&metadata.author),
        subject: text(&metadata.subject),
        keywords: text(&metadata.keywords)
            .map(|value| {
                value
                    .split([';', ','])
                    .map(str::trim)
                    .filter(|keyword| !keyword.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        creator: text(&metadata.creator),
        created: metadata.creation_date.as_ref().map(to_folio_datetime),
        modified: metadata.modification_date.as_ref().map(to_folio_datetime),
        language: None,
    }
}

impl HayroPdfDocument {
    /// Opens a PDF from in-memory bytes.
    pub fn open_bytes(bytes: Vec<u8>) -> Result<Self, PdfError> {
        Self::open_bytes_with_fonts(bytes, None)
    }

    /// Opens a PDF from in-memory bytes with an optional fallback font provider.
    pub fn open_bytes_with_fonts(
        bytes: Vec<u8>,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, PdfError> {
        Self::open_bytes_with_fonts_and_password(bytes, font_provider, None)
    }

    /// Opens a PDF from memory with a password and an optional fallback font provider.
    pub fn open_bytes_with_fonts_and_password(
        bytes: Vec<u8>,
        font_provider: Option<Box<dyn FontProvider>>,
        password: Option<&str>,
    ) -> Result<Self, PdfError> {
        let mut document = Self::from_pdf_with_password(Arc::new(bytes), password)?;
        document.font_provider = font_provider;
        Ok(document)
    }

    /// Loads every page and all document-level metadata into a standalone [`FixedDocument`].
    ///
    /// The conversion keeps the page tree, metadata, outline, attachments, form
    /// metadata, signatures, optional-content state, output intents, annotations and
    /// the fonts and images referenced by the loaded pages.
    pub fn load_fixed_document(&mut self) -> Result<FixedDocument, PageError> {
        <Self as DocumentSource>::load_fixed_document(self)
    }

    /// Opens a PDF by memory-mapping the file.
    ///
    /// The mapping is read-only; the OS faults in only the pages that the lazy
    /// parser touches, so the whole file does not become private process memory.
    #[allow(unsafe_code)]
    pub fn open_mmap(path: impl AsRef<std::path::Path>) -> Result<Self, PdfError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: the mapping is read-only and the file is kept open for the map
        // lifetime. The document contract requires the file not to be mutated
        // while it is open; all PDF readers assume stable input bytes anyway.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        Self::from_pdf(Arc::new(mmap))
    }

    /// Opens a PDF by memory-mapping the file with an optional fallback font provider.
    ///
    /// The mapped path is the fast one, and it used to skip the provider: every document
    /// opened by path silently lost the fonts that are not embedded.
    pub fn open_mmap_with_fonts(
        path: impl AsRef<std::path::Path>,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, PdfError> {
        let mut document = Self::open_mmap(path)?;
        document.font_provider = font_provider;
        Ok(document)
    }

    /// Opens a PDF by memory-mapping the file with a password and a fallback font provider.
    #[allow(unsafe_code)]
    pub fn open_mmap_with_fonts_and_password(
        path: impl AsRef<std::path::Path>,
        font_provider: Option<Box<dyn FontProvider>>,
        password: Option<&str>,
    ) -> Result<Self, PdfError> {
        let file = std::fs::File::open(path)?;
        // SAFETY: the mapping is read-only and the file is kept open for the map lifetime.
        let mmap = unsafe { memmap2::Mmap::map(&file)? };
        let mut document = Self::from_pdf_with_password(Arc::new(mmap), password)?;
        document.font_provider = font_provider;
        Ok(document)
    }

    fn from_pdf<T: AsRef<[u8]> + Send + Sync + 'static>(data: Arc<T>) -> Result<Self, PdfError> {
        Self::from_pdf_with_password(data, None)
    }

    /// Parses a document, unlocking it with `password` when it is encrypted.
    fn from_pdf_with_password<T: AsRef<[u8]> + Send + Sync + 'static>(
        data: Arc<T>,
        password: Option<&str>,
    ) -> Result<Self, PdfError> {
        // hayro can decrypt; the empty password it uses by default only opens documents that
        // have no user password at all.
        let pdf =
            Pdf::new_with_password(data, password.unwrap_or_default()).map_err(
                |error| match error {
                    LoadPdfError::Decryption(DecryptionError::PasswordProtected) => {
                        if password.is_some() {
                            PdfError::PasswordIncorrect
                        } else {
                            PdfError::PasswordRequired
                        }
                    }
                    LoadPdfError::Decryption(other) => {
                        PdfError::Parse(format!("hayro-syntax: decryption failed: {other:?}"))
                    }
                    LoadPdfError::Invalid => {
                        PdfError::Parse("hayro-syntax: invalid PDF".to_owned())
                    }
                },
            )?;
        let mut catalog = crate::hayro_catalog::read(&pdf);
        let mut metadata = pdf_metadata(&pdf);
        if let Some(xmp) = catalog.xmp_metadata.as_deref() {
            apply_xmp_metadata(&mut metadata, xmp);
        }
        if let Some(language) = catalog.language.clone() {
            metadata.language = Some(language);
        }
        let dss_chain_certificates = parse_certificate_streams(&catalog.dss_certificate_ders);
        let dss_crls = parse_crl_streams(&catalog.dss_crl_ders);
        let dss_ocsps = parse_ocsp_streams(&catalog.dss_ocsp_ders);
        let mut signatures = catalog.signatures;
        for signature in &mut signatures {
            signature.digest_matches = verify_signature_digest(pdf.data().as_ref(), signature);
            if let Some(certificate) =
                cms_signer_certificate_with_extra(&signature.contents, &dss_chain_certificates)
            {
                let cms_key = signature_public_key(
                    certificate.rsa_modulus.as_deref(),
                    certificate.rsa_exponent.as_deref(),
                    certificate.p256_public_key.as_deref(),
                );
                signature.signer_common_name = certificate.common_name;
                signature.signer_issuer_common_name = certificate.issuer_common_name;
                signature.signer_serial_number = certificate.serial_number;
                signature.signer_not_before = certificate.not_before;
                signature.signer_not_after = certificate.not_after;
                signature.signer_signature_algorithm = certificate.signature_algorithm;
                signature.signer_public_key_algorithm = certificate.public_key_algorithm;
                if let Some(key) = cms_key {
                    signature.cms_signature_valid = cms_signature_valid_with_key(
                        &signature.contents,
                        pdf.data().as_ref(),
                        signature.byte_range,
                        &key,
                    );
                }
            }
            if let Some((signing_time, signature_algorithm)) =
                cms_signer_info_details(&signature.contents)
            {
                signature.cms_signing_time = signing_time;
                signature.cms_signature_algorithm = signature_algorithm;
            }
            let signing_time = signature.cms_signing_time.or(signature.signed_at_datetime);
            signature.signer_chain_valid = cms_certificate_chain_valid(
                &signature.contents,
                signing_time,
                &dss_chain_certificates,
            );
            signature.signer_chain_subjects =
                cms_chain_subjects(&signature.contents, &dss_chain_certificates);
            signature.signer_crl_valid = signature_crl_valid(
                &signature.contents,
                &dss_chain_certificates,
                &dss_crls,
                signing_time,
            );
            signature.signer_ocsp_valid = signature_ocsp_valid(
                &signature.contents,
                &dss_chain_certificates,
                &dss_ocsps,
                signing_time,
            );
        }
        let dss_certificate_details = catalog
            .dss_certificate_ders
            .iter()
            .filter_map(|der| parse_certificate_summary(der))
            .collect();
        catalog.acroform.dss_certificate_details = dss_certificate_details;
        let output_intent = catalog
            .output_intents
            .first()
            .and_then(|intent| intent.profile.as_deref())
            .and_then(icc_color_space_bytes)
            .map(Arc::new);
        let info = DocumentInfo {
            format: SourceFormat::Pdf,
            metadata,
            page_count: pdf.pages().len(),
            outline: catalog.outline,
            attachments: catalog.attachments,
            form_fields: catalog.form_fields,
            signatures,
            optional_content_groups: catalog.optional_content_groups,
            optional_content_configurations: catalog.optional_content_configurations,
            optional_content_properties: catalog.optional_content_properties,
            annotations: catalog.annotations,
            acroform: catalog.acroform,
            output_intents: catalog.output_intents,
        };
        let default_hidden_ocgs = Arc::new(catalog.hidden_ocgs);
        let ocg_config_hidden = catalog
            .ocg_config_hidden
            .into_iter()
            .map(|(name, hidden)| (name, Arc::new(hidden)))
            .collect();
        Ok(Self {
            pdf,
            info,
            attachment_streams: catalog.attachment_streams,
            hidden_ocgs: Arc::clone(&default_hidden_ocgs),
            output_intent,
            default_hidden_ocgs,
            ocg_config_hidden,
            ocg_ids: catalog.ocg_ids,
            next_asset_id: Cell::new(0),
            font_cache: RefCell::new(HashMap::new()),
            font_provider: None,
            dss_chain_certificates,
        })
    }

    /// Verifies each signature's certificate chain against caller-supplied trust anchors.
    ///
    /// Each anchor entry may hold one or more concatenated DER X.509 certificates. Returns
    /// `None` for signatures whose CMS is malformed, has no matching signer certificate,
    /// uses an unsupported algorithm, or lacks a checkable validation time; an empty
    /// anchor list yields `None` entries.
    pub fn signature_chain_valid_with_trust_anchors(
        &self,
        trust_anchors: &[Vec<u8>],
    ) -> Vec<Option<bool>> {
        let anchors = parse_certificate_streams(trust_anchors);
        if anchors.is_empty() {
            return vec![None; self.info.signatures.len()];
        }
        self.info
            .signatures
            .iter()
            .map(|signature| {
                let at = signature.cms_signing_time.or(signature.signed_at_datetime);
                cms_certificate_chain_valid_with_anchors(
                    &signature.contents,
                    at,
                    &self.dss_chain_certificates,
                    &anchors,
                )
            })
            .collect()
    }

    /// Selects the default OCG configuration (`None`) or one named `/Configs`
    /// configuration, returning `false` when the requested name is unknown.
    pub fn select_optional_content_configuration(&mut self, name: Option<&str>) -> bool {
        match name {
            None => {
                self.hidden_ocgs = Arc::clone(&self.default_hidden_ocgs);
                true
            }
            Some(name) => match self.ocg_config_hidden.get(name) {
                Some(hidden) => {
                    self.hidden_ocgs = Arc::clone(hidden);
                    true
                }
                None => false,
            },
        }
    }

    /// Toggles one optional content group by display name for subsequently loaded
    /// pages, returning `false` when no group has that name.
    pub fn set_optional_content_group_visibility(&mut self, name: &str, visible: bool) -> bool {
        let Some(&id) = self.ocg_ids.get(name) else {
            return false;
        };
        let mut hidden = (*self.hidden_ocgs).clone();
        if visible {
            hidden.remove(&id);
        } else {
            hidden.insert(id);
        }
        self.hidden_ocgs = Arc::new(hidden);
        if let Some(group) = self
            .info
            .optional_content_groups
            .iter_mut()
            .find(|group| group.name == name)
        {
            group.visible = visible;
        }
        true
    }

    fn page(&self, index: usize) -> Result<&Page<'_>, PdfError> {
        self.pdf
            .pages()
            .get(index)
            .ok_or(PdfError::InvalidPage(index))
    }
}

fn field_value_state(annotation: &Dict<'_>) -> Option<Vec<u8>> {
    let mut current = annotation.clone();
    for _ in 0..16 {
        if let Some(value) = current.get::<Object<'_>>(b"V") {
            return match value {
                Object::Name(name) => Some(name.as_ref().to_vec()),
                Object::String(name) => Some(name.as_bytes().to_vec()),
                _ => None,
            };
        }
        let parent = current.get::<Dict<'_>>(b"Parent")?;
        current = parent;
    }
    None
}

fn inherited_field_object<'a>(annotation: &Dict<'a>, key: &[u8]) -> Option<Object<'a>> {
    let mut current = annotation.clone();
    for _ in 0..16 {
        if let Some(value) = current.get::<Object<'a>>(key) {
            return Some(value);
        }
        current = current.get::<Dict<'a>>(b"Parent")?;
    }
    None
}

fn inherited_field_dict<'a>(annotation: &Dict<'a>, key: &[u8]) -> Option<Dict<'a>> {
    let mut current = annotation.clone();
    for _ in 0..16 {
        if let Some(value) = current.get::<Dict<'a>>(key) {
            return Some(value);
        }
        current = current.get::<Dict<'a>>(b"Parent")?;
    }
    None
}

fn inherited_field_text(annotation: &Dict<'_>, key: &[u8]) -> Option<String> {
    inherited_field_object(annotation, key)
        .and_then(|object| crate::hayro_catalog::pdf_object_text(&object))
}

struct FallbackAppearance {
    font_name: String,
    font_size: f64,
    color: [f64; 3],
}

fn parse_fallback_number(token: &str) -> Option<f64> {
    token.parse::<f64>().ok().filter(|value| value.is_finite())
}

fn parse_fallback_appearance(value: Option<&str>) -> FallbackAppearance {
    let mut appearance = FallbackAppearance {
        font_name: "Helv".to_owned(),
        font_size: 12.0,
        color: [0.0, 0.0, 0.0],
    };
    let Some(value) = value else {
        return appearance;
    };
    let tokens: Vec<&str> = value.split_ascii_whitespace().collect();
    for index in 0..tokens.len() {
        match tokens[index] {
            "Tf" if index >= 2 => {
                let name = tokens[index - 2].trim_start_matches('/');
                if !name.is_empty() {
                    appearance.font_name = name.to_owned();
                }
                if let Some(size) = parse_fallback_number(tokens[index - 1])
                    && size > 0.0
                {
                    appearance.font_size = size;
                }
            }
            "g" if index >= 1 => {
                if let Some(gray) = parse_fallback_number(tokens[index - 1]) {
                    appearance.color = [gray, gray, gray];
                }
            }
            "rg" if index >= 3 => {
                if let (Some(r), Some(g), Some(b)) = (
                    parse_fallback_number(tokens[index - 3]),
                    parse_fallback_number(tokens[index - 2]),
                    parse_fallback_number(tokens[index - 1]),
                ) {
                    appearance.color = [r, g, b];
                }
            }
            "k" if index >= 4 => {
                if let (Some(c), Some(m), Some(y), Some(k)) = (
                    parse_fallback_number(tokens[index - 4]),
                    parse_fallback_number(tokens[index - 3]),
                    parse_fallback_number(tokens[index - 2]),
                    parse_fallback_number(tokens[index - 1]),
                ) {
                    appearance.color = [
                        (1.0 - c) * (1.0 - k),
                        (1.0 - m) * (1.0 - k),
                        (1.0 - y) * (1.0 - k),
                    ];
                }
            }
            _ => {}
        }
    }
    appearance
}

fn parse_fallback_color(array: &Array<'_>) -> Option<[f64; 3]> {
    let values: Vec<f64> = array
        .iter::<Object<'_>>()
        .filter_map(|object| number_of(&object))
        .collect();
    match values.as_slice() {
        [gray] => Some([*gray, *gray, *gray]),
        [r, g, b] => Some([*r, *g, *b]),
        [c, m, y, k] => Some([
            (1.0 - c) * (1.0 - k),
            (1.0 - m) * (1.0 - k),
            (1.0 - y) * (1.0 - k),
        ]),
        _ => None,
    }
}

fn encode_winansi(text: &str) -> Vec<u8> {
    use crate::glyph_names::BaseEncoding;
    let mut bytes = Vec::with_capacity(text.len());
    for character in text.chars() {
        if let Some(code) = (0..=255_u8)
            .find(|code| BaseEncoding::WinAnsi.code_to_unicode(*code) == Some(character))
        {
            bytes.push(code);
        } else {
            bytes.push(b'?');
        }
    }
    bytes
}

fn pdf_literal_string(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('(');
    for &byte in bytes {
        match byte {
            b'(' | b')' | b'\\' => {
                out.push('\\');
                out.push(byte as char);
            }
            b'\n' => out.push_str("\\n"),
            b'\r' => out.push_str("\\r"),
            b'\t' => out.push_str("\\t"),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push_str(&format!("\\{byte:03o}")),
        }
    }
    out.push(')');
    out
}

fn encode_fallback_text(line: &str, font: Option<&LoadedFont>) -> String {
    if let Some(font) = font
        && font.identity
    {
        let mut reverse = HashMap::new();
        for (&code, segment) in &font.to_unicode {
            for character in segment.chars() {
                reverse.entry(character).or_insert(code);
            }
        }
        let mut encoded = String::from("<");
        for character in line.chars() {
            let code = reverse.get(&character).copied().unwrap_or(0) & 0xFFFF;
            encoded.push_str(&format!("{code:04X}"));
        }
        encoded.push('>');
        encoded
    } else {
        pdf_literal_string(&encode_winansi(line))
    }
}

fn format_pdf_number(value: f64) -> String {
    if value == 0.0 {
        return "0".to_owned();
    }
    let mut text = format!("{value:.4}");
    while text.contains('.') && text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    text
}

#[allow(clippy::too_many_arguments)]
fn render_widget_value_fallback(
    annotation: &Dict<'_>,
    acroform: Option<&Dict<'_>>,
    page: &Page<'_>,
    page_root: Matrix,
    output_intent: Option<Arc<ColorSpace>>,
    scene: &mut Scene,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    hidden_ocgs: &Arc<HashSet<ObjectIdentifier>>,
) -> bool {
    let Some(rect) = annotation.get::<Array<'_>>(b"Rect").map(|array| {
        array
            .iter::<Object<'_>>()
            .filter_map(|object| number_of(&object))
            .collect::<Vec<_>>()
    }) else {
        return false;
    };
    if rect.len() < 4 {
        return false;
    }
    let (rx0, rx1) = (rect[0].min(rect[2]), rect[0].max(rect[2]));
    let (ry0, ry1) = (rect[1].min(rect[3]), rect[1].max(rect[3]));
    let width = rx1 - rx0;
    let height = ry1 - ry0;
    if width <= 1.0e-6 || height <= 1.0e-6 {
        return false;
    }
    let kind = inherited_field_text(annotation, b"FT").unwrap_or_default();
    if !matches!(kind.as_str(), "Tx" | "Ch" | "Btn") {
        return false;
    }
    let flags = inherited_field_object(annotation, b"Ff")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as i64;
    let quadding = inherited_field_object(annotation, b"Q")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as i64;
    let appearance = parse_fallback_appearance(inherited_field_text(annotation, b"DA").as_deref());
    let value = if kind == "Btn" {
        let state = annotation
            .get::<Name<'_>>(b"AS")
            .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned())
            .or_else(|| inherited_field_text(annotation, b"V"));
        match state {
            Some(state) if state != "Off" && !state.is_empty() => Some("X".to_owned()),
            _ => None,
        }
    } else {
        let text = inherited_field_text(annotation, b"V")
            .or_else(|| inherited_field_text(annotation, b"DV"))
            .unwrap_or_default();
        if text.is_empty() {
            None
        } else if flags & (1 << 13) != 0 {
            Some(
                text.chars()
                    .map(|character| {
                        if character.is_whitespace() {
                            character
                        } else {
                            '*'
                        }
                    })
                    .collect(),
            )
        } else {
            Some(text)
        }
    };
    let mk = annotation.get::<Dict<'_>>(b"MK");
    let background = mk
        .as_ref()
        .and_then(|mk| mk.get::<Array<'_>>(b"BG"))
        .and_then(|array| parse_fallback_color(&array));
    let border_color = mk
        .as_ref()
        .and_then(|mk| mk.get::<Array<'_>>(b"BC"))
        .and_then(|array| parse_fallback_color(&array));
    let mut border_width = annotation
        .get::<Dict<'_>>(b"BS")
        .and_then(|bs| bs.get::<Object<'_>>(b"W"))
        .and_then(|object| number_of(&object))
        .unwrap_or_else(|| {
            annotation
                .get::<Array<'_>>(b"Border")
                .and_then(|array| array.iter::<Object<'_>>().next())
                .and_then(|object| number_of(&object))
                .unwrap_or(0.0)
        });
    if border_color.is_some() && border_width <= 0.0 {
        border_width = 1.0;
    }
    let mut resources = inherited_field_dict(annotation, b"DR")
        .or_else(|| acroform.and_then(|form| form.get::<Dict<'_>>(b"DR")))
        .map(Resources::new)
        .unwrap_or_else(|| page.resources().clone());
    let mut font_name = appearance.font_name.clone();
    let mut has_font = resources.fonts.contains_key(font_name.as_bytes());
    if !has_font {
        if let Some(name) = resources.fonts.keys().next() {
            font_name = String::from_utf8_lossy(name.as_ref()).into_owned();
            has_font = true;
        } else {
            let page_resources = page.resources().clone();
            let first_name = page_resources
                .fonts
                .keys()
                .next()
                .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned());
            if page_resources.fonts.contains_key(font_name.as_bytes()) {
                resources = page_resources;
                has_font = true;
            } else if let Some(name) = first_name {
                font_name = name;
                resources = page_resources;
                has_font = true;
            }
        }
    }
    let loaded_font = if has_font {
        let name = Name::new_unescaped(font_name.as_bytes());
        load_font(
            &resources.fonts,
            &name,
            next_asset_id,
            font_cache,
            font_provider,
        )
    } else {
        None
    };
    let mut content = String::new();
    if let Some([r, g, b]) = background {
        content.push_str(&format!(
            "{} {} {} rg 0 0 {} {} re f\n",
            format_pdf_number(r),
            format_pdf_number(g),
            format_pdf_number(b),
            format_pdf_number(width),
            format_pdf_number(height)
        ));
    }
    if let (Some([r, g, b]), true) = (border_color, border_width > 0.0) {
        content.push_str(&format!(
            "{} {} {} RG {} w 0 0 {} {} re S\n",
            format_pdf_number(r),
            format_pdf_number(g),
            format_pdf_number(b),
            format_pdf_number(border_width),
            format_pdf_number(width),
            format_pdf_number(height)
        ));
    }
    if let Some(text) = value.as_ref()
        && loaded_font.is_some()
    {
        let lines: Vec<&str> = text.split('\n').collect();
        let character_count = text.chars().count().max(1) as f64;
        let mut font_size = appearance.font_size;
        if font_size <= 0.0 {
            let by_height = height * 0.75 / lines.len().max(1) as f64;
            let by_width = width * 0.9 / (character_count * 0.5);
            font_size = by_height.min(by_width).clamp(4.0, 72.0);
        }
        let margin = 1.5_f64;
        let line_height = font_size * 1.2;
        let single_y = ((height - font_size) / 2.0).max(0.0) + font_size * 0.2;
        let multiline_y = height - margin - font_size * 0.8;
        let base_y = if lines.len() == 1 {
            single_y
        } else {
            multiline_y
        };
        for (line_index, line) in lines.iter().enumerate() {
            if line.is_empty() {
                continue;
            }
            let count = line.chars().count().max(1) as f64;
            let estimate = count * font_size * 0.5;
            let x = match quadding {
                1 => ((width - estimate) / 2.0).max(margin),
                2 => (width - margin - estimate).max(margin),
                _ => margin,
            };
            let y = base_y - line_index as f64 * line_height;
            if y < -font_size {
                break;
            }
            content.push_str(&format!(
                "BT /{} {} Tf {} {} {} rg 1 0 0 1 {} {} Tm {} Tj ET\n",
                font_name,
                format_pdf_number(font_size),
                format_pdf_number(appearance.color[0]),
                format_pdf_number(appearance.color[1]),
                format_pdf_number(appearance.color[2]),
                format_pdf_number(x),
                format_pdf_number(y),
                encode_fallback_text(line, loaded_font.as_deref())
            ));
        }
    }
    if content.is_empty() {
        return false;
    }
    let wrapped = format!(
        "q\n0 0 {} {} re W n\n{}Q\n",
        format_pdf_number(width),
        format_pdf_number(height),
        content
    );
    let rotation_degrees = annotation
        .get::<Dict<'_>>(b"MK")
        .and_then(|characteristics| characteristics.get::<Object<'_>>(b"R"))
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as i64;
    let normalized_rotation = rotation_degrees.rem_euclid(360);
    let rotation = if normalized_rotation == 0 {
        Matrix::IDENTITY
    } else {
        let center_x = (rx0 + rx1) / 2.0;
        let center_y = (ry0 + ry1) / 2.0;
        Matrix::translate(-center_x, -center_y)
            .then(Matrix::rotate((normalized_rotation as f64).to_radians()))
            .then(Matrix::translate(center_x, center_y))
    };
    let form_transform = Matrix::translate(rx0, ry0).then(rotation);
    let mut state = State {
        page_root,
        hidden_ocgs: Arc::clone(hidden_ocgs),
        output_intent,
        ctm: form_transform,
        ..State::default()
    };
    let mut clip = Path::new();
    clip.move_to(Point::new(rx0, ry0));
    clip.line_to(Point::new(rx1, ry0));
    clip.line_to(Point::new(rx1, ry1));
    clip.line_to(Point::new(rx0, ry1));
    clip.close();
    state.clips.push(Arc::new(Clip {
        path: Arc::new(clip),
        rule: FillRule::NonZero,
    }));
    let opacity = annotation
        .get::<Object<'_>>(b"CA")
        .and_then(|object| number_of(&object))
        .map(|value| value.clamp(0.0, 1.0) as f32)
        .unwrap_or(1.0);
    if opacity < 1.0 {
        let mut appearance_scene = Scene {
            size: scene.size,
            root: Group::default(),
            diagnostics: Vec::new(),
        };
        execute(
            wrapped.as_bytes(),
            &resources,
            &mut state,
            &mut appearance_scene,
            fonts,
            next_asset_id,
            font_cache,
            font_provider,
            1,
        );
        scene.diagnostics.append(&mut appearance_scene.diagnostics);
        if !appearance_scene.root.children.is_empty() {
            scene.root.children.push(Element::Group(Group {
                opacity,
                children: appearance_scene.root.children,
                ..Group::default()
            }));
        }
    } else {
        execute(
            wrapped.as_bytes(),
            &resources,
            &mut state,
            scene,
            fonts,
            next_asset_id,
            font_cache,
            font_provider,
            1,
        );
    }
    true
}

#[allow(clippy::too_many_arguments)]
fn render_annotations(
    pdf: &Pdf,
    page: &Page<'_>,
    page_root: Matrix,
    output_intent: Option<Arc<ColorSpace>>,
    scene: &mut Scene,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    hidden_ocgs: &Arc<HashSet<ObjectIdentifier>>,
) {
    let Some(annotations) = page.raw().get::<Array<'_>>(b"Annots") else {
        return;
    };
    let acroform = crate::hayro_catalog::root_catalog(pdf)
        .and_then(|catalog| catalog.get::<Dict<'_>>(b"AcroForm"));
    let need_appearances = acroform.as_ref().is_some_and(|form| {
        matches!(
            form.get::<Object<'_>>(b"NeedAppearances"),
            Some(Object::Boolean(true))
        )
    });
    for annotation in annotations.iter::<Dict<'_>>() {
        let subtype = annotation.get::<Name<'_>>(b"Subtype");
        if subtype
            .as_ref()
            .is_some_and(|subtype| subtype.as_ref() == b"Popup")
        {
            continue;
        }
        let flags = annotation
            .get::<Object<'_>>(b"F")
            .and_then(|object| number_of(&object))
            .unwrap_or(0.0) as i64;
        if flags & (1 | 2 | 32) != 0 {
            continue;
        }
        if let Some(optional_content) = annotation.get::<Dict<'_>>(b"OC")
            && ocg_dict_hidden(&optional_content, hidden_ocgs, 0)
        {
            continue;
        }
        let is_widget = subtype
            .as_ref()
            .is_some_and(|subtype| subtype.as_ref() == b"Widget");
        let is_text_widget = is_widget
            && matches!(
                inherited_field_text(&annotation, b"FT").as_deref(),
                Some("Tx" | "Ch" | "Btn")
            );
        let has_appearance = annotation.get::<Dict<'_>>(b"AP").is_some_and(|appearance| {
            matches!(
                appearance.get::<Object<'_>>(b"N"),
                Some(Object::Stream(_) | Object::Dict(_))
            )
        });
        if is_text_widget && (need_appearances || !has_appearance) {
            let _ = render_widget_value_fallback(
                &annotation,
                acroform.as_ref(),
                page,
                page_root,
                output_intent.clone(),
                scene,
                fonts,
                next_asset_id,
                font_cache,
                font_provider,
                hidden_ocgs,
            );
            continue;
        }
        let Some(appearance) = annotation.get::<Dict<'_>>(b"AP") else {
            continue;
        };
        let stream = match appearance.get::<Object<'_>>(b"N") {
            Some(Object::Stream(stream)) => stream,
            Some(Object::Dict(states)) => {
                let state = annotation
                    .get::<Name<'_>>(b"AS")
                    .map(|name| name.as_ref().to_vec())
                    .or_else(|| field_value_state(&annotation));
                let Some(state) = state else {
                    continue;
                };
                let Some(stream) = states
                    .get::<Stream<'_>>(state.as_slice())
                    .or_else(|| states.get::<Stream<'_>>(b"Off"))
                else {
                    continue;
                };
                stream
            }
            _ => continue,
        };
        let rect: Vec<f64> = annotation
            .get::<Array<'_>>(b"Rect")
            .map(|array| {
                array
                    .iter::<Object<'_>>()
                    .filter_map(|object| number_of(&object))
                    .collect()
            })
            .unwrap_or_default();
        let bbox: Vec<f64> = stream
            .dict()
            .get::<Array<'_>>(b"BBox")
            .map(|array| {
                array
                    .iter::<Object<'_>>()
                    .filter_map(|object| number_of(&object))
                    .collect()
            })
            .unwrap_or_default();
        if rect.len() < 4 || bbox.len() < 4 {
            continue;
        }
        let (rx0, rx1) = (rect[0].min(rect[2]), rect[0].max(rect[2]));
        let (ry0, ry1) = (rect[1].min(rect[3]), rect[1].max(rect[3]));
        let matrix = matrix_from_dict(stream.dict(), b"Matrix");
        let mut min_x = f64::INFINITY;
        let mut min_y = f64::INFINITY;
        let mut max_x = f64::NEG_INFINITY;
        let mut max_y = f64::NEG_INFINITY;
        for (x, y) in [
            (bbox[0], bbox[1]),
            (bbox[2], bbox[1]),
            (bbox[2], bbox[3]),
            (bbox[0], bbox[3]),
        ] {
            let point = matrix.transform_point(Point::new(x, y));
            min_x = min_x.min(point.x);
            min_y = min_y.min(point.y);
            max_x = max_x.max(point.x);
            max_y = max_y.max(point.y);
        }
        let width = max_x - min_x;
        let height = max_y - min_y;
        let sx = if width > 1.0e-9 {
            (rx1 - rx0) / width
        } else {
            1.0
        };
        let sy = if height > 1.0e-9 {
            (ry1 - ry0) / height
        } else {
            1.0
        };
        let placement = Matrix::new(sx, 0.0, 0.0, sy, rx0 - min_x * sx, ry0 - min_y * sy);
        let rotation_degrees = annotation
            .get::<Dict<'_>>(b"MK")
            .and_then(|characteristics| characteristics.get::<Object<'_>>(b"R"))
            .and_then(|object| number_of(&object))
            .unwrap_or(0.0) as i64;
        let normalized_rotation = rotation_degrees.rem_euclid(360);
        let rotation = if normalized_rotation == 0 {
            Matrix::IDENTITY
        } else {
            let center_x = (rx0 + rx1) / 2.0;
            let center_y = (ry0 + ry1) / 2.0;
            Matrix::translate(-center_x, -center_y)
                .then(Matrix::rotate((normalized_rotation as f64).to_radians()))
                .then(Matrix::translate(center_x, center_y))
        };
        let form_transform = matrix.then(placement).then(rotation);
        let form_resources = stream
            .dict()
            .get::<Dict<'_>>(b"Resources")
            .map(Resources::new)
            .unwrap_or_else(|| page.resources().clone());
        let mut state = State {
            page_root,
            hidden_ocgs: Arc::clone(hidden_ocgs),
            output_intent: output_intent.clone(),
            ctm: form_transform,
            ..State::default()
        };
        let mut clip = Path::new();
        clip.move_to(Point::new(rx0, ry0));
        clip.line_to(Point::new(rx1, ry0));
        clip.line_to(Point::new(rx1, ry1));
        clip.line_to(Point::new(rx0, ry1));
        clip.close();
        state.clips.push(Arc::new(Clip {
            path: Arc::new(clip),
            rule: FillRule::NonZero,
        }));
        let (bx0, bx1) = (bbox[0].min(bbox[2]), bbox[0].max(bbox[2]));
        let (by0, by1) = (bbox[1].min(bbox[3]), bbox[1].max(bbox[3]));
        let mut bbox_clip = Path::new();
        for (index, (x, y)) in [(bx0, by0), (bx1, by0), (bx1, by1), (bx0, by1)]
            .into_iter()
            .enumerate()
        {
            let point = form_transform.transform_point(Point::new(x, y));
            let point = Point::new(point.x, point.y);
            if index == 0 {
                bbox_clip.move_to(point);
            } else {
                bbox_clip.line_to(point);
            }
        }
        bbox_clip.close();
        state.clips.push(Arc::new(Clip {
            path: Arc::new(bbox_clip),
            rule: FillRule::NonZero,
        }));
        if let Ok(data) = stream.decoded_data() {
            let opacity = annotation
                .get::<Object<'_>>(b"CA")
                .and_then(|object| number_of(&object))
                .map(|value| value.clamp(0.0, 1.0) as f32)
                .unwrap_or(1.0);
            if opacity < 1.0 {
                let mut appearance_scene = Scene {
                    size: scene.size,
                    root: Group::default(),
                    diagnostics: Vec::new(),
                };
                execute(
                    &data,
                    &form_resources,
                    &mut state,
                    &mut appearance_scene,
                    fonts,
                    next_asset_id,
                    font_cache,
                    font_provider,
                    1,
                );
                scene.diagnostics.append(&mut appearance_scene.diagnostics);
                if !appearance_scene.root.children.is_empty() {
                    scene.root.children.push(Element::Group(Group {
                        opacity,
                        children: appearance_scene.root.children,
                        ..Group::default()
                    }));
                }
            } else {
                execute(
                    &data,
                    &form_resources,
                    &mut state,
                    scene,
                    fonts,
                    next_asset_id,
                    font_cache,
                    font_provider,
                    1,
                );
            }
        }
    }
}

fn pdf_links(page: &Page<'_>, transform: Matrix, pdf: &Pdf) -> Vec<LinkArea> {
    let Some(annotations) = page.raw().get::<Array<'_>>(b"Annots") else {
        return Vec::new();
    };
    let mut links = Vec::new();
    for annotation in annotations.iter::<Dict<'_>>() {
        let subtype = annotation.get::<Name<'_>>(b"Subtype");
        if !subtype.is_some_and(|subtype| subtype.as_ref() == b"Link") {
            continue;
        }
        let Some(rect) = annotation.get::<Array<'_>>(b"Rect") else {
            continue;
        };
        let values: Vec<f64> = rect
            .iter::<Object<'_>>()
            .filter_map(|object| number_of(&object))
            .collect();
        if values.len() < 4 {
            continue;
        }
        let target = annotation
            .get::<Dict<'_>>(b"A")
            .filter(|action| {
                action
                    .get::<Name<'_>>(b"S")
                    .is_some_and(|kind| kind.as_ref() == b"URI")
            })
            .and_then(|action| match action.get::<Object<'_>>(b"URI") {
                Some(Object::String(uri)) => {
                    let uri = String::from_utf8_lossy(uri.as_bytes()).into_owned();
                    (!uri.is_empty()).then_some(LinkTarget::Uri(uri))
                }
                _ => None,
            })
            .or_else(|| {
                crate::hayro_catalog::link_destination(pdf, &annotation)
                    .map(|destination| LinkTarget::Page(destination.page))
            });
        let Some(target) = target else {
            continue;
        };
        let quad_points: Vec<f64> = annotation
            .get::<Array<'_>>(b"QuadPoints")
            .map(|array| {
                array
                    .iter::<Object<'_>>()
                    .filter_map(|object| number_of(&object))
                    .collect()
            })
            .unwrap_or_default();
        let mut emitted = false;
        let (quads, _) = quad_points.as_chunks::<8>();
        for quad in quads {
            let xs = [quad[0], quad[2], quad[4], quad[6]];
            let ys = [quad[1], quad[3], quad[5], quad[7]];
            let x0 = xs.iter().copied().fold(f64::INFINITY, f64::min);
            let x1 = xs.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            let y0 = ys.iter().copied().fold(f64::INFINITY, f64::min);
            let y1 = ys.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            if x0.is_finite() && x1.is_finite() && y0.is_finite() && y1.is_finite() {
                let rect = transform.transform_rect(Rect::new(x0, y0, x1 - x0, y1 - y0));
                links.push(LinkArea {
                    rect,
                    target: target.clone(),
                });
                emitted = true;
            }
        }
        if !emitted {
            let x0 = values[0].min(values[2]);
            let y0 = values[1].min(values[3]);
            let x1 = values[0].max(values[2]);
            let y1 = values[1].max(values[3]);
            let rect = transform.transform_rect(Rect::new(x0, y0, x1 - x0, y1 - y0));
            links.push(LinkArea { rect, target });
        }
    }
    links
}

fn page_user_unit(page: &Page<'_>) -> f64 {
    page.raw()
        .get::<Object<'_>>(b"UserUnit")
        .and_then(|object| number_of(&object))
        .filter(|value| value.is_finite() && *value > 0.0)
        .unwrap_or(1.0)
}

impl DocumentSource for HayroPdfDocument {
    fn info(&self) -> &DocumentInfo {
        &self.info
    }

    fn page_info(&self, index: usize) -> Result<PageInfo, PageError> {
        let page = self.page(index)?;
        let crop = page.intersected_crop_box();
        let media = page.media_box();
        let scale = page_user_unit(page) * PT_TO_MM;
        Ok(PageInfo {
            media_box: Rect::new(
                media.x0 * scale,
                media.y0 * scale,
                (media.x1 - media.x0) * scale,
                (media.y1 - media.y0) * scale,
            ),
            crop_box: Rect::new(
                crop.x0 * scale,
                crop.y0 * scale,
                (crop.x1 - crop.x0) * scale,
                (crop.y1 - crop.y0) * scale,
            ),
            rotation: rotation_of(page.rotation()),
            label: crate::hayro_catalog::page_label(&self.pdf, index),
        })
    }

    fn load_page(&mut self, index: usize) -> Result<FixedPage, PageError> {
        let Self {
            pdf,
            next_asset_id,
            font_cache,
            font_provider,
            hidden_ocgs,
            output_intent,
            ..
        } = self;
        let page = pdf.pages().get(index).ok_or(PdfError::InvalidPage(index))?;
        let crop = page.intersected_crop_box();
        let (render_width, render_height) = page.render_dimensions();
        let initial = page.initial_transform(true).as_coeffs();
        let user_unit = page_user_unit(page);
        let scale = user_unit * PT_TO_MM;
        // `initial_transform` maps PDF points to display points; apply it first,
        // then convert to millimetres. Scaling before the transform would leave
        // the page translation in points (e.g. 3.84mm instead of 1.35mm).
        let root = Matrix::new(
            initial[0], initial[1], initial[2], initial[3], initial[4], initial[5],
        )
        .then(Matrix::scale(scale, scale));
        let mut scene = Scene {
            size: Size::new(
                f64::from(render_width) * scale,
                f64::from(render_height) * scale,
            ),
            root: Group::new(root),
            diagnostics: Vec::new(),
        };
        let mut state = State {
            page_root: root,
            hidden_ocgs: Arc::clone(hidden_ocgs),
            output_intent: output_intent.clone(),
            ..State::default()
        };
        let mut fonts = HashMap::new();
        if let Some(data) = page.page_stream() {
            execute(
                data,
                page.resources(),
                &mut state,
                &mut scene,
                &mut fonts,
                next_asset_id,
                font_cache,
                font_provider,
                0,
            );
        }
        render_annotations(
            pdf,
            page,
            root,
            output_intent.clone(),
            &mut scene,
            &mut fonts,
            next_asset_id,
            font_cache,
            font_provider,
            hidden_ocgs,
        );
        let media = page.media_box();
        let info = PageInfo {
            media_box: Rect::new(
                media.x0 * scale,
                media.y0 * scale,
                (media.x1 - media.x0) * scale,
                (media.y1 - media.y0) * scale,
            ),
            crop_box: Rect::new(
                crop.x0 * scale,
                crop.y0 * scale,
                (crop.x1 - crop.x0) * scale,
                (crop.y1 - crop.y0) * scale,
            ),
            rotation: rotation_of(page.rotation()),
            label: crate::hayro_catalog::page_label(pdf, index),
        };
        let text = crate::text_layer::build_text_layer(&scene, index);
        let links = pdf_links(page, root, pdf);
        let mut page = FixedPage::new(info, scene);
        page.text = text;
        page.links = links;
        Ok(page)
    }

    fn load_attachment(&mut self, id: AttachmentId) -> Result<Arc<[u8]>, PageError> {
        let stream_id = self
            .attachment_streams
            .iter()
            .find_map(|(attachment, stream)| (*attachment == id).then_some(*stream))
            .ok_or_else(|| PageError::Decode(format!("attachment not found: {}", id.get())))?;
        let stream = self
            .pdf
            .xref()
            .get::<Stream<'_>>(stream_id)
            .ok_or_else(|| {
                PageError::Decode(format!("attachment stream not found: {}", id.get()))
            })?;
        let bytes = stream
            .decoded()
            .map_or_else(|_| stream.raw_data().into_owned(), |data| data.into_owned());
        Ok(Arc::from(bytes))
    }
}

#[derive(Clone, Copy)]
struct CidWidthRange {
    start: u32,
    end: u32,
    width: f64,
}

#[derive(Clone, Copy)]
struct CidVerticalRange {
    start: u32,
    end: u32,
    w1y: f64,
    v_x: Option<f64>,
    v_y: Option<f64>,
}

struct LoadedFont {
    asset: Arc<FontAsset>,
    face: FaceCell,
    identity: bool,
    cid_to_gid: Option<Vec<u16>>,
    /// Default `/DW` width for CID fonts, in thousandths of an em.
    cid_default_width: f64,
    /// `/W` horizontal width ranges for CID fonts.
    cid_width_ranges: Vec<CidWidthRange>,
    /// `true` for vertical Type0 writing (`Identity-V` or CMap `/WMode 1`).
    vertical: bool,
    /// Default `/DW2` metrics: `(v_y, w1y)`, in thousandths of an em.
    default_vertical: (f64, f64),
    /// `/W2` vertical metric ranges.
    vertical_ranges: Vec<CidVerticalRange>,
    /// Text for a character code. A code can stand for more than one character: a ligature
    /// such as "ff" is a single glyph whose ToUnicode entry is the expanded spelling.
    to_unicode: HashMap<u32, String>,
    /// `/Widths` of a simple font, in thousandths of an em.
    widths: Option<Vec<f64>>,
    /// `/FirstChar`, the code the first `/Widths` entry belongs to.
    first_char: u32,
    /// Character-to-glyph built from the font's glyph names; a wrapped CFF has no
    /// usable `cmap`, but its glyph names still identify the character.
    unicode_to_gid: HashMap<u32, u16>,
    /// Code to glyph index from a wrapped CFF encoding. A bare CFF carries its own encoding,
    /// which is the only way to reach a glyph that no single character can name (a ligature).
    code_to_gid: HashMap<u8, u16>,
    /// Code to glyph index through the glyph names the font's `/Encoding` declares.
    ///
    /// A subset program often carries no `cmap`, and its glyph names are the only link from a
    /// character code to a glyph. Those names also survive the switch to a substitute face,
    /// where the same name is the right glyph of the substitute.
    name_to_gid: HashMap<u32, u16>,
}

impl LoadedFont {
    /// Advance width declared by the PDF, in thousandths of an em.
    ///
    /// A substitute face has its own metrics, so the declared widths keep the line
    /// layout of the original document even when the glyph shapes differ.
    fn declared_width(&self, code: u32) -> Option<f64> {
        if self.identity {
            return Some(
                self.cid_width_ranges
                    .iter()
                    .rev()
                    .find(|range| code >= range.start && code <= range.end)
                    .map(|range| range.width)
                    .unwrap_or(self.cid_default_width),
            );
        }
        let index = code.checked_sub(self.first_char)? as usize;
        self.widths
            .as_ref()?
            .get(index)
            .copied()
            .filter(|width| *width > 0.0)
    }

    /// Returns `(w1y, v_x, v_y)` vertical metrics in thousandths of an em.
    fn vertical_metrics(&self, code: u32, horizontal_width: f64) -> (f64, f64, f64) {
        let (default_v_y, default_w1y) = self.default_vertical;
        let range = self
            .vertical_ranges
            .iter()
            .rev()
            .find(|range| code >= range.start && code <= range.end)
            .copied();
        match range {
            Some(range) => (
                range.w1y,
                range.v_x.unwrap_or(horizontal_width / 2.0),
                range.v_y.unwrap_or(default_v_y),
            ),
            None => (default_w1y, horizontal_width / 2.0, default_v_y),
        }
    }

    fn glyph_id(&self, code: u32) -> u32 {
        if self.identity {
            self.cid_to_gid
                .as_ref()
                .and_then(|map| map.get(code as usize).copied())
                .map(u32::from)
                .unwrap_or(code)
        } else {
            self.code_to_gid
                .get(&(code as u8))
                .copied()
                .map(u32::from)
                .unwrap_or(code)
        }
    }
}

#[derive(Clone)]
struct TilingTemplate {
    children: Vec<Element>,
    transform: Matrix,
    bbox: Option<[f64; 4]>,
    bbox_clip: Option<Arc<Clip>>,
    cell_width: f64,
    cell_height: f64,
    tiling_type: u8,
    isolated: bool,
}

#[derive(Clone)]
enum PatternPaint {
    Tiling(Arc<Group>),
    TilingPattern(Arc<TilingTemplate>),
    Shading {
        paint: Paint,
        path: Arc<Path>,
        transform: Matrix,
        clip: Option<Arc<Clip>>,
    },
}

#[derive(Clone)]
struct Type3Font {
    name: Vec<u8>,
    char_procs: HashMap<u32, Arc<[u8]>>,
    widths: Option<Vec<f64>>,
    fallback_widths: HashMap<u32, f64>,
    bboxes: HashMap<u32, [f64; 4]>,
    first_char: u32,
    font_matrix: Matrix,
}

#[derive(Clone)]
struct State {
    ctm: Matrix,
    /// Page root transform from PDF user space to scene millimetres.
    page_root: Matrix,
    font: Option<Arc<LoadedFont>>,
    type3_font: Option<Arc<Type3Font>>,
    /// Name of the font the last `Tf` selected, for diagnostics.
    font_name: Option<String>,
    font_size: f64,
    horizontal_scale: f64,
    leading: f64,
    char_spacing: f64,
    word_spacing: f64,
    text_matrix: Matrix,
    line_matrix: Matrix,
    fill: Rgba,
    stroke: Rgba,
    line_width: f64,
    line_cap: LineCap,
    line_join: LineJoin,
    line_dash: Vec<f64>,
    line_dash_offset: f64,
    line_miter_limit: f64,
    fill_alpha: f32,
    stroke_alpha: f32,
    /// Active clipping paths, in paint coordinates; every `W`/`W*` appends one
    /// and the nested groups intersect them.
    clips: Vec<Arc<Clip>>,
    /// Selected fill pattern paint, applied to the next fill path.
    fill_pattern: Option<PatternPaint>,
    /// Selected stroke pattern paint, applied to the next stroked path.
    stroke_pattern: Option<PatternPaint>,
    /// ExtGState blend mode for subsequently painted elements.
    blend: BlendMode,
    /// ExtGState /SMask for subsequently painted elements.
    soft_mask: Option<Arc<SoftMask>>,
    /// PDF text render mode (`Tr`).
    text_render_mode: u8,
    /// PDF text rise (`Ts`), kept in text-space units.
    rise: f64,
    /// One diagnostic per page when a text rendering mode also requests a glyph clip.
    text_clip_warned: bool,
    /// One diagnostic per page when an ExtGState /SMask is encountered.
    smask_warned: bool,
    /// Optional content groups hidden by the catalog default configuration.
    hidden_ocgs: Arc<HashSet<ObjectIdentifier>>,
    /// Document output intent profile for device colour conversion.
    output_intent: Option<Arc<ColorSpace>>,
    /// Current fill colour space (0 = device gray, 1 = RGB, 3 = RGB blend, 4 = CMYK,
    /// plus the tint transform of a Separation space).
    fill_space: ColorSpace,
    stroke_space: ColorSpace,
    fill_source_space: Option<ColorSourceSpace>,
    stroke_source_space: Option<ColorSourceSpace>,
}

/// Tone reproduction curve for a calibrated or ICC colour space.
#[derive(Clone, Debug)]
enum ToneCurve {
    Gamma(f64),
    Table(Arc<[f64]>),
    Parametric { kind: u8, params: [f64; 7] },
}

impl ToneCurve {
    fn decode(&self, value: f64) -> f64 {
        let value = value.clamp(0.0, 1.0);
        match self {
            Self::Gamma(gamma) => {
                if (*gamma - 1.0).abs() < 1.0e-12 {
                    value
                } else {
                    value.powf(*gamma)
                }
            }
            Self::Table(table) => {
                if table.len() < 2 {
                    return value;
                }
                let position = value * (table.len() - 1) as f64;
                let index = (position.floor() as usize).min(table.len() - 2);
                let fraction = position - index as f64;
                table[index] + (table[index + 1] - table[index]) * fraction
            }
            Self::Parametric { kind, params } => {
                let g = params[0];
                match kind {
                    0 => value.powf(g),
                    1 => {
                        let threshold = -params[2] / params[1];
                        if value >= threshold {
                            (params[1] * value + params[2]).max(0.0).powf(g)
                        } else {
                            0.0
                        }
                    }
                    2 => {
                        let threshold = -params[2] / params[1];
                        if value >= threshold {
                            (params[1] * value + params[2]).max(0.0).powf(g) + params[3]
                        } else {
                            params[3]
                        }
                    }
                    3 => {
                        if value >= params[4] {
                            (params[1] * value + params[2]).max(0.0).powf(g)
                        } else {
                            params[3] * value
                        }
                    }
                    4 => {
                        if value >= params[4] {
                            (params[1] * value + params[2]).max(0.0).powf(g) + params[5]
                        } else {
                            params[3] * value + params[6]
                        }
                    }
                    _ => value,
                }
            }
        }
    }
}

/// The colour space a fill or stroke currently uses.
#[derive(Clone, Debug, Default)]
enum ColorSpace {
    #[default]
    Gray,
    Rgb,
    Cmyk,
    /// CalGray or an ICC matrix/TRC gray profile.
    CalGray {
        white: [f64; 3],
        curve: ToneCurve,
    },
    /// CalRGB or an ICC matrix/TRC RGB profile.
    CalRgb {
        white: [f64; 3],
        curves: [ToneCurve; 3],
        matrix: [f64; 9],
    },
    /// CIE L*a*b* with PDF white point and component range.
    Lab {
        white: [f64; 3],
        range: [f64; 6],
    },
    /// Indexed colour lookup into a base colour space.
    Indexed {
        base: Box<ColorSpace>,
        hival: u32,
        lookup: Arc<[u8]>,
    },
    /// Pattern colour space; an optional base space serves uncolored patterns.
    Pattern {
        base: Option<Box<ColorSpace>>,
    },
    /// A Separation (spot) colour: the tint reaches the alternate space through a
    /// function, sampled once into a lookup table.
    Separation {
        samples: Vec<Vec<f64>>,
        alternate: Box<ColorSpace>,
    },
    /// Multi-component DeviceN using a PostScript calculator tint transform.
    DeviceN {
        components: usize,
        alternate: Box<ColorSpace>,
        program: Arc<[u8]>,
    },
    /// Multi-component DeviceN using a Type 0 sampled tint transform.
    DeviceNSampled {
        components: usize,
        alternate: Box<ColorSpace>,
        sampled: Arc<SampledFunction>,
    },
    /// ICC profile using a LUT-based A2B0 transform (Clut8/Clut16).
    IccLut {
        components: usize,
        lut: Arc<IccLut>,
    },
}

#[derive(Clone, Debug)]
struct IccLut {
    inputs: usize,
    outputs: usize,
    grid: usize,
    matrix: Option<[f64; 9]>,
    matrix_after_clut: bool,
    input_tables: Vec<Vec<f64>>,
    middle_tables: Option<Vec<Vec<f64>>>,
    clut: Option<Vec<f64>>,
    output_tables: Vec<Vec<f64>>,
    xyz_scale: f64,
    pcs_lab: bool,
}

impl ColorSpace {
    fn components(&self) -> usize {
        match self {
            Self::Gray | Self::Separation { .. } | Self::Pattern { .. } | Self::CalGray { .. } => 1,
            Self::Rgb | Self::Lab { .. } | Self::CalRgb { .. } => 3,
            Self::Cmyk => 4,
            Self::Indexed { .. } => 1,
            Self::DeviceN { components, .. }
            | Self::DeviceNSampled { components, .. }
            | Self::IccLut { components, .. } => *components,
        }
    }
}

impl Default for State {
    fn default() -> Self {
        Self {
            ctm: Matrix::IDENTITY,
            page_root: Matrix::IDENTITY,
            font: None,
            type3_font: None,
            font_name: None,
            font_size: 0.0,
            horizontal_scale: 1.0,
            leading: 0.0,
            char_spacing: 0.0,
            word_spacing: 0.0,
            text_matrix: Matrix::IDENTITY,
            line_matrix: Matrix::IDENTITY,
            fill: Rgba::BLACK,
            stroke: Rgba::BLACK,
            line_width: 1.0,
            line_cap: LineCap::Butt,
            line_join: LineJoin::Miter,
            line_dash: Vec::new(),
            line_dash_offset: 0.0,
            line_miter_limit: 10.0,
            fill_alpha: 1.0,
            stroke_alpha: 1.0,
            clips: Vec::new(),
            fill_pattern: None,
            stroke_pattern: None,
            blend: BlendMode::Normal,
            soft_mask: None,
            text_render_mode: 0,
            rise: 0.0,
            text_clip_warned: false,
            smask_warned: false,
            hidden_ocgs: Arc::new(HashSet::new()),
            output_intent: None,
            fill_space: ColorSpace::default(),
            stroke_space: ColorSpace::default(),
            fill_source_space: None,
            stroke_source_space: None,
        }
    }
}

/// Resolves a colour space name from the resources into something `sc`/`scn` can use.
fn color_space(spaces: &Dict<'_>, name: &[u8]) -> ColorSpace {
    match spaces.get::<Object<'_>>(name) {
        Some(object) => color_space_from_object(&object),
        None => color_space_from_name(name),
    }
}

fn color_space_from_name(name: &[u8]) -> ColorSpace {
    match name {
        b"DeviceGray" | b"G" | b"CalGray" => ColorSpace::Gray,
        b"DeviceRGB" | b"RGB" | b"CalRGB" => ColorSpace::Rgb,
        b"DeviceCMYK" | b"CMYK" => ColorSpace::Cmyk,
        b"Pattern" => ColorSpace::Pattern { base: None },
        _ => ColorSpace::Rgb,
    }
}

fn color_space_from_object(object: &Object<'_>) -> ColorSpace {
    match object {
        Object::Name(name) => color_space_from_name(name.as_ref()),
        Object::Array(array) => color_space_from_array(array),
        Object::Stream(stream) => {
            if let Some(space) = icc_color_space(stream) {
                return space;
            }
            let dict = stream.dict();
            if let Some(alternate) = dict.get::<Object<'_>>(b"Alternate") {
                return color_space_from_object(&alternate);
            }
            let components = dict
                .get::<Object<'_>>(b"N")
                .and_then(|object| number_of(&object))
                .unwrap_or(3.0) as u32;
            match components {
                1 => ColorSpace::Gray,
                4 => ColorSpace::Cmyk,
                _ => ColorSpace::Rgb,
            }
        }
        _ => ColorSpace::Rgb,
    }
}

fn calibrated_color_space(array: &Array<'_>, first: &Name<'_>) -> ColorSpace {
    let dict = match array.iter::<Object<'_>>().nth(1) {
        Some(Object::Dict(dict)) => Some(dict),
        _ => None,
    };
    let numbers = |key: &[u8]| -> Vec<f64> {
        dict.as_ref()
            .and_then(|dict| dict.get::<Array<'_>>(key))
            .map(|array| {
                array
                    .iter::<Object<'_>>()
                    .filter_map(|object| number_of(&object))
                    .collect()
            })
            .unwrap_or_default()
    };
    let white_values = numbers(b"WhitePoint");
    let white = if white_values.len() >= 3 {
        [white_values[0], white_values[1], white_values[2]]
    } else {
        [0.9505, 1.0, 1.089]
    };
    if first.as_ref() == b"CalGray" {
        let gamma = dict
            .as_ref()
            .and_then(|dict| dict.get::<Object<'_>>(b"Gamma"))
            .and_then(|object| number_of(&object))
            .unwrap_or(1.0);
        ColorSpace::CalGray {
            white,
            curve: ToneCurve::Gamma(gamma),
        }
    } else {
        let gamma_values = numbers(b"Gamma");
        let gamma = if gamma_values.len() >= 3 {
            [gamma_values[0], gamma_values[1], gamma_values[2]]
        } else {
            [1.0, 1.0, 1.0]
        };
        let matrix_values = numbers(b"Matrix");
        let matrix = if matrix_values.len() >= 9 {
            [
                matrix_values[0],
                matrix_values[1],
                matrix_values[2],
                matrix_values[3],
                matrix_values[4],
                matrix_values[5],
                matrix_values[6],
                matrix_values[7],
                matrix_values[8],
            ]
        } else {
            [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
        };
        ColorSpace::CalRgb {
            white,
            curves: [
                ToneCurve::Gamma(gamma[0]),
                ToneCurve::Gamma(gamma[1]),
                ToneCurve::Gamma(gamma[2]),
            ],
            matrix,
        }
    }
}

fn color_space_from_array(array: &Array<'_>) -> ColorSpace {
    let Some(first) = array.iter::<Name<'_>>().next() else {
        return ColorSpace::Rgb;
    };
    match first.as_ref() {
        b"Separation" => {
            // [ /Separation name alternateSpace tintTransform ]
            let alternate = array
                .iter::<Object<'_>>()
                .nth(2)
                .map(|object| Box::new(color_space_from_object(&object)))
                .unwrap_or_else(|| Box::new(ColorSpace::Rgb));
            let Some(function) = array.iter::<Object<'_>>().nth(3) else {
                return ColorSpace::Gray;
            };
            match sample_function(&function) {
                Some(samples) => ColorSpace::Separation { samples, alternate },
                None => ColorSpace::Gray,
            }
        }
        b"DeviceN" => {
            let components = array
                .iter::<Object<'_>>()
                .nth(1)
                .map(|object| match object {
                    Object::Array(names) => names.iter::<Name<'_>>().count(),
                    _ => 0,
                })
                .unwrap_or(0);
            let alternate = array
                .iter::<Object<'_>>()
                .nth(2)
                .map(|object| Box::new(color_space_from_object(&object)))
                .unwrap_or_else(|| Box::new(ColorSpace::Rgb));
            let function = array.iter::<Object<'_>>().nth(3);
            let program = function.as_ref().and_then(|object| match object {
                Object::Stream(stream) => {
                    let kind = stream
                        .dict()
                        .get::<Object<'_>>(b"FunctionType")
                        .and_then(|object| number_of(&object))?;
                    if (kind - 4.0).abs() > f64::EPSILON {
                        return None;
                    }
                    let body = stream.decoded_data().ok()?;
                    let start = body.iter().position(|byte| *byte == b'{')?;
                    let end = body
                        .iter()
                        .rposition(|byte| *byte == b'}')
                        .unwrap_or(body.len());
                    Some(Arc::<[u8]>::from(body[start + 1..end].to_vec()))
                }
                _ => None,
            });
            if components > 0
                && let Some(program) = program
            {
                ColorSpace::DeviceN {
                    components,
                    alternate,
                    program,
                }
            } else if components > 0
                && let Some(Object::Stream(stream)) = function.as_ref()
                && stream
                    .dict()
                    .get::<Object<'_>>(b"FunctionType")
                    .and_then(|object| number_of(&object))
                    .is_some_and(|kind| kind.abs() < f64::EPSILON)
                && let Some(sampled) = SampledFunction::from_stream(stream)
            {
                ColorSpace::DeviceNSampled {
                    components,
                    alternate,
                    sampled: Arc::new(sampled),
                }
            } else if components == 1
                && let Some(function) = function
                && let Some(samples) = sample_function(&function)
            {
                // A one-component DeviceN colour space has the same one-input tint
                // transform shape as Separation and can reuse its sampled form.
                ColorSpace::Separation { samples, alternate }
            } else {
                ColorSpace::Gray
            }
        }
        b"CalGray" | b"CalRGB" => calibrated_color_space(array, &first),
        b"ICCBased" => array
            .iter::<Object<'_>>()
            .nth(1)
            .map(|object| color_space_from_object(&object))
            .unwrap_or(ColorSpace::Rgb),
        b"Lab" => {
            let numbers = |index: usize| {
                array
                    .iter::<Object<'_>>()
                    .nth(index)
                    .map(|object| match object {
                        Object::Array(values) => values
                            .iter::<Object<'_>>()
                            .filter_map(|item| number_of(&item))
                            .collect::<Vec<f64>>(),
                        _ => Vec::new(),
                    })
                    .unwrap_or_default()
            };
            let white = numbers(1);
            let white = if white.len() >= 3 {
                [white[0], white[1], white[2]]
            } else {
                [0.9642, 1.0, 0.8249]
            };
            let range = numbers(2);
            let range = if range.len() >= 4 {
                [0.0, 100.0, range[0], range[1], range[2], range[3]]
            } else {
                [0.0, 100.0, -100.0, 100.0, -100.0, 100.0]
            };
            ColorSpace::Lab { white, range }
        }
        b"Indexed" | b"I" => {
            let base = array
                .iter::<Object<'_>>()
                .nth(1)
                .map(|object| Box::new(color_space_from_object(&object)))
                .unwrap_or_else(|| Box::new(ColorSpace::Rgb));
            let hival = array
                .iter::<Object<'_>>()
                .nth(2)
                .and_then(|object| number_of(&object))
                .unwrap_or(255.0)
                .clamp(0.0, 255.0) as u32;
            let lookup = match array.iter::<Object<'_>>().nth(3) {
                Some(Object::String(string)) => Some(Arc::<[u8]>::from(string.as_bytes().to_vec())),
                Some(Object::Stream(stream)) => stream
                    .decoded_data()
                    .ok()
                    .map(|data| Arc::<[u8]>::from(data.into_owned())),
                _ => None,
            };
            match lookup {
                Some(lookup) => ColorSpace::Indexed {
                    base,
                    hival,
                    lookup,
                },
                None => *base,
            }
        }
        b"Pattern" => ColorSpace::Pattern {
            base: array
                .iter::<Object<'_>>()
                .nth(1)
                .map(|object| Box::new(color_space_from_object(&object))),
        },
        _ => ColorSpace::Rgb,
    }
}

fn be_u16(data: &[u8], offset: usize) -> Option<u16> {
    let bytes = data.get(offset..offset + 2)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn be_u32(data: &[u8], offset: usize) -> Option<u32> {
    let bytes = data.get(offset..offset + 4)?;
    Some(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

fn s15_fixed(data: &[u8], offset: usize) -> Option<f64> {
    Some(f64::from(be_u32(data, offset)? as i32) / 65536.0)
}

fn icc_tag<'a>(data: &'a [u8], tag: &[u8; 4]) -> Option<&'a [u8]> {
    let count = be_u32(data, 128)? as usize;
    if count > 4096 {
        return None;
    }
    for index in 0..count {
        let base = 132 + index * 12;
        if data.get(base..base + 4)? != tag {
            continue;
        }
        let offset = be_u32(data, base + 4)? as usize;
        let size = be_u32(data, base + 8)? as usize;
        return data.get(offset..offset.checked_add(size)?);
    }
    None
}

fn icc_xyz(tag: &[u8]) -> Option<[f64; 3]> {
    if tag.get(0..4)? != b"XYZ " {
        return None;
    }
    Some([s15_fixed(tag, 8)?, s15_fixed(tag, 12)?, s15_fixed(tag, 16)?])
}

fn icc_curve(tag: &[u8]) -> Option<ToneCurve> {
    match tag.get(0..4)? {
        b"curv" => {
            let count = be_u32(tag, 8)? as usize;
            if count == 0 {
                Some(ToneCurve::Gamma(1.0))
            } else if count == 1 {
                Some(ToneCurve::Gamma(f64::from(be_u16(tag, 12)?) / 256.0))
            } else if count <= 4096 {
                let table: Vec<f64> = (0..count)
                    .map(|index| be_u16(tag, 12 + index * 2).map(|v| f64::from(v) / 65535.0))
                    .collect::<Option<_>>()?;
                Some(ToneCurve::Table(Arc::from(table)))
            } else {
                None
            }
        }
        b"para" => {
            let kind = be_u16(tag, 8)?;
            let count = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            let mut params = [0.0_f64; 7];
            for (index, value) in params.iter_mut().enumerate().take(count) {
                *value = s15_fixed(tag, 12 + index * 4)?;
            }
            Some(ToneCurve::Parametric {
                kind: kind as u8,
                params,
            })
        }
        _ => None,
    }
}

fn icc_color_space(stream: &Stream<'_>) -> Option<ColorSpace> {
    let data = stream.decoded_data().ok()?;
    icc_color_space_bytes(&data)
}

fn icc_color_space_bytes(data: &[u8]) -> Option<ColorSpace> {
    if data.len() < 132 {
        return None;
    }
    icc_matrix_color_space(data).or_else(|| icc_lut_color_space(data))
}

fn icc_matrix_color_space(data: &[u8]) -> Option<ColorSpace> {
    match data.get(16..20)? {
        b"RGB " => {
            let red = icc_xyz(icc_tag(data, b"rXYZ")?)?;
            let green = icc_xyz(icc_tag(data, b"gXYZ")?)?;
            let blue = icc_xyz(icc_tag(data, b"bXYZ")?)?;
            let red_curve = icc_curve(icc_tag(data, b"rTRC")?)?;
            let green_curve = icc_curve(icc_tag(data, b"gTRC")?)?;
            let blue_curve = icc_curve(icc_tag(data, b"bTRC")?)?;
            let white = [0.9642, 1.0, 0.8249];
            let matrix = [
                red[0], green[0], blue[0], red[1], green[1], blue[1], red[2], green[2], blue[2],
            ];
            Some(ColorSpace::CalRgb {
                white,
                curves: [red_curve, green_curve, blue_curve],
                matrix,
            })
        }
        b"GRAY" => {
            let companion = icc_tag(data, b"kTRC").and_then(icc_curve)?;
            let white = [0.9642, 1.0, 0.8249];
            Some(ColorSpace::CalGray {
                white,
                curve: companion,
            })
        }
        _ => None,
    }
}

impl IccLut {
    fn apply_matrix(values: &mut Vec<f64>, matrix: [f64; 9]) {
        if values.len() != 3 {
            return;
        }
        let (r, g, b) = (values[0], values[1], values[2]);
        *values = vec![
            (matrix[0] * r + matrix[1] * g + matrix[2] * b).clamp(0.0, 1.0),
            (matrix[3] * r + matrix[4] * g + matrix[5] * b).clamp(0.0, 1.0),
            (matrix[6] * r + matrix[7] * g + matrix[8] * b).clamp(0.0, 1.0),
        ];
    }

    fn evaluate(&self, inputs: &[f64]) -> Option<Vec<f64>> {
        if inputs.len() < self.inputs {
            return None;
        }
        let mut values: Vec<f64> = inputs[..self.inputs]
            .iter()
            .map(|value| value.clamp(0.0, 1.0))
            .collect();
        if !self.matrix_after_clut
            && let Some(matrix) = self.matrix
        {
            Self::apply_matrix(&mut values, matrix);
        }
        for (index, value) in values.iter_mut().enumerate() {
            *value = lookup_curve(self.input_tables.get(index)?, *value);
        }
        let mut outputs = if let Some(clut) = &self.clut {
            let grid = self.grid;
            let grid_max = (grid - 1) as f64;
            let mut coordinates = Vec::with_capacity(self.inputs);
            for value in &values {
                let position = value.clamp(0.0, 1.0) * grid_max;
                let index = (position.floor() as usize).min(grid - 1);
                coordinates.push((index, position - index as f64));
            }
            let mut strides = vec![1usize; self.inputs];
            for index in (0..self.inputs.saturating_sub(1)).rev() {
                strides[index] = strides[index + 1] * grid;
            }
            let mut outputs = vec![0.0_f64; self.outputs];
            for corner in 0..(1usize << self.inputs) {
                let mut weight = 1.0_f64;
                let mut flat = 0usize;
                for (input, &(base, fraction)) in coordinates.iter().enumerate() {
                    let upper = (corner >> input) & 1 == 1;
                    weight *= if upper { fraction } else { 1.0 - fraction };
                    let coordinate = (base + usize::from(upper)).min(grid - 1);
                    flat += coordinate * strides[input];
                }
                if weight == 0.0 {
                    continue;
                }
                let sample = flat.checked_mul(self.outputs)?;
                for (output_index, result) in outputs.iter_mut().enumerate() {
                    *result += weight * clut.get(sample + output_index)?;
                }
            }
            outputs
        } else {
            values
        };
        if self.matrix_after_clut
            && let Some(matrix) = self.matrix
        {
            Self::apply_matrix(&mut outputs, matrix);
        }
        if let Some(tables) = &self.middle_tables {
            for (index, value) in outputs.iter_mut().enumerate() {
                *value = lookup_curve(tables.get(index)?, *value);
            }
        }
        for (index, value) in outputs.iter_mut().enumerate() {
            *value = lookup_curve(self.output_tables.get(index)?, *value);
        }
        Some(outputs)
    }
}

fn lookup_curve(table: &[f64], value: f64) -> f64 {
    if table.is_empty() {
        return value;
    }
    if table.len() == 1 {
        return table[0];
    }
    let position = value.clamp(0.0, 1.0) * (table.len() - 1) as f64;
    let index = (position.floor() as usize).min(table.len() - 2);
    let fraction = position - index as f64;
    table[index] + (table[index + 1] - table[index]) * fraction
}

fn icc_lut_color_space(data: &[u8]) -> Option<ColorSpace> {
    for tag_name in [b"A2B0", b"A2B1", b"A2B2"] {
        if let Some(tag) = icc_tag(data, tag_name)
            && let Some(space) = icc_lut_tag_space(data, tag)
        {
            return Some(space);
        }
    }
    None
}

fn icc_lut_tag_space(data: &[u8], tag: &[u8]) -> Option<ColorSpace> {
    let kind = tag.get(0..4)?;
    if kind == b"mAB " {
        return icc_lut_ab_space(data, tag);
    }
    let (entries_in, entries_out, bits) = match kind {
        b"mft1" => (256usize, 256usize, 8u32),
        b"mft2" => (
            usize::from(be_u16(tag, 48)?),
            usize::from(be_u16(tag, 50)?),
            16u32,
        ),
        _ => return None,
    };
    let inputs = usize::from(*tag.get(8)?);
    let outputs = usize::from(*tag.get(9)?);
    let grid = usize::from(*tag.get(10)?);
    if inputs == 0 || inputs > 4 || outputs < 3 || grid < 2 || entries_in < 2 || entries_out < 2 {
        return None;
    }
    let mut matrix = [0.0_f64; 9];
    for (index, value) in matrix.iter_mut().enumerate() {
        *value = s15_fixed(tag, 12 + index * 4)?;
    }
    let matrix = (inputs == 3).then_some(matrix).filter(|matrix| {
        matrix
            .iter()
            .zip([1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0])
            .any(|(left, right)| (*left - right).abs() > 1.0e-6)
    });
    let max = if bits == 8 { 255.0 } else { 65535.0 };
    let read_table = |offset: &mut usize, count: usize| -> Option<Vec<f64>> {
        let values: Vec<f64> = (0..count)
            .map(|index| {
                let raw = if bits == 8 {
                    f64::from(*tag.get(*offset + index)?)
                } else {
                    f64::from(be_u16(tag, *offset + index * 2)?)
                };
                Some(raw / max)
            })
            .collect::<Option<_>>()?;
        *offset += count * if bits == 8 { 1 } else { 2 };
        Some(values)
    };
    let mut offset = if bits == 8 { 48 } else { 52 };
    let mut input_tables = Vec::with_capacity(inputs);
    for _ in 0..inputs {
        input_tables.push(read_table(&mut offset, entries_in)?);
    }
    let clut_points = grid
        .checked_pow(u32::try_from(inputs).ok()?)?
        .checked_mul(outputs)?;
    let clut = read_table(&mut offset, clut_points)?;
    let mut output_tables = Vec::with_capacity(outputs);
    for _ in 0..outputs {
        output_tables.push(read_table(&mut offset, entries_out)?);
    }
    let pcs_lab = data.get(20..24) == Some(b"Lab ");
    let xyz_scale = if bits == 8 {
        255.0 / 128.0
    } else {
        65535.0 / 32768.0
    };
    Some(ColorSpace::IccLut {
        components: inputs,
        lut: Arc::new(IccLut {
            inputs,
            outputs,
            grid,
            matrix,
            matrix_after_clut: false,
            input_tables,
            middle_tables: None,
            clut: Some(clut),
            output_tables,
            xyz_scale,
            pcs_lab,
        }),
    })
}

fn icc_curve_from_sequence(tag: &[u8], offset: usize) -> Option<(ToneCurve, usize)> {
    let signature = tag.get(offset..offset + 4)?;
    let size = match signature {
        b"curv" => {
            let count = be_u32(tag, offset + 8)? as usize;
            12usize.checked_add(count.checked_mul(2)?)?
        }
        b"para" => {
            let kind = be_u16(tag, offset + 8)?;
            let count = match kind {
                0 => 1,
                1 => 3,
                2 => 4,
                3 => 5,
                4 => 7,
                _ => return None,
            };
            12 + count * 4
        }
        _ => return None,
    };
    let curve = icc_curve(tag.get(offset..offset.checked_add(size)?)?)?;
    Some((curve, size))
}

fn icc_curve_array(tag: &[u8], offset: usize, count: usize) -> Option<Vec<Vec<f64>>> {
    let mut cursor = offset;
    let mut tables = Vec::with_capacity(count);
    for _ in 0..count {
        let (curve, size) = icc_curve_from_sequence(tag, cursor)?;
        cursor = cursor.checked_add(size)?;
        tables.push(
            (0..=512)
                .map(|index| curve.decode(index as f64 / 512.0))
                .collect(),
        );
    }
    Some(tables)
}

fn icc_lut_ab_space(data: &[u8], tag: &[u8]) -> Option<ColorSpace> {
    let inputs = usize::from(*tag.get(8)?);
    let outputs = usize::from(*tag.get(9)?);
    if inputs == 0 || inputs > 4 || outputs < 3 {
        return None;
    }
    let b_offset = be_u32(tag, 12)? as usize;
    let matrix_offset = be_u32(tag, 16)? as usize;
    let m_offset = be_u32(tag, 20)? as usize;
    let clut_offset = be_u32(tag, 24)? as usize;
    let a_offset = be_u32(tag, 28)? as usize;
    let has_clut = clut_offset != 0;
    if !has_clut && inputs != outputs {
        return None;
    }
    let matrix = if matrix_offset == 0 {
        None
    } else {
        let mut values = [0.0_f64; 9];
        for (index, value) in values.iter_mut().enumerate() {
            *value = s15_fixed(tag, matrix_offset + index * 4)?;
        }
        let identity = [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0];
        values
            .iter()
            .zip(identity)
            .any(|(left, right)| (*left - right).abs() > 1.0e-6)
            .then_some(values)
    };
    let input_tables = if a_offset == 0 {
        vec![Vec::new(); inputs]
    } else {
        icc_curve_array(tag, a_offset, inputs)?
    };
    let middle_count = if has_clut { outputs } else { inputs };
    let middle_tables = if m_offset == 0 {
        None
    } else {
        Some(icc_curve_array(tag, m_offset, middle_count)?)
    };
    let output_tables = if b_offset == 0 {
        vec![Vec::new(); outputs]
    } else {
        icc_curve_array(tag, b_offset, outputs)?
    };
    let (grid, clut) = if has_clut {
        let grid = usize::from(*tag.get(clut_offset)?);
        if grid < 2 {
            return None;
        }
        let precision = usize::from(*tag.get(clut_offset + 1)?);
        let (bits, max) = match precision {
            1 => (8u32, 255.0),
            2 => (16u32, 65535.0),
            _ => return None,
        };
        let count = grid
            .checked_pow(u32::try_from(inputs).ok()?)?
            .checked_mul(outputs)?;
        let data_offset = clut_offset + 2;
        let clut: Vec<f64> = (0..count)
            .map(|index| {
                let raw = if bits == 8 {
                    f64::from(*tag.get(data_offset + index)?)
                } else {
                    f64::from(be_u16(tag, data_offset + index * 2)?)
                };
                Some(raw / max)
            })
            .collect::<Option<_>>()?;
        (grid, Some(clut))
    } else {
        (2, None)
    };
    let pcs_lab = data.get(20..24) == Some(b"Lab ");
    Some(ColorSpace::IccLut {
        components: inputs,
        lut: Arc::new(IccLut {
            inputs,
            outputs,
            grid,
            matrix,
            matrix_after_clut: true,
            input_tables,
            middle_tables,
            clut,
            output_tables,
            xyz_scale: 1.0,
            pcs_lab,
        }),
    })
}

fn profiled_color_space(profile: Option<&ColorSpace>, space: &ColorSpace) -> ColorSpace {
    let device_components = match space {
        ColorSpace::Gray => 1usize,
        ColorSpace::Rgb => 3,
        ColorSpace::Cmyk => 4,
        _ => 0,
    };
    if device_components != 0
        && let Some(profile) = profile
        && profile.components() == device_components
    {
        return profile.clone();
    }
    space.clone()
}

fn profiled_space(state: &State, space: &ColorSpace) -> ColorSpace {
    profiled_color_space(state.output_intent.as_deref(), space)
}

fn device_color(state: &State, space: &ColorSpace, values: &[f64]) -> Option<Rgba> {
    let color = rgba_for_space(&profiled_space(state, space), values)?;
    Some(match source_color_for_space(space, values) {
        Some(source) => color.with_source(source),
        None => color,
    })
}

fn profiled_image_space(state: &State, space: ImageColorSpace) -> ImageColorSpace {
    if let Some(profile) = &state.output_intent {
        let matches = match &space {
            ImageColorSpace::Gray => profile.components() == 1,
            ImageColorSpace::Rgb => profile.components() == 3,
            ImageColorSpace::Cmyk => profile.components() == 4,
            _ => false,
        };
        if matches {
            return ImageColorSpace::Color(Box::new((**profile).clone()));
        }
    }
    match space {
        ImageColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => ImageColorSpace::Indexed {
            base: Box::new(profiled_image_space(state, *base)),
            hival,
            lookup,
        },
        other => other,
    }
}

/// Converts operands of `sc`/`scn` through the current colour space.
fn color_with_alpha(color: Rgba, alpha: f32) -> Rgba {
    let source = color.color_source();
    let color = Rgba::new(color.r, color.g, color.b, alpha_value(alpha));
    match source {
        Some(source) => color.with_source(source),
        None => color,
    }
}

fn source_color_for_space(space: &ColorSpace, values: &[f64]) -> Option<ColorSource> {
    match space {
        ColorSpace::Gray if !values.is_empty() => Some(ColorSource::Gray(values[0] as f32)),
        ColorSpace::Rgb if values.len() >= 3 => Some(ColorSource::Rgb([
            values[0] as f32,
            values[1] as f32,
            values[2] as f32,
        ])),
        ColorSpace::Cmyk if values.len() >= 4 => Some(ColorSource::Cmyk([
            values[0] as f32,
            values[1] as f32,
            values[2] as f32,
            values[3] as f32,
        ])),
        _ => None,
    }
}

fn source_function_at(object: &Object<'_>, inputs: &[f64]) -> Option<Vec<f64>> {
    match object {
        Object::Dict(_) if inputs.len() == 1 => sample_function_at(object, inputs[0]),
        Object::Stream(stream) => {
            let kind = stream
                .dict()
                .get::<Object<'_>>(b"FunctionType")
                .and_then(|object| number_of(&object))?;
            if (kind - 0.0).abs() < f64::EPSILON {
                sample_sampled_function(stream, inputs)
            } else if (kind - 4.0).abs() < f64::EPSILON {
                let body = stream.decoded_data().ok()?;
                let start = body.iter().position(|byte| *byte == b'{')?;
                let end = body
                    .iter()
                    .rposition(|byte| *byte == b'}')
                    .unwrap_or(body.len());
                evaluate_postscript(&body[start + 1..end], inputs)
            } else if inputs.len() == 1 {
                sample_function_at(object, inputs[0])
            } else {
                None
            }
        }
        _ if inputs.len() == 1 => sample_function_at(object, inputs[0]),
        _ => None,
    }
}

fn sample_tint_transform(
    function: &Object<'_>,
    grid: &[u16],
    outputs: usize,
) -> Option<SampledTint> {
    if outputs == 0 || outputs > 4 {
        return None;
    }
    let total = grid
        .iter()
        .try_fold(1usize, |total, &size| total.checked_mul(usize::from(size)))?;
    if total == 0 || total > 4096 {
        return None;
    }
    let mut samples = Vec::with_capacity(total * outputs);
    for flat in 0..total {
        let mut remaining = flat;
        let mut inputs = Vec::with_capacity(grid.len());
        for &size in grid {
            let size = usize::from(size);
            let index = remaining % size;
            remaining /= size;
            inputs.push(if size > 1 {
                index as f64 / (size - 1) as f64
            } else {
                0.0
            });
        }
        let values = source_function_at(function, &inputs)?;
        if values.len() < outputs {
            return None;
        }
        for value in values.into_iter().take(outputs) {
            samples.push((value.clamp(0.0, 1.0) * 65535.0).round() as u16);
        }
    }
    Some(SampledTint {
        grid: grid.to_vec(),
        outputs: outputs as u16,
        samples,
    })
}

fn image_color_space_source(dict: &Dict<'_>) -> Option<IrImageColorSpace> {
    let object = dict.get::<Object<'_>>(b"ColorSpace")?;
    image_color_space_source_from_object(&object, 0)
}

fn image_color_space_source_from_object(
    object: &Object<'_>,
    depth: usize,
) -> Option<IrImageColorSpace> {
    if depth > 8 {
        return None;
    }
    match object {
        Object::Name(name) => match name.as_ref() {
            b"DeviceGray" | b"G" | b"CalGray" => Some(IrImageColorSpace::Gray),
            b"DeviceRGB" | b"RGB" | b"CalRGB" => Some(IrImageColorSpace::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(IrImageColorSpace::Cmyk),
            _ => None,
        },
        Object::Stream(stream) => {
            let components = stream
                .dict()
                .get::<Object<'_>>(b"N")
                .and_then(|object| number_of(&object))?;
            if !(1.0..=4.0).contains(&components) {
                return None;
            }
            let profile = stream.decoded_data().ok()?.into_owned();
            if profile.is_empty() {
                return None;
            }
            Some(IrImageColorSpace::Icc {
                profile,
                components: components as u8,
            })
        }
        Object::Array(array) => {
            let first = array.iter::<Name<'_>>().next()?;
            match first.as_ref() {
                b"Indexed" | b"I" => {
                    let base = array
                        .iter::<Object<'_>>()
                        .nth(1)
                        .and_then(|object| image_color_space_source_from_object(&object, depth + 1))
                        .unwrap_or(IrImageColorSpace::Rgb);
                    let hival = array
                        .iter::<Object<'_>>()
                        .nth(2)
                        .and_then(|object| match object {
                            Object::Number(number) => Some(number.as_f64() as u32),
                            _ => None,
                        })
                        .unwrap_or(255);
                    let lookup = match array.iter::<Object<'_>>().nth(3)? {
                        Object::String(string) => Arc::<[u8]>::from(string.as_bytes().to_vec()),
                        Object::Stream(stream) => {
                            Arc::<[u8]>::from(stream.decoded_data().ok()?.into_owned())
                        }
                        _ => return None,
                    };
                    Some(IrImageColorSpace::Indexed {
                        base: Box::new(base),
                        hival,
                        lookup,
                    })
                }
                b"ICCBased" | b"Separation" | b"DeviceN" => {
                    color_source_space_from_object(object, depth).map(Into::into)
                }
                b"CalGray" | b"CalRGB" => {
                    let metadata = match array.iter::<Object<'_>>().nth(1) {
                        Some(Object::Dict(dict)) => Some(dict),
                        _ => None,
                    };
                    let numbers = |key: &[u8]| -> Vec<f64> {
                        metadata
                            .as_ref()
                            .and_then(|dict| dict.get::<Array<'_>>(key))
                            .map(|array| {
                                array
                                    .iter::<Object<'_>>()
                                    .filter_map(|object| number_of(&object))
                                    .collect()
                            })
                            .unwrap_or_default()
                    };
                    let white = numbers(b"WhitePoint");
                    let white = if white.len() >= 3 {
                        [white[0], white[1], white[2]]
                    } else {
                        [0.9505, 1.0, 1.089]
                    };
                    let black = numbers(b"BlackPoint");
                    let black = (black.len() >= 3).then(|| [black[0], black[1], black[2]]);
                    if first.as_ref() == b"CalGray" {
                        let gamma = metadata
                            .as_ref()
                            .and_then(|dict| dict.get::<Object<'_>>(b"Gamma"))
                            .and_then(|object| number_of(&object))
                            .unwrap_or(1.0);
                        Some(IrImageColorSpace::CalGray {
                            white_point: white,
                            black_point: black,
                            gamma,
                        })
                    } else {
                        let gamma = numbers(b"Gamma");
                        let gamma = if gamma.len() >= 3 {
                            [gamma[0], gamma[1], gamma[2]]
                        } else {
                            [1.0, 1.0, 1.0]
                        };
                        let matrix = numbers(b"Matrix");
                        let matrix = if matrix.len() >= 9 {
                            [
                                matrix[0], matrix[1], matrix[2], matrix[3], matrix[4], matrix[5],
                                matrix[6], matrix[7], matrix[8],
                            ]
                        } else {
                            [1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0]
                        };
                        Some(IrImageColorSpace::CalRgb {
                            white_point: white,
                            black_point: black,
                            gamma,
                            matrix,
                        })
                    }
                }
                b"Lab" => {
                    let numbers = |index: usize| -> Vec<f64> {
                        array
                            .iter::<Object<'_>>()
                            .nth(index)
                            .map(|object| match object {
                                Object::Array(values) => values
                                    .iter::<Object<'_>>()
                                    .filter_map(|item| number_of(&item))
                                    .collect(),
                                _ => Vec::new(),
                            })
                            .unwrap_or_default()
                    };
                    let white = numbers(1);
                    let white = if white.len() >= 3 {
                        [white[0], white[1], white[2]]
                    } else {
                        [0.9642, 1.0, 0.8249]
                    };
                    let range = numbers(2);
                    let range = if range.len() >= 4 {
                        [range[0], range[1], range[2], range[3]]
                    } else {
                        [-100.0, 100.0, -100.0, 100.0]
                    };
                    Some(IrImageColorSpace::Lab {
                        white_point: white,
                        range,
                    })
                }
                _ => color_source_space_from_object(object, depth).map(Into::into),
            }
        }
        _ => None,
    }
}

fn color_source_space_from_object(object: &Object<'_>, depth: usize) -> Option<ColorSourceSpace> {
    if depth > 8 {
        return None;
    }
    match object {
        Object::Name(name) => match name.as_ref() {
            b"DeviceGray" | b"G" => Some(ColorSourceSpace::Gray),
            b"DeviceRGB" | b"RGB" => Some(ColorSourceSpace::Rgb),
            b"DeviceCMYK" | b"CMYK" => Some(ColorSourceSpace::Cmyk),
            _ => None,
        },
        Object::Stream(stream) => {
            let components = stream
                .dict()
                .get::<Object<'_>>(b"N")
                .and_then(|object| number_of(&object))?;
            if !(1.0..=4.0).contains(&components) {
                return None;
            }
            let profile = stream.decoded_data().ok()?.into_owned();
            if profile.is_empty() {
                return None;
            }
            Some(ColorSourceSpace::Icc {
                profile,
                components: components as u8,
            })
        }
        Object::Array(array) => {
            let first = array.iter::<Name<'_>>().next()?;
            match first.as_ref() {
                b"ICCBased" => {
                    let profile = array.iter::<Object<'_>>().nth(1)?;
                    color_source_space_from_object(&profile, depth + 1)
                }
                b"Separation" => {
                    let name = match array.iter::<Object<'_>>().nth(1)? {
                        Object::Name(name) => String::from_utf8_lossy(name.as_ref()).into_owned(),
                        _ => return None,
                    };
                    let alternate = array.iter::<Object<'_>>().nth(2)?;
                    let alternate = color_source_space_from_object(&alternate, depth + 1)?;
                    let outputs = alternate.components();
                    let function = array.iter::<Object<'_>>().nth(3)?;
                    let tint = sample_tint_transform(&function, &[33], outputs)?;
                    Some(ColorSourceSpace::Separation {
                        name,
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                b"DeviceN" => {
                    let names = match array.iter::<Object<'_>>().nth(1)? {
                        Object::Array(names) => names
                            .iter::<Name<'_>>()
                            .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned())
                            .collect::<Vec<_>>(),
                        _ => return None,
                    };
                    if names.is_empty() || names.len() > 8 {
                        return None;
                    }
                    let alternate = array.iter::<Object<'_>>().nth(2)?;
                    let alternate = color_source_space_from_object(&alternate, depth + 1)?;
                    let outputs = alternate.components();
                    let grid_size = if names.len() == 1 {
                        33.0
                    } else {
                        (4096.0_f64.powf(1.0 / names.len() as f64))
                            .floor()
                            .clamp(2.0, 16.0)
                    } as u16;
                    let grid = vec![grid_size; names.len()];
                    let function = array.iter::<Object<'_>>().nth(3)?;
                    let tint = sample_tint_transform(&function, &grid, outputs)?;
                    Some(ColorSourceSpace::DeviceN {
                        names,
                        alternate: Box::new(alternate),
                        tint,
                    })
                }
                _ => None,
            }
        }
        _ => None,
    }
}

fn color_source_for_values(
    space: &ColorSpace,
    source_space: Option<&ColorSourceSpace>,
    values: &[f64],
) -> Option<ColorSource> {
    match source_space {
        Some(ColorSourceSpace::Gray) if !values.is_empty() => {
            Some(ColorSource::Gray(values[0] as f32))
        }
        Some(ColorSourceSpace::Rgb) if values.len() >= 3 => Some(ColorSource::Rgb([
            values[0] as f32,
            values[1] as f32,
            values[2] as f32,
        ])),
        Some(ColorSourceSpace::Cmyk) if values.len() >= 4 => Some(ColorSource::Cmyk([
            values[0] as f32,
            values[1] as f32,
            values[2] as f32,
            values[3] as f32,
        ])),
        Some(source_space) if !values.is_empty() => Some(ColorSource::ColorSpace {
            values: values.iter().map(|value| *value as f32).collect(),
            space: source_space.clone(),
        }),
        _ => source_color_for_space(space, values),
    }
}

fn color_in_space(
    space: &ColorSpace,
    source_space: Option<&ColorSourceSpace>,
    operands: &[&Object<'_>],
    state: &State,
) -> Option<Rgba> {
    let values: Vec<f64> = operands
        .iter()
        .filter_map(|object| number_of(object))
        .collect();
    if values.is_empty() {
        // A pattern name is not a colour.
        return None;
    }
    let color = rgba_for_space(&profiled_space(state, space), &values)?;
    Some(
        match color_source_for_values(space, source_space, &values) {
            Some(source) => color.with_source(source),
            None => color,
        },
    )
}

fn rgba_for_space(space: &ColorSpace, values: &[f64]) -> Option<Rgba> {
    let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    match space {
        ColorSpace::Gray => Some(Rgba::new(
            channel(values[0]),
            channel(values[0]),
            channel(values[0]),
            255,
        )),
        ColorSpace::Rgb => (values.len() >= 3).then(|| {
            Rgba::new(
                channel(values[0]),
                channel(values[1]),
                channel(values[2]),
                255,
            )
        }),
        ColorSpace::Cmyk => {
            (values.len() >= 4).then(|| cmyk_to_rgba(values[0], values[1], values[2], values[3]))
        }
        ColorSpace::CalGray { white, curve } => {
            let linear = curve.decode(values.first().copied().unwrap_or(0.0));
            let (x, y, z) = adapt_to_d50(
                white[0] * linear,
                white[1] * linear,
                white[2] * linear,
                *white,
            );
            Some(xyz_to_rgba(x, y, z))
        }
        ColorSpace::CalRgb {
            white,
            curves,
            matrix,
        } => (values.len() >= 3).then(|| {
            let red = curves[0].decode(values[0]);
            let green = curves[1].decode(values[1]);
            let blue = curves[2].decode(values[2]);
            let x = matrix[0] * red + matrix[1] * green + matrix[2] * blue;
            let y = matrix[3] * red + matrix[4] * green + matrix[5] * blue;
            let z = matrix[6] * red + matrix[7] * green + matrix[8] * blue;
            let (x, y, z) = adapt_to_d50(x, y, z, *white);
            xyz_to_rgba(x, y, z)
        }),
        ColorSpace::Lab { white, range } => (values.len() >= 3).then(|| {
            let lightness = values[0].clamp(0.0, 100.0);
            let a = values[1].clamp(range[2], range[3]);
            let b = values[2].clamp(range[4], range[5]);
            lab_to_rgba(lightness, a, b, *white)
        }),
        ColorSpace::Indexed {
            base,
            hival,
            lookup,
        } => {
            let index = values[0].round().clamp(0.0, f64::from(*hival)) as usize;
            let components = base.components();
            let start = index.checked_mul(components)?;
            let bytes = lookup.get(start..start + components)?;
            let values: Vec<f64> = bytes.iter().map(|byte| f64::from(*byte) / 255.0).collect();
            rgba_for_space(base, &values)
        }
        ColorSpace::Separation { samples, alternate } => {
            if samples.is_empty() {
                return None;
            }
            let tint = values[0].clamp(0.0, 1.0) * (samples.len() - 1) as f64;
            let index = (tint.floor() as usize).min(samples.len() - 1);
            let next = (index + 1).min(samples.len() - 1);
            let fraction = tint - index as f64;
            let start = samples.get(index)?;
            let end = samples.get(next)?;
            let components: Vec<f64> = start
                .iter()
                .zip(end)
                .map(|(from, to)| from + (to - from) * fraction)
                .collect();
            rgba_for_space(alternate, &components)
        }
        ColorSpace::DeviceN {
            components,
            alternate,
            program,
        } => {
            if values.len() < *components {
                return None;
            }
            let outputs = evaluate_postscript(program, &values[..*components])?;
            rgba_for_space(alternate, &outputs)
        }
        ColorSpace::DeviceNSampled {
            components,
            alternate,
            sampled,
        } => {
            if values.len() < *components {
                return None;
            }
            let outputs = sampled.evaluate(&values[..*components])?;
            rgba_for_space(alternate, &outputs)
        }
        ColorSpace::IccLut { components, lut } => {
            if values.len() < *components {
                return None;
            }
            let outputs = lut.evaluate(&values[..*components])?;
            if outputs.len() < 3 {
                return None;
            }
            if lut.pcs_lab {
                Some(lab_to_rgba(
                    outputs[0] * 100.0,
                    outputs[1] * 255.0 - 128.0,
                    outputs[2] * 255.0 - 128.0,
                    [0.9642, 1.0, 0.8249],
                ))
            } else {
                Some(xyz_to_rgba(
                    outputs[0] * lut.xyz_scale,
                    outputs[1] * lut.xyz_scale,
                    outputs[2] * lut.xyz_scale,
                ))
            }
        }
        ColorSpace::Pattern { .. } => None,
    }
}

fn adapt_to_d50(x: f64, y: f64, z: f64, white: [f64; 3]) -> (f64, f64, f64) {
    let cone = |x: f64, y: f64, z: f64| {
        (
            0.8951 * x + 0.2664 * y - 0.1614 * z,
            -0.7502 * x + 1.7135 * y + 0.0367 * z,
            0.0389 * x - 0.0685 * y + 1.0296 * z,
        )
    };
    let source = cone(white[0], white[1], white[2]);
    if source.0.abs() < 1e-9 || source.1.abs() < 1e-9 || source.2.abs() < 1e-9 {
        return (x, y, z);
    }
    let destination = cone(0.9642, 1.0, 0.8249);
    let current = cone(x, y, z);
    let adapted = (
        current.0 * destination.0 / source.0,
        current.1 * destination.1 / source.1,
        current.2 * destination.2 / source.2,
    );
    (
        0.986_992_9 * adapted.0 - 0.147_054_3 * adapted.1 + 0.159_962_7 * adapted.2,
        0.432_305_3 * adapted.0 + 0.518_360_3 * adapted.1 + 0.049_291_2 * adapted.2,
        -0.008_528_7 * adapted.0 + 0.040_042_8 * adapted.1 + 0.968_486_7 * adapted.2,
    )
}

fn xyz_to_rgba(x: f64, y: f64, z: f64) -> Rgba {
    // CIE XYZ (D50) to linear sRGB, then sRGB companding.
    let red = 3.133_856_1 * x - 1.616_866_7 * y - 0.490_614_6 * z;
    let green = -0.978_768_4 * x + 1.916_141_5 * y + 0.033_454_0 * z;
    let blue = 0.071_945_3 * x - 0.228_991_4 * y + 1.405_242_7 * z;
    let gamma = |value: f64| {
        let value = value.clamp(0.0, 1.0);
        let encoded = if value <= 0.003_130_8 {
            12.92 * value
        } else {
            1.055 * value.powf(1.0 / 2.4) - 0.055
        };
        (encoded * 255.0).round() as u8
    };
    Rgba::new(gamma(red), gamma(green), gamma(blue), 255)
}

fn lab_to_rgba(lightness: f64, a: f64, b: f64, white: [f64; 3]) -> Rgba {
    let fy = (lightness + 16.0) / 116.0;
    let fx = fy + a / 500.0;
    let fz = fy - b / 200.0;
    let inverse = |value: f64| {
        let delta = 6.0 / 29.0;
        if value > delta {
            value.powi(3)
        } else {
            3.0 * delta * delta * (value - 4.0 / 29.0)
        }
    };
    let x = white[0] * inverse(fx);
    let y = white[1] * inverse(fy);
    let z = white[2] * inverse(fz);
    xyz_to_rgba(x, y, z)
}

fn cmyk_to_rgba(c: f64, m: f64, y: f64, k: f64) -> Rgba {
    let black = k.clamp(0.0, 1.0);
    Rgba::new(
        (((1.0 - c.clamp(0.0, 1.0)) * (1.0 - black)) * 255.0).round() as u8,
        (((1.0 - m.clamp(0.0, 1.0)) * (1.0 - black)) * 255.0).round() as u8,
        (((1.0 - y.clamp(0.0, 1.0)) * (1.0 - black)) * 255.0).round() as u8,
        255,
    )
}

/// Converts one, three or four components into a colour.
fn rgba_from_components(values: &[f64]) -> Option<Rgba> {
    let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
    match values {
        [gray] => Some(Rgba::new(
            channel(*gray),
            channel(*gray),
            channel(*gray),
            255,
        )),
        [red, green, blue] => Some(Rgba::new(
            channel(*red),
            channel(*green),
            channel(*blue),
            255,
        )),
        [cyan, magenta, yellow, black] => Some(cmyk_to_rgba(*cyan, *magenta, *yellow, *black)),
        _ => None,
    }
}

/// Samples a tint-transform function at 33 positions into alternate-space values.
fn sample_function_at(object: &Object<'_>, position: f64) -> Option<Vec<f64>> {
    match object {
        Object::Dict(dictionary) => {
            let kind = dictionary
                .get::<Object<'_>>(b"FunctionType")
                .and_then(|object| number_of(&object))?;
            if kind == 2.0 {
                evaluate_function(dictionary, position)
            } else if kind == 3.0 {
                evaluate_stitching_function(dictionary, position)
            } else {
                None
            }
        }
        Object::Stream(stream) => {
            let kind = stream
                .dict()
                .get::<Object<'_>>(b"FunctionType")
                .and_then(|object| number_of(&object))?;
            if kind == 4.0 {
                // A PostScript calculator function, e.g. `{0 0 0 4 -1 roll}` for
                // "black at the requested tint".
                let body = stream.decoded_data().ok()?;
                let start = body.iter().position(|byte| *byte == b'{')?;
                let end = body
                    .iter()
                    .rposition(|byte| *byte == b'}')
                    .unwrap_or(body.len());
                let program = &body[start + 1..end];
                evaluate_postscript(program, &[position])
            } else {
                Some(sample_sampled_function(stream, &[position])?)
            }
        }
        _ => None,
    }
}

fn evaluate_stitching_function(dictionary: &Dict<'_>, position: f64) -> Option<Vec<f64>> {
    let position = position.clamp(0.0, 1.0);
    let functions = dictionary.get::<Array<'_>>(b"Functions")?;
    let bounds: Vec<f64> = dictionary
        .get::<Array<'_>>(b"Bounds")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect()
        })
        .unwrap_or_default();
    let encode: Vec<f64> = dictionary
        .get::<Array<'_>>(b"Encode")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect()
        })
        .unwrap_or_default();
    let count = functions.iter::<Object<'_>>().count();
    if count == 0 {
        return None;
    }
    let mut index = 0;
    while index < bounds.len() && position > bounds[index] {
        index += 1;
    }
    let index = index.min(count - 1);
    let lower = if index == 0 {
        0.0
    } else {
        *bounds.get(index - 1)?
    };
    let upper = bounds.get(index).copied().unwrap_or(1.0);
    let mut input = position;
    if upper > lower
        && let (Some(start), Some(end)) = (encode.get(index * 2), encode.get(index * 2 + 1))
    {
        input = start + (position - lower) / (upper - lower) * (end - start);
    }
    let function = functions.iter::<Object<'_>>().nth(index)?;
    sample_function_at(&function, input)
}

/// Samples a tint-transform function at 33 positions into alternate-space values.
fn sample_function(object: &Object<'_>) -> Option<Vec<Vec<f64>>> {
    const SAMPLES: usize = 32;
    (0..=SAMPLES)
        .map(|index| sample_function_at(object, index as f64 / SAMPLES as f64))
        .collect()
}

/// Evaluates the handful of PostScript calculator operators that tint transforms use.
#[derive(Clone, Debug)]
enum PostScriptToken {
    Word(String),
    Procedure(Vec<PostScriptToken>),
}

#[derive(Clone, Debug)]
enum PostScriptValue {
    Number(f64),
    Procedure(Vec<PostScriptToken>),
}

fn parse_postscript(program: &str) -> Option<Vec<PostScriptToken>> {
    let mut stack: Vec<Vec<PostScriptToken>> = vec![Vec::new()];
    let mut chars = program.chars().peekable();
    while let Some(character) = chars.next() {
        if character == '%' {
            for next in chars.by_ref() {
                if next == '\n' {
                    break;
                }
            }
            continue;
        }
        if character.is_whitespace() {
            continue;
        }
        if character == '{' {
            stack.push(Vec::new());
            continue;
        }
        if character == '}' {
            let finished = stack.pop()?;
            if stack.is_empty() {
                return None;
            }
            stack.last_mut()?.push(PostScriptToken::Procedure(finished));
            continue;
        }
        let mut word = String::new();
        word.push(character);
        while let Some(&next) = chars.peek() {
            if next.is_whitespace() || next == '{' || next == '}' || next == '%' {
                break;
            }
            word.push(chars.next()?);
        }
        stack.last_mut()?.push(PostScriptToken::Word(word));
    }
    if stack.len() == 1 { stack.pop() } else { None }
}

fn pop_ps_number(stack: &mut Vec<PostScriptValue>) -> Option<f64> {
    match stack.pop()? {
        PostScriptValue::Number(value) => Some(value),
        PostScriptValue::Procedure(_) => None,
    }
}

fn pop_ps_procedure(stack: &mut Vec<PostScriptValue>) -> Option<Vec<PostScriptToken>> {
    match stack.pop()? {
        PostScriptValue::Procedure(procedure) => Some(procedure),
        PostScriptValue::Number(_) => None,
    }
}

fn execute_postscript(
    tokens: &[PostScriptToken],
    stack: &mut Vec<PostScriptValue>,
    depth: usize,
) -> Option<()> {
    if depth > 64 {
        return None;
    }
    let push = |stack: &mut Vec<PostScriptValue>, value: f64| {
        stack.push(PostScriptValue::Number(value));
    };
    for token in tokens {
        let word = match token {
            PostScriptToken::Procedure(procedure) => {
                stack.push(PostScriptValue::Procedure(procedure.clone()));
                continue;
            }
            PostScriptToken::Word(word) => word.as_str(),
        };
        match word {
            "dup" => {
                let value = stack.last()?.clone();
                stack.push(value);
            }
            "exch" => {
                let length = stack.len();
                if length < 2 {
                    return None;
                }
                stack.swap(length - 1, length - 2);
            }
            "pop" => {
                stack.pop()?;
            }
            "roll" => {
                let shift = pop_ps_number(stack)? as i64;
                let count = pop_ps_number(stack)? as i64;
                if count < 0 || count as usize > stack.len() {
                    return None;
                }
                let start = stack.len() - count as usize;
                let slice = stack[start..].to_vec();
                let count = slice.len() as i64;
                if count == 0 {
                    continue;
                }
                for (offset, value) in slice.iter().enumerate() {
                    let target = (((offset as i64 + shift) % count) + count) % count;
                    stack[start + target as usize] = value.clone();
                }
            }
            "copy" => {
                let count = pop_ps_number(stack)? as i64;
                if count < 0 || count as usize > stack.len() {
                    return None;
                }
                let start = stack.len() - count as usize;
                let values = stack[start..].to_vec();
                stack.extend(values);
            }
            "index" => {
                let index = pop_ps_number(stack)? as i64;
                if index < 0 || index as usize >= stack.len() {
                    return None;
                }
                let value = stack[stack.len() - 1 - index as usize].clone();
                stack.push(value);
            }
            "if" => {
                let procedure = pop_ps_procedure(stack)?;
                let condition = pop_ps_number(stack)?;
                if condition != 0.0 {
                    execute_postscript(&procedure, stack, depth + 1)?;
                }
            }
            "ifelse" => {
                let false_procedure = pop_ps_procedure(stack)?;
                let true_procedure = pop_ps_procedure(stack)?;
                let condition = pop_ps_number(stack)?;
                let procedure = if condition != 0.0 {
                    true_procedure
                } else {
                    false_procedure
                };
                execute_postscript(&procedure, stack, depth + 1)?;
            }
            "exec" => {
                let procedure = pop_ps_procedure(stack)?;
                execute_postscript(&procedure, stack, depth + 1)?;
            }
            "add" | "sub" | "mul" | "div" => {
                let right = pop_ps_number(stack)?;
                let left = pop_ps_number(stack)?;
                let value = match word {
                    "add" => left + right,
                    "sub" => left - right,
                    "mul" => left * right,
                    _ => {
                        if right == 0.0 {
                            return None;
                        }
                        left / right
                    }
                };
                push(stack, value);
            }
            "neg" | "abs" | "exp" | "ln" | "log" | "sqrt" | "sin" | "cos" | "floor" | "ceiling"
            | "round" | "truncate" | "not" | "cvi" | "cvr" => {
                let value = pop_ps_number(stack)?;
                let result = match word {
                    "neg" => -value,
                    "abs" => value.abs(),
                    "exp" => {
                        let exponent = value;
                        let base = pop_ps_number(stack)?;
                        base.powf(exponent)
                    }
                    "ln" => value.ln(),
                    "log" => value.log10(),
                    "sqrt" => value.sqrt(),
                    "sin" => value.to_radians().sin(),
                    "cos" => value.to_radians().cos(),
                    "floor" => value.floor(),
                    "ceiling" => value.ceil(),
                    "round" => value.round(),
                    "truncate" | "cvi" => value.trunc(),
                    "cvr" => value,
                    _ => (!(value as i64)) as f64,
                };
                push(stack, result);
            }
            "idiv" | "mod" => {
                let right = pop_ps_number(stack)? as i64;
                let left = pop_ps_number(stack)? as i64;
                if right == 0 {
                    return None;
                }
                push(
                    stack,
                    if word == "idiv" {
                        (left / right) as f64
                    } else {
                        (left % right) as f64
                    },
                );
            }
            "atan" => {
                let x = pop_ps_number(stack)?;
                let y = pop_ps_number(stack)?;
                push(stack, y.atan2(x).to_degrees());
            }
            "min" | "max" => {
                let right = pop_ps_number(stack)?;
                let left = pop_ps_number(stack)?;
                push(
                    stack,
                    if word == "min" {
                        left.min(right)
                    } else {
                        left.max(right)
                    },
                );
            }
            "and" | "or" | "xor" | "bitshift" => {
                let right = pop_ps_number(stack)? as i64;
                let left = pop_ps_number(stack)? as i64;
                let result = match word {
                    "and" => left & right,
                    "or" => left | right,
                    "xor" => left ^ right,
                    _ => {
                        if right >= 0 {
                            left.wrapping_shl(right as u32)
                        } else {
                            left.wrapping_shr(right.unsigned_abs() as u32)
                        }
                    }
                };
                push(stack, result as f64);
            }
            "true" => push(stack, 1.0),
            "false" => push(stack, 0.0),
            "eq" | "ne" | "gt" | "ge" | "lt" | "le" => {
                let right = pop_ps_number(stack)?;
                let left = pop_ps_number(stack)?;
                let result = match word {
                    "eq" => left == right,
                    "ne" => left != right,
                    "gt" => left > right,
                    "ge" => left >= right,
                    "lt" => left < right,
                    _ => left <= right,
                };
                push(stack, if result { 1.0 } else { 0.0 });
            }
            other => {
                let value: f64 = other.parse().ok()?;
                push(stack, value);
            }
        }
    }
    Some(())
}

fn evaluate_postscript(program: &[u8], inputs: &[f64]) -> Option<Vec<f64>> {
    let text = String::from_utf8_lossy(program);
    let tokens = parse_postscript(&text)?;
    let mut stack: Vec<PostScriptValue> = inputs
        .iter()
        .copied()
        .map(PostScriptValue::Number)
        .collect();
    execute_postscript(&tokens, &mut stack, 0)?;
    let mut values = Vec::with_capacity(stack.len());
    for value in stack {
        match value {
            PostScriptValue::Number(value) => values.push(value),
            PostScriptValue::Procedure(_) => return None,
        }
    }
    Some(values)
}

/// Builds the paint for a `/Shading` resource (ShadingType 2 or 3).
fn shading_bbox(shadings: &Dict<'_>, name: &[u8]) -> Option<[f64; 4]> {
    let object = shadings.get::<Object<'_>>(name)?;
    let shading = match &object {
        Object::Dict(dictionary) => dictionary,
        Object::Stream(stream) => stream.dict(),
        _ => return None,
    };
    shading_bbox_dict(shading)
}

fn shading_bbox_clip(shadings: &Dict<'_>, name: &[u8], ctm: Matrix) -> Option<Arc<Clip>> {
    let object = shadings.get::<Object<'_>>(name)?;
    let shading = match &object {
        Object::Dict(dictionary) => dictionary,
        Object::Stream(stream) => stream.dict(),
        _ => return None,
    };
    let bbox = shading_bbox_dict(shading)?;
    let matrix = matrix_from_dict(shading, b"Matrix");
    Some(bbox_clip(bbox, matrix.then(ctm)))
}

fn shading_bbox_dict(shading: &Dict<'_>) -> Option<[f64; 4]> {
    let values: Vec<f64> = shading
        .get::<Array<'_>>(b"BBox")?
        .iter::<Object<'_>>()
        .filter_map(|object| number_of(&object))
        .collect();
    if values.len() < 4 {
        return None;
    }
    Some([values[0], values[1], values[2], values[3]])
}

fn bbox_clip(bbox: [f64; 4], transform: Matrix) -> Arc<Clip> {
    let (min_x, max_x) = (bbox[0].min(bbox[2]), bbox[0].max(bbox[2]));
    let (min_y, max_y) = (bbox[1].min(bbox[3]), bbox[1].max(bbox[3]));
    let mut path = Path::new();
    for (index, (x, y)) in [
        (min_x, min_y),
        (max_x, min_y),
        (max_x, max_y),
        (min_x, max_y),
    ]
    .into_iter()
    .enumerate()
    {
        let point = transform.transform_point(Point::new(x, y));
        let point = Point::new(point.x, point.y);
        if index == 0 {
            path.move_to(point);
        } else {
            path.line_to(point);
        }
    }
    path.close();
    Arc::new(Clip {
        path: Arc::new(path),
        rule: FillRule::NonZero,
    })
}

fn shading_paint(
    shadings: &Dict<'_>,
    name: &[u8],
    output_intent: Option<&ColorSpace>,
    page_root: Matrix,
    scene_size: Size,
    outer_transform: Matrix,
) -> Option<(Paint, Arc<Path>, Matrix)> {
    let object = shadings.get::<Object<'_>>(name)?;
    let shading = match &object {
        Object::Dict(dictionary) => dictionary,
        Object::Stream(stream) => stream.dict(),
        _ => return None,
    };
    shading_paint_dict(
        shading,
        output_intent,
        page_root,
        scene_size,
        outer_transform,
    )
}

fn polygon_shading_path(points: [Point; 4]) -> Arc<Path> {
    let mut path = Path::new();
    path.move_to(points[0]);
    path.line_to(points[1]);
    path.line_to(points[2]);
    path.line_to(points[3]);
    path.close();
    Arc::new(path)
}

fn rect_shading_path(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Arc<Path> {
    // A vertical or horizontal gradient is degenerate along one axis, so pad by the
    // larger extent: the clip, not this rectangle, decides where the paint lands.
    let extent = (max_x - min_x).abs().max((max_y - min_y).abs());
    let pad = extent * 16.0 + 100_000.0;
    polygon_shading_path([
        Point::new(min_x - pad, min_y - pad),
        Point::new(max_x + pad, min_y - pad),
        Point::new(max_x + pad, max_y + pad),
        Point::new(min_x - pad, max_y + pad),
    ])
}

fn linear_shading_path(
    start: Point,
    end: Point,
    start_extend: bool,
    end_extend: bool,
) -> Arc<Path> {
    let dx = end.x - start.x;
    let dy = end.y - start.y;
    let length = dx.hypot(dy);
    if length <= 1.0e-9 {
        return rect_shading_path(start.x, start.y, end.x, end.y);
    }
    let ux = dx / length;
    let uy = dy / length;
    let nx = -uy;
    let ny = ux;
    let big = length * 16.0 + 100_000.0;
    let t0 = if start_extend { -big / length } else { 0.0 };
    let t1 = if end_extend { 1.0 + big / length } else { 1.0 };
    let point = |t: f64, normal: f64| {
        Point::new(
            start.x + ux * t * length + nx * normal,
            start.y + uy * t * length + ny * normal,
        )
    };
    polygon_shading_path([
        point(t0, -big),
        point(t1, -big),
        point(t1, big),
        point(t0, big),
    ])
}

fn shading_extend(shading: &Dict<'_>) -> (bool, bool) {
    let flags: Vec<bool> = shading
        .get::<Array<'_>>(b"Extend")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .map(|object| matches!(object, Object::Boolean(true)))
                .collect()
        })
        .unwrap_or_default();
    (
        flags.first().copied().unwrap_or(false),
        flags.get(1).copied().unwrap_or(false),
    )
}

fn circle_subpath(path: &mut Path, center: Point, radius: f64, clockwise: bool) {
    let kappa = 0.552_284_749_830_793_6 * radius;
    if clockwise {
        path.move_to(Point::new(center.x + radius, center.y));
        path.cubic_to(
            Point::new(center.x + radius, center.y - kappa),
            Point::new(center.x + kappa, center.y - radius),
            Point::new(center.x, center.y - radius),
        );
        path.cubic_to(
            Point::new(center.x - kappa, center.y - radius),
            Point::new(center.x - radius, center.y - kappa),
            Point::new(center.x - radius, center.y),
        );
        path.cubic_to(
            Point::new(center.x - radius, center.y + kappa),
            Point::new(center.x - kappa, center.y + radius),
            Point::new(center.x, center.y + radius),
        );
        path.cubic_to(
            Point::new(center.x + kappa, center.y + radius),
            Point::new(center.x + radius, center.y + kappa),
            Point::new(center.x + radius, center.y),
        );
    } else {
        path.move_to(Point::new(center.x + radius, center.y));
        path.cubic_to(
            Point::new(center.x + radius, center.y + kappa),
            Point::new(center.x + kappa, center.y + radius),
            Point::new(center.x, center.y + radius),
        );
        path.cubic_to(
            Point::new(center.x - kappa, center.y + radius),
            Point::new(center.x - radius, center.y + kappa),
            Point::new(center.x - radius, center.y),
        );
        path.cubic_to(
            Point::new(center.x - radius, center.y - kappa),
            Point::new(center.x - kappa, center.y - radius),
            Point::new(center.x, center.y - radius),
        );
        path.cubic_to(
            Point::new(center.x + kappa, center.y - radius),
            Point::new(center.x + radius, center.y - kappa),
            Point::new(center.x + radius, center.y),
        );
    }
    path.close();
}

fn arc_segments(path: &mut Path, center: Point, radius: f64, start: f64, end: f64) {
    let delta = end - start;
    if radius <= 0.0 || delta.abs() <= 1.0e-9 {
        return;
    }
    let segments = (delta.abs() / std::f64::consts::FRAC_PI_2).ceil().max(1.0) as usize;
    let step = delta / segments as f64;
    let mut angle = start;
    for _ in 0..segments {
        let next = angle + step;
        let kappa = 4.0 / 3.0 * (step / 4.0).tan();
        let start_point = Point::new(
            center.x + radius * angle.cos(),
            center.y + radius * angle.sin(),
        );
        let end_point = Point::new(
            center.x + radius * next.cos(),
            center.y + radius * next.sin(),
        );
        let control1 = Point::new(
            start_point.x - kappa * radius * angle.sin(),
            start_point.y + kappa * radius * angle.cos(),
        );
        let control2 = Point::new(
            end_point.x + kappa * radius * next.sin(),
            end_point.y - kappa * radius * next.cos(),
        );
        path.cubic_to(control1, control2, end_point);
        angle = next;
    }
}

fn circle_hull_path(
    start_center: Point,
    start_radius: f64,
    end_center: Point,
    end_radius: f64,
) -> Arc<Path> {
    let dx = end_center.x - start_center.x;
    let dy = end_center.y - start_center.y;
    let distance = dx.hypot(dy);
    if distance <= 1.0e-9 {
        let mut path = Path::new();
        circle_subpath(&mut path, start_center, start_radius.max(end_radius), false);
        return Arc::new(path);
    }
    if (start_radius - end_radius).abs() >= distance - 1.0e-9 {
        let mut path = Path::new();
        if start_radius >= end_radius {
            circle_subpath(&mut path, start_center, start_radius, false);
        } else {
            circle_subpath(&mut path, end_center, end_radius, false);
        }
        return Arc::new(path);
    }
    let theta = dy.atan2(dx);
    let beta = ((start_radius - end_radius) / distance)
        .clamp(-1.0, 1.0)
        .acos();
    let start_angle = theta + beta;
    let end_angle = theta - beta + std::f64::consts::TAU;
    let mut path = Path::new();
    path.move_to(Point::new(
        start_center.x + start_radius * start_angle.cos(),
        start_center.y + start_radius * start_angle.sin(),
    ));
    arc_segments(
        &mut path,
        start_center,
        start_radius,
        start_angle,
        end_angle,
    );
    let end_tangent = Point::new(
        end_center.x + end_radius * (theta - beta).cos(),
        end_center.y + end_radius * (theta - beta).sin(),
    );
    path.line_to(end_tangent);
    arc_segments(
        &mut path,
        end_center,
        end_radius,
        theta - beta,
        theta + beta,
    );
    path.close();
    Arc::new(path)
}

fn radial_shading_path(
    center: Point,
    start_radius: f64,
    end_radius: f64,
    start_extend: bool,
    end_extend: bool,
) -> Arc<Path> {
    let increasing = end_radius >= start_radius;
    let outer = if increasing {
        (!end_extend).then_some(end_radius)
    } else {
        (!start_extend).then_some(start_radius)
    };
    let inner = if increasing {
        if start_extend { 0.0 } else { start_radius }
    } else if end_extend {
        0.0
    } else {
        end_radius
    };
    let outer_radius = outer.unwrap_or(100_000.0);
    if outer_radius <= 0.0 || inner > outer_radius {
        return Arc::new(Path::new());
    }
    let mut path = Path::new();
    circle_subpath(&mut path, center, outer_radius, true);
    if inner > 0.0 {
        circle_subpath(&mut path, center, inner, false);
    }
    Arc::new(path)
}

fn shading_paint_dict(
    shading: &Dict<'_>,
    output_intent: Option<&ColorSpace>,
    page_root: Matrix,
    scene_size: Size,
    outer_transform: Matrix,
) -> Option<(Paint, Arc<Path>, Matrix)> {
    let kind = shading
        .get::<Object<'_>>(b"ShadingType")
        .and_then(|object| number_of(&object))? as i64;
    let coords: Vec<f64> = shading
        .get::<Array<'_>>(b"Coords")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect()
        })
        .unwrap_or_default();
    let stops = shading_stops(shading, output_intent)?;
    let matrix = matrix_from_dict(shading, b"Matrix");
    let (paint, path) = match kind {
        2 if coords.len() >= 4 => {
            let start = Point::new(coords[0], coords[1]);
            let end = Point::new(coords[2], coords[3]);
            let (start_extend, end_extend) = shading_extend(shading);
            (
                Paint::LinearGradient(LinearGradient {
                    start,
                    end,
                    stops,
                    extend: GradientExtend::Pad,
                    extend_start: start_extend,
                    extend_end: end_extend,
                }),
                linear_shading_path(start, end, start_extend, end_extend),
            )
        }
        3 if coords.len() >= 6 => {
            let start_radius = coords[2].max(0.0);
            let end_radius = coords[5].max(0.0);
            let (start_extend, end_extend) = shading_extend(shading);
            let concentric =
                (coords[0] - coords[3]).abs() <= 1.0e-9 && (coords[1] - coords[4]).abs() <= 1.0e-9;
            let visible = page_root.invert().and_then(|page_inverse| {
                let page = page_inverse.transform_rect(Rect::new(
                    0.0,
                    0.0,
                    scene_size.width,
                    scene_size.height,
                ));
                matrix
                    .then(outer_transform)
                    .invert()
                    .map(|inverse| inverse.transform_rect(page))
            });
            let path = if concentric {
                radial_shading_path(
                    Point::new(coords[0], coords[1]),
                    start_radius,
                    end_radius,
                    start_extend,
                    end_extend,
                )
            } else if !start_extend && !end_extend {
                circle_hull_path(
                    Point::new(coords[0], coords[1]),
                    start_radius,
                    Point::new(coords[3], coords[4]),
                    end_radius,
                )
            } else if start_extend && !end_extend && end_radius > start_radius {
                let ratio = start_radius / (end_radius - start_radius);
                let apex = Point::new(
                    coords[0] - ratio * (coords[3] - coords[0]),
                    coords[1] - ratio * (coords[4] - coords[1]),
                );
                circle_hull_path(apex, 0.0, Point::new(coords[3], coords[4]), end_radius)
            } else if end_extend && !start_extend && start_radius > end_radius {
                let ratio = end_radius / (start_radius - end_radius);
                let apex = Point::new(
                    coords[3] + ratio * (coords[3] - coords[0]),
                    coords[4] + ratio * (coords[4] - coords[1]),
                );
                circle_hull_path(Point::new(coords[0], coords[1]), start_radius, apex, 0.0)
            } else if start_extend && !end_extend && start_radius >= end_radius {
                let delta = start_radius - end_radius;
                let start_center = Point::new(coords[0], coords[1]);
                let end_center = Point::new(coords[3], coords[4]);
                let dx = end_center.x - start_center.x;
                let dy = end_center.y - start_center.y;
                let distance = dx.hypot(dy);
                let bound = visible
                    .map(|rect| {
                        let center_x = rect.x + rect.width / 2.0;
                        let center_y = rect.y + rect.height / 2.0;
                        (center_x - start_center.x).hypot(center_y - start_center.y)
                            + (rect.width / 2.0).hypot(rect.height / 2.0)
                    })
                    .unwrap_or(1000.0);
                let denominator = (distance - delta).max(distance * 0.25).max(1.0e-9);
                let steps = ((bound + start_radius + delta) / denominator).max(1.0) * 2.0;
                let far_center =
                    Point::new(start_center.x - steps * dx, start_center.y - steps * dy);
                let far_radius = start_radius + steps * delta;
                circle_hull_path(far_center, far_radius, end_center, end_radius)
            } else if end_extend && !start_extend && end_radius >= start_radius {
                let delta = end_radius - start_radius;
                let start_center = Point::new(coords[0], coords[1]);
                let end_center = Point::new(coords[3], coords[4]);
                let dx = end_center.x - start_center.x;
                let dy = end_center.y - start_center.y;
                let distance = dx.hypot(dy);
                let bound = visible
                    .map(|rect| {
                        let center_x = rect.x + rect.width / 2.0;
                        let center_y = rect.y + rect.height / 2.0;
                        (center_x - end_center.x).hypot(center_y - end_center.y)
                            + (rect.width / 2.0).hypot(rect.height / 2.0)
                    })
                    .unwrap_or(1000.0);
                let denominator = (distance - delta).max(distance * 0.25).max(1.0e-9);
                let steps = ((bound + end_radius + delta) / denominator).max(1.0) * 2.0;
                let far_center = Point::new(end_center.x + steps * dx, end_center.y + steps * dy);
                let far_radius = end_radius + steps * delta;
                circle_hull_path(start_center, start_radius, far_center, far_radius)
            } else {
                let start_center = Point::new(coords[0], coords[1]);
                let end_center = Point::new(coords[3], coords[4]);
                let dx = end_center.x - start_center.x;
                let dy = end_center.y - start_center.y;
                let distance = dx.hypot(dy);
                let bound = visible
                    .map(|rect| {
                        let center_x = rect.x + rect.width / 2.0;
                        let center_y = rect.y + rect.height / 2.0;
                        (center_x - start_center.x).hypot(center_y - start_center.y)
                            + (rect.width / 2.0).hypot(rect.height / 2.0)
                    })
                    .unwrap_or(1000.0);
                let delta = (end_radius - start_radius).abs();
                if delta <= 1.0e-9 {
                    let steps = ((bound + start_radius) / distance.max(1.0e-9)).max(1.0) * 2.0;
                    let far_start =
                        Point::new(start_center.x - steps * dx, start_center.y - steps * dy);
                    let far_end = Point::new(end_center.x + steps * dx, end_center.y + steps * dy);
                    circle_hull_path(far_start, start_radius, far_end, end_radius)
                } else if end_radius > start_radius {
                    let ratio = start_radius / delta;
                    let apex = Point::new(start_center.x - ratio * dx, start_center.y - ratio * dy);
                    let denominator = (distance - delta).max(distance * 0.25).max(1.0e-9);
                    let steps = ((bound + start_radius + delta) / denominator).max(1.0) * 2.0;
                    let far_center =
                        Point::new(end_center.x + steps * dx, end_center.y + steps * dy);
                    let far_radius = end_radius + steps * delta;
                    circle_hull_path(apex, 0.0, far_center, far_radius)
                } else {
                    let ratio = end_radius / delta;
                    let apex = Point::new(end_center.x + ratio * dx, end_center.y + ratio * dy);
                    let denominator = (distance - delta).max(distance * 0.25).max(1.0e-9);
                    let steps = ((bound + end_radius + delta) / denominator).max(1.0) * 2.0;
                    let far_center =
                        Point::new(start_center.x - steps * dx, start_center.y - steps * dy);
                    let far_radius = start_radius + steps * delta;
                    circle_hull_path(far_center, far_radius, apex, 0.0)
                }
            };
            (
                Paint::RadialGradient(RadialGradient {
                    start_center: Point::new(coords[0], coords[1]),
                    start_radius,
                    end_center: Point::new(coords[3], coords[4]),
                    end_radius,
                    stops,
                    extend: GradientExtend::Pad,
                    extend_start: start_extend,
                    extend_end: end_extend,
                    eccentricity: 0.0,
                    angle: 0.0,
                    shading: None,
                }),
                path,
            )
        }
        _ => return None,
    };
    Some((paint, path, matrix))
}

fn matrix_from_dict(dict: &Dict<'_>, key: &[u8]) -> Matrix {
    dict.get::<Array<'_>>(key)
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect::<Vec<f64>>()
        })
        .filter(|values| values.len() >= 6)
        .map(|values| {
            Matrix::new(
                values[0], values[1], values[2], values[3], values[4], values[5],
            )
        })
        .unwrap_or(Matrix::IDENTITY)
}

/// A sampled PDF shading plus any native mesh preserved for writeback.
struct RasterShading {
    image: Arc<ImageAsset>,
    rect: Rect,
    transform: Matrix,
    mesh: Option<MeshFill>,
}

/// Samples a type-1 (function) shading into a small image.
fn shading_type1_dict(
    shading: &Dict<'_>,
    next_asset_id: &Cell<u64>,
    output_intent: Option<&ColorSpace>,
    keep_native_mesh: bool,
) -> Option<RasterShading> {
    let kind = shading
        .get::<Object<'_>>(b"ShadingType")
        .and_then(|object| number_of(&object))? as i64;
    if kind != 1 {
        return None;
    }
    let domain: Vec<f64> = shading
        .get::<Array<'_>>(b"Domain")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect()
        })
        .unwrap_or_else(|| vec![0.0, 1.0, 0.0, 1.0]);
    if domain.len() < 4 {
        return None;
    }
    let function = shading.get::<Object<'_>>(b"Function")?;
    let space = shading
        .get::<Object<'_>>(b"ColorSpace")
        .map(|object| color_space_from_object(&object))
        .map(|space| profiled_color_space(output_intent, &space));
    let width = 64_u32;
    let height = 64_u32;
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for py in 0..height {
        for px in 0..width {
            let x = domain[0] + (f64::from(px) + 0.5) / f64::from(width) * (domain[1] - domain[0]);
            let y = domain[3] - (f64::from(py) + 0.5) / f64::from(height) * (domain[3] - domain[2]);
            let values = sample_function_2d(&function, x, y)?;
            let color = color_for_shading_values(&values, space.as_ref())?;
            rgba.extend_from_slice(&[color.r, color.g, color.b, 255]);
        }
    }
    let png = encode_png_rgba(width, height, &rgba);
    let id = next_asset_id.get() + 1;
    next_asset_id.set(id);
    let image = Arc::new(
        ImageAsset::new(ImageFormat::Png, Arc::from(png), width, height).with_id(AssetId::new(id)),
    );
    let matrix = matrix_from_dict(shading, b"Matrix");
    let mesh = keep_native_mesh
        .then(|| shading_type1_mesh(&domain, matrix, &function, space.as_ref()))
        .flatten();
    let local = Matrix::new(
        (domain[1] - domain[0]) / f64::from(width),
        0.0,
        0.0,
        -(domain[3] - domain[2]) / f64::from(height),
        domain[0],
        domain[3],
    );
    Some(RasterShading {
        image,
        rect: Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
        transform: local.then(matrix),
        mesh,
    })
}

fn color_for_shading_values(values: &[f64], space: Option<&ColorSpace>) -> Option<Rgba> {
    space
        .and_then(|space| rgba_for_space(space, values))
        .or_else(|| rgba_from_components(values))
}

/// Triangularizes a type 1 function shading over its domain at the sampling grid.
fn shading_type1_mesh(
    domain: &[f64],
    matrix: Matrix,
    function: &Object<'_>,
    space: Option<&ColorSpace>,
) -> Option<MeshFill> {
    const GRID: usize = 64;
    if !(domain[1] > domain[0] && domain[3] > domain[2]) {
        return None;
    }
    let mut points = Vec::with_capacity(GRID * GRID);
    for row in 0..GRID {
        let y = domain[3] - row as f64 / (GRID - 1) as f64 * (domain[3] - domain[2]);
        for column in 0..GRID {
            let x = domain[0] + column as f64 / (GRID - 1) as f64 * (domain[1] - domain[0]);
            let values = sample_function_2d(function, x, y)?;
            let color = color_for_shading_values(&values, space)?;
            points.push(MeshPoint {
                position: matrix.apply(Point::new(x, y)),
                color: Rgba::new(color.r, color.g, color.b, 255),
            });
        }
    }
    let mut triangles = Vec::with_capacity((GRID - 1) * (GRID - 1) * 2);
    for row in 0..GRID - 1 {
        for column in 0..GRID - 1 {
            let a = row * GRID + column;
            let b = a + 1;
            let c = a + GRID;
            let d = c + 1;
            triangles.push([a, b, c]);
            triangles.push([b, d, c]);
        }
    }
    Some(MeshFill {
        points,
        triangles: Some(triangles),
        vertices_per_row: None,
        back_color: None,
        extend: false,
        alpha: 1.0,
    })
}

fn shading_raster_object(
    object: &Object<'_>,
    next_asset_id: &Cell<u64>,
    output_intent: Option<&ColorSpace>,
    keep_native_mesh: bool,
) -> Option<RasterShading> {
    let (dict, stream) = match object {
        Object::Dict(dictionary) => (dictionary, None),
        Object::Stream(stream) => (stream.dict(), Some(stream)),
        _ => return None,
    };
    let kind = dict
        .get::<Object<'_>>(b"ShadingType")
        .and_then(|object| number_of(&object))? as i64;
    if kind == 4 || kind == 5 {
        return shading_mesh_stream(
            stream?,
            kind,
            next_asset_id,
            output_intent,
            keep_native_mesh,
        );
    }
    if kind == 6 || kind == 7 {
        return shading_patch_mesh_stream(
            stream?,
            kind,
            next_asset_id,
            output_intent,
            keep_native_mesh,
        );
    }
    shading_type1_dict(dict, next_asset_id, output_intent, keep_native_mesh)
}

#[derive(Clone)]
struct MeshVertex {
    point: Point,
    color: Rgba,
}

struct MeshBitReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl MeshBitReader<'_> {
    fn read(&mut self, bits: usize) -> Option<u64> {
        let value = read_bits(self.data, self.position, bits)?;
        self.position = self.position.checked_add(bits)?;
        Some(value)
    }
}

#[allow(clippy::too_many_arguments)]
fn read_mesh_vertex(
    reader: &mut MeshBitReader<'_>,
    bits_coordinate: usize,
    bits_component: usize,
    components: usize,
    decode: &[f64],
    raw_space: Option<&ColorSpace>,
    space: Option<&ColorSpace>,
    function: Option<&Object<'_>>,
) -> Option<MeshVertex> {
    let max_coordinate = ((1_u64 << bits_coordinate) - 1) as f64;
    let x =
        decode[0] + reader.read(bits_coordinate)? as f64 / max_coordinate * (decode[1] - decode[0]);
    let y =
        decode[2] + reader.read(bits_coordinate)? as f64 / max_coordinate * (decode[3] - decode[2]);
    let max_component = ((1_u64 << bits_component) - 1) as f64;
    let mut values = Vec::with_capacity(components);
    for index in 0..components {
        let raw = reader.read(bits_component)? as f64 / max_component;
        let lower = decode.get(4 + 2 * index).copied().unwrap_or(0.0);
        let upper = decode.get(5 + 2 * index).copied().unwrap_or(1.0);
        values.push(lower + raw * (upper - lower));
    }
    let (color, source_values) = if let Some(function) = function {
        let mapped = sample_function_at(function, values.first().copied().unwrap_or(0.0))?;
        let color = match space {
            Some(space) => {
                rgba_for_space(space, &mapped).or_else(|| rgba_from_components(&mapped))?
            }
            None => rgba_from_components(&mapped)?,
        };
        (color, mapped)
    } else {
        let color = match space {
            Some(space) => {
                rgba_for_space(space, &values).or_else(|| rgba_from_components(&values))?
            }
            None => rgba_from_components(&values)?,
        };
        (color, values)
    };
    let color = match raw_space.and_then(|space| source_color_for_space(space, &source_values)) {
        Some(source) => color.with_source(source),
        None => color,
    };
    Some(MeshVertex {
        point: Point::new(x, y),
        color,
    })
}

fn shading_mesh_stream(
    stream: &Stream<'_>,
    kind: i64,
    next_asset_id: &Cell<u64>,
    output_intent: Option<&ColorSpace>,
    keep_native_mesh: bool,
) -> Option<RasterShading> {
    let dict = stream.dict();
    let bits_coordinate = dict
        .get::<Object<'_>>(b"BitsPerCoordinate")
        .and_then(|object| number_of(&object))
        .unwrap_or(16.0) as usize;
    let bits_component = dict
        .get::<Object<'_>>(b"BitsPerComponent")
        .and_then(|object| number_of(&object))
        .unwrap_or(8.0) as usize;
    let bits_flag = dict
        .get::<Object<'_>>(b"BitsPerFlag")
        .and_then(|object| number_of(&object))
        .unwrap_or(2.0) as usize;
    if bits_coordinate == 0
        || bits_coordinate > 32
        || bits_component == 0
        || bits_component > 32
        || bits_flag == 0
        || bits_flag > 8
    {
        return None;
    }
    let function = dict.get::<Object<'_>>(b"Function");
    let raw_space = dict
        .get::<Object<'_>>(b"ColorSpace")
        .map(|object| color_space_from_object(&object));
    let space = raw_space
        .as_ref()
        .map(|space| profiled_color_space(output_intent, space));
    let components = if function.is_some() {
        1
    } else {
        space.as_ref().map(ColorSpace::components).unwrap_or(1)
    };
    let mut decode: Vec<f64> = dict
        .get::<Array<'_>>(b"Decode")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect()
        })
        .unwrap_or_default();
    while decode.len() < 4 + 2 * components {
        decode.push(if decode.len().is_multiple_of(2) {
            0.0
        } else {
            1.0
        });
    }
    if decode.len() < 4 + 2 * components {
        return None;
    }
    let data = stream.decoded_data().ok()?;
    let mut reader = MeshBitReader {
        data: &data,
        position: 0,
    };
    let mut triangles: Vec<[MeshVertex; 3]> = Vec::new();
    if kind == 4 {
        let mut previous: Option<[MeshVertex; 3]> = None;
        while reader.position + bits_flag <= data.len() * 8 {
            let Some(flag) = reader.read(bits_flag) else {
                break;
            };
            if flag == 0 {
                let Some(first) = read_mesh_vertex(
                    &mut reader,
                    bits_coordinate,
                    bits_component,
                    components,
                    &decode,
                    raw_space.as_ref(),
                    space.as_ref(),
                    function.as_ref(),
                ) else {
                    break;
                };
                if reader.read(bits_flag).is_none() {
                    break;
                }
                let Some(second) = read_mesh_vertex(
                    &mut reader,
                    bits_coordinate,
                    bits_component,
                    components,
                    &decode,
                    raw_space.as_ref(),
                    space.as_ref(),
                    function.as_ref(),
                ) else {
                    break;
                };
                if reader.read(bits_flag).is_none() {
                    break;
                }
                let Some(third) = read_mesh_vertex(
                    &mut reader,
                    bits_coordinate,
                    bits_component,
                    components,
                    &decode,
                    raw_space.as_ref(),
                    space.as_ref(),
                    function.as_ref(),
                ) else {
                    break;
                };
                let triangle = [first, second, third];
                triangles.push(triangle.clone());
                previous = Some(triangle);
            } else if flag == 1 || flag == 2 {
                let Some(previous_triangle) = previous else {
                    break;
                };
                let Some(vertex) = read_mesh_vertex(
                    &mut reader,
                    bits_coordinate,
                    bits_component,
                    components,
                    &decode,
                    raw_space.as_ref(),
                    space.as_ref(),
                    function.as_ref(),
                ) else {
                    break;
                };
                let triangle = if flag == 1 {
                    [
                        previous_triangle[1].clone(),
                        previous_triangle[2].clone(),
                        vertex,
                    ]
                } else {
                    [
                        previous_triangle[0].clone(),
                        previous_triangle[2].clone(),
                        vertex,
                    ]
                };
                triangles.push(triangle.clone());
                previous = Some(triangle);
            } else {
                break;
            }
            if triangles.len() >= MAX_MESH_TRIANGLES {
                break;
            }
        }
    } else {
        let vertices_per_row = dict
            .get::<Object<'_>>(b"VerticesPerRow")
            .and_then(|object| number_of(&object))?
            .max(2.0) as usize;
        let mut vertices = Vec::new();
        while vertices.len() < 65_536 {
            let Some(vertex) = read_mesh_vertex(
                &mut reader,
                bits_coordinate,
                bits_component,
                components,
                &decode,
                raw_space.as_ref(),
                space.as_ref(),
                function.as_ref(),
            ) else {
                break;
            };
            vertices.push(vertex);
        }
        let rows = vertices.len() / vertices_per_row;
        if rows >= 2 {
            for row in 0..rows - 1 {
                for column in 0..vertices_per_row - 1 {
                    let a = vertices[row * vertices_per_row + column].clone();
                    let b = vertices[row * vertices_per_row + column + 1].clone();
                    let c = vertices[(row + 1) * vertices_per_row + column].clone();
                    let d = vertices[(row + 1) * vertices_per_row + column + 1].clone();
                    triangles.push([a, b.clone(), c.clone()]);
                    triangles.push([b, d, c]);
                }
            }
        }
    }
    mesh_image(triangles, dict, next_asset_id, keep_native_mesh)
}

#[derive(Clone)]
struct MeshPatch {
    points: [[Point; 4]; 4],
    colors: [[Rgba; 2]; 2],
}

impl MeshPatch {
    fn zero() -> Self {
        Self {
            points: [[Point::default(); 4]; 4],
            colors: std::array::from_fn(|_| std::array::from_fn(|_| Rgba::BLACK.clone())),
        }
    }

    fn fill_coons_interior(&mut self) {
        for (u_row, v_col) in [(1, 1), (1, 2), (2, 1), (2, 2)] {
            let (fa, fb, fc, fd, fe, ff, fg, fh) = match (u_row, v_col) {
                (1, 1) => (
                    (0, 0),
                    (0, 1),
                    (1, 0),
                    (0, 3),
                    (3, 0),
                    (3, 1),
                    (1, 3),
                    (3, 3),
                ),
                (1, 2) => (
                    (0, 3),
                    (0, 2),
                    (1, 3),
                    (0, 0),
                    (3, 3),
                    (3, 2),
                    (1, 0),
                    (3, 0),
                ),
                (2, 1) => (
                    (3, 0),
                    (3, 1),
                    (2, 0),
                    (3, 3),
                    (0, 0),
                    (0, 1),
                    (2, 3),
                    (0, 3),
                ),
                _ => (
                    (3, 3),
                    (3, 2),
                    (2, 3),
                    (3, 0),
                    (0, 3),
                    (0, 2),
                    (2, 0),
                    (0, 0),
                ),
            };
            let a = self.points[fa.0][fa.1];
            let b = self.points[fb.0][fb.1];
            let c = self.points[fc.0][fc.1];
            let d = self.points[fd.0][fd.1];
            let e = self.points[fe.0][fe.1];
            let f = self.points[ff.0][ff.1];
            let g = self.points[fg.0][fg.1];
            let h = self.points[fh.0][fh.1];
            self.points[u_row][v_col] = Point::new(
                (-4.0 * a.x + 6.0 * (b.x + c.x) - 2.0 * (d.x + e.x) + 3.0 * (f.x + g.x) - h.x)
                    / 9.0,
                (-4.0 * a.y + 6.0 * (b.y + c.y) - 2.0 * (d.y + e.y) + 3.0 * (f.y + g.y) - h.y)
                    / 9.0,
            );
        }
    }
}

fn read_mesh_color(
    reader: &mut MeshBitReader<'_>,
    bits_component: usize,
    components: usize,
    decode: &[f64],
    raw_space: Option<&ColorSpace>,
    space: Option<&ColorSpace>,
    function: Option<&Object<'_>>,
) -> Option<Rgba> {
    let max = ((1_u64 << bits_component) - 1) as f64;
    let mut values = Vec::with_capacity(components);
    for index in 0..components {
        let raw = reader.read(bits_component)? as f64 / max;
        let lower = decode.get(4 + 2 * index).copied().unwrap_or(0.0);
        let upper = decode.get(5 + 2 * index).copied().unwrap_or(1.0);
        values.push(lower + raw * (upper - lower));
    }
    let (color, source_values) = if let Some(function) = function {
        let mapped = sample_function_at(function, values.first().copied().unwrap_or(0.0))?;
        let color = match space {
            Some(space) => {
                rgba_for_space(space, &mapped).or_else(|| rgba_from_components(&mapped))?
            }
            None => rgba_from_components(&mapped)?,
        };
        (color, mapped)
    } else {
        let color = match space {
            Some(space) => {
                rgba_for_space(space, &values).or_else(|| rgba_from_components(&values))?
            }
            None => rgba_from_components(&values)?,
        };
        (color, values)
    };
    Some(
        match raw_space.and_then(|space| source_color_for_space(space, &source_values)) {
            Some(source) => color.with_source(source),
            None => color,
        },
    )
}

fn read_patch_points(
    reader: &mut MeshBitReader<'_>,
    count: usize,
    bits_coordinate: usize,
    decode: &[f64],
) -> Option<Vec<Point>> {
    let max = ((1_u64 << bits_coordinate) - 1) as f64;
    let mut points = Vec::with_capacity(count);
    for _ in 0..count {
        let x = decode[0] + reader.read(bits_coordinate)? as f64 / max * (decode[1] - decode[0]);
        let y = decode[2] + reader.read(bits_coordinate)? as f64 / max * (decode[3] - decode[2]);
        points.push(Point::new(x, y));
    }
    Some(points)
}

fn patch_from_points(
    kind: i64,
    flag: u64,
    previous: Option<&MeshPatch>,
    points: &[Point],
    colors: &[Rgba],
) -> Option<MeshPatch> {
    let mut patch = MeshPatch::zero();
    if kind == 6 {
        match flag {
            0 if points.len() >= 12 && colors.len() >= 4 => {
                patch.points[0][0] = points[0];
                patch.points[0][1] = points[1];
                patch.points[0][2] = points[2];
                patch.points[0][3] = points[3];
                patch.points[1][3] = points[4];
                patch.points[2][3] = points[5];
                patch.points[3][3] = points[6];
                patch.points[3][2] = points[7];
                patch.points[3][1] = points[8];
                patch.points[3][0] = points[9];
                patch.points[2][0] = points[10];
                patch.points[1][0] = points[11];
                patch.colors[0][0] = colors[0].clone();
                patch.colors[0][1] = colors[1].clone();
                patch.colors[1][1] = colors[2].clone();
                patch.colors[1][0] = colors[3].clone();
                patch.fill_coons_interior();
            }
            1..=3 if points.len() >= 8 && colors.len() >= 2 => {
                let previous = previous?;
                match flag {
                    1 => {
                        for row in 0..4 {
                            patch.points[row][0] = previous.points[row][3];
                        }
                        patch.colors[0][0] = previous.colors[0][1].clone();
                        patch.colors[1][0] = previous.colors[1][1].clone();
                        patch.points[0][1] = points[0];
                        patch.points[0][2] = points[1];
                        patch.points[0][3] = points[2];
                        patch.points[1][3] = points[3];
                        patch.points[2][3] = points[4];
                        patch.points[3][3] = points[5];
                        patch.points[3][2] = points[6];
                        patch.points[3][1] = points[7];
                        patch.colors[0][1] = colors[0].clone();
                        patch.colors[1][1] = colors[1].clone();
                    }
                    2 => {
                        for column in 0..4 {
                            patch.points[0][column] = previous.points[3][column];
                        }
                        patch.colors[0][0] = previous.colors[1][0].clone();
                        patch.colors[0][1] = previous.colors[1][1].clone();
                        patch.points[1][3] = points[0];
                        patch.points[2][3] = points[1];
                        patch.points[3][3] = points[2];
                        patch.points[3][2] = points[3];
                        patch.points[3][1] = points[4];
                        patch.points[3][0] = points[5];
                        patch.points[2][0] = points[6];
                        patch.points[1][0] = points[7];
                        patch.colors[1][1] = colors[0].clone();
                        patch.colors[1][0] = colors[1].clone();
                    }
                    _ => {
                        for row in 0..4 {
                            patch.points[row][3] = previous.points[row][0];
                        }
                        patch.colors[0][1] = previous.colors[0][0].clone();
                        patch.colors[1][1] = previous.colors[1][0].clone();
                        patch.points[3][2] = points[0];
                        patch.points[3][1] = points[1];
                        patch.points[3][0] = points[2];
                        patch.points[2][0] = points[3];
                        patch.points[1][0] = points[4];
                        patch.points[0][0] = points[5];
                        patch.points[0][1] = points[6];
                        patch.points[0][2] = points[7];
                        patch.colors[0][0] = colors[0].clone();
                        patch.colors[1][0] = colors[1].clone();
                    }
                }
                patch.fill_coons_interior();
            }
            _ => return None,
        }
    } else {
        match flag {
            0 if points.len() >= 16 && colors.len() >= 4 => {
                patch.points[0][0] = points[0];
                patch.points[0][1] = points[1];
                patch.points[0][2] = points[2];
                patch.points[0][3] = points[3];
                patch.points[1][3] = points[4];
                patch.points[2][3] = points[5];
                patch.points[3][3] = points[6];
                patch.points[3][2] = points[7];
                patch.points[3][1] = points[8];
                patch.points[3][0] = points[9];
                patch.points[2][0] = points[10];
                patch.points[1][0] = points[11];
                patch.points[1][1] = points[12];
                patch.points[1][2] = points[13];
                patch.points[2][2] = points[14];
                patch.points[2][1] = points[15];
                patch.colors[0][0] = colors[0].clone();
                patch.colors[0][1] = colors[1].clone();
                patch.colors[1][1] = colors[2].clone();
                patch.colors[1][0] = colors[3].clone();
            }
            1..=3 if points.len() >= 12 && colors.len() >= 2 => {
                let previous = previous?;
                match flag {
                    1 => {
                        for row in 0..4 {
                            patch.points[row][0] = previous.points[row][3];
                        }
                        patch.colors[0][0] = previous.colors[0][1].clone();
                        patch.colors[1][0] = previous.colors[1][1].clone();
                        patch.points[0][1] = points[0];
                        patch.points[0][2] = points[1];
                        patch.points[0][3] = points[2];
                        patch.points[1][3] = points[3];
                        patch.points[2][3] = points[4];
                        patch.points[3][3] = points[5];
                        patch.points[3][2] = points[6];
                        patch.points[3][1] = points[7];
                        patch.points[1][1] = points[8];
                        patch.points[1][2] = points[9];
                        patch.points[2][2] = points[10];
                        patch.points[2][1] = points[11];
                        patch.colors[0][1] = colors[0].clone();
                        patch.colors[1][1] = colors[1].clone();
                    }
                    2 => {
                        for column in 0..4 {
                            patch.points[0][column] = previous.points[3][column];
                        }
                        patch.colors[0][0] = previous.colors[1][0].clone();
                        patch.colors[0][1] = previous.colors[1][1].clone();
                        patch.points[1][3] = points[0];
                        patch.points[2][3] = points[1];
                        patch.points[3][3] = points[2];
                        patch.points[3][2] = points[3];
                        patch.points[3][1] = points[4];
                        patch.points[3][0] = points[5];
                        patch.points[2][0] = points[6];
                        patch.points[1][0] = points[7];
                        patch.points[1][1] = points[8];
                        patch.points[1][2] = points[9];
                        patch.points[2][2] = points[10];
                        patch.points[2][1] = points[11];
                        patch.colors[1][1] = colors[0].clone();
                        patch.colors[1][0] = colors[1].clone();
                    }
                    _ => {
                        for row in 0..4 {
                            patch.points[row][3] = previous.points[row][0];
                        }
                        patch.colors[0][1] = previous.colors[0][0].clone();
                        patch.colors[1][1] = previous.colors[1][0].clone();
                        patch.points[3][2] = points[0];
                        patch.points[3][1] = points[1];
                        patch.points[3][0] = points[2];
                        patch.points[2][0] = points[3];
                        patch.points[1][0] = points[4];
                        patch.points[0][0] = points[5];
                        patch.points[0][1] = points[6];
                        patch.points[0][2] = points[7];
                        patch.points[1][1] = points[8];
                        patch.points[1][2] = points[9];
                        patch.points[2][2] = points[10];
                        patch.points[2][1] = points[11];
                        patch.colors[0][0] = colors[0].clone();
                        patch.colors[1][0] = colors[1].clone();
                    }
                }
            }
            _ => return None,
        }
    }
    Some(patch)
}

fn patch_surface_point(patch: &MeshPatch, u: f64, v: f64) -> Point {
    let bu = [
        (1.0 - u) * (1.0 - u) * (1.0 - u),
        3.0 * (1.0 - u) * (1.0 - u) * u,
        3.0 * (1.0 - u) * u * u,
        u * u * u,
    ];
    let bv = [
        (1.0 - v) * (1.0 - v) * (1.0 - v),
        3.0 * (1.0 - v) * (1.0 - v) * v,
        3.0 * (1.0 - v) * v * v,
        v * v * v,
    ];
    let mut x = 0.0;
    let mut y = 0.0;
    for row in 0..4 {
        for column in 0..4 {
            let weight = bu[row] * bv[column];
            x += weight * patch.points[row][column].x;
            y += weight * patch.points[row][column].y;
        }
    }
    Point::new(x, y)
}

fn patch_surface_color(patch: &MeshPatch, u: f64, v: f64) -> Rgba {
    let weights = [(1.0 - u) * (1.0 - v), (1.0 - u) * v, u * (1.0 - v), u * v];
    let colors = [
        patch.colors[0][0].clone(),
        patch.colors[0][1].clone(),
        patch.colors[1][0].clone(),
        patch.colors[1][1].clone(),
    ];
    let channel = |selector: fn(&Rgba) -> u8| {
        let value = weights
            .iter()
            .zip(colors.iter())
            .map(|(weight, color)| weight * f64::from(selector(color)))
            .sum::<f64>();
        value.round().clamp(0.0, 255.0) as u8
    };
    Rgba::new(
        channel(|color| color.r),
        channel(|color| color.g),
        channel(|color| color.b),
        255,
    )
}

fn tessellate_patch(patch: &MeshPatch, triangles: &mut Vec<[MeshVertex; 3]>) {
    const STEPS: usize = 6;
    for row in 0..STEPS {
        for column in 0..STEPS {
            let u0 = row as f64 / STEPS as f64;
            let u1 = (row + 1) as f64 / STEPS as f64;
            let v0 = column as f64 / STEPS as f64;
            let v1 = (column + 1) as f64 / STEPS as f64;
            let vertex = |u: f64, v: f64| MeshVertex {
                point: patch_surface_point(patch, u, v),
                color: patch_surface_color(patch, u, v),
            };
            let a = vertex(u0, v0);
            let b = vertex(u0, v1);
            let c = vertex(u1, v0);
            let d = vertex(u1, v1);
            triangles.push([a, b.clone(), c.clone()]);
            triangles.push([b, d, c]);
        }
    }
}

fn shading_patch_mesh_stream(
    stream: &Stream<'_>,
    kind: i64,
    next_asset_id: &Cell<u64>,
    output_intent: Option<&ColorSpace>,
    keep_native_mesh: bool,
) -> Option<RasterShading> {
    let dict = stream.dict();
    let bits_coordinate = dict
        .get::<Object<'_>>(b"BitsPerCoordinate")
        .and_then(|object| number_of(&object))
        .unwrap_or(16.0) as usize;
    let bits_component = dict
        .get::<Object<'_>>(b"BitsPerComponent")
        .and_then(|object| number_of(&object))
        .unwrap_or(8.0) as usize;
    let bits_flag = dict
        .get::<Object<'_>>(b"BitsPerFlag")
        .and_then(|object| number_of(&object))
        .unwrap_or(2.0) as usize;
    if bits_coordinate == 0
        || bits_coordinate > 32
        || bits_component == 0
        || bits_component > 32
        || bits_flag == 0
        || bits_flag > 8
    {
        return None;
    }
    let function = dict.get::<Object<'_>>(b"Function");
    let raw_space = dict
        .get::<Object<'_>>(b"ColorSpace")
        .map(|object| color_space_from_object(&object));
    let space = raw_space
        .as_ref()
        .map(|space| profiled_color_space(output_intent, space));
    let components = if function.is_some() {
        1
    } else {
        space.as_ref().map(ColorSpace::components).unwrap_or(1)
    };
    let mut decode: Vec<f64> = dict
        .get::<Array<'_>>(b"Decode")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect()
        })
        .unwrap_or_default();
    while decode.len() < 4 + 2 * components {
        decode.push(if decode.len().is_multiple_of(2) {
            0.0
        } else {
            1.0
        });
    }
    let data = stream.decoded_data().ok()?;
    let mut reader = MeshBitReader {
        data: &data,
        position: 0,
    };
    let mut triangles: Vec<[MeshVertex; 3]> = Vec::new();
    let mut previous: Option<MeshPatch> = None;
    while reader.position + bits_flag <= data.len() * 8 && triangles.len() < MAX_MESH_TRIANGLES {
        let Some(flag) = reader.read(bits_flag) else {
            break;
        };
        let (point_count, color_count) = match (kind, flag) {
            (6, 0) => (12, 4),
            (6, 1..=3) => (8, 2),
            (7, 0) => (16, 4),
            (7, 1..=3) => (12, 2),
            _ => break,
        };
        let Some(points) = read_patch_points(&mut reader, point_count, bits_coordinate, &decode)
        else {
            break;
        };
        let mut colors = Vec::with_capacity(color_count);
        let mut failed = false;
        for _ in 0..color_count {
            let Some(color) = read_mesh_color(
                &mut reader,
                bits_component,
                components,
                &decode,
                raw_space.as_ref(),
                space.as_ref(),
                function.as_ref(),
            ) else {
                failed = true;
                break;
            };
            colors.push(color);
        }
        if failed {
            break;
        }
        let Some(patch) = patch_from_points(kind, flag, previous.as_ref(), &points, &colors) else {
            break;
        };
        tessellate_patch(&patch, &mut triangles);
        previous = Some(patch);
    }
    mesh_image(triangles, dict, next_asset_id, keep_native_mesh)
}

/// Maximum triangles retained while extracting a mesh shading.
const MAX_MESH_TRIANGLES: usize = 1_048_576;

fn mesh_image(
    triangles: Vec<[MeshVertex; 3]>,
    dict: &Dict<'_>,
    next_asset_id: &Cell<u64>,
    keep_native_mesh: bool,
) -> Option<RasterShading> {
    if triangles.is_empty() {
        return None;
    }
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for triangle in &triangles {
        for vertex in triangle {
            min_x = min_x.min(vertex.point.x);
            min_y = min_y.min(vertex.point.y);
            max_x = max_x.max(vertex.point.x);
            max_y = max_y.max(vertex.point.y);
        }
    }
    let width = max_x - min_x;
    let height = max_y - min_y;
    if !(width > 0.0 && height > 0.0) {
        return None;
    }
    let (image_width, image_height) = if width >= height {
        (
            128_u32,
            ((128.0 * height / width).round() as u32).clamp(1, 128),
        )
    } else {
        (
            ((128.0 * width / height).round() as u32).clamp(1, 128),
            128_u32,
        )
    };
    let mut rgba = vec![0_u8; (image_width * image_height * 4) as usize];
    for py in 0..image_height {
        for px in 0..image_width {
            let x = min_x + (f64::from(px) + 0.5) / f64::from(image_width) * width;
            let y = max_y - (f64::from(py) + 0.5) / f64::from(image_height) * height;
            for triangle in &triangles {
                let [a, b, c] = triangle;
                let denominator = (b.point.y - c.point.y) * (a.point.x - c.point.x)
                    + (c.point.x - b.point.x) * (a.point.y - c.point.y);
                if denominator.abs() < 1.0e-12 {
                    continue;
                }
                let wa = ((b.point.y - c.point.y) * (x - c.point.x)
                    + (c.point.x - b.point.x) * (y - c.point.y))
                    / denominator;
                let wb = ((c.point.y - a.point.y) * (x - c.point.x)
                    + (a.point.x - c.point.x) * (y - c.point.y))
                    / denominator;
                let wc = 1.0 - wa - wb;
                if wa < -1.0e-6 || wb < -1.0e-6 || wc < -1.0e-6 {
                    continue;
                }
                let interpolate = |channel: fn(&Rgba) -> u8| {
                    let value = wa * f64::from(channel(&a.color))
                        + wb * f64::from(channel(&b.color))
                        + wc * f64::from(channel(&c.color));
                    value.round().clamp(0.0, 255.0) as u8
                };
                let start = ((py * image_width + px) * 4) as usize;
                rgba[start] = interpolate(|color| color.r);
                rgba[start + 1] = interpolate(|color| color.g);
                rgba[start + 2] = interpolate(|color| color.b);
                rgba[start + 3] = 255;
                break;
            }
        }
    }
    let png = encode_png_rgba(image_width, image_height, &rgba);
    let id = next_asset_id.get() + 1;
    next_asset_id.set(id);
    let image = Arc::new(
        ImageAsset::new(ImageFormat::Png, Arc::from(png), image_width, image_height)
            .with_id(AssetId::new(id)),
    );
    let matrix = matrix_from_dict(dict, b"Matrix");
    let local = Matrix::new(
        width / f64::from(image_width),
        0.0,
        0.0,
        -height / f64::from(image_height),
        min_x,
        max_y,
    );
    let mesh = (keep_native_mesh && triangles.len() <= MAX_MESH_TRIANGLES).then(|| {
        let mut points = Vec::with_capacity(triangles.len() * 3);
        let mut indices = Vec::with_capacity(triangles.len());
        for triangle in &triangles {
            let base = points.len();
            for vertex in triangle {
                points.push(MeshPoint {
                    position: matrix.apply(vertex.point),
                    color: Rgba::new(vertex.color.r, vertex.color.g, vertex.color.b, 255),
                });
            }
            indices.push([base, base + 1, base + 2]);
        }
        MeshFill {
            points,
            triangles: Some(indices),
            vertices_per_row: None,
            back_color: None,
            extend: false,
            alpha: 1.0,
        }
    });
    Some(RasterShading {
        image,
        rect: Rect::new(0.0, 0.0, f64::from(image_width), f64::from(image_height)),
        transform: local.then(matrix),
        mesh,
    })
}

fn shading_type1(
    shadings: &Dict<'_>,
    name: &[u8],
    next_asset_id: &Cell<u64>,
    output_intent: Option<&ColorSpace>,
) -> Option<RasterShading> {
    let object = shadings.get::<Object<'_>>(name)?;
    shading_raster_object(&object, next_asset_id, output_intent, true)
}

fn mesh_bounds_clip(mesh: &MeshFill) -> Option<Arc<Clip>> {
    let mut min_x = f64::INFINITY;
    let mut min_y = f64::INFINITY;
    let mut max_x = f64::NEG_INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for point in &mesh.points {
        if !point.position.x.is_finite() || !point.position.y.is_finite() {
            return None;
        }
        min_x = min_x.min(point.position.x);
        min_y = min_y.min(point.position.y);
        max_x = max_x.max(point.position.x);
        max_y = max_y.max(point.position.y);
    }
    if !(max_x > min_x && max_y > min_y) {
        return None;
    }
    let mut path = Path::new();
    path.move_to(Point::new(min_x, min_y));
    path.line_to(Point::new(max_x, min_y));
    path.line_to(Point::new(max_x, max_y));
    path.line_to(Point::new(min_x, max_y));
    path.close();
    Some(Arc::new(Clip {
        path: Arc::new(path),
        rule: FillRule::NonZero,
    }))
}

fn native_mesh_element(
    mut mesh: MeshFill,
    approximation: Element,
    ctm: Matrix,
    alpha: f32,
) -> Element {
    for point in &mut mesh.points {
        point.position = ctm.apply(point.position);
    }
    mesh.alpha = alpha;
    let Some(clip) = mesh_bounds_clip(&mesh) else {
        return approximation;
    };
    Element::Group(Group {
        clip: Some(clip),
        native_fill: Some(Arc::new(NativeFill::Mesh(mesh))),
        children: vec![approximation],
        ..Group::default()
    })
}

fn shading_type1_pattern(
    patterns: &Dict<'_>,
    name: &[u8],
    state: &State,
    next_asset_id: &Cell<u64>,
) -> Option<PatternPaint> {
    let pattern = patterns.get::<Stream<'_>>(name)?;
    let dict = pattern.dict();
    let kind = dict
        .get::<Object<'_>>(b"PatternType")
        .and_then(|object| number_of(&object))?;
    if (kind - 2.0).abs() > f64::EPSILON {
        return None;
    }
    let shading_object = dict.get::<Object<'_>>(b"Shading")?;
    let shading_dict = match &shading_object {
        Object::Dict(dictionary) => dictionary,
        Object::Stream(stream) => stream.dict(),
        _ => return None,
    };
    let RasterShading {
        image,
        rect,
        transform,
        mesh,
    } = shading_raster_object(
        &shading_object,
        next_asset_id,
        state.output_intent.as_deref(),
        true,
    )?;
    let pattern_matrix = matrix_from_dict(dict, b"Matrix");
    let transform = transform.then(pattern_matrix).then(state.ctm);
    let clip = shading_bbox_dict(shading_dict).map(|bbox| {
        let shading_matrix = matrix_from_dict(shading_dict, b"Matrix");
        bbox_clip(bbox, shading_matrix.then(pattern_matrix).then(state.ctm))
    });
    let mut group = Group {
        children: vec![Element::Image(ImageElement {
            image,
            rect,
            transform,
            alpha: state.fill_alpha,
        })],
        clip,
        ..Group::default()
    };
    if let Some(mut mesh) = mesh {
        let mesh_transform = pattern_matrix.then(state.ctm);
        for point in &mut mesh.points {
            point.position = mesh_transform.apply(point.position);
        }
        group.clip = group.clip.or_else(|| mesh_bounds_clip(&mesh));
        group.native_fill = Some(Arc::new(NativeFill::Mesh(mesh)));
    }
    Some(PatternPaint::Tiling(Arc::new(group)))
}

fn sample_function_2d(object: &Object<'_>, x: f64, y: f64) -> Option<Vec<f64>> {
    let Object::Stream(stream) = object else {
        return None;
    };
    let kind = stream
        .dict()
        .get::<Object<'_>>(b"FunctionType")
        .and_then(|object| number_of(&object))?;
    if (kind - 0.0).abs() < f64::EPSILON {
        return sample_sampled_function(stream, &[x, y]);
    }
    if (kind - 4.0).abs() > f64::EPSILON {
        return None;
    }
    let data = stream.decoded_data().ok()?;
    let start = data.iter().position(|byte| *byte == b'{')?;
    let end = data
        .iter()
        .rposition(|byte| *byte == b'}')
        .unwrap_or(data.len());
    evaluate_postscript(&data[start + 1..end], &[x, y])
}

#[derive(Clone, Debug)]
struct SampledFunction {
    domain: Vec<f64>,
    encode: Vec<f64>,
    size: Vec<usize>,
    decode: Vec<f64>,
    range: Vec<f64>,
    bits: usize,
    data: Arc<[u8]>,
    outputs: usize,
    total_samples: usize,
}

impl SampledFunction {
    fn from_stream(stream: &Stream<'_>) -> Option<Self> {
        let dict = stream.dict();
        let values = |key: &[u8]| {
            dict.get::<Array<'_>>(key).map(|array| {
                array
                    .iter::<Object<'_>>()
                    .filter_map(|object| number_of(&object))
                    .collect::<Vec<f64>>()
            })
        };
        let domain = values(b"Domain").unwrap_or_default();
        let size: Vec<usize> = values(b"Size")
            .unwrap_or_default()
            .into_iter()
            .map(|value| value.max(1.0) as usize)
            .collect();
        let range = values(b"Range").unwrap_or_default();
        let bits = dict
            .get::<Object<'_>>(b"BitsPerSample")
            .and_then(|object| number_of(&object))
            .unwrap_or(8.0) as usize;
        if bits == 0
            || bits > 32
            || size.is_empty()
            || domain.len() < size.len() * 2
            || range.len() < 2
        {
            return None;
        }
        let encode = values(b"Encode").unwrap_or_default();
        let decode = values(b"Decode").unwrap_or_else(|| range.clone());
        let outputs = range.len() / 2;
        let data: Arc<[u8]> = stream.decoded_data().ok()?.into();
        let total_samples = size
            .iter()
            .try_fold(1usize, |total, &value| total.checked_mul(value))?;
        let total_bits = total_samples.checked_mul(outputs)?.checked_mul(bits)?;
        if total_bits > data.len().checked_mul(8)? {
            return None;
        }
        Some(Self {
            domain,
            encode,
            size,
            decode,
            range,
            bits,
            data,
            outputs,
            total_samples,
        })
    }

    fn evaluate(&self, inputs: &[f64]) -> Option<Vec<f64>> {
        let mut flat = 0;
        let mut stride = 1;
        for (index, &size_i) in self.size.iter().enumerate() {
            let lower = self.domain[2 * index].min(self.domain[2 * index + 1]);
            let upper = self.domain[2 * index].max(self.domain[2 * index + 1]);
            let value = inputs
                .get(index)
                .copied()
                .unwrap_or(lower)
                .clamp(lower, upper);
            let (e0, e1) = match (self.encode.get(2 * index), self.encode.get(2 * index + 1)) {
                (Some(&e0), Some(&e1)) => (e0, e1),
                _ => (0.0, (size_i.saturating_sub(1)) as f64),
            };
            let position = if (upper - lower).abs() > 1.0e-12 {
                e0 + (value - lower) / (upper - lower) * (e1 - e0)
            } else {
                e0
            };
            let sample_index = (position.round() as isize).clamp(0, size_i as isize - 1) as usize;
            flat += sample_index * stride;
            stride *= size_i;
        }
        if flat >= self.total_samples {
            return None;
        }
        let max = ((1_u64 << self.bits) - 1) as f64;
        let mut values = Vec::with_capacity(self.outputs);
        for output in 0..self.outputs {
            let sample_offset = (flat * self.outputs + output) * self.bits;
            let raw = read_bits(&self.data, sample_offset, self.bits)? as f64 / max;
            let (d0, d1) = match (self.decode.get(2 * output), self.decode.get(2 * output + 1)) {
                (Some(&d0), Some(&d1)) => (d0, d1),
                _ => (self.range[2 * output], self.range[2 * output + 1]),
            };
            values.push(d0 + raw * (d1 - d0));
        }
        Some(values)
    }
}

fn sample_sampled_function(stream: &Stream<'_>, inputs: &[f64]) -> Option<Vec<f64>> {
    SampledFunction::from_stream(stream)?.evaluate(inputs)
}

fn read_bits(data: &[u8], offset: usize, count: usize) -> Option<u64> {
    let mut value = 0_u64;
    for bit_index in 0..count {
        let index = offset + bit_index;
        let byte = *data.get(index / 8)?;
        let bit = (byte >> (7 - (index % 8))) & 1;
        value = (value << 1) | u64::from(bit);
    }
    Some(value)
}

/// Resolves a PatternType 2 gradient pattern into its paint, extent and transform.
type ShadingPattern = (Paint, Arc<Path>, Matrix, Option<Arc<Clip>>);

fn shading_pattern(
    patterns: &Dict<'_>,
    name: &[u8],
    state: &State,
    scene_size: Size,
) -> Option<ShadingPattern> {
    let pattern = patterns.get::<Stream<'_>>(name)?;
    let dict = pattern.dict();
    let kind = dict
        .get::<Object<'_>>(b"PatternType")
        .and_then(|object| number_of(&object))?;
    if (kind - 2.0).abs() > f64::EPSILON {
        return None;
    }
    let shading_object = dict.get::<Object<'_>>(b"Shading")?;
    let shading = match &shading_object {
        Object::Dict(dictionary) => dictionary,
        Object::Stream(stream) => stream.dict(),
        _ => return None,
    };
    let pattern_matrix = matrix_from_dict(dict, b"Matrix");
    let (paint, path, shading_matrix) = shading_paint_dict(
        shading,
        state.output_intent.as_deref(),
        state.page_root,
        scene_size,
        pattern_matrix.then(state.ctm),
    )?;
    let transform = shading_matrix.then(pattern_matrix).then(state.ctm);
    let clip = shading_bbox_dict(shading).map(|bbox| bbox_clip(bbox, transform));
    Some((paint, path, transform, clip))
}

fn shading_stops(
    shading: &Dict<'_>,
    output_intent: Option<&ColorSpace>,
) -> Option<Vec<GradientStop>> {
    const SAMPLES: usize = 32;
    let mut stops = Vec::with_capacity(SAMPLES + 1);
    let function = shading.get::<Object<'_>>(b"Function")?;
    let raw_space = shading
        .get::<Object<'_>>(b"ColorSpace")
        .map(|object| color_space_from_object(&object));
    let space = raw_space
        .as_ref()
        .map(|space| profiled_color_space(output_intent, space));
    for index in 0..=SAMPLES {
        let position = index as f64 / SAMPLES as f64;
        let values = sample_function_at(&function, position)?;
        let color = match &space {
            Some(space) => rgba_for_space(space, &values)?,
            None => rgba_from_components(&values)?,
        };
        let color = match raw_space
            .as_ref()
            .and_then(|space| source_color_for_space(space, &values))
        {
            Some(source) => color.with_source(source),
            None => color,
        };
        stops.push(GradientStop {
            offset: position,
            color,
        });
    }
    Some(stops)
}

/// Evaluates a type-2 (exponential) PDF function.
fn evaluate_function(dictionary: &Dict<'_>, position: f64) -> Option<Vec<f64>> {
    let kind = dictionary
        .get::<Object<'_>>(b"FunctionType")
        .and_then(|object| number_of(&object))? as i64;
    if kind != 2 {
        return None;
    }
    let values = |key: &[u8]| {
        dictionary.get::<Array<'_>>(key).map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect::<Vec<f64>>()
        })
    };
    let start = values(b"C0")?;
    let end = values(b"C1")?;
    if start.len() != end.len() {
        return None;
    }
    let exponent = dictionary
        .get::<Object<'_>>(b"N")
        .and_then(|object| number_of(&object))
        .unwrap_or(1.0);
    let position = if (exponent - 1.0).abs() < f64::EPSILON {
        position
    } else {
        position.max(0.0).powf(exponent)
    };
    Some(
        start
            .iter()
            .zip(&end)
            .map(|(from, to)| from + (to - from) * position)
            .collect(),
    )
}

/// Expands a tiling pattern (PatternType 1) into a group of elements.
///
/// The pattern's content stream is executed once with the pattern matrix folded into the
/// current transform; the caller's clip restricts the result to the fill area, and the
/// fill that follows paints no solid colour.
#[allow(clippy::too_many_arguments)]
fn tiling_pattern(
    patterns: &Dict<'_>,
    parent_resources: &Resources<'_>,
    name: &[u8],
    state: &State,
    size: Size,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    depth: usize,
) -> Option<TilingTemplate> {
    if depth > 8 {
        return None;
    }
    let pattern = patterns.get::<Stream<'_>>(name)?;
    let dict = pattern.dict();
    let kind = dict
        .get::<Object<'_>>(b"PatternType")
        .and_then(|object| number_of(&object))?;
    if kind != 1.0 {
        return None;
    }
    let matrix = matrix_from_dict(dict, b"Matrix");
    let combined = matrix.then(state.ctm);
    let isolated = dict.get::<Dict<'_>>(b"Group").is_some_and(|group| {
        group
            .get::<Name<'_>>(b"S")
            .is_some_and(|kind| kind.as_ref() == b"Transparency")
            && group
                .get::<Object<'_>>(b"I")
                .is_some_and(|value| matches!(value, Object::Boolean(true)))
    });
    let pattern_resources = dict
        .get::<Dict<'_>>(b"Resources")
        .map(Resources::new)
        .unwrap_or_else(|| parent_resources.clone());
    let data = pattern.decoded_data().ok()?;

    let mut inner = Scene {
        size,
        root: Group::default(),
        diagnostics: Vec::new(),
    };
    // Pattern content is interpreted in pattern space; the tile transform below applies
    // the pattern matrix and the current CTM to every tile.
    let mut inner_state = State {
        ctm: Matrix::IDENTITY,
        page_root: state.page_root,
        fill: state.fill.clone(),
        stroke: state.stroke.clone(),
        hidden_ocgs: Arc::clone(&state.hidden_ocgs),
        output_intent: state.output_intent.clone(),
        ..State::default()
    };
    execute(
        &data,
        &pattern_resources,
        &mut inner_state,
        &mut inner,
        fonts,
        next_asset_id,
        font_cache,
        font_provider,
        depth + 1,
    );
    if inner.root.children.is_empty() {
        return None;
    }
    let bbox = dict
        .get::<Array<'_>>(b"BBox")
        .map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect::<Vec<f64>>()
        })
        .filter(|values| values.len() >= 4)
        .map(|values| [values[0], values[1], values[2], values[3]]);
    let bbox_clip = bbox.map(|values| {
        let (x0, x1) = (values[0].min(values[2]), values[0].max(values[2]));
        let (y0, y1) = (values[1].min(values[3]), values[1].max(values[3]));
        let mut path = Path::new();
        path.move_to(Point::new(x0, y0));
        path.line_to(Point::new(x1, y0));
        path.line_to(Point::new(x1, y1));
        path.line_to(Point::new(x0, y1));
        path.close();
        Arc::new(Clip {
            path: Arc::new(path),
            rule: FillRule::NonZero,
        })
    });
    let cell_width = dict
        .get::<Object<'_>>(b"XStep")
        .and_then(|object| number_of(&object))
        .map(f64::abs)
        .filter(|value| *value > 1.0e-6)
        .unwrap_or_else(|| bbox.map_or(1.0, |values| (values[2] - values[0]).abs().max(1.0)));
    let cell_height = dict
        .get::<Object<'_>>(b"YStep")
        .and_then(|object| number_of(&object))
        .map(f64::abs)
        .filter(|value| *value > 1.0e-6)
        .unwrap_or_else(|| bbox.map_or(1.0, |values| (values[3] - values[1]).abs().max(1.0)));
    let tiling_type = dict
        .get::<Object<'_>>(b"TilingType")
        .and_then(|object| number_of(&object))
        .map(|value| value.round() as i64)
        .filter(|value| (1..=3).contains(value))
        .unwrap_or(1) as u8;
    Some(TilingTemplate {
        children: inner.root.children,
        transform: combined,
        bbox,
        bbox_clip,
        cell_width,
        cell_height,
        tiling_type,
        isolated,
    })
}

fn expand_tiling(
    template: &TilingTemplate,
    paint_bounds: Option<Rect>,
    page_root: Matrix,
    scene_size: Size,
) -> Element {
    let paint_bounds = paint_bounds.map(|bounds| page_root.transform_rect(bounds));
    let bbox = template.bbox.map(|values| {
        let x0 = values[0].min(values[2]);
        let y0 = values[1].min(values[3]);
        let x1 = values[0].max(values[2]);
        let y1 = values[1].max(values[3]);
        Rect::new(x0, y0, (x1 - x0).abs(), (y1 - y0).abs())
    });
    Element::Group(Group {
        transform: Matrix::IDENTITY,
        tiling: Some(Arc::new(TilingElement {
            children: template.children.clone(),
            transform: template.transform,
            bbox,
            bbox_clip: template.bbox_clip.clone(),
            cell_width: template.cell_width,
            cell_height: template.cell_height,
            tiling_type: template.tiling_type,
            isolated: template.isolated,
            paint_bounds,
            scene_size,
        })),
        children: Vec::new(),
        ..Group::default()
    })
}

fn stroke_style(state: &State) -> StrokeStyle {
    StrokeStyle {
        width: state.line_width * PT_TO_MM,
        cap: state.line_cap,
        join: state.line_join,
        dash: state
            .line_dash
            .iter()
            .map(|value| value * PT_TO_MM)
            .collect(),
        dash_offset: state.line_dash_offset * PT_TO_MM,
        miter_limit: state.line_miter_limit,
    }
}

fn user_space_stroke_style(state: &State) -> StrokeStyle {
    StrokeStyle {
        width: state.line_width,
        cap: state.line_cap,
        join: state.line_join,
        dash: state.line_dash.clone(),
        dash_offset: state.line_dash_offset,
        miter_limit: state.line_miter_limit,
    }
}

fn line_cap(value: f64) -> Option<LineCap> {
    match value.round() as i32 {
        0 => Some(LineCap::Butt),
        1 => Some(LineCap::Round),
        2 => Some(LineCap::Square),
        _ => None,
    }
}

fn line_join(value: f64) -> Option<LineJoin> {
    match value.round() as i32 {
        0 => Some(LineJoin::Miter),
        1 => Some(LineJoin::Round),
        2 => Some(LineJoin::Bevel),
        _ => None,
    }
}

fn parse_dash(object: &Object<'_>, phase: f64) -> Option<(Vec<f64>, f64)> {
    let Object::Array(array) = object else {
        return None;
    };
    let values: Vec<f64> = array
        .iter::<Object<'_>>()
        .filter_map(|item| number_of(&item))
        .collect();
    if !values.len().is_multiple_of(2) {
        return None;
    }
    Some((
        values.into_iter().map(|value| value.max(0.0)).collect(),
        phase.max(0.0),
    ))
}

fn apply_graphics_state(ext: &Dict<'_>, state: &mut State) {
    let number = |key: &[u8]| {
        ext.get::<Object<'_>>(key)
            .and_then(|object| number_of(&object))
    };
    if let Some(value) = number(b"LW") {
        state.line_width = value.max(0.0);
    }
    if let Some(value) = number(b"LC").and_then(line_cap) {
        state.line_cap = value;
    }
    if let Some(value) = number(b"LJ").and_then(line_join) {
        state.line_join = value;
    }
    if let Some(value) = number(b"ML") {
        state.line_miter_limit = value.max(1.0);
    }
    if let Some(Object::Array(array)) = ext.get::<Object<'_>>(b"D") {
        let mut iter = array.iter::<Object<'_>>();
        if let Some(dash) = iter.next()
            && let Some((values, offset)) = parse_dash(
                &dash,
                iter.next().and_then(|item| number_of(&item)).unwrap_or(0.0),
            )
        {
            state.line_dash = values;
            state.line_dash_offset = offset;
        }
    }
    if let Some(value) = number(b"ca") {
        state.fill_alpha = value.clamp(0.0, 1.0) as f32;
    }
    if let Some(value) = number(b"CA") {
        state.stroke_alpha = value.clamp(0.0, 1.0) as f32;
    }
    if let Some(blend) = ext
        .get::<Object<'_>>(b"BM")
        .and_then(|object| blend_mode_from_operand(&object))
    {
        state.blend = blend;
    }
}

fn blend_mode_from_operand(object: &Object<'_>) -> Option<BlendMode> {
    let name = match object {
        Object::Name(name) => name.as_ref().to_vec(),
        Object::Array(array) => array.iter::<Name<'_>>().next()?.as_ref().to_vec(),
        _ => return Some(BlendMode::Normal),
    };
    Some(blend_mode(&name))
}

fn blend_mode(name: &[u8]) -> BlendMode {
    match name {
        b"Multiply" => BlendMode::Multiply,
        b"Screen" => BlendMode::Screen,
        b"Overlay" => BlendMode::Overlay,
        b"Darken" => BlendMode::Darken,
        b"Lighten" => BlendMode::Lighten,
        b"ColorDodge" => BlendMode::ColorDodge,
        b"ColorBurn" => BlendMode::ColorBurn,
        b"HardLight" => BlendMode::HardLight,
        b"SoftLight" => BlendMode::SoftLight,
        b"Difference" => BlendMode::Difference,
        b"Exclusion" => BlendMode::Exclusion,
        b"Hue" => BlendMode::Hue,
        b"Saturation" => BlendMode::Saturation,
        b"Color" => BlendMode::Color,
        b"Luminosity" => BlendMode::Luminosity,
        b"Normal" | b"Compatible" => BlendMode::Normal,
        _ => BlendMode::Normal,
    }
}

fn number_of(object: &Object<'_>) -> Option<f64> {
    match object {
        Object::Number(value) => Some(value.as_f64()),
        _ => None,
    }
}

fn matrix_of(operands: &[&Object<'_>]) -> Option<Matrix> {
    if operands.len() < 6 {
        return None;
    }
    Some(Matrix::new(
        number_of(operands[0])?,
        number_of(operands[1])?,
        number_of(operands[2])?,
        number_of(operands[3])?,
        number_of(operands[4])?,
        number_of(operands[5])?,
    ))
}

fn point_of(operands: &[&Object<'_>], index: usize) -> Option<Point> {
    Some(Point::new(
        number_of(operands.get(index)?)?,
        number_of(operands.get(index + 1)?)?,
    ))
}

/// Wraps a bare CFF font program (`/Type1C`, `/CIDFontType0C`) into a minimal OpenType
/// container so `ttf_parser` can read the outlines.
///
/// Advances come from the font dictionary (`/FirstChar` + `/Widths`), the same way the
/// `lopdf` frontend builds them; a CID font keeps the default width for now.
/// Character code to glyph name from `/Encoding /Differences`.
fn encoding_differences(font: &Dict<'_>) -> Vec<(u8, String)> {
    let Some(encoding) = font.get::<Dict<'_>>(b"Encoding") else {
        return Vec::new();
    };
    let Some(array) = encoding.get::<Array<'_>>(b"Differences") else {
        return Vec::new();
    };
    let mut result = Vec::new();
    let mut code = 0_u16;
    for object in array.iter::<Object<'_>>() {
        if let Some(number) = number_of(&object) {
            if (0.0..=255.0).contains(&number) {
                code = number as u16;
            }
        } else if let Object::Name(name) = object {
            result.push((
                code as u8,
                String::from_utf8_lossy(name.as_ref()).into_owned(),
            ));
            code = code.saturating_add(1);
        }
    }
    result
}

fn wrap_bare_cff_font(
    data: &[u8],
    is_cid: bool,
    font: &Dict<'_>,
    descriptor: Option<&Dict<'_>>,
) -> Option<(Vec<u8>, HashMap<u8, u16>)> {
    use ofdbox_folio_ir::cff::{parse_bare_cff, wrap_otf};

    let cff = parse_bare_cff(data).ok()?;
    let mut advances = vec![1000_u16; usize::from(cff.glyphs)];
    if !is_cid {
        let first_char = font
            .get::<Object<'_>>(b"FirstChar")
            .and_then(|object| number_of(&object))
            .unwrap_or(0.0)
            .max(0.0) as u32;
        let widths = font.get::<Array<'_>>(b"Widths").map(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect::<Vec<f64>>()
        });
        if let Some(widths) = widths {
            for (code, gid) in &cff.code_to_gid {
                let index = u32::from(*code).saturating_sub(first_char) as usize;
                if let Some(width) = widths.get(index)
                    && let Some(slot) = advances.get_mut(usize::from(*gid))
                {
                    *slot = (*width as u16).max(1);
                }
            }
        }
    }
    let bbox = descriptor
        .and_then(|descriptor| descriptor.get::<Array<'_>>(b"FontBBox"))
        .and_then(|array| {
            let values: Vec<f64> = array
                .iter::<Object<'_>>()
                .filter_map(|object| number_of(&object))
                .collect();
            (values.len() >= 4).then(|| {
                [
                    values[0] as i16,
                    values[1] as i16,
                    values[2] as i16,
                    values[3] as i16,
                ]
            })
        })
        .unwrap_or([0, -200, 1000, 800]);
    let mut code_to_gid = cff.code_to_gid.clone();
    // A code that names a glyph instead of a character (`/Differences`) has no encoding
    // entry: look the name up in the CFF charset, which is how a ligature is reached.
    for (code, name) in encoding_differences(font) {
        if code_to_gid.contains_key(&code) {
            continue;
        }
        let gid = (0..cff.glyphs).find(|gid| cff.glyph_name(*gid) == Some(name.as_str()));
        if let Some(gid) = gid {
            code_to_gid.insert(code, gid);
        }
    }
    wrap_otf(&cff, data, &advances, bbox)
        .ok()
        .map(|bytes| (bytes, code_to_gid))
}

fn type3_proc_metrics(data: &[u8]) -> (Option<f64>, Option<[f64; 4]>) {
    let mut operations = UntypedIter::new(data);
    let Some(instruction) = operations.next() else {
        return (None, None);
    };
    let operator = &**instruction.operator;
    if operator != b"d0" && operator != b"d1" {
        return (None, None);
    }
    let mut operands = instruction.operands().filter_map(number_of);
    let width = operands.next();
    if operator == b"d0" {
        return (width, None);
    }
    let _wy = operands.next();
    let bbox = match (
        operands.next(),
        operands.next(),
        operands.next(),
        operands.next(),
    ) {
        (Some(llx), Some(lly), Some(urx), Some(ury)) => Some([llx, lly, urx, ury]),
        _ => None,
    };
    (width, bbox)
}

fn type3_encoding_names(font: &Dict<'_>) -> HashMap<u32, Vec<u8>> {
    use crate::glyph_names::BaseEncoding;
    let (encoding, base) = match font.get::<Object<'_>>(b"Encoding") {
        Some(Object::Name(name)) => (
            None,
            BaseEncoding::from_name(name.as_ref()).unwrap_or(BaseEncoding::Standard),
        ),
        Some(Object::Dict(encoding)) => {
            let base = encoding
                .get::<Name<'_>>(b"BaseEncoding")
                .and_then(|name| BaseEncoding::from_name(name.as_ref()))
                .unwrap_or(BaseEncoding::Standard);
            (Some(encoding), base)
        }
        _ => (None, BaseEncoding::Standard),
    };
    let mut names = HashMap::new();
    for code in 0..=255_u8 {
        if let Some(glyph_name) = base.glyph_name(code) {
            names.insert(u32::from(code), glyph_name.as_bytes().to_vec());
        }
    }
    if let Some(encoding) = encoding
        && let Some(differences) = encoding.get::<Array<'_>>(b"Differences")
    {
        let mut code = 0_u32;
        for object in differences.iter::<Object<'_>>() {
            match object {
                Object::Number(number) => {
                    code = number.as_f64().max(0.0) as u32;
                }
                Object::Name(glyph) => {
                    names.insert(code, glyph.as_ref().to_vec());
                    code = code.saturating_add(1);
                }
                _ => {}
            }
        }
    }
    names
}

fn load_type3_font(fonts: &Dict<'_>, name: &Name<'_>) -> Option<Arc<Type3Font>> {
    let font = fonts.get::<Dict<'_>>(name.as_ref())?;
    if font
        .get::<Name<'_>>(b"Subtype")
        .is_none_or(|subtype| subtype.as_ref() != b"Type3")
    {
        return None;
    }
    let char_procs = font.get::<Dict<'_>>(b"CharProcs")?;
    let names = type3_encoding_names(&font);
    let mut procs = HashMap::new();
    let mut fallback_widths = HashMap::new();
    let mut bboxes = HashMap::new();
    for (code, glyph_name) in names {
        if let Some(stream) = char_procs.get::<Stream<'_>>(glyph_name.as_slice())
            && let Ok(data) = stream.decoded_data()
        {
            let (width, bbox) = type3_proc_metrics(&data);
            if let Some(width) = width {
                fallback_widths.insert(code, width);
            }
            if let Some(bbox) = bbox {
                bboxes.insert(code, bbox);
            }
            procs.insert(code, Arc::<[u8]>::from(data.as_ref()));
        }
    }
    if procs.is_empty() {
        return None;
    }
    let widths = font.get::<Array<'_>>(b"Widths").map(|array| {
        array
            .iter::<Object<'_>>()
            .filter_map(|object| number_of(&object))
            .collect()
    });
    let first_char = font
        .get::<Object<'_>>(b"FirstChar")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    let font_matrix = if font.get::<Array<'_>>(b"FontMatrix").is_some() {
        matrix_from_dict(&font, b"FontMatrix")
    } else {
        Matrix::new(0.001, 0.0, 0.0, 0.001, 0.0, 0.0)
    };
    Some(Arc::new(Type3Font {
        name: name.as_ref().to_vec(),
        char_procs: procs,
        widths,
        fallback_widths,
        bboxes,
        first_char,
        font_matrix,
    }))
}

fn is_cmap_ident(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn cmap_wmode_is_vertical(data: &[u8]) -> bool {
    let mut index = 0usize;
    while index < data.len() {
        if data[index] == b'%' {
            while index < data.len() && data[index] != b'\n' && data[index] != b'\r' {
                index += 1;
            }
            continue;
        }
        if data[index..].starts_with(b"WMode")
            && index
                .checked_sub(1)
                .is_none_or(|previous| !is_cmap_ident(data[previous]))
            && data.get(index + 5).is_none_or(|next| !is_cmap_ident(*next))
        {
            let mut cursor = index + 5;
            while cursor < data.len() && data[cursor].is_ascii_whitespace() {
                cursor += 1;
            }
            let start = cursor;
            let mut value = 0_u32;
            while cursor < data.len() && data[cursor].is_ascii_digit() {
                value = value
                    .saturating_mul(10)
                    .saturating_add(u32::from(data[cursor] - b'0'));
                cursor += 1;
            }
            if cursor > start && value == 1 {
                return true;
            }
            index = cursor;
            continue;
        }
        index += 1;
    }
    false
}

fn type0_vertical(font: &Dict<'_>) -> bool {
    match font.get::<Object<'_>>(b"Encoding") {
        Some(Object::Name(name)) => name.as_ref().ends_with(b"-V"),
        Some(Object::Stream(stream)) => stream
            .decoded_data()
            .is_ok_and(|data| cmap_wmode_is_vertical(&data)),
        Some(Object::Dict(dict)) => {
            dict.get::<Name<'_>>(b"CMapName")
                .is_some_and(|name| name.as_ref().ends_with(b"-V"))
                || dict
                    .get::<Object<'_>>(b"WMode")
                    .and_then(|object| number_of(&object))
                    .is_some_and(|value| (value - 1.0).abs() < 1.0e-9)
        }
        _ => false,
    }
}

fn parse_dw(object: Option<Object<'_>>) -> f64 {
    object.as_ref().and_then(number_of).unwrap_or(1000.0)
}

fn parse_cid_widths(object: Option<Object<'_>>) -> Vec<CidWidthRange> {
    let Some(Object::Array(array)) = object else {
        return Vec::new();
    };
    let items: Vec<Object<'_>> = array.iter::<Object<'_>>().collect();
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index < items.len() {
        let Some(first) = number_of(&items[index]) else {
            break;
        };
        let start = first.round().max(0.0) as u32;
        index += 1;
        match items.get(index) {
            Some(Object::Number(number)) => {
                let end = number.as_f64().round().max(0.0) as u32;
                index += 1;
                let Some(width) = items.get(index).and_then(|item| number_of(item)) else {
                    break;
                };
                index += 1;
                if end >= start {
                    ranges.push(CidWidthRange { start, end, width });
                }
            }
            Some(Object::Array(array)) => {
                index += 1;
                for (offset, width) in array
                    .iter::<Object<'_>>()
                    .filter_map(|item| number_of(&item))
                    .enumerate()
                {
                    let cid = start.saturating_add(offset as u32);
                    ranges.push(CidWidthRange {
                        start: cid,
                        end: cid,
                        width,
                    });
                }
            }
            _ => break,
        }
    }
    ranges
}

fn parse_dw2(object: Option<Object<'_>>) -> (f64, f64) {
    let default = (880.0, -1000.0);
    let Some(Object::Array(array)) = object else {
        return default;
    };
    let values: Vec<f64> = array
        .iter::<Object<'_>>()
        .filter_map(|item| number_of(&item))
        .collect();
    if values.len() >= 2 {
        (values[0], values[1])
    } else {
        default
    }
}

fn parse_vertical_metrics(object: Option<Object<'_>>) -> Vec<CidVerticalRange> {
    let Some(Object::Array(array)) = object else {
        return Vec::new();
    };
    let items: Vec<Object<'_>> = array.iter::<Object<'_>>().collect();
    let mut ranges = Vec::new();
    let mut index = 0usize;
    while index < items.len() {
        let Some(first) = number_of(&items[index]) else {
            break;
        };
        let start = first.round().max(0.0) as u32;
        index += 1;
        match items.get(index) {
            Some(Object::Number(number)) => {
                let end = number.as_f64().round().max(0.0) as u32;
                index += 1;
                let Some(w1y) = items.get(index).and_then(|item| number_of(item)) else {
                    break;
                };
                index += 1;
                let Some(v_x) = items.get(index).and_then(|item| number_of(item)) else {
                    break;
                };
                index += 1;
                let Some(v_y) = items.get(index).and_then(|item| number_of(item)) else {
                    break;
                };
                index += 1;
                if end >= start {
                    ranges.push(CidVerticalRange {
                        start,
                        end,
                        w1y,
                        v_x: Some(v_x),
                        v_y: Some(v_y),
                    });
                }
            }
            Some(Object::Array(array)) => {
                index += 1;
                for (offset, chunk) in array
                    .iter::<Object<'_>>()
                    .filter_map(|item| number_of(&item))
                    .collect::<Vec<_>>()
                    .as_chunks::<3>()
                    .0
                    .iter()
                    .enumerate()
                {
                    let cid = start.saturating_add(offset as u32);
                    ranges.push(CidVerticalRange {
                        start: cid,
                        end: cid,
                        w1y: chunk[0],
                        v_x: Some(chunk[1]),
                        v_y: Some(chunk[2]),
                    });
                }
            }
            _ => break,
        }
    }
    ranges
}

fn load_font(
    fonts: &Dict<'_>,
    name: &Name<'_>,
    next_asset_id: &Cell<u64>,
    cache: &FontCache,
    provider: &mut Option<Box<dyn FontProvider>>,
) -> Option<Arc<LoadedFont>> {
    let font = fonts.get::<Dict<'_>>(name.as_ref())?;
    let subtype = font.get::<Name<'_>>(b"Subtype")?;
    let identity = subtype.as_ref() == b"Type0";
    let descendant = if identity {
        font.get::<Array<'_>>(b"DescendantFonts")?
            .iter::<Dict<'_>>()
            .next()?
    } else {
        font.clone()
    };
    let descriptor = descendant
        .get::<Dict<'_>>(b"FontDescriptor")
        .or_else(|| font.get::<Dict<'_>>(b"FontDescriptor"));
    let stream = descriptor.as_ref().and_then(|descriptor| {
        descriptor
            .get::<Stream<'_>>(b"FontFile2")
            .or_else(|| descriptor.get::<Stream<'_>>(b"FontFile3"))
    });
    let base_font = font
        .get::<Name<'_>>(b"BaseFont")
        .map(|name| String::from_utf8_lossy(name.as_ref()).into_owned());

    let first_char = font
        .get::<Object<'_>>(b"FirstChar")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0)
        .max(0.0) as u32;
    let widths = font.get::<Array<'_>>(b"Widths").map(|array| {
        array
            .iter::<Object<'_>>()
            .filter_map(|object| number_of(&object))
            .collect::<Vec<f64>>()
    });
    // A bare CFF (`/Type1C` or `/CIDFontType0C`) is not an sfnt container, so it has to be
    // wrapped before `ttf_parser` can read its outlines; remember the subtype while the
    // stream is still around.
    let stream_subtype = stream
        .as_ref()
        .and_then(|stream| stream.dict().get::<Name<'_>>(b"Subtype"))
        .map(|subtype| subtype.as_ref().to_vec());
    let (data, key): (Arc<[u8]>, (u32, i32, bool)) = match stream {
        Some(stream) => {
            let id = stream.obj_id();
            // Two fonts of one family can share a single embedded program: the simple face
            // and the Type0 face of the same font point at the same stream, and a key built
            // from the stream alone handed the Type0 request the simple font back, which then
            // decoded its two-byte text one byte at a time.
            let key = (id.obj_number, id.gen_number, identity);
            if let Some(font) = cache.borrow().get(&key) {
                return Some(Arc::clone(font));
            }
            (Arc::from(stream.decoded_data().ok()?.into_owned()), key)
        }
        None => {
            // No embedded font program: substitute through the injected provider so
            // the text keeps rendering instead of disappearing from the page.
            let bytes = substitute_bytes(provider, base_font.as_deref())?;
            let substitute = font_name_hash(base_font.as_deref().unwrap_or_default());
            (bytes, (u32::MAX, substitute as i32, identity))
        }
    };

    // The face borrows the same allocation as the FontAsset instead of copying
    // the font program a second time.
    // A bare CFF or Type 1 program is not an sfnt container, so `ttf_parser` rejects
    // it. Substitute through the provider instead of dropping the text entirely.
    let mut wrapped_code_to_gid: HashMap<u8, u16> = HashMap::new();
    let (data, face) =
        match FaceCell::try_new(Arc::clone(&data), |bytes| ttf_parser::Face::parse(bytes, 0)) {
            Ok(face) => (data, face),
            Err(_) => {
                // Wrapping keeps the real outlines and their widths, which a substitute face
                // cannot: the text keeps its design instead of merely being visible.
                let wrapped = stream_subtype
                    .as_deref()
                    .filter(|subtype| *subtype == b"Type1C" || *subtype == b"CIDFontType0C")
                    .and_then(|subtype| {
                        wrap_bare_cff_font(
                            &data,
                            subtype == b"CIDFontType0C",
                            &font,
                            descriptor.as_ref(),
                        )
                    })
                    .and_then(|(wrapped, mapping)| {
                        let bytes: Arc<[u8]> = Arc::from(wrapped);
                        match FaceCell::try_new(Arc::clone(&bytes), |bytes| {
                            ttf_parser::Face::parse(bytes, 0)
                        }) {
                            Ok(face) => Some((bytes, face, mapping)),
                            Err(_) => None,
                        }
                    });
                match wrapped {
                    Some((bytes, face, mapping)) => {
                        wrapped_code_to_gid = mapping;
                        (bytes, face)
                    }
                    None => {
                        let bytes = substitute_bytes(provider, base_font.as_deref())?;
                        let face = FaceCell::try_new(Arc::clone(&bytes), |bytes| {
                            ttf_parser::Face::parse(bytes, 0)
                        })
                        .ok()?;
                        (bytes, face)
                    }
                }
            }
        };
    let unicode_to_gid = if identity {
        HashMap::new()
    } else {
        build_unicode_gid(&face)
    };
    let name_to_gid = if identity {
        HashMap::new()
    } else {
        build_encoding_gid(&font, &face)
    };
    let cid_to_gid = match descendant.get::<Object<'_>>(b"CIDToGIDMap") {
        Some(Object::Name(name)) if name.as_ref() == b"Identity" => None,
        Some(Object::Stream(stream)) => {
            let bytes = stream.decoded_data().ok()?.into_owned();
            Some(
                bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect(),
            )
        }
        _ => None,
    };
    let mut to_unicode = font
        .get::<Stream<'_>>(b"ToUnicode")
        .and_then(|stream| stream.decoded_data().ok())
        .map(|bytes| parse_to_unicode(&bytes))
        .unwrap_or_default();
    // `/ToUnicode` wins where it exists; `/Encoding /Differences` fills the rest so a
    // custom encoding still maps a code to the right character (and therefore glyph).
    for (code, character) in code_unicode_from_encoding(&font) {
        to_unicode
            .entry(code)
            .or_insert_with(|| character.to_string());
    }
    let vertical = identity && type0_vertical(&font);
    let cid_default_width = if identity {
        parse_dw(descendant.get::<Object<'_>>(b"DW"))
    } else {
        1000.0
    };
    let cid_width_ranges = if identity {
        parse_cid_widths(descendant.get::<Object<'_>>(b"W"))
    } else {
        Vec::new()
    };
    let default_vertical = if identity {
        parse_dw2(descendant.get::<Object<'_>>(b"DW2"))
    } else {
        (880.0, -1000.0)
    };
    let vertical_ranges = if identity {
        parse_vertical_metrics(descendant.get::<Object<'_>>(b"W2"))
    } else {
        Vec::new()
    };
    let mut asset = FontAsset::new(Arc::clone(&data), 0);
    let _ = &wrapped_code_to_gid;
    if let Some(base_font) = base_font {
        asset = asset.with_postscript_name(base_font);
    }
    // Fonts need a stable, unique asset id: the renderer's font cache is keyed
    // by it, so leaving every font at the unassigned id would make the first
    // font on a page leak into all later text. Ids are allocated per document
    // and not retained by a resource table, so evicting a page eventually frees
    // its font/image bytes.
    let id = next_asset_id.get() + 1;
    next_asset_id.set(id);
    let asset = Arc::new(asset.with_id(AssetId::new(id)));
    let font = Arc::new(LoadedFont {
        asset,
        face,
        identity,
        cid_to_gid,
        cid_default_width,
        cid_width_ranges,
        vertical,
        default_vertical,
        vertical_ranges,
        to_unicode,
        code_to_gid: wrapped_code_to_gid,
        widths,
        first_char,
        unicode_to_gid,
        name_to_gid,
    });
    {
        let mut cache = cache.borrow_mut();
        if cache.len() >= 128 {
            cache.clear();
        }
        cache.insert(key, Arc::clone(&font));
    }
    Some(font)
}

/// Asks the provider for a stand-in, deriving style hints from the BaseFont name.
fn substitute_bytes(
    provider: &mut Option<Box<dyn FontProvider>>,
    base_font: Option<&str>,
) -> Option<Arc<[u8]>> {
    // Strip the six-letter subset tag ("ABCDEF+Arial") so the provider sees the family.
    let raw_name = base_font.unwrap_or_default();
    let family = raw_name.split_once('+').map_or(raw_name, |(_, rest)| rest);
    let lower = family.to_ascii_lowercase();
    let request = FontRequest {
        font_id: None,
        font_name: Some(family),
        family_name: Some(family),
        charset: None,
        bold: lower.contains("bold") || lower.contains("black") || lower.contains("heavy"),
        italic: lower.contains("italic") || lower.contains("oblique"),
        serif: lower.contains("times")
            || lower.contains("serif")
            || lower.contains("roman")
            || lower.contains("georgia")
            || lower.contains("garamond")
            || lower.contains("bookman"),
        fixed_width: lower.contains("courier")
            || lower.contains("mono")
            || lower.contains("consol"),
        font_file: None,
    };
    provider
        .as_mut()
        .and_then(|provider| provider.load(&request).ok().flatten())
}

/// Builds a code-to-character map from the font's `/Encoding /Differences` array.
fn code_unicode_from_encoding(font: &Dict<'_>) -> HashMap<u32, char> {
    use crate::glyph_names::BaseEncoding;
    let mut map = HashMap::new();
    // Start from the declared base encoding: a font with `/Encoding /WinAnsiEncoding`
    // and no `/ToUnicode` still needs every code mapped, not just the exceptions.
    let (encoding, base) = match font.get::<Object<'_>>(b"Encoding") {
        Some(Object::Name(name)) => (
            None,
            BaseEncoding::from_name(name.as_ref()).unwrap_or(BaseEncoding::Standard),
        ),
        Some(Object::Dict(encoding)) => {
            let base = encoding
                .get::<Name<'_>>(b"BaseEncoding")
                .and_then(|name| BaseEncoding::from_name(name.as_ref()))
                .unwrap_or(BaseEncoding::Standard);
            (Some(encoding), base)
        }
        _ => return map,
    };
    for code in 0..=255_u8 {
        if let Some(character) = base.code_to_unicode(code) {
            map.insert(u32::from(code), character);
        }
    }
    let Some(encoding) = encoding else {
        return map;
    };
    let Some(differences) = encoding.get::<Array<'_>>(b"Differences") else {
        return map;
    };
    let mut code = 0_u32;
    for item in differences.iter::<Object<'_>>() {
        match item {
            Object::Number(number) => {
                code = number.as_f64().max(0.0) as u32;
            }
            Object::Name(name) => {
                let text = String::from_utf8_lossy(name.as_ref());
                if let Some(character) = crate::glyph_names::name_to_unicode(&text) {
                    map.insert(code, character);
                }
                code = code.saturating_add(1);
            }
            _ => {}
        }
    }
    map
}

/// Builds character-to-glyph from the face's glyph names.
fn build_unicode_gid(face: &FaceCell) -> HashMap<u32, u16> {
    let face = face.borrow_dependent();
    let mut map = HashMap::new();
    for glyph in 0..face.number_of_glyphs() {
        if let Some(name) = face.glyph_name(ttf_parser::GlyphId(glyph))
            && let Some(character) = crate::glyph_names::name_to_unicode(name)
        {
            map.entry(character as u32).or_insert(glyph);
        }
    }
    map
}

/// Builds code-to-glyph from the glyph names the font's `/Encoding` declares.
///
/// A subset program is often a bare CFF with no `cmap`: its glyph names are then the only
/// link from a code to a glyph. The base encoding covers the codes `/Differences` leaves
/// alone, and both are resolved through the face's own charset so the mapping also works
/// after the font was replaced by a substitute.
fn build_encoding_gid(font: &Dict<'_>, face: &FaceCell) -> HashMap<u32, u16> {
    use crate::glyph_names::BaseEncoding;
    let face = face.borrow_dependent();
    let mut by_name: HashMap<String, u16> = HashMap::new();
    for glyph in 0..face.number_of_glyphs() {
        if let Some(name) = face.glyph_name(ttf_parser::GlyphId(glyph)) {
            by_name.entry(name.to_owned()).or_insert(glyph);
        }
    }
    if by_name.is_empty() {
        return HashMap::new();
    }
    let (encoding, base) = match font.get::<Object<'_>>(b"Encoding") {
        Some(Object::Name(name)) => (
            None,
            BaseEncoding::from_name(name.as_ref()).unwrap_or(BaseEncoding::Standard),
        ),
        Some(Object::Dict(encoding)) => {
            let base = encoding
                .get::<Name<'_>>(b"BaseEncoding")
                .and_then(|name| BaseEncoding::from_name(name.as_ref()))
                .unwrap_or(BaseEncoding::Standard);
            (Some(encoding), base)
        }
        _ => (None, BaseEncoding::Standard),
    };
    let mut map = HashMap::new();
    for code in 0..=255_u8 {
        if let Some(name) = base.glyph_name(code)
            && let Some(glyph) = by_name.get(name)
        {
            map.insert(u32::from(code), *glyph);
        }
    }
    let Some(encoding) = encoding else {
        return map;
    };
    let Some(differences) = encoding.get::<Array<'_>>(b"Differences") else {
        return map;
    };
    let mut code = 0_u32;
    for item in differences.iter::<Object<'_>>() {
        match item {
            Object::Number(number) => code = number.as_f64().max(0.0) as u32,
            Object::Name(name) => {
                let text = String::from_utf8_lossy(name.as_ref());
                match by_name.get(text.as_ref()) {
                    Some(glyph) => {
                        map.insert(code, *glyph);
                    }
                    None => {
                        map.remove(&code);
                    }
                }
                code = code.saturating_add(1);
            }
            _ => {}
        }
    }
    map
}

/// Stable cache key for a font substituted through the provider.
fn font_name_hash(name: &str) -> u32 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in name.bytes() {
        hash ^= u64::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    (hash ^ (hash >> 32)) as u32
}

fn parse_to_unicode(bytes: &[u8]) -> HashMap<u32, String> {
    let text = String::from_utf8_lossy(bytes);
    let tokens: Vec<&str> = text.split_whitespace().collect();
    let mut map = HashMap::new();
    let mut index = 0;
    while index < tokens.len() {
        match tokens[index] {
            "beginbfchar" => {
                index += 1;
                while index + 1 < tokens.len() && tokens[index] != "endbfchar" {
                    if let (Some(source), Some(destination)) =
                        (hex_token(tokens[index]), hex_token(tokens[index + 1]))
                        && let Some(code) = source.first()
                        && !destination.is_empty()
                    {
                        // The destination is UTF-16BE and may hold several code units.
                        map.insert(u32::from(*code), String::from_utf16_lossy(&destination));
                    }
                    index += 2;
                }
            }
            "beginbfrange" => {
                index += 1;
                while index + 2 < tokens.len() && tokens[index] != "endbfrange" {
                    if let (Some(start), Some(end)) =
                        (hex_token(tokens[index]), hex_token(tokens[index + 1]))
                        && let (Some(start), Some(end)) =
                            (start.first().copied(), end.first().copied())
                        && let Some(base) = hex_token(tokens[index + 2])
                        && let Some(base) = base.first()
                    {
                        for code in start..=end {
                            let value = u32::from(*base) + u32::from(code - start);
                            if let Some(character) = char::from_u32(value) {
                                map.insert(u32::from(code), character.to_string());
                            }
                        }
                    }
                    index += 3;
                }
            }
            _ => index += 1,
        }
    }
    map
}

fn hex_token(token: &str) -> Option<Vec<u16>> {
    let token = token.trim().strip_prefix('<')?.strip_suffix('>')?;
    let digits: String = token
        .chars()
        .filter(|character| character.is_ascii_hexdigit())
        .collect();
    if !digits.len().is_multiple_of(4) {
        return None;
    }
    Some(
        digits
            .as_bytes()
            .chunks(4)
            .filter_map(|chunk| std::str::from_utf8(chunk).ok())
            .filter_map(|chunk| u16::from_str_radix(chunk, 16).ok())
            .collect(),
    )
}

#[allow(clippy::too_many_arguments)]
fn show_text(
    bytes: &[u8],
    state: &mut State,
    scene: &mut Scene,
    resources: &Resources<'_>,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    depth: usize,
) {
    if let Some(type3) = state.type3_font.clone() {
        show_type3_text(
            bytes,
            &type3,
            state,
            scene,
            resources,
            fonts,
            next_asset_id,
            font_cache,
            font_provider,
            depth,
        );
        return;
    }
    let Some(font) = state.font.clone() else {
        let wanted = state.font_name.as_deref().unwrap_or("unnamed");
        diagnose(
            scene,
            DiagnosticCode::MissingFont,
            format!("text skipped: font {wanted} could not be loaded"),
        );
        return;
    };
    let face = font.face.borrow_dependent();
    let mut glyphs = Vec::new();
    let mut text = String::new();
    let mut clusters = Vec::new();
    let mut x = 0.0;
    let mut pen_y = 0.0;
    let vertical = font.vertical;
    let codes: Vec<u32> = if font.identity {
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u32::from(u16::from_be_bytes([pair[0], pair[1]])))
            .collect()
    } else {
        bytes.iter().map(|byte| u32::from(*byte)).collect()
    };
    for code in codes {
        let segment = font
            .to_unicode
            .get(&code)
            .cloned()
            .or_else(|| char::from_u32(code).map(String::from))
            .unwrap_or_else(|| "\u{FFFD}".to_owned());
        let single = if segment.chars().count() == 1 {
            segment.chars().next()
        } else {
            None
        };
        // A simple font code is an encoding code, not a glyph index: resolve it through
        // the face's Unicode cmap whenever the character is known. Using the raw code
        // as the glyph index produced pages of valid-looking but wrong glyphs.
        //
        // A code that spells several characters (a ligature) has no single character to look
        // up, and the encoding already names its glyph, so the raw mapping is the right one.
        let mut glyph_id = font.glyph_id(code);
        let cmap_glyph = single
            .and_then(|character| crate::glyph_lookup(face, character))
            .map(|mapped| u32::from(mapped.0));
        if let Some(character) = single
            && let Some(mapped) = font.unicode_to_gid.get(&(character as u32))
        {
            glyph_id = u32::from(*mapped);
        } else if !font.identity {
            if let Some(mapped) = cmap_glyph {
                glyph_id = mapped;
            }
        } else if (glyph_id == 0 || glyph_id >= u32::from(face.number_of_glyphs()))
            && let Some(mapped) = cmap_glyph
        {
            glyph_id = mapped;
        }
        // An encoding code or a stale mapping can name a glyph the face does not have, and a
        // subset program without a `cmap` leaves both the character lookup and the code lookup
        // empty. The glyph names in `/Encoding` still identify the glyph, and they survive a
        // switch to a substitute face, so that is the last mapping to try.
        if (glyph_id == 0 || glyph_id >= u32::from(face.number_of_glyphs()))
            && let Some(mapped) = font.name_to_gid.get(&code)
        {
            glyph_id = u32::from(*mapped);
        }
        // Nothing can be drawn for a code the face does not have: the outline reader panics on
        // such an index, which takes the whole reader down. Fall back to .notdef.
        if glyph_id >= u32::from(face.number_of_glyphs()) {
            glyph_id = cmap_glyph.unwrap_or(0);
        }
        let units = f64::from(face.units_per_em());
        let horizontal_width = font.declared_width(code).unwrap_or_else(|| {
            f64::from(
                face.glyph_hor_advance(ttf_parser::GlyphId(u16::try_from(glyph_id).unwrap_or(0)))
                    .unwrap_or(0),
            ) * 1000.0
                / units
        });
        let spacing = state.char_spacing
            + if segment == " " {
                state.word_spacing
            } else {
                0.0
            };
        let advance = horizontal_width * state.font_size / 1000.0 + spacing;
        let (glyph_x, glyph_y) = if vertical {
            let (w1y, v_x, v_y) = font.vertical_metrics(code, horizontal_width);
            let size = state.font_size;
            let glyph_x = if state.horizontal_scale.abs() > 1.0e-12 {
                -v_x * size / 1000.0 / state.horizontal_scale
            } else {
                0.0
            };
            let glyph_y = -pen_y + v_y * size / 1000.0 - state.rise;
            pen_y += w1y * size / 1000.0 + spacing;
            (glyph_x, glyph_y)
        } else {
            let glyph_x = x;
            x += advance;
            (glyph_x, state.rise)
        };
        let index = text.chars().count() as u32;
        text.push_str(&segment);
        clusters.push(Cluster {
            text_start: index,
            text_end: index + segment.chars().count() as u32,
            glyph_start: glyphs.len() as u32,
            glyph_end: glyphs.len() as u32 + 1,
        });
        glyphs.push(Glyph {
            id: glyph_id,
            x: glyph_x,
            y: glyph_y,
            advance: if vertical {
                horizontal_width * state.font_size / 1000.0
            } else {
                advance
            },
        });
    }
    if glyphs.is_empty() {
        return;
    }
    let transform = Matrix::scale(state.horizontal_scale, 1.0)
        .then(Matrix::scale(1.0, -1.0))
        .then(state.text_matrix)
        .then(state.ctm);
    let mode = state.text_render_mode;
    let clip_path =
        (mode >= 4).then(|| glyph_outline_path(face, &glyphs, state.font_size, transform));
    let run = Arc::new(GlyphRun::new(text, glyphs, clusters));
    let fill = matches!(mode, 0 | 2 | 4 | 6)
        .then(|| Paint::Color(color_with_alpha(state.fill.clone(), state.fill_alpha)));
    let stroke = matches!(mode, 1 | 2 | 5 | 6).then(|| StrokePaint {
        paint: Paint::Color(color_with_alpha(state.stroke.clone(), state.stroke_alpha)),
        style: stroke_style(state),
    });
    let element = TextElement {
        font: Arc::clone(&font.asset),
        font_size: state.font_size,
        transform,
        run,
        fill,
        stroke,
    };
    push_element(scene, state, Element::Text(element));
    if let Some(clip_path) = clip_path {
        if clip_path.is_empty() {
            if !state.text_clip_warned {
                state.text_clip_warned = true;
                diagnose(
                    scene,
                    DiagnosticCode::Approximation,
                    "PDF text rendering mode includes glyph clipping; no glyph outlines were available",
                );
            }
        } else {
            state.clips.push(Arc::new(Clip {
                path: Arc::new(clip_path),
                rule: FillRule::NonZero,
            }));
        }
    }
    state.text_matrix = if vertical {
        Matrix::translate(0.0, pen_y).then(state.text_matrix)
    } else {
        Matrix::translate(x, 0.0).then(state.text_matrix)
    };
}

fn collect_glyph_clips(element: &Element, transform: Matrix, clips: &mut Vec<Arc<Clip>>) {
    match element {
        Element::Path(path) => {
            if path.fill.is_some() || path.stroke.is_some() {
                let combined = path.transform.then(transform);
                let clip_path = transformed_path(&path.path, combined);
                if !clip_path.is_empty() {
                    clips.push(Arc::new(Clip {
                        path: Arc::new(clip_path),
                        rule: path.rule,
                    }));
                }
            }
        }
        Element::Group(group) => {
            let combined = group.transform.then(transform);
            for child in &group.children {
                collect_glyph_clips(child, combined, clips);
            }
        }
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                collect_glyph_clips(child, transform, clips);
            }
        }
        _ => {}
    }
}

#[allow(clippy::too_many_arguments)]
fn show_type3_text(
    bytes: &[u8],
    font: &Type3Font,
    state: &mut State,
    scene: &mut Scene,
    resources: &Resources<'_>,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let mode = state.text_render_mode;
    let glyph_resources = resources
        .fonts
        .get::<Dict<'_>>(font.name.as_slice())
        .and_then(|dict| dict.get::<Dict<'_>>(b"Resources"))
        .map(Resources::new);
    let glyph_resources = glyph_resources.as_ref().unwrap_or(resources);
    let mut x = 0.0;
    for code in bytes.iter().map(|byte| u32::from(*byte)) {
        let width = font
            .widths
            .as_ref()
            .and_then(|widths| widths.get(code.saturating_sub(font.first_char) as usize))
            .copied()
            .or_else(|| font.fallback_widths.get(&code).copied())
            .unwrap_or(0.0);
        let advance = width * font.font_matrix.a * state.font_size
            + state.char_spacing
            + if code == 32 { state.word_spacing } else { 0.0 };
        if mode == 3 {
            x += advance;
            continue;
        }
        if let Some(data) = font.char_procs.get(&code) {
            let transform = font
                .font_matrix
                .then(Matrix::scale(state.font_size, state.font_size))
                .then(Matrix::translate(x, state.rise))
                .then(Matrix::scale(state.horizontal_scale, 1.0))
                .then(state.text_matrix)
                .then(state.ctm);
            let mut glyph_scene = Scene {
                size: scene.size,
                root: Group::default(),
                diagnostics: Vec::new(),
            };
            let mut glyph_state = state.clone();
            glyph_state.ctm = transform;
            glyph_state.font = None;
            glyph_state.type3_font = None;
            glyph_state.text_matrix = Matrix::IDENTITY;
            glyph_state.line_matrix = Matrix::IDENTITY;
            glyph_state.blend = BlendMode::Normal;
            glyph_state.clips.clear();
            if let Some(bbox) = font.bboxes.get(&code) {
                let (x0, x1) = (bbox[0].min(bbox[2]), bbox[0].max(bbox[2]));
                let (y0, y1) = (bbox[1].min(bbox[3]), bbox[1].max(bbox[3]));
                let mut path = Path::new();
                path.move_to(Point::new(x0, y0));
                path.line_to(Point::new(x1, y0));
                path.line_to(Point::new(x1, y1));
                path.line_to(Point::new(x0, y1));
                path.close();
                let clip_path = transformed_path(&path, transform);
                if !clip_path.is_empty() {
                    glyph_state.clips.push(Arc::new(Clip {
                        path: Arc::new(clip_path),
                        rule: FillRule::NonZero,
                    }));
                }
            }
            execute(
                data,
                glyph_resources,
                &mut glyph_state,
                &mut glyph_scene,
                fonts,
                next_asset_id,
                font_cache,
                font_provider,
                depth + 1,
            );
            scene.diagnostics.append(&mut glyph_scene.diagnostics);
            let mut glyph_clips = Vec::new();
            if mode >= 4 {
                for child in &glyph_scene.root.children {
                    collect_glyph_clips(child, Matrix::IDENTITY, &mut glyph_clips);
                }
            }
            if matches!(mode, 0 | 1 | 2 | 5 | 6) && !glyph_scene.root.children.is_empty() {
                push_element(
                    scene,
                    state,
                    Element::Group(Group {
                        transform: Matrix::IDENTITY,
                        children: glyph_scene.root.children,
                        ..Group::default()
                    }),
                );
            }
            if mode >= 4 {
                state.clips.extend(glyph_clips);
            }
        }
        x += advance;
    }
    state.text_matrix = Matrix::translate(x, 0.0).then(state.text_matrix);
}

struct GlyphPathBuilder<'a> {
    path: &'a mut Path,
    transform: Matrix,
}

impl GlyphPathBuilder<'_> {
    fn point(&self, x: f32, y: f32) -> Point {
        let point = self
            .transform
            .transform_point(Point::new(f64::from(x), f64::from(y)));
        Point::new(point.x, point.y)
    }
}

impl ttf_parser::OutlineBuilder for GlyphPathBuilder<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        self.path.move_to(self.point(x, y));
    }

    fn line_to(&mut self, x: f32, y: f32) {
        self.path.line_to(self.point(x, y));
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        self.path.quadratic_to(self.point(x1, y1), self.point(x, y));
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        self.path
            .cubic_to(self.point(x1, y1), self.point(x2, y2), self.point(x, y));
    }

    fn close(&mut self) {
        self.path.close();
    }
}

fn glyph_outline_path(
    face: &Face<'_>,
    glyphs: &[Glyph],
    font_size: f64,
    transform: Matrix,
) -> Path {
    let units = f64::from(face.units_per_em());
    let scale = font_size / units;
    let mut path = Path::new();
    for glyph in glyphs {
        let Some(glyph_id) = u16::try_from(glyph.id).ok() else {
            continue;
        };
        let glyph_transform = Matrix::scale(scale, -scale)
            .then(Matrix::translate(glyph.x, glyph.y))
            .then(transform);
        let mut builder = GlyphPathBuilder {
            path: &mut path,
            transform: glyph_transform,
        };
        let _ = face.outline_glyph(ttf_parser::GlyphId(glyph_id), &mut builder);
    }
    path
}

fn transformed_path(path: &Path, matrix: Matrix) -> Path {
    let mut out = Path::new();
    let map = |point: Point| {
        let point = matrix.transform_point(point);
        Point::new(point.x, point.y)
    };
    for segment in path.segments() {
        match *segment {
            ofdbox_folio_ir::PathSegment::MoveTo(point) => out.move_to(map(point)),
            ofdbox_folio_ir::PathSegment::LineTo(point) => out.line_to(map(point)),
            ofdbox_folio_ir::PathSegment::QuadTo(control, point) => {
                out.quadratic_to(map(control), map(point));
            }
            ofdbox_folio_ir::PathSegment::CubicTo(control_a, control_b, point) => {
                out.cubic_to(map(control_a), map(control_b), map(point));
            }
            ofdbox_folio_ir::PathSegment::ArcTo { .. } | ofdbox_folio_ir::PathSegment::Close => {
                // Arcs only come from our own builders; close is handled below.
                if matches!(segment, ofdbox_folio_ir::PathSegment::Close) {
                    out.close();
                }
            }
            _ => {}
        }
    }
    out
}

fn stroke_outline(path: &Path, style: &StrokeStyle) -> Option<Path> {
    let mut bez = kurbo::BezPath::new();
    let mut started = false;
    for segment in path.segments() {
        match *segment {
            ofdbox_folio_ir::PathSegment::MoveTo(point) => {
                started = true;
                bez.move_to(kurbo::Point::new(point.x, point.y));
            }
            ofdbox_folio_ir::PathSegment::LineTo(point) => {
                if !started {
                    return None;
                }
                bez.line_to(kurbo::Point::new(point.x, point.y));
            }
            ofdbox_folio_ir::PathSegment::QuadTo(control, point) => {
                if !started {
                    return None;
                }
                bez.quad_to(
                    kurbo::Point::new(control.x, control.y),
                    kurbo::Point::new(point.x, point.y),
                );
            }
            ofdbox_folio_ir::PathSegment::CubicTo(control_a, control_b, point) => {
                if !started {
                    return None;
                }
                bez.curve_to(
                    kurbo::Point::new(control_a.x, control_a.y),
                    kurbo::Point::new(control_b.x, control_b.y),
                    kurbo::Point::new(point.x, point.y),
                );
            }
            ofdbox_folio_ir::PathSegment::Close => {
                if !started {
                    return None;
                }
                bez.close_path();
            }
            ofdbox_folio_ir::PathSegment::ArcTo { .. } => return None,
            _ => return None,
        }
    }
    let mut stroke = kurbo::Stroke::new(style.width);
    stroke.miter_limit = style.miter_limit;
    stroke.start_cap = match style.cap {
        LineCap::Butt => kurbo::Cap::Butt,
        LineCap::Round => kurbo::Cap::Round,
        LineCap::Square => kurbo::Cap::Square,
    };
    stroke.end_cap = stroke.start_cap;
    stroke.join = match style.join {
        LineJoin::Miter => kurbo::Join::Miter,
        LineJoin::Round => kurbo::Join::Round,
        LineJoin::Bevel => kurbo::Join::Bevel,
    };
    if !style.dash.is_empty() {
        stroke.dash_pattern = style.dash.iter().copied().collect();
        stroke.dash_offset = style.dash_offset;
    }
    let stroked = kurbo::stroke(bez.iter(), &stroke, &kurbo::StrokeOpts::default(), 0.1);
    let mut outline = Path::new();
    for element in stroked.iter() {
        match element {
            kurbo::PathEl::MoveTo(point) => {
                outline.move_to(Point::new(point.x, point.y));
            }
            kurbo::PathEl::LineTo(point) => {
                outline.line_to(Point::new(point.x, point.y));
            }
            kurbo::PathEl::QuadTo(control, point) => {
                outline.quadratic_to(
                    Point::new(control.x, control.y),
                    Point::new(point.x, point.y),
                );
            }
            kurbo::PathEl::CurveTo(control_a, control_b, point) => {
                outline.cubic_to(
                    Point::new(control_a.x, control_a.y),
                    Point::new(control_b.x, control_b.y),
                    Point::new(point.x, point.y),
                );
            }
            kurbo::PathEl::ClosePath => outline.close(),
        }
    }
    (!outline.is_empty()).then_some(outline)
}

#[allow(clippy::too_many_arguments)]
fn build_soft_mask(
    mask: &Dict<'_>,
    state: &State,
    resources: &Resources<'_>,
    scene: &mut Scene,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    depth: usize,
) -> Result<Arc<SoftMask>, &'static str> {
    let subtype = mask
        .get::<Name<'_>>(b"S")
        .ok_or("ExtGState /SMask has no /S subtype")?;
    let mode = match subtype.as_ref() {
        b"Alpha" => SoftMaskMode::Alpha,
        b"Luminosity" => SoftMaskMode::Luminosity,
        _ => return Err("ExtGState /SMask has an unsupported /S subtype"),
    };
    let transfer = match mask.get::<Object<'_>>(b"TR") {
        None => None,
        Some(Object::Name(name)) if name.as_ref() == b"Identity" => None,
        Some(Object::Name(_)) => {
            return Err("ExtGState /SMask has an unsupported /TR name");
        }
        Some(object) => {
            let mut table = Vec::with_capacity(256);
            for index in 0..256 {
                let position = f64::from(index) / 255.0;
                let values = sample_function_at(&object, position)
                    .ok_or("ExtGState /SMask transfer function (/TR) could not be sampled")?;
                let value = values
                    .first()
                    .copied()
                    .ok_or("ExtGState /SMask transfer function (/TR) has no output")?
                    .clamp(0.0, 1.0);
                table.push((value * 255.0).round() as u8);
            }
            if table
                .iter()
                .enumerate()
                .all(|(index, value)| usize::from(*value) == index)
            {
                None
            } else {
                Some(table)
            }
        }
    };
    let backdrop = if mode == SoftMaskMode::Luminosity {
        let values: Vec<f64> = mask
            .get::<Array<'_>>(b"BC")
            .map(|backdrop| {
                backdrop
                    .iter::<Object<'_>>()
                    .filter_map(|object| match object {
                        Object::Number(number) => Some(number.as_f64()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if values.is_empty() {
            None
        } else {
            rgba_from_components(&values).filter(|color| *color != Rgba::BLACK)
        }
    } else {
        None
    };
    let stream = mask
        .get::<Stream<'_>>(b"G")
        .ok_or("ExtGState /SMask has no /G form XObject")?;
    let form_resources = stream
        .dict()
        .get::<Dict<'_>>(b"Resources")
        .map(Resources::new)
        .unwrap_or_else(|| resources.clone());
    let form_matrix = stream
        .dict()
        .get::<Array<'_>>(b"Matrix")
        .and_then(|array| {
            let values: Vec<f64> = array
                .iter::<Object<'_>>()
                .filter_map(|object| match object {
                    Object::Number(number) => Some(number.as_f64()),
                    _ => None,
                })
                .collect();
            (values.len() >= 6).then(|| {
                Matrix::new(
                    values[0], values[1], values[2], values[3], values[4], values[5],
                )
            })
        })
        .unwrap_or(Matrix::IDENTITY);
    let data = stream
        .decoded_data()
        .map_err(|_| "ExtGState /SMask form content could not be decoded")?;
    let mut mask_state = state.clone();
    mask_state.soft_mask = None;
    mask_state.ctm = form_matrix.then(state.ctm);
    if let Some(bbox) = stream.dict().get::<Array<'_>>(b"BBox") {
        let values: Vec<f64> = bbox
            .iter::<Object<'_>>()
            .filter_map(|object| number_of(&object))
            .collect();
        if values.len() >= 4 {
            let corners = [
                (values[0], values[1]),
                (values[2], values[1]),
                (values[2], values[3]),
                (values[0], values[3]),
            ];
            let mut clip = Path::new();
            for (index, (x, y)) in corners.into_iter().enumerate() {
                let point = mask_state.ctm.transform_point(Point::new(x, y));
                if index == 0 {
                    clip.move_to(point);
                } else {
                    clip.line_to(point);
                }
            }
            clip.close();
            mask_state.clips.push(Arc::new(Clip {
                path: Arc::new(clip),
                rule: FillRule::NonZero,
            }));
        }
    }
    let mut mask_scene = Scene {
        size: scene.size,
        root: Group::default(),
        diagnostics: Vec::new(),
    };
    execute(
        &data,
        &form_resources,
        &mut mask_state,
        &mut mask_scene,
        fonts,
        next_asset_id,
        font_cache,
        font_provider,
        depth + 1,
    );
    scene.diagnostics.append(&mut mask_scene.diagnostics);
    Ok(Arc::new(SoftMask {
        group: Arc::new(Group {
            isolated: true,
            children: mask_scene.root.children,
            ..Group::default()
        }),
        mode,
        backdrop,
        transfer,
    }))
}

fn push_element(scene: &mut Scene, state: &State, element: Element) {
    // Every active clip wraps the element once: nested groups intersect their clip
    // paths, whereas a single group would only keep the last clip.
    let mut element = element;
    for clip in state.clips.iter().rev() {
        element = Element::Group(Group {
            transform: Matrix::IDENTITY,
            clip: Some(Arc::clone(clip)),
            opacity: 1.0,
            children: vec![element],
            ..Group::default()
        });
    }
    if state.blend != BlendMode::Normal || state.soft_mask.is_some() {
        element = Element::Group(Group {
            transform: Matrix::IDENTITY,
            blend: state.blend,
            mask: state.soft_mask.clone(),
            children: vec![element],
            ..Group::default()
        });
    }
    scene.root.children.push(element);
}

fn alpha_value(alpha: f32) -> u8 {
    (alpha.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn encode_png_rgba(width: u32, height: u32, rgba: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(rgba).expect("png data");
    }
    out
}

#[derive(Clone, Debug)]
enum ImageColorSpace {
    Gray,
    Rgb,
    Cmyk,
    Indexed {
        base: Box<ImageColorSpace>,
        hival: u32,
        lookup: Arc<[u8]>,
    },
    Icc {
        components: u32,
    },
    Color(Box<ColorSpace>),
}

impl ImageColorSpace {
    fn components(&self) -> u32 {
        match self {
            Self::Gray | Self::Indexed { .. } => 1,
            Self::Rgb => 3,
            Self::Cmyk => 4,
            Self::Icc { components } => *components,
            Self::Color(space) => space.components() as u32,
        }
    }
}

fn image_color_space(dict: &Dict<'_>) -> Option<ImageColorSpace> {
    let object = dict.get::<Object<'_>>(b"ColorSpace")?;
    image_color_space_from_object(&object)
}

fn image_color_space_from_object(object: &Object<'_>) -> Option<ImageColorSpace> {
    match object {
        Object::Name(name) => image_color_space_from_name(name.as_ref()),
        Object::Array(array) => image_color_space_from_array(array),
        Object::Stream(stream) => {
            if let Some(space) = icc_color_space(stream) {
                return Some(ImageColorSpace::Color(Box::new(space)));
            }
            let components = stream
                .dict()
                .get::<Object<'_>>(b"N")
                .and_then(|object| number_of(&object))
                .unwrap_or(3.0) as u32;
            Some(match components {
                1 => ImageColorSpace::Gray,
                4 => ImageColorSpace::Cmyk,
                other => ImageColorSpace::Icc { components: other },
            })
        }
        _ => None,
    }
}

fn image_color_space_from_name(name: &[u8]) -> Option<ImageColorSpace> {
    match name {
        b"DeviceGray" | b"CalGray" => Some(ImageColorSpace::Gray),
        b"DeviceRGB" | b"CalRGB" => Some(ImageColorSpace::Rgb),
        b"DeviceCMYK" => Some(ImageColorSpace::Cmyk),
        _ => None,
    }
}

fn image_color_space_from_array(array: &Array<'_>) -> Option<ImageColorSpace> {
    let first = array.iter::<Name<'_>>().next()?;
    match first.as_ref() {
        b"Indexed" | b"I" => {
            // The base space may itself be an indirect array or an ICC profile stream,
            // not just a device name.
            let base = array
                .iter::<Object<'_>>()
                .nth(1)
                .and_then(|object| image_color_space_from_object(&object))
                .unwrap_or(ImageColorSpace::Rgb);
            let hival = array
                .iter::<Object<'_>>()
                .nth(2)
                .and_then(|object| match object {
                    Object::Number(number) => Some(number.as_f64() as u32),
                    _ => None,
                })
                .unwrap_or(255);
            let lookup = match array.iter::<Object<'_>>().nth(3)? {
                Object::String(string) => Arc::from(string.as_bytes().to_vec()),
                Object::Stream(stream) => Arc::from(stream.decoded_data().ok()?.into_owned()),
                _ => return None,
            };
            Some(ImageColorSpace::Indexed {
                base: Box::new(base),
                hival,
                lookup,
            })
        }
        b"ICCBased" => {
            let stream = array
                .iter::<Object<'_>>()
                .nth(1)
                .and_then(|object| match object {
                    Object::Stream(stream) => Some(stream),
                    _ => None,
                })?;
            let components = stream
                .dict()
                .get::<Object<'_>>(b"N")
                .and_then(|object| number_of(&object))
                .unwrap_or(3.0) as u32;
            if let Some(space) = icc_color_space(&stream) {
                return Some(ImageColorSpace::Color(Box::new(space)));
            }
            Some(ImageColorSpace::Icc { components })
        }
        b"CalGray" | b"CalRGB" => Some(ImageColorSpace::Color(Box::new(calibrated_color_space(
            array, &first,
        )))),
        b"Lab" | b"Separation" | b"DeviceN" => Some(ImageColorSpace::Color(Box::new(
            color_space_from_array(array),
        ))),
        _ => image_color_space_from_name(first.as_ref()),
    }
}

fn image_decode(dict: &Dict<'_>) -> Vec<f64> {
    if let Some(array) = dict.get::<Array<'_>>(b"Decode") {
        return array
            .iter::<Object<'_>>()
            .filter_map(|object| match object {
                Object::Number(number) => Some(number.as_f64()),
                _ => None,
            })
            .collect();
    }
    Vec::new()
}

fn decode_component(sample: u16, max: u16, decode: &[f64], index: usize) -> u8 {
    let normalized = if max == 0 {
        0.0
    } else {
        f64::from(sample) / f64::from(max)
    };
    let mapped = if let Some(pair) = decode.get(index * 2..index * 2 + 2) {
        pair[0] + normalized * (pair[1] - pair[0])
    } else {
        normalized
    };
    (mapped.clamp(0.0, 1.0) * 255.0).round() as u8
}

fn unpack_samples(
    data: &[u8],
    width: usize,
    height: usize,
    bits: u32,
    components: usize,
) -> Option<Vec<u16>> {
    if !matches!(bits, 1 | 2 | 4 | 8 | 16) || components == 0 {
        return None;
    }
    let max = ((1u32 << bits) - 1) as u16;
    let row_bits = width * components * bits as usize;
    let stride = row_bits.div_ceil(8);
    if data.len() < stride * height {
        return None;
    }
    let mut samples = Vec::with_capacity(width * height * components);
    for row in 0..height {
        let row_data = &data[row * stride..(row + 1) * stride];
        for pixel in 0..width * components {
            let bit_offset = pixel * bits as usize;
            let byte = row_data[bit_offset / 8];
            let shift = 8 - bits as usize - (bit_offset % 8);
            let value = match bits {
                1 => u16::from((byte >> shift) & 1),
                2 => u16::from((byte >> shift) & 3),
                4 => u16::from((byte >> shift) & 0xf),
                8 => u16::from(row_data[bit_offset / 8]),
                16 => {
                    let high = row_data[bit_offset / 8];
                    let low = row_data[bit_offset / 8 + 1];
                    u16::from_be_bytes([high, low])
                }
                _ => return None,
            };
            samples.push(value.min(max));
        }
    }
    Some(samples)
}

fn index_to_rgb(space: &ImageColorSpace, lookup: &[u8], index: usize) -> [u8; 4] {
    match space {
        ImageColorSpace::Gray => {
            let value = lookup.get(index).copied().unwrap_or(0);
            [value, value, value, 255]
        }
        ImageColorSpace::Rgb => {
            let base = index * 3;
            [
                lookup.get(base).copied().unwrap_or(0),
                lookup.get(base + 1).copied().unwrap_or(0),
                lookup.get(base + 2).copied().unwrap_or(0),
                255,
            ]
        }
        ImageColorSpace::Cmyk => {
            let base = index * 4;
            let c = f64::from(lookup.get(base).copied().unwrap_or(0)) / 255.0;
            let m = f64::from(lookup.get(base + 1).copied().unwrap_or(0)) / 255.0;
            let y = f64::from(lookup.get(base + 2).copied().unwrap_or(0)) / 255.0;
            let k = f64::from(lookup.get(base + 3).copied().unwrap_or(0)) / 255.0;
            [
                ((1.0 - c) * (1.0 - k) * 255.0).round() as u8,
                ((1.0 - m) * (1.0 - k) * 255.0).round() as u8,
                ((1.0 - y) * (1.0 - k) * 255.0).round() as u8,
                255,
            ]
        }
        // An ICC-based base space was treated as black, so an indexed palette over a
        // CMYK profile painted the whole page black.
        ImageColorSpace::Icc { components } => match components {
            1 => {
                let value = lookup.get(index).copied().unwrap_or(0);
                [value, value, value, 255]
            }
            4 => {
                let base = index * 4;
                let c = f64::from(lookup.get(base).copied().unwrap_or(0)) / 255.0;
                let m = f64::from(lookup.get(base + 1).copied().unwrap_or(0)) / 255.0;
                let y = f64::from(lookup.get(base + 2).copied().unwrap_or(0)) / 255.0;
                let k = f64::from(lookup.get(base + 3).copied().unwrap_or(0)) / 255.0;
                [
                    ((1.0 - c) * (1.0 - k) * 255.0).round() as u8,
                    ((1.0 - m) * (1.0 - k) * 255.0).round() as u8,
                    ((1.0 - y) * (1.0 - k) * 255.0).round() as u8,
                    255,
                ]
            }
            _ => {
                let base = index * 3;
                [
                    lookup.get(base).copied().unwrap_or(0),
                    lookup.get(base + 1).copied().unwrap_or(0),
                    lookup.get(base + 2).copied().unwrap_or(0),
                    255,
                ]
            }
        },
        ImageColorSpace::Color(space) => {
            let components = space.components();
            let base = index * components;
            let values: Vec<f64> = (0..components)
                .map(|offset| f64::from(lookup.get(base + offset).copied().unwrap_or(0)) / 255.0)
                .collect();
            rgba_for_space(space, &values)
                .map(|color| [color.r, color.g, color.b, color.a])
                .unwrap_or([0, 0, 0, 255])
        }
        ImageColorSpace::Indexed { .. } => [0, 0, 0, 255],
    }
}

fn image_to_rgba(
    data: &[u8],
    width: u32,
    height: u32,
    bits: u32,
    space: &ImageColorSpace,
    decode: &[f64],
) -> Option<Vec<u8>> {
    let width = width as usize;
    let height = height as usize;
    let components = space.components();
    let samples = unpack_samples(data, width, height, bits, components as usize)?;
    let max = ((1u64 << bits.min(16)) - 1) as u16;
    let mut rgba = Vec::with_capacity(width * height * 4);
    for (pixel, sample) in samples.chunks_exact(components as usize).enumerate() {
        match space {
            ImageColorSpace::Gray => {
                let gray = decode_component(sample[0], max, decode, 0);
                rgba.extend_from_slice(&[gray, gray, gray, 255]);
            }
            ImageColorSpace::Rgb => {
                let r = decode_component(sample[0], max, decode, 0);
                let g = decode_component(sample[1], max, decode, 1);
                let b = decode_component(sample[2], max, decode, 2);
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
            ImageColorSpace::Cmyk => {
                let c = f64::from(decode_component(sample[0], max, decode, 0)) / 255.0;
                let m = f64::from(decode_component(sample[1], max, decode, 1)) / 255.0;
                let y = f64::from(decode_component(sample[2], max, decode, 2)) / 255.0;
                let k = f64::from(decode_component(sample[3], max, decode, 3)) / 255.0;
                rgba.extend_from_slice(&[
                    ((1.0 - c) * (1.0 - k) * 255.0).round() as u8,
                    ((1.0 - m) * (1.0 - k) * 255.0).round() as u8,
                    ((1.0 - y) * (1.0 - k) * 255.0).round() as u8,
                    255,
                ]);
            }
            ImageColorSpace::Indexed {
                base,
                hival,
                lookup,
            } => {
                let index = usize::from(sample[0]).min(*hival as usize);
                let rgb = index_to_rgb(base, lookup, index);
                rgba.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            ImageColorSpace::Icc { components } => match components {
                1 => {
                    let gray = decode_component(sample[0], max, decode, 0);
                    rgba.extend_from_slice(&[gray, gray, gray, 255]);
                }
                4 => {
                    let c = f64::from(decode_component(sample[0], max, decode, 0)) / 255.0;
                    let m = f64::from(decode_component(sample[1], max, decode, 1)) / 255.0;
                    let y = f64::from(decode_component(sample[2], max, decode, 2)) / 255.0;
                    let k = f64::from(decode_component(sample[3], max, decode, 3)) / 255.0;
                    rgba.extend_from_slice(&[
                        ((1.0 - c) * (1.0 - k) * 255.0).round() as u8,
                        ((1.0 - m) * (1.0 - k) * 255.0).round() as u8,
                        ((1.0 - y) * (1.0 - k) * 255.0).round() as u8,
                        255,
                    ]);
                }
                _ => {
                    let r = decode_component(sample[0], max, decode, 0);
                    let g = decode_component(sample[1], max, decode, 1);
                    let b = decode_component(sample[2], max, decode, 2);
                    rgba.extend_from_slice(&[r, g, b, 255]);
                }
            },
            ImageColorSpace::Color(space) => {
                let values: Vec<f64> = (0..space.components())
                    .map(|index| {
                        f64::from(decode_component(sample[index], max, decode, index)) / 255.0
                    })
                    .collect();
                let color = rgba_for_space(space, &values).unwrap_or(Rgba::new(0, 0, 0, 255));
                rgba.extend_from_slice(&[color.r, color.g, color.b, color.a]);
            }
        }
        let _ = pixel;
    }
    Some(rgba)
}

/// Applies every filter except the last (the image codec) to the raw stream bytes.
fn decode_leading_filters(filters: &[Filter], data: &[u8]) -> Option<Vec<u8>> {
    let leading = filters
        .split_last()
        .map(|(_, leading)| leading)
        .unwrap_or(&[]);
    let mut current = data.to_vec();
    for filter in leading {
        let name: &[u8] = match filter {
            Filter::AsciiHexDecode => b"ASCIIHexDecode",
            Filter::Ascii85Decode => b"ASCII85Decode",
            Filter::LzwDecode => b"LZWDecode",
            Filter::FlateDecode => b"FlateDecode",
            Filter::RunLengthDecode => b"RunLengthDecode",
            Filter::Crypt => return None,
            _ => return None,
        };
        current = crate::filters::decode_filter(name, &current).ok()?;
    }
    Some(current)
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

fn l16_jpeg_to_rgba(
    samples: &[u16],
    width: u32,
    height: u32,
    precision: u32,
    space: &ImageColorSpace,
    decode: &[f64],
) -> Option<Vec<u8>> {
    if !matches!(
        space,
        ImageColorSpace::Gray | ImageColorSpace::Icc { components: 1 }
    ) {
        return None;
    }
    let count = width as usize * height as usize;
    if samples.len() != count {
        return None;
    }
    let max = ((1u64 << precision.clamp(1, 16)) - 1) as u16;
    let mut rgba = Vec::with_capacity(count * 4);
    for &sample in samples {
        let gray = decode_component(sample, max, decode, 0);
        rgba.extend_from_slice(&[gray, gray, gray, 255]);
    }
    Some(rgba)
}

fn l16_jpeg_asset(
    data: &[u8],
    precision: u32,
    dict: &Dict<'_>,
    state: &State,
    color_key: &mut Option<ImageAsset>,
) -> Option<ImageAsset> {
    let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(data));
    decoder.read_info().ok()?;
    let header = decoder.info()?;
    if header.pixel_format != jpeg_decoder::PixelFormat::L16 {
        return None;
    }
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    let width = u32::from(info.width);
    let height = u32::from(info.height);
    let count = width as usize * height as usize;
    let samples = pixels
        .as_chunks::<2>()
        .0
        .iter()
        .take(count)
        .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
        .collect::<Vec<_>>();
    if count == 0 || samples.len() != count {
        return None;
    }
    let space = image_color_space(dict).map(|space| profiled_image_space(state, space))?;
    let decode = image_decode(dict);
    let rgba = l16_jpeg_to_rgba(&samples, width, height, precision, &space, &decode)?;
    if let Some(ranges) = dict.get::<Array<'_>>(b"Mask") {
        *color_key =
            color_key_mask_from_samples(&samples, width as usize, height as usize, 1, &ranges);
    }
    let encoded = encode_png_rgba(width, height, &rgba);
    Some(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(encoded),
        width,
        height,
    ))
}

fn decode_jpeg_mask_luminance(data: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(data));
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    let pixels = decoder.decode().ok()?;
    let luminance = match info.pixel_format {
        jpeg_decoder::PixelFormat::L8 => pixels,
        jpeg_decoder::PixelFormat::RGB24 => pixels
            .as_chunks::<3>()
            .0
            .iter()
            .map(|pixel| {
                ((u16::from(pixel[0]) * 77 + u16::from(pixel[1]) * 150 + u16::from(pixel[2]) * 29)
                    / 256) as u8
            })
            .collect(),
        jpeg_decoder::PixelFormat::L16 => {
            let precision = jpeg_precision(data).unwrap_or(16);
            let max = ((1u64 << precision.clamp(1, 16)) - 1) as f64;
            pixels
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| {
                    let sample = u16::from_ne_bytes([pair[0], pair[1]]);
                    ((f64::from(sample) / max) * 255.0).round() as u8
                })
                .collect()
        }
        _ => return None,
    };
    Some((u32::from(info.width), u32::from(info.height), luminance))
}

fn soft_mask_asset(stream: &Stream<'_>) -> Option<ImageAsset> {
    let dict = stream.dict();
    let width = dict
        .get::<Object<'_>>(b"Width")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    let height = dict
        .get::<Object<'_>>(b"Height")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    let bits = dict
        .get::<Object<'_>>(b"BitsPerComponent")
        .and_then(|object| number_of(&object))
        .unwrap_or(8.0) as u32;
    // A JPEG soft mask is passed to the renderer as-is: the decoder already produces
    // single-channel pixels for it.
    if stream.filters().last() == Some(&Filter::DctDecode) {
        let filters = stream.filters();
        let raw = if filters.len() > 1 {
            decode_leading_filters(&filters, &stream.raw_data())?
        } else {
            stream.raw_data().into_owned()
        };
        let decode = image_decode(dict);
        if !decode.is_empty()
            && let Some((mask_width, mask_height, luminance)) = decode_jpeg_mask_luminance(&raw)
            && mask_width == width
            && mask_height == height
        {
            let mut rgba = Vec::with_capacity(luminance.len() * 4);
            for value in luminance {
                let value = decode_component(u16::from(value), 255, &decode, 0);
                rgba.extend_from_slice(&[value, value, value, 255]);
            }
            let encoded = encode_png_rgba(width, height, &rgba);
            return Some(ImageAsset::new(
                ImageFormat::Png,
                Arc::from(encoded),
                width,
                height,
            ));
        }
        return Some(ImageAsset::new(
            ImageFormat::Jpeg,
            Arc::from(raw),
            width,
            height,
        ));
    }
    // A JPEG 2000 soft mask has no RGB payload `decoded_data` can hand over, so decode
    // it here and keep its luminance. Without this the mask was dropped and a
    // transparent background turned black.
    if stream.filters().last() == Some(&Filter::JpxDecode) {
        let filters = stream.filters();
        let raw = if filters.len() > 1 {
            decode_leading_filters(&filters, &stream.raw_data())?
        } else {
            stream.raw_data().into_owned()
        };
        let image =
            hayro_jpeg2000::Image::new(&raw, &hayro_jpeg2000::DecodeSettings::default()).ok()?;
        let (mask_width, mask_height) = (image.width(), image.height());
        if mask_width == 0 || mask_height == 0 {
            return None;
        }
        let channels = usize::from(image.color_space().num_channels());
        let has_alpha = image.has_alpha();
        let samples = {
            let mut context = hayro_jpeg2000::DecoderContext::default();
            image.decode(&mut context).ok()?.data_u8()
        };
        let decoded = jpx_to_rgba(&samples, channels, has_alpha);
        if decoded.len() < (mask_width as usize * mask_height as usize) * 4 {
            return None;
        }
        let decode = image_decode(dict);
        let mut rgba = Vec::with_capacity(decoded.len());
        for pixel in decoded.as_chunks::<4>().0 {
            // A gray mask carries the same value in every channel; a colour mask is
            // reduced through the usual luminance weights.
            let luminance =
                ((u16::from(pixel[0]) * 77 + u16::from(pixel[1]) * 150 + u16::from(pixel[2]) * 29)
                    / 256) as u8;
            let luminance = decode_component(u16::from(luminance), 255, &decode, 0);
            rgba.extend_from_slice(&[luminance, luminance, luminance, 255]);
        }
        let encoded = encode_png_rgba(mask_width, mask_height, &rgba);
        return Some(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(encoded),
            mask_width,
            mask_height,
        ));
    }
    let data = stream.decoded_data().ok()?;
    let space = image_color_space(dict).unwrap_or(ImageColorSpace::Gray);
    let decode = image_decode(dict);
    let rgba = image_to_rgba(&data, width, height, bits, &space, &decode)?;
    let encoded = encode_png_rgba(width, height, &rgba);
    Some(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(encoded),
        width,
        height,
    ))
}

/// Decodes an image color-key `/Mask` array into a grayscale asset the renderer multiplies in.
fn color_key_mask_asset(
    stream: &Stream<'_>,
    dict: &Dict<'_>,
    ranges: &Array<'_>,
) -> Option<ImageAsset> {
    let width = dict
        .get::<Object<'_>>(b"Width")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as usize;
    let height = dict
        .get::<Object<'_>>(b"Height")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as usize;
    if width == 0 || height == 0 {
        return None;
    }
    if stream.filters().last() == Some(&Filter::DctDecode) {
        let filters = stream.filters();
        let data = if filters.len() > 1 {
            decode_leading_filters(&filters, &stream.raw_data())?
        } else {
            stream.raw_data().into_owned()
        };
        let mut decoder = jpeg_decoder::Decoder::new(std::io::Cursor::new(data));
        decoder.read_info().ok()?;
        let info = decoder.info()?;
        if usize::from(info.width) != width || usize::from(info.height) != height {
            return None;
        }
        let pixels = decoder.decode().ok()?;
        let (components, samples) = match info.pixel_format {
            jpeg_decoder::PixelFormat::L8 => (
                1usize,
                pixels.into_iter().map(u16::from).collect::<Vec<_>>(),
            ),
            jpeg_decoder::PixelFormat::RGB24 => (
                3usize,
                pixels.into_iter().map(u16::from).collect::<Vec<_>>(),
            ),
            jpeg_decoder::PixelFormat::CMYK32 => (
                4usize,
                pixels.into_iter().map(u16::from).collect::<Vec<_>>(),
            ),
            jpeg_decoder::PixelFormat::L16 => (
                1usize,
                pixels
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|pair| u16::from_ne_bytes([pair[0], pair[1]]))
                    .collect(),
            ),
        };
        return color_key_mask_from_samples(&samples, width, height, components, ranges);
    }
    let bits = dict
        .get::<Object<'_>>(b"BitsPerComponent")
        .and_then(|object| number_of(&object))
        .unwrap_or(8.0) as u32;
    let space = image_color_space(dict)?;
    let components = space.components() as usize;
    let data = stream.decoded_data().ok()?;
    let samples = unpack_samples(&data, width, height, bits, components)?;
    color_key_mask_from_samples(&samples, width, height, components, ranges)
}

fn color_key_mask_from_samples(
    samples: &[u16],
    width: usize,
    height: usize,
    components: usize,
    ranges: &Array<'_>,
) -> Option<ImageAsset> {
    let values: Vec<f64> = ranges
        .iter::<Object<'_>>()
        .filter_map(|object| number_of(&object))
        .collect();
    if values.len() < components * 2 {
        return None;
    }
    let mut rgba = Vec::with_capacity(width * height * 4);
    for pixel in samples.chunks_exact(components) {
        let masked = (0..components).all(|index| {
            let lower = values[2 * index].min(values[2 * index + 1]);
            let upper = values[2 * index].max(values[2 * index + 1]);
            let sample = f64::from(pixel[index]);
            sample >= lower && sample <= upper
        });
        let value = if masked { 0 } else { 255 };
        rgba.extend_from_slice(&[value, value, value, 255]);
    }
    let encoded = encode_png_rgba(width as u32, height as u32, &rgba);
    Some(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(encoded),
        width as u32,
        height as u32,
    ))
}

fn stencil_mask_asset(stream: &Stream<'_>) -> Option<ImageAsset> {
    let dict = stream.dict();
    let width = dict
        .get::<Object<'_>>(b"Width")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    let height = dict
        .get::<Object<'_>>(b"Height")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    if width == 0 || height == 0 {
        return None;
    }
    let invert = image_decode(dict).first().is_some_and(|value| *value < 0.5);
    let painted: Vec<bool> = match stream.filters().first() {
        Some(Filter::Jbig2Decode) => {
            let data = stream.raw_data();
            let page = decode_jbig2_page(&data)?;
            let mut bits = Vec::with_capacity(page.width as usize * page.height as usize);
            for y in 0..page.height {
                for x in 0..page.width {
                    bits.push((page.get_pixel(x, y) != 0) ^ invert);
                }
            }
            bits
        }
        Some(Filter::CcittFaxDecode) => {
            let data = stream.raw_data();
            let (rgba, mask_width, mask_height) = decode_ccitt(&data, dict, false, &Rgba::BLACK)?;
            let mut bits = Vec::with_capacity(mask_width as usize * mask_height as usize);
            for pixel in 0..(mask_width as usize * mask_height as usize) {
                bits.push(rgba[pixel * 4] == 0);
            }
            bits
        }
        _ => {
            let data = stream.decoded_data().ok()?;
            let stride = (width as usize).div_ceil(8);
            if data.len() < stride * height as usize {
                return None;
            }
            let mut bits = Vec::with_capacity(width as usize * height as usize);
            for y in 0..height as usize {
                for x in 0..width as usize {
                    let byte = data[y * stride + x / 8];
                    let bit = (byte >> (7 - (x % 8))) & 1;
                    bits.push((bit == 1) ^ invert);
                }
            }
            bits
        }
    };
    let mut rgba = Vec::with_capacity(painted.len() * 4);
    for flag in painted {
        let value = if flag { 255 } else { 0 };
        rgba.extend_from_slice(&[value, value, value, 255]);
    }
    let encoded = encode_png_rgba(width, height, &rgba);
    Some(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(encoded),
        width,
        height,
    ))
}

/// Decodes the first JBIG2 page, appending an End-of-Page segment when the stream
/// omits it.
///
/// PDF producers routinely stop after the page's last stripe; the decoder only marks a
/// page complete when it sees `EndOfPage` (segment type 49), so a stream without one
/// decodes to zero pages.
fn decode_jbig2_page(data: &[u8]) -> Option<justbig2::Page> {
    let pages = justbig2::decode(data)
        .or_else(|_| justbig2::decode_embedded(data))
        .ok()
        .unwrap_or_default();
    if let Some(page) = pages.into_iter().next() {
        return Some(page);
    }
    let mut patched = data.to_vec();
    // Segment number 0 is already used by the page information segment; reuse a high
    // number, flags 0x31 = EndOfPage, no referrers, page 1, zero-length data.
    patched.extend_from_slice(&[
        0xFF, 0xFF, 0xFF, 0xF0, 0x31, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00,
    ]);
    justbig2::decode_embedded(&patched).ok()?.into_iter().next()
}

/// Records a skipped or unrepresentable item instead of dropping it silently.
fn diagnose(scene: &mut Scene, code: DiagnosticCode, message: impl Into<String>) {
    scene
        .diagnostics
        .push(Diagnostic::new(Severity::Warning, code, message));
}

fn pdf_image(stream: &Stream<'_>, state: &State, scene: &mut Scene, next_asset_id: &Cell<u64>) {
    let dict = stream.dict();
    let width = dict
        .get::<Object<'_>>(b"Width")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    let height = dict
        .get::<Object<'_>>(b"Height")
        .and_then(|object| number_of(&object))
        .unwrap_or(0.0) as u32;
    if width == 0 || height == 0 {
        diagnose(scene, DiagnosticCode::Image, "image with zero size");
        return;
    }
    let bits = dict
        .get::<Object<'_>>(b"BitsPerComponent")
        .and_then(|object| number_of(&object))
        .unwrap_or(8.0) as u32;
    let image_mask = dict
        .get::<Object<'_>>(b"ImageMask")
        .and_then(|object| match object {
            Object::Boolean(value) => Some(value),
            _ => None,
        })
        .unwrap_or(false);
    let filters = stream.filters();
    // The image codec is the *last* filter; ASCII85 or Flate frequently wrap it, and
    // handing the fully decoded bytes to a JPEG decoder produced a blank image.
    let filter = filters.last();
    let payload: Option<Vec<u8>> = if filters.len() > 1 {
        decode_leading_filters(&filters, &stream.raw_data())
    } else {
        None
    };
    let raw = |stream: &Stream<'_>| match &payload {
        Some(data) => data.clone(),
        None => stream.raw_data().into_owned(),
    };
    let mut precomputed_color_key = None;
    let mut raw_image = None;
    let asset = match filter {
        Some(Filter::DctDecode) => {
            let data = raw(stream);
            if let Some(precision) = jpeg_precision(&data).filter(|precision| *precision > 8) {
                let Some(asset) =
                    l16_jpeg_asset(&data, precision, dict, state, &mut precomputed_color_key)
                else {
                    diagnose(
                        scene,
                        DiagnosticCode::Image,
                        "16-bit grayscale JPEG image failed to decode",
                    );
                    return;
                };
                asset
            } else {
                let mut asset = ImageAsset::new(ImageFormat::Jpeg, Arc::from(data), width, height);
                if let Some(space) = image_color_space_source(dict) {
                    asset = asset.with_color_space(space);
                }
                asset
            }
        }
        Some(Filter::Jbig2Decode) => {
            let data = raw(stream);
            ImageAsset::new(ImageFormat::Jbig2, Arc::from(data), width, height)
        }
        Some(Filter::CcittFaxDecode) => {
            let data = raw(stream);
            let Some((rgba, ccitt_width, ccitt_height)) =
                decode_ccitt(&data, dict, image_mask, &state.fill)
            else {
                diagnose(scene, DiagnosticCode::Image, "CCITT image failed to decode");
                return;
            };
            let encoded = encode_png_rgba(ccitt_width, ccitt_height, &rgba);
            let mut asset = ImageAsset::new(
                ImageFormat::Png,
                Arc::from(encoded),
                ccitt_width,
                ccitt_height,
            );
            if let Some(ccitt) = ccitt_image(&data, dict, ccitt_width, ccitt_height) {
                asset = asset.with_ccitt(ccitt);
            }
            asset
        }
        Some(Filter::JpxDecode) => {
            let data = raw(stream);
            let Ok(image) =
                hayro_jpeg2000::Image::new(&data, &hayro_jpeg2000::DecodeSettings::default())
            else {
                diagnose(
                    scene,
                    DiagnosticCode::Image,
                    "JPEG 2000 image failed to parse",
                );
                return;
            };
            let (jpx_width, jpx_height) = (image.width(), image.height());
            let channels = usize::from(image.color_space().num_channels());
            let has_alpha = image.has_alpha();
            let samples = {
                let mut context = hayro_jpeg2000::DecoderContext::default();
                let Ok(decoded) = image.decode(&mut context) else {
                    diagnose(
                        scene,
                        DiagnosticCode::Image,
                        "JPEG 2000 image failed to decode",
                    );
                    return;
                };
                decoded.data_u8()
            };
            let color_channels = channels.saturating_sub(usize::from(has_alpha));
            let profile = state
                .output_intent
                .as_deref()
                .filter(|profile| profile.components() == color_channels)
                .filter(|_| {
                    image_color_space(dict).as_ref().is_some_and(|space| {
                        matches!(
                            space,
                            ImageColorSpace::Gray | ImageColorSpace::Rgb | ImageColorSpace::Cmyk
                        )
                    })
                });
            let rgba = if let Some(profile) = profile {
                let mut converted =
                    Vec::with_capacity(jpx_width as usize * jpx_height as usize * 4);
                let mut converted_ok = true;
                for index in 0..(jpx_width as usize * jpx_height as usize) {
                    let base = index * channels;
                    let Some(slice) = samples.get(base..base + color_channels) else {
                        converted_ok = false;
                        break;
                    };
                    let values: Vec<f64> = slice
                        .iter()
                        .map(|value| f64::from(*value) / 255.0)
                        .collect();
                    let Some(color) = rgba_for_space(profile, &values) else {
                        converted_ok = false;
                        break;
                    };
                    let alpha = if has_alpha {
                        *samples.get(base + color_channels).unwrap_or(&255)
                    } else {
                        255
                    };
                    converted.extend_from_slice(&[color.r, color.g, color.b, alpha]);
                }
                if converted_ok {
                    converted
                } else {
                    jpx_to_rgba(&samples, channels, has_alpha)
                }
            } else {
                jpx_to_rgba(&samples, channels, has_alpha)
            };
            if let Some(ranges) = dict.get::<Array<'_>>(b"Mask") {
                let bits = dict
                    .get::<Object<'_>>(b"BitsPerComponent")
                    .and_then(|object| number_of(&object))
                    .unwrap_or(8.0);
                let color_channels = channels.saturating_sub(usize::from(has_alpha));
                if (bits - 8.0).abs() < f64::EPSILON && color_channels > 0 {
                    let expanded: Vec<u16> =
                        samples.iter().map(|value| u16::from(*value)).collect();
                    precomputed_color_key = color_key_mask_from_samples(
                        &expanded,
                        jpx_width as usize,
                        jpx_height as usize,
                        color_channels,
                        &ranges,
                    );
                }
            }
            if rgba.is_empty() || jpx_width == 0 || jpx_height == 0 {
                diagnose(
                    scene,
                    DiagnosticCode::Image,
                    "JPEG 2000 image used an unsupported colour layout",
                );
                return;
            }
            let encoded = encode_png_rgba(jpx_width, jpx_height, &rgba);
            ImageAsset::new(ImageFormat::Png, Arc::from(encoded), jpx_width, jpx_height)
        }
        _ => {
            let Ok(data) = stream.decoded_data() else {
                diagnose(
                    scene,
                    DiagnosticCode::Image,
                    "image stream failed to decode",
                );
                return;
            };
            if image_mask {
                let pixels = width as usize * height as usize;
                let stride = (width as usize).div_ceil(8);
                if data.len() < stride * height as usize {
                    return;
                }
                let mut rgba = vec![0u8; pixels * 4];
                let decode = image_decode(dict);
                let invert = decode.first().is_some_and(|value| *value < 0.5);
                for y in 0..height as usize {
                    for x in 0..width as usize {
                        let byte = data[y * stride + x / 8];
                        let value = (byte >> (7 - (x % 8))) & 1;
                        // A stencil mask is not an alpha ramp: the samples that are 0
                        // select the painted area. Painting the complement turned a
                        // scanned page into a solid block (74% error on J4I447QIOR).
                        if (value == 0) != invert {
                            rgba[(y * width as usize + x) * 4..][..4]
                                .copy_from_slice(&state.fill.to_array());
                        }
                    }
                }
                let encoded = encode_png_rgba(width, height, &rgba);
                ImageAsset::new(ImageFormat::Png, Arc::from(encoded), width, height)
            } else {
                let Some(space) =
                    image_color_space(dict).map(|space| profiled_image_space(state, space))
                else {
                    diagnose(
                        scene,
                        DiagnosticCode::Image,
                        "image uses an unsupported colour space",
                    );
                    return;
                };
                let decode = image_decode(dict);
                let Some(rgba) = image_to_rgba(&data, width, height, bits, &space, &decode) else {
                    diagnose(
                        scene,
                        DiagnosticCode::Image,
                        "image samples failed to decode",
                    );
                    return;
                };
                let encoded = encode_png_rgba(width, height, &rgba);
                let mut asset =
                    ImageAsset::new(ImageFormat::Png, Arc::from(encoded), width, height);
                if let Some(space) = image_color_space_source(dict) {
                    asset = asset.with_color_space(space.clone());
                    if (1..=16).contains(&bits) {
                        let decode = image_decode(dict);
                        raw_image = Some(RawImage {
                            samples: Arc::from(data.as_ref()),
                            color_space: space,
                            bits_per_component: bits as u8,
                            decode: (!decode.is_empty()).then_some(decode),
                        });
                    }
                }
                asset
            }
        }
    };
    let asset = match raw_image {
        Some(raw) => asset.with_raw_image(raw),
        None => asset,
    };
    let asset = if let Some(mask_stream) = dict.get::<Stream<'_>>(b"SMask") {
        match soft_mask_asset(&mask_stream) {
            Some(mask) => asset.with_mask(Arc::new(mask)),
            None => asset,
        }
    } else if let Some(mask_stream) = dict.get::<Stream<'_>>(b"Mask") {
        // A stencil `/Mask` selects which pixels of the image exist at all. Ignoring
        // it painted the filler colour stored under the transparent region.
        match stencil_mask_asset(&mask_stream) {
            Some(mask) => asset.with_mask(Arc::new(mask)),
            None => asset,
        }
    } else if let Some(mask_ranges) = dict.get::<Array<'_>>(b"Mask") {
        let mask =
            precomputed_color_key.or_else(|| color_key_mask_asset(stream, dict, &mask_ranges));
        match mask {
            Some(mask) => asset.with_mask(Arc::new(mask)),
            None => asset,
        }
    } else {
        asset
    };
    // The renderer caches decoded pixmaps by asset id; assign a unique id so
    // different images on the same page do not share a cached pixmap. The id is
    // not retained by a resource table, so page eviction frees the bytes.
    let id = next_asset_id.get() + 1;
    next_asset_id.set(id);
    let asset = Arc::new(asset.with_id(AssetId::new(id)));
    let local = Matrix::scale(1.0 / f64::from(width), 1.0 / f64::from(height))
        .then(Matrix::scale(1.0, -1.0))
        .then(Matrix::translate(0.0, 1.0));
    let element = Element::Group(Group {
        transform: state.ctm,
        children: vec![Element::Image(ImageElement {
            image: asset,
            rect: Rect::new(0.0, 0.0, f64::from(width), f64::from(height)),
            transform: local,
            alpha: state.fill_alpha,
        })],
        ..Group::default()
    });
    push_element(scene, state, element);
}

/// Converts interleaved JPEG 2000 samples into packed RGBA8.
///
/// Gray, RGB and CMYK are supported, with an optional trailing alpha channel. CMYK is
/// converted with the naive ink model rather than through an ICC transform, which is
/// good enough for rendering fidelity but not colorimetrically exact.
fn jpx_to_rgba(samples: &[u8], channels: usize, has_alpha: bool) -> Vec<u8> {
    if channels == 0 {
        return Vec::new();
    }
    let color_channels = channels - usize::from(has_alpha);
    let pixels = samples.len() / channels;
    let mut out = Vec::with_capacity(pixels * 4);
    for index in 0..pixels {
        let base = index * channels;
        let alpha = if has_alpha {
            samples[base + color_channels]
        } else {
            255
        };
        let (red, green, blue) = match color_channels {
            1 => {
                let value = samples[base];
                (value, value, value)
            }
            3 => (samples[base], samples[base + 1], samples[base + 2]),
            4 => {
                let c = u32::from(samples[base]);
                let m = u32::from(samples[base + 1]);
                let y = u32::from(samples[base + 2]);
                let k = u32::from(samples[base + 3]);
                (
                    ((255 - c) * (255 - k) / 255) as u8,
                    ((255 - m) * (255 - k) / 255) as u8,
                    ((255 - y) * (255 - k) / 255) as u8,
                )
            }
            _ => return Vec::new(),
        };
        out.extend_from_slice(&[red, green, blue, alpha]);
    }
    out
}

/// Collects CCITT Fax pixels row by row.
struct CcittPixels {
    width: u32,
    pixels: Vec<u8>,
}

impl hayro_ccitt::Decoder for CcittPixels {
    fn push_pixel(&mut self, white: bool) {
        self.pixels.push(if white { 255 } else { 0 });
    }

    fn push_pixel_chunk(&mut self, white: bool, chunk_count: u32) {
        let value = if white { 255 } else { 0 };
        for _ in 0..chunk_count * 8 {
            self.pixels.push(value);
        }
    }

    fn next_line(&mut self) {
        let width = self.width as usize;
        if width == 0 {
            return;
        }
        let remainder = self.pixels.len() % width;
        if remainder != 0 {
            let padding = width - remainder;
            self.pixels.extend(std::iter::repeat_n(255, padding));
        }
    }
}

/// Whether a CCITT stream decodes with inverted polarity.
///
/// `/BlackIs1` flips the meaning of the bits, and a `/Decode` array starting at 1
/// flips it a second time; both appear in the wild and must be combined.
fn ccitt_decode_parms<'a>(dict: &Dict<'a>) -> Option<Dict<'a>> {
    dict.get::<Dict<'_>>(b"DecodeParms").or_else(|| {
        dict.get::<Array<'_>>(b"DecodeParms").and_then(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| match object {
                    Object::Dict(inner) => Some(inner),
                    _ => None,
                })
                .last()
        })
    })
}

fn ccitt_decode_starts_at_one(dict: &Dict<'_>) -> bool {
    dict.get::<Array<'_>>(b"Decode")
        .and_then(|array| array.iter::<Object<'_>>().next())
        .and_then(|object| number_of(&object))
        .is_some_and(|first| first >= 0.5)
}

fn ccitt_image(data: &[u8], dict: &Dict<'_>, columns: u32, rows: u32) -> Option<CcittImage> {
    let params = ccitt_decode_parms(dict);
    let number = |key: &[u8]| {
        params
            .as_ref()
            .and_then(|params| params.get::<Object<'_>>(key))
            .and_then(|object| number_of(&object))
    };
    let boolean = |key: &[u8]| {
        params
            .as_ref()
            .and_then(|params| params.get::<Object<'_>>(key))
            .and_then(|object| match object {
                Object::Boolean(value) => Some(value),
                _ => None,
            })
    };
    Some(CcittImage {
        encoded: Arc::from(data),
        columns,
        rows,
        k: number(b"K").unwrap_or(0.0).round() as i32,
        black_is_one: boolean(b"BlackIs1").unwrap_or(false),
        decode_inverted: ccitt_decode_starts_at_one(dict),
        end_of_line: boolean(b"EndOfLine").unwrap_or(false),
        encoded_byte_align: boolean(b"EncodedByteAlign").unwrap_or(false),
        end_of_block: boolean(b"EndOfBlock").unwrap_or(true),
        damaged_rows_before_error: number(b"DamagedRowsBeforeError").unwrap_or(0.0).max(0.0) as u32,
    })
}

fn ccitt_inverted(dict: &Dict<'_>) -> bool {
    let black_is_1 = ccitt_decode_parms(dict)
        .and_then(|params| {
            params
                .get::<Object<'_>>(b"BlackIs1")
                .and_then(|value| match value {
                    Object::Boolean(value) => Some(value),
                    _ => None,
                })
        })
        .unwrap_or(false);
    black_is_1 ^ ccitt_decode_starts_at_one(dict)
}

/// Decodes a CCITT Fax stream into packed RGBA8.
///
/// The stream alone does not identify the encoding, so `/DecodeParms` supplies `K`
/// (Group 3/4), `Columns`, `Rows`, `BlackIs1` and the alignment flags. Black pixels use
/// the image mask fill colour when the image is a mask, and opaque black otherwise.
fn decode_ccitt(
    data: &[u8],
    dict: &Dict<'_>,
    image_mask: bool,
    fill: &Rgba,
) -> Option<(Vec<u8>, u32, u32)> {
    // `/DecodeParms` is an array with one entry per filter, often `[null <<...>>]`, so
    // the entry that belongs to the fax codec is the last dictionary, not the first.
    let decode_parms = dict.get::<Array<'_>>(b"DecodeParms");
    let params: Option<Dict<'_>> = dict.get::<Dict<'_>>(b"DecodeParms").or_else(|| {
        // The array holds one entry per filter and is usually `[null <<...>>]`; walk the
        // raw objects because the typed iterator stops at the null.
        decode_parms.and_then(|array| {
            array
                .iter::<Object<'_>>()
                .filter_map(|object| match object {
                    Object::Dict(inner) => Some(inner),
                    _ => None,
                })
                .last()
        })
    });
    let number = |key: &[u8]| {
        params
            .as_ref()
            .and_then(|params| params.get::<Object<'_>>(key))
            .and_then(|object| number_of(&object))
    };
    let boolean = |key: &[u8]| {
        params
            .as_ref()
            .and_then(|params| params.get::<Object<'_>>(key))
            .and_then(|object| match object {
                Object::Boolean(value) => Some(value),
                _ => None,
            })
    };

    let columns = number(b"Columns").unwrap_or(1728.0).max(0.0) as u32;
    let rows = number(b"Rows")
        .map(|value| value.max(0.0) as u32)
        .unwrap_or_else(|| {
            dict.get::<Object<'_>>(b"Height")
                .and_then(|object| number_of(&object))
                .unwrap_or(0.0)
                .max(0.0) as u32
        });
    if columns == 0 || rows == 0 {
        return None;
    }
    let k = number(b"K").unwrap_or(0.0);
    let encoding = if k < 0.0 {
        hayro_ccitt::EncodingMode::Group4
    } else if k == 0.0 {
        hayro_ccitt::EncodingMode::Group3_1D
    } else {
        hayro_ccitt::EncodingMode::Group3_2D { k: k as u32 }
    };
    let settings = hayro_ccitt::DecodeSettings {
        columns,
        rows,
        end_of_block: boolean(b"EndOfBlock").unwrap_or(true),
        end_of_line: boolean(b"EndOfLine").unwrap_or(false),
        rows_are_byte_aligned: boolean(b"EncodedByteAlign").unwrap_or(false),
        encoding,
        invert_black: ccitt_inverted(dict),
    };

    let mut collector = CcittPixels {
        width: columns,
        pixels: Vec::new(),
    };
    let mut context = hayro_ccitt::DecoderContext::new(settings);
    hayro_ccitt::decode(data, &mut collector, &mut context).ok()?;

    let expected = columns as usize * rows as usize;
    if collector.pixels.len() < expected {
        collector
            .pixels
            .extend(std::iter::repeat_n(255, expected - collector.pixels.len()));
    }
    collector.pixels.truncate(expected);

    let mut rgba = Vec::with_capacity(expected * 4);
    if image_mask {
        // A CCITT image used as a stencil paints the current fill colour where the
        // mask selects a pixel and stays transparent everywhere else. `/Decode [1 0]`
        // inverts the selection.
        for value in &collector.pixels {
            let selected = *value != 255;
            if selected {
                rgba.extend_from_slice(&[fill.r, fill.g, fill.b, 255]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    } else {
        for value in &collector.pixels {
            if *value == 255 {
                rgba.extend_from_slice(&[255, 255, 255, 255]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 255]);
            }
        }
    }
    Some((rgba, columns, rows))
}

fn push_path(
    scene: &mut Scene,
    state: &State,
    path: Arc<Path>,
    fill: Option<Paint>,
    stroke: Option<StrokePaint>,
    rule: FillRule,
) {
    let element = Element::Group(Group {
        transform: state.ctm,
        children: vec![Element::Path(PathElement {
            path,
            transform: Matrix::IDENTITY,
            fill,
            stroke,
            rule,
        })],
        ..Group::default()
    });
    push_element(scene, state, element);
}

fn flush_path(
    path: &mut Path,
    state: &State,
    scene: &mut Scene,
    rule: FillRule,
    fill: bool,
    stroke: bool,
) {
    if path.is_empty() {
        return;
    }
    let path = Arc::new(std::mem::take(path));
    if fill {
        if let Some(pattern) = state.fill_pattern.as_ref() {
            let clip = Arc::new(Clip {
                path: Arc::new(transformed_path(&path, state.ctm)),
                rule,
            });
            let pattern_element = match pattern {
                PatternPaint::Tiling(group) => Element::Group(group.as_ref().clone()),
                PatternPaint::TilingPattern(template) => expand_tiling(
                    template,
                    path.bounds().map(|bounds| state.ctm.transform_rect(bounds)),
                    state.page_root,
                    scene.size,
                ),
                PatternPaint::Shading {
                    paint,
                    path,
                    transform,
                    clip,
                } => {
                    let element = Element::Path(PathElement {
                        path: Arc::clone(path),
                        transform: *transform,
                        fill: Some(paint.clone()),
                        stroke: None,
                        rule: FillRule::NonZero,
                    });
                    if let Some(clip) = clip {
                        Element::Group(Group {
                            clip: Some(Arc::clone(clip)),
                            children: vec![element],
                            ..Group::default()
                        })
                    } else {
                        element
                    }
                }
            };
            push_element(
                scene,
                state,
                Element::Group(Group {
                    transform: Matrix::IDENTITY,
                    clip: Some(clip),
                    opacity: state.fill_alpha.clamp(0.0, 1.0),
                    children: vec![pattern_element],
                    ..Group::default()
                }),
            );
        } else {
            let fill_color = color_with_alpha(state.fill.clone(), state.fill_alpha);
            push_path(
                scene,
                state,
                Arc::clone(&path),
                Some(Paint::Color(fill_color)),
                None,
                rule,
            );
        }
    }
    if stroke {
        if let Some(pattern) = state.stroke_pattern.as_ref()
            && let Some(outline) = stroke_outline(&path, &user_space_stroke_style(state))
        {
            let clip = Arc::new(Clip {
                path: Arc::new(transformed_path(&outline, state.ctm)),
                rule: FillRule::NonZero,
            });
            let pattern_element = match pattern {
                PatternPaint::Tiling(group) => Element::Group(group.as_ref().clone()),
                PatternPaint::TilingPattern(template) => expand_tiling(
                    template,
                    outline
                        .bounds()
                        .map(|bounds| state.ctm.transform_rect(bounds)),
                    state.page_root,
                    scene.size,
                ),
                PatternPaint::Shading {
                    paint,
                    path,
                    transform,
                    clip,
                } => {
                    let element = Element::Path(PathElement {
                        path: Arc::clone(path),
                        transform: *transform,
                        fill: Some(paint.clone()),
                        stroke: None,
                        rule: FillRule::NonZero,
                    });
                    if let Some(clip) = clip {
                        Element::Group(Group {
                            clip: Some(Arc::clone(clip)),
                            children: vec![element],
                            ..Group::default()
                        })
                    } else {
                        element
                    }
                }
            };
            push_element(
                scene,
                state,
                Element::Group(Group {
                    transform: Matrix::IDENTITY,
                    clip: Some(clip),
                    opacity: state.stroke_alpha.clamp(0.0, 1.0),
                    children: vec![pattern_element],
                    ..Group::default()
                }),
            );
        } else {
            let stroke_color = color_with_alpha(state.stroke.clone(), state.stroke_alpha);
            push_path(
                scene,
                state,
                path,
                None,
                Some(StrokePaint {
                    paint: Paint::Color(stroke_color),
                    style: stroke_style(state),
                }),
                rule,
            );
        }
    }
}

fn ocg_dict_hidden(
    group: &Dict<'_>,
    hidden_ocgs: &HashSet<ObjectIdentifier>,
    depth: usize,
) -> bool {
    if depth > 16 {
        return false;
    }
    if let Some(id) = group.obj_id()
        && hidden_ocgs.contains(&id)
    {
        return true;
    }
    let Some(ocgs) = group.get::<Array<'_>>(b"OCGs") else {
        return false;
    };
    if let Some(expression) = group.get::<Array<'_>>(b"VE")
        && let Some(visible) = ocg_visibility_expression(&expression, hidden_ocgs, depth + 1)
    {
        return !visible;
    }
    let members: Vec<bool> = ocgs
        .iter::<Dict<'_>>()
        .map(|member| !ocg_dict_hidden(&member, hidden_ocgs, depth + 1))
        .collect();
    let policy = group
        .get::<Name<'_>>(b"P")
        .map(|name| name.as_ref().to_vec());
    let visible = match policy.as_deref() {
        Some(b"AllOn") => members.iter().all(|visible| *visible),
        Some(b"AnyOff") => members.iter().any(|visible| !*visible),
        Some(b"AllOff") => members.iter().all(|visible| !*visible),
        _ => members.iter().any(|visible| *visible),
    };
    !visible
}

fn ocg_dict_names(group: &Dict<'_>, depth: usize) -> Vec<String> {
    if depth > 16 {
        return Vec::new();
    }
    if let Some(name) = group
        .get::<Object<'_>>(b"Name")
        .and_then(|object| crate::hayro_catalog::pdf_object_text(&object))
    {
        return vec![name];
    }
    let Some(ocgs) = group.get::<Array<'_>>(b"OCGs") else {
        return Vec::new();
    };
    let mut names = Vec::new();
    for member in ocgs.iter::<Dict<'_>>() {
        for name in ocg_dict_names(&member, depth + 1) {
            if !names.contains(&name) {
                names.push(name);
            }
        }
    }
    names
}

fn ocg_target_details(
    target: Option<&Object<'_>>,
    resources: &Resources<'_>,
    hidden_ocgs: &HashSet<ObjectIdentifier>,
) -> (bool, Vec<String>) {
    match target {
        Some(Object::Name(name)) => resources
            .properties
            .get::<Dict<'_>>(name.as_ref())
            .map(|group| {
                (
                    ocg_dict_hidden(&group, hidden_ocgs, 0),
                    ocg_dict_names(&group, 0),
                )
            })
            .unwrap_or_default(),
        Some(Object::Dict(group)) => (
            ocg_dict_hidden(group, hidden_ocgs, 0),
            ocg_dict_names(group, 0),
        ),
        _ => (false, Vec::new()),
    }
}

fn ocg_visibility_expression(
    expression: &Array<'_>,
    hidden_ocgs: &HashSet<ObjectIdentifier>,
    depth: usize,
) -> Option<bool> {
    if depth > 16 {
        return None;
    }
    let mut values = expression.iter::<Object<'_>>();
    let Some(Object::Name(operator)) = values.next() else {
        return None;
    };
    let operands: Vec<Object<'_>> = values.collect();
    let evaluate = |operand: &Object<'_>| match operand {
        Object::Dict(dict) => Some(!ocg_dict_hidden(dict, hidden_ocgs, depth + 1)),
        Object::Array(array) => ocg_visibility_expression(array, hidden_ocgs, depth + 1),
        _ => None,
    };
    match operator.as_ref() {
        b"Not" => operands.first().and_then(evaluate).map(|visible| !visible),
        b"And" => operands.iter().try_fold(true, |all, operand| {
            evaluate(operand).map(|visible| all && visible)
        }),
        b"Or" => operands.iter().try_fold(false, |any, operand| {
            evaluate(operand).map(|visible| any || visible)
        }),
        _ => None,
    }
}

struct MarkedContent {
    hidden: bool,
    ocg: Option<MarkedOptionalContent>,
}

struct MarkedOptionalContent {
    start: usize,
    groups: Vec<String>,
    visible: bool,
}

#[allow(clippy::too_many_arguments)]
fn execute(
    data: &[u8],
    resources: &hayro_syntax::page::Resources<'_>,
    state: &mut State,
    scene: &mut Scene,
    fonts: &mut HashMap<Vec<u8>, Arc<LoadedFont>>,
    next_asset_id: &Cell<u64>,
    font_cache: &FontCache,
    font_provider: &mut Option<Box<dyn FontProvider>>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }
    let mut operations = UntypedIter::new(data);
    let mut stack: Vec<State> = Vec::new();
    let mut marked: Vec<MarkedContent> = Vec::new();
    let mut path = Path::new();
    let mut current = Point::default();
    while let Some(instruction) = operations.next() {
        let operator = &**instruction.operator;
        let operands: Vec<&Object<'_>> = instruction.operands().collect();
        if marked.iter().any(|entry| entry.hidden) {
            match operator {
                b"BDC" | b"BMC" => marked.push(MarkedContent {
                    hidden: true,
                    ocg: None,
                }),
                b"EMC" => {
                    marked.pop();
                }
                _ => {}
            }
            continue;
        }
        if matches!(operator, b"BDC" | b"BMC") {
            let target = operands.get(1).copied();
            let (hidden, groups) = if operator == b"BDC"
                && operands.first().is_some_and(
                    |object| matches!(object, Object::Name(tag) if tag.as_ref() == b"OC"),
                ) {
                ocg_target_details(target, resources, &state.hidden_ocgs)
            } else {
                (false, Vec::new())
            };
            if hidden && groups.is_empty() {
                marked.push(MarkedContent {
                    hidden: true,
                    ocg: None,
                });
                continue;
            }
            let ocg = (!groups.is_empty()).then_some(MarkedOptionalContent {
                start: scene.root.children.len(),
                groups,
                visible: !hidden,
            });
            marked.push(MarkedContent { hidden: false, ocg });
            continue;
        }
        if operator == b"EMC" {
            if let Some(entry) = marked.pop()
                && let Some(ocg) = entry.ocg
            {
                let children = scene.root.children.split_off(ocg.start);
                if !children.is_empty() {
                    scene
                        .root
                        .children
                        .push(Element::OptionalContent(OptionalContentElement {
                            groups: ocg.groups,
                            visible: ocg.visible,
                            children,
                        }));
                }
            }
            continue;
        }
        match operator {
            b"q" => stack.push(state.clone()),
            b"Q" => {
                if let Some(previous) = stack.pop() {
                    *state = previous;
                }
            }
            b"cm" => {
                if let Some(value) = matrix_of(&operands) {
                    state.ctm = value.then(state.ctm);
                }
            }
            b"BT" => {
                state.text_matrix = Matrix::IDENTITY;
                state.line_matrix = Matrix::IDENTITY;
            }
            b"ET" => {}
            b"Tf" => {
                if let Some(size) = operands.get(1).and_then(|object| number_of(object)) {
                    state.font_size = size;
                }
                if let Some(Object::Name(name)) = operands.first().copied() {
                    let key = name.as_ref().to_vec();
                    // Kept even when the program cannot be loaded: the diagnostic should say
                    // which family the page asked for instead of "no font available".
                    state.font_name = resources
                        .fonts
                        .get::<Dict<'_>>(name.as_ref())
                        .and_then(|font| font.get::<Name<'_>>(b"BaseFont"))
                        .map(|base| String::from_utf8_lossy(base.as_ref()).into_owned());
                    let is_type3 = resources
                        .fonts
                        .get::<Dict<'_>>(name.as_ref())
                        .and_then(|font| font.get::<Name<'_>>(b"Subtype"))
                        .is_some_and(|subtype| subtype.as_ref() == b"Type3");
                    if is_type3 {
                        state.type3_font = load_type3_font(&resources.fonts, name);
                        state.font = None;
                    } else if let Some(font) = fonts.get(&key) {
                        state.font = Some(Arc::clone(font));
                        state.type3_font = None;
                    } else if let Some(font) = load_font(
                        &resources.fonts,
                        name,
                        next_asset_id,
                        font_cache,
                        font_provider,
                    ) {
                        fonts.insert(key, Arc::clone(&font));
                        state.font = Some(font);
                        state.type3_font = None;
                    } else {
                        // The program could not be loaded and nothing named a stand-in. Keeping
                        // the previous font here draws the text with another family's glyphs,
                        // which looks like scrambled letters; no font draws nothing.
                        state.font = None;
                        state.type3_font = None;
                    }
                }
            }
            b"Tm" => {
                if let Some(value) = matrix_of(&operands) {
                    state.text_matrix = value;
                    state.line_matrix = value;
                }
            }
            b"Td" => {
                if let (Some(tx), Some(ty)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                ) {
                    state.line_matrix = Matrix::translate(tx, ty).then(state.line_matrix);
                    state.text_matrix = state.line_matrix;
                }
            }
            b"TD" => {
                if let (Some(tx), Some(ty)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                ) {
                    state.leading = -ty;
                    state.line_matrix = Matrix::translate(tx, ty).then(state.line_matrix);
                    state.text_matrix = state.line_matrix;
                }
            }
            b"T*" => {
                state.line_matrix = Matrix::translate(0.0, -state.leading).then(state.line_matrix);
                state.text_matrix = state.line_matrix;
            }
            b"TL" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.leading = value;
                }
            }
            b"Tc" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.char_spacing = value;
                }
            }
            b"Tw" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.word_spacing = value;
                }
            }
            b"Tz" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.horizontal_scale = value / 100.0;
                }
            }
            b"Tr" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    let mode = value.round() as i32;
                    if (0..=7).contains(&mode) {
                        state.text_render_mode = mode as u8;
                    }
                }
            }
            b"Ts" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.rise = value;
                }
            }
            b"rg" => {
                if let (Some(r), Some(g), Some(b)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                    operands.get(2).and_then(|object| number_of(object)),
                ) && let Some(color) = device_color(state, &ColorSpace::Rgb, &[r, g, b])
                {
                    state.fill = color;
                    state.fill_pattern = None;
                }
            }
            b"g" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object))
                    && let Some(color) = device_color(state, &ColorSpace::Gray, &[value])
                {
                    state.fill = color;
                    state.fill_pattern = None;
                }
            }
            b"RG" => {
                if let (Some(r), Some(g), Some(b)) = (
                    operands.first().and_then(|object| number_of(object)),
                    operands.get(1).and_then(|object| number_of(object)),
                    operands.get(2).and_then(|object| number_of(object)),
                ) && let Some(color) = device_color(state, &ColorSpace::Rgb, &[r, g, b])
                {
                    state.stroke = color;
                    state.stroke_pattern = None;
                }
            }
            b"G" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object))
                    && let Some(color) = device_color(state, &ColorSpace::Gray, &[value])
                {
                    state.stroke = color;
                    state.stroke_pattern = None;
                }
            }
            b"scn" | b"sc" => {
                let pattern_name = operands.iter().find_map(|object| match object {
                    Object::Name(name) => Some(name.as_ref().to_vec()),
                    _ => None,
                });
                let mut pattern_selected = false;
                if let Some(name) = pattern_name {
                    let uncolored = resources
                        .patterns
                        .get::<Stream<'_>>(name.as_slice())
                        .and_then(|pattern| {
                            pattern
                                .dict()
                                .get::<Object<'_>>(b"PaintType")
                                .and_then(|object| number_of(&object))
                        })
                        .is_some_and(|paint_type| (paint_type - 2.0).abs() < f64::EPSILON);
                    if uncolored && let ColorSpace::Pattern { base: Some(base) } = &state.fill_space
                    {
                        let values: Vec<f64> = operands
                            .iter()
                            .filter_map(|object| number_of(object))
                            .collect();
                        if !values.is_empty()
                            && let Some(color) = rgba_for_space(base, &values)
                        {
                            state.fill = match source_color_for_space(base, &values) {
                                Some(source) => color.with_source(source),
                                None => color,
                            };
                        }
                    }
                    if let Some(group) = tiling_pattern(
                        &resources.patterns,
                        resources,
                        name.as_slice(),
                        state,
                        scene.size,
                        fonts,
                        next_asset_id,
                        font_cache,
                        font_provider,
                        depth,
                    ) {
                        state.fill_pattern = Some(PatternPaint::TilingPattern(Arc::new(group)));
                        pattern_selected = true;
                    } else if let Some(pattern) = shading_type1_pattern(
                        &resources.patterns,
                        name.as_slice(),
                        state,
                        next_asset_id,
                    ) {
                        state.fill_pattern = Some(pattern);
                        pattern_selected = true;
                    } else if let Some((paint, path, transform, clip)) =
                        shading_pattern(&resources.patterns, name.as_slice(), state, scene.size)
                    {
                        state.fill_pattern = Some(PatternPaint::Shading {
                            paint,
                            path,
                            transform,
                            clip,
                        });
                        pattern_selected = true;
                    }
                }
                if !pattern_selected
                    && let Some(color) = color_in_space(
                        &state.fill_space,
                        state.fill_source_space.as_ref(),
                        &operands,
                        state,
                    )
                {
                    state.fill = color;
                    state.fill_pattern = None;
                }
            }
            b"SCN" | b"SC" => {
                let pattern_name = operands.iter().find_map(|object| match object {
                    Object::Name(name) => Some(name.as_ref().to_vec()),
                    _ => None,
                });
                let mut pattern_selected = false;
                if let Some(name) = pattern_name {
                    let uncolored = resources
                        .patterns
                        .get::<Stream<'_>>(name.as_slice())
                        .and_then(|pattern| {
                            pattern
                                .dict()
                                .get::<Object<'_>>(b"PaintType")
                                .and_then(|object| number_of(&object))
                        })
                        .is_some_and(|paint_type| (paint_type - 2.0).abs() < f64::EPSILON);
                    if uncolored
                        && let ColorSpace::Pattern { base: Some(base) } = &state.stroke_space
                    {
                        let values: Vec<f64> = operands
                            .iter()
                            .filter_map(|object| number_of(object))
                            .collect();
                        if !values.is_empty()
                            && let Some(color) = rgba_for_space(base, &values)
                        {
                            state.stroke = match source_color_for_space(base, &values) {
                                Some(source) => color.with_source(source),
                                None => color,
                            };
                        }
                    }
                    if let Some(group) = tiling_pattern(
                        &resources.patterns,
                        resources,
                        name.as_slice(),
                        state,
                        scene.size,
                        fonts,
                        next_asset_id,
                        font_cache,
                        font_provider,
                        depth,
                    ) {
                        state.stroke_pattern = Some(PatternPaint::TilingPattern(Arc::new(group)));
                        pattern_selected = true;
                    } else if let Some(pattern) = shading_type1_pattern(
                        &resources.patterns,
                        name.as_slice(),
                        state,
                        next_asset_id,
                    ) {
                        state.stroke_pattern = Some(pattern);
                        pattern_selected = true;
                    } else if let Some((paint, path, transform, clip)) =
                        shading_pattern(&resources.patterns, name.as_slice(), state, scene.size)
                    {
                        state.stroke_pattern = Some(PatternPaint::Shading {
                            paint,
                            path,
                            transform,
                            clip,
                        });
                        pattern_selected = true;
                    }
                }
                if !pattern_selected
                    && let Some(color) = color_in_space(
                        &state.stroke_space,
                        state.stroke_source_space.as_ref(),
                        &operands,
                        state,
                    )
                {
                    state.stroke = color;
                    state.stroke_pattern = None;
                }
            }
            b"cs" => {
                if let Some(Object::Name(name)) = operands.first().copied() {
                    let space = color_space(&resources.color_spaces, name.as_ref());
                    state.fill_space = profiled_space(state, &space);
                    state.fill_source_space = resources
                        .color_spaces
                        .get::<Object<'_>>(name.as_ref())
                        .and_then(|object| color_source_space_from_object(&object, 0));
                    state.fill_pattern = None;
                }
            }
            b"CS" => {
                if let Some(Object::Name(name)) = operands.first().copied() {
                    let space = color_space(&resources.color_spaces, name.as_ref());
                    state.stroke_space = profiled_space(state, &space);
                    state.stroke_source_space = resources
                        .color_spaces
                        .get::<Object<'_>>(name.as_ref())
                        .and_then(|object| color_source_space_from_object(&object, 0));
                    state.stroke_pattern = None;
                }
            }
            b"k" => {
                let values: Vec<f64> = operands
                    .iter()
                    .filter_map(|object| number_of(object))
                    .collect();
                if values.len() >= 4
                    && let Some(color) = device_color(state, &ColorSpace::Cmyk, &values[..4])
                {
                    state.fill = color;
                    state.fill_pattern = None;
                }
            }
            b"K" => {
                let values: Vec<f64> = operands
                    .iter()
                    .filter_map(|object| number_of(object))
                    .collect();
                if values.len() >= 4
                    && let Some(color) = device_color(state, &ColorSpace::Cmyk, &values[..4])
                {
                    state.stroke = color;
                    state.stroke_pattern = None;
                }
            }
            b"Tj" => {
                if let Some(Object::String(string)) = operands.first().copied() {
                    show_text(
                        string.as_bytes(),
                        state,
                        scene,
                        resources,
                        fonts,
                        next_asset_id,
                        font_cache,
                        font_provider,
                        depth,
                    );
                }
            }
            b"'" => {
                state.line_matrix = Matrix::translate(0.0, -state.leading).then(state.line_matrix);
                state.text_matrix = state.line_matrix;
                if let Some(Object::String(string)) = operands.first().copied() {
                    show_text(
                        string.as_bytes(),
                        state,
                        scene,
                        resources,
                        fonts,
                        next_asset_id,
                        font_cache,
                        font_provider,
                        depth,
                    );
                }
            }
            b"TJ" => {
                if let Some(Object::Array(array)) = operands.first().copied() {
                    let mut iter = array.flex_iter();
                    while let Some(object) = iter.next::<Object<'_>>() {
                        match object {
                            Object::Number(adjust) => {
                                let vertical =
                                    state.font.as_ref().is_some_and(|font| font.vertical);
                                let amount = -adjust.as_f64() / 1000.0
                                    * state.font_size
                                    * if vertical {
                                        1.0
                                    } else {
                                        state.horizontal_scale
                                    };
                                state.text_matrix = if vertical {
                                    Matrix::translate(0.0, amount).then(state.text_matrix)
                                } else {
                                    Matrix::translate(amount, 0.0).then(state.text_matrix)
                                };
                            }
                            Object::String(string) => {
                                show_text(
                                    string.as_bytes(),
                                    state,
                                    scene,
                                    resources,
                                    fonts,
                                    next_asset_id,
                                    font_cache,
                                    font_provider,
                                    depth,
                                );
                            }
                            _ => {}
                        }
                    }
                }
            }
            b"m" => {
                if let Some(point) = point_of(&operands, 0) {
                    current = point;
                    path.move_to(point);
                }
            }
            b"l" => {
                if let Some(point) = point_of(&operands, 0) {
                    current = point;
                    path.line_to(point);
                }
            }
            b"c" => {
                if let (Some(c1), Some(c2), Some(end)) = (
                    point_of(&operands, 0),
                    point_of(&operands, 2),
                    point_of(&operands, 4),
                ) {
                    path.cubic_to(c1, c2, end);
                    current = end;
                }
            }
            b"h" => path.close(),
            b"re" => {
                let x = operands
                    .first()
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                let y = operands
                    .get(1)
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                let width = operands
                    .get(2)
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                let height = operands
                    .get(3)
                    .and_then(|object| number_of(object))
                    .unwrap_or(0.0);
                path.move_to(Point::new(x, y));
                path.line_to(Point::new(x + width, y));
                path.line_to(Point::new(x + width, y + height));
                path.line_to(Point::new(x, y + height));
                path.close();
                current = Point::new(x, y);
            }
            b"f" | b"F" => {
                flush_path(&mut path, state, scene, FillRule::NonZero, true, false);
            }
            b"f*" => {
                flush_path(&mut path, state, scene, FillRule::EvenOdd, true, false);
            }
            b"S" => flush_path(&mut path, state, scene, FillRule::NonZero, false, true),
            b"s" => {
                path.close();
                flush_path(&mut path, state, scene, FillRule::NonZero, false, true);
            }
            b"B" => {
                flush_path(&mut path, state, scene, FillRule::NonZero, true, true);
            }
            b"B*" => {
                flush_path(&mut path, state, scene, FillRule::EvenOdd, true, true);
            }
            b"b" => {
                path.close();
                flush_path(&mut path, state, scene, FillRule::NonZero, true, true);
            }
            b"b*" => {
                path.close();
                flush_path(&mut path, state, scene, FillRule::EvenOdd, true, true);
            }
            b"n" => path = Path::new(),
            b"w" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.line_width = value.max(0.0);
                }
            }
            b"J" => {
                if let Some(cap) = operands
                    .first()
                    .and_then(|object| number_of(object))
                    .and_then(line_cap)
                {
                    state.line_cap = cap;
                }
            }
            b"j" => {
                if let Some(join) = operands
                    .first()
                    .and_then(|object| number_of(object))
                    .and_then(line_join)
                {
                    state.line_join = join;
                }
            }
            b"M" => {
                if let Some(value) = operands.first().and_then(|object| number_of(object)) {
                    state.line_miter_limit = value.max(1.0);
                }
            }
            b"d" => {
                if let Some(dash) = operands.first().copied()
                    && let Some((values, offset)) = parse_dash(
                        dash,
                        operands
                            .get(1)
                            .and_then(|object| number_of(object))
                            .unwrap_or(0.0),
                    )
                {
                    state.line_dash = values;
                    state.line_dash_offset = offset;
                }
            }
            b"W" | b"W*" => {
                if !path.is_empty() {
                    let rule = if operator == b"W*" {
                        FillRule::EvenOdd
                    } else {
                        FillRule::NonZero
                    };
                    state.clips.push(Arc::new(Clip {
                        path: Arc::new(transformed_path(&path, state.ctm)),
                        rule,
                    }));
                }
            }
            b"gs" => {
                if let Some(Object::Name(name)) = operands.first().copied()
                    && let Some(ext) = resources.ext_g_states.get::<Dict<'_>>(name.as_ref())
                {
                    apply_graphics_state(&ext, state);
                    match ext.get::<Object<'_>>(b"SMask") {
                        None => {}
                        Some(Object::Null(_)) => state.soft_mask = None,
                        Some(Object::Name(name)) if name.as_ref() == b"None" => {
                            state.soft_mask = None;
                        }
                        Some(Object::Dict(mask)) => {
                            match build_soft_mask(
                                &mask,
                                state,
                                resources,
                                scene,
                                fonts,
                                next_asset_id,
                                font_cache,
                                font_provider,
                                depth,
                            ) {
                                Ok(mask) => state.soft_mask = Some(mask),
                                Err(message) => {
                                    state.soft_mask = None;
                                    if !state.smask_warned {
                                        state.smask_warned = true;
                                        diagnose(scene, DiagnosticCode::Unsupported, message);
                                    }
                                }
                            }
                        }
                        Some(_) => {
                            state.soft_mask = None;
                            if !state.smask_warned {
                                state.smask_warned = true;
                                diagnose(
                                    scene,
                                    DiagnosticCode::Unsupported,
                                    "ExtGState /SMask value is not a dictionary; painting without it",
                                );
                            }
                        }
                    }
                }
            }
            b"Do" => {
                if let Some(Object::Name(name)) = operands.first().copied()
                    && let Some(stream) = resources.x_objects.get::<Stream<'_>>(name.as_ref())
                {
                    let subtype = stream.dict().get::<Name<'_>>(b"Subtype");
                    if subtype
                        .as_ref()
                        .is_some_and(|name| name.as_ref() == b"Form")
                    {
                        let form_resources = stream
                            .dict()
                            .get::<Dict<'_>>(b"Resources")
                            .map(Resources::new)
                            .unwrap_or_else(|| resources.clone());
                        let form_matrix = stream
                            .dict()
                            .get::<Array<'_>>(b"Matrix")
                            .and_then(|array| {
                                let values: Vec<f64> = array
                                    .iter::<Object<'_>>()
                                    .filter_map(|object| match object {
                                        Object::Number(number) => Some(number.as_f64()),
                                        _ => None,
                                    })
                                    .collect();
                                (values.len() >= 6).then(|| {
                                    Matrix::new(
                                        values[0], values[1], values[2], values[3], values[4],
                                        values[5],
                                    )
                                })
                            })
                            .unwrap_or(Matrix::IDENTITY);
                        let saved = state.clone();
                        state.ctm = form_matrix.then(state.ctm);
                        if let Some(bbox) = stream.dict().get::<Array<'_>>(b"BBox") {
                            let values: Vec<f64> = bbox
                                .iter::<Object<'_>>()
                                .filter_map(|object| number_of(&object))
                                .collect();
                            if values.len() >= 4 {
                                let corners = [
                                    (values[0], values[1]),
                                    (values[2], values[1]),
                                    (values[2], values[3]),
                                    (values[0], values[3]),
                                ];
                                let mut clip = Path::new();
                                for (index, (x, y)) in corners.into_iter().enumerate() {
                                    let point = state.ctm.transform_point(Point::new(x, y));
                                    if index == 0 {
                                        clip.move_to(point);
                                    } else {
                                        clip.line_to(point);
                                    }
                                }
                                clip.close();
                                state.clips.push(Arc::new(Clip {
                                    path: Arc::new(clip),
                                    rule: FillRule::NonZero,
                                }));
                            }
                        }
                        let group = stream.dict().get::<Dict<'_>>(b"Group");
                        let transparency_group = group.as_ref().is_some_and(|group| {
                            group
                                .get::<Name<'_>>(b"S")
                                .is_some_and(|subtype| subtype.as_ref() == b"Transparency")
                        });
                        let knockout = transparency_group
                            && group
                                .as_ref()
                                .and_then(|group| group.get::<Object<'_>>(b"K"))
                                .is_some_and(|flag| matches!(flag, Object::Boolean(true)));
                        let isolated = transparency_group
                            && group
                                .as_ref()
                                .and_then(|group| group.get::<Object<'_>>(b"I"))
                                .is_some_and(|flag| matches!(flag, Object::Boolean(true)));
                        let group_alpha = state.fill_alpha;
                        if transparency_group {
                            // A transparency group starts from alpha 1; the current
                            // nonstroking alpha applies when the group is composited.
                            state.fill_alpha = 1.0;
                            state.stroke_alpha = 1.0;
                        }
                        let before = scene.root.children.len();
                        if let Ok(data) = stream.decoded_data() {
                            execute(
                                &data,
                                &form_resources,
                                state,
                                scene,
                                fonts,
                                next_asset_id,
                                font_cache,
                                font_provider,
                                depth + 1,
                            );
                        }
                        if isolated || knockout || (transparency_group && group_alpha < 1.0) {
                            let children = scene.root.children.split_off(before);
                            if !children.is_empty() {
                                scene.root.children.push(Element::Group(Group {
                                    isolated,
                                    knockout,
                                    opacity: if transparency_group {
                                        group_alpha.clamp(0.0, 1.0)
                                    } else {
                                        1.0
                                    },
                                    children,
                                    ..Group::default()
                                }));
                            }
                        }
                        *state = saved;
                    } else {
                        pdf_image(&stream, state, scene, next_asset_id);
                    }
                }
            }
            b"BI" => {
                if let Some(stream) = operands.iter().find_map(|object| match object {
                    Object::Stream(stream) => Some(stream.clone()),
                    _ => None,
                }) {
                    pdf_image(&stream, state, scene, next_asset_id);
                }
            }
            b"sh" => {
                if let Some(Object::Name(name)) = operands.first().copied() {
                    if let Some(RasterShading {
                        image,
                        rect,
                        transform,
                        mesh,
                    }) = shading_type1(
                        &resources.shadings,
                        name.as_ref(),
                        next_asset_id,
                        state.output_intent.as_deref(),
                    ) {
                        let element = Element::Image(ImageElement {
                            image,
                            rect,
                            transform: transform.then(state.ctm),
                            alpha: state.fill_alpha,
                        });
                        let element = if let Some(mesh) = mesh {
                            native_mesh_element(mesh, element, state.ctm, state.fill_alpha)
                        } else {
                            element
                        };
                        let element = if let Some(clip) =
                            shading_bbox_clip(&resources.shadings, name.as_ref(), state.ctm)
                        {
                            Element::Group(Group {
                                clip: Some(clip),
                                children: vec![element],
                                ..Group::default()
                            })
                        } else {
                            element
                        };
                        push_element(scene, state, element);
                    } else if let Some((paint, path, matrix)) = shading_paint(
                        &resources.shadings,
                        name.as_ref(),
                        state.output_intent.as_deref(),
                        state.page_root,
                        scene.size,
                        state.ctm,
                    ) {
                        let transform = matrix.then(state.ctm);
                        let mut shading_state = state.clone();
                        if let Some([x0, y0, x1, y1]) =
                            shading_bbox(&resources.shadings, name.as_ref())
                        {
                            let (min_x, max_x) = (x0.min(x1), x0.max(x1));
                            let (min_y, max_y) = (y0.min(y1), y0.max(y1));
                            let mut clip = Path::new();
                            for (index, (x, y)) in [
                                (min_x, min_y),
                                (max_x, min_y),
                                (max_x, max_y),
                                (min_x, max_y),
                            ]
                            .into_iter()
                            .enumerate()
                            {
                                let point = transform.transform_point(Point::new(x, y));
                                let point = Point::new(point.x, point.y);
                                if index == 0 {
                                    clip.move_to(point);
                                } else {
                                    clip.line_to(point);
                                }
                            }
                            clip.close();
                            shading_state.clips.push(Arc::new(Clip {
                                path: Arc::new(clip),
                                rule: FillRule::NonZero,
                            }));
                        }
                        push_element(
                            scene,
                            &shading_state,
                            Element::Path(PathElement {
                                path,
                                transform,
                                fill: Some(paint),
                                stroke: None,
                                rule: FillRule::NonZero,
                            }),
                        );
                    }
                }
            }
            _ => {}
        }
    }
    let _ = current;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_a_memory_mapped_text_page() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/hayro-simple-text.pdf");
        let mut document = HayroPdfDocument::open_mmap(path).expect("open mmap");
        assert_eq!(document.info().page_count, 1);
        let page = document.load_page(0).expect("page");
        assert!(page.text.plain_text().contains("Hello"));
    }

    #[test]
    fn opens_and_builds_a_text_page() {
        let bytes = include_bytes!("../tests/fixtures/hayro-simple-text.pdf").to_vec();
        let mut document = HayroPdfDocument::open_bytes(bytes).expect("open");
        assert_eq!(document.info().page_count, 1);
        let page = document.load_page(0).expect("page");
        let text = page.text.plain_text();
        assert!(text.contains("Hello"), "extracted text: {text:?}");
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SignatureDigestAlgorithm {
    Sha1,
    Sha224,
    Sha256,
    Sha384,
    Sha512,
}

fn digest_algorithm_from_oid(oid: &[u8]) -> Option<SignatureDigestAlgorithm> {
    if oid == [0x2b, 0x0e, 0x03, 0x02, 0x1a] {
        Some(SignatureDigestAlgorithm::Sha1)
    } else if oid == [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x04] {
        Some(SignatureDigestAlgorithm::Sha224)
    } else if oid == [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01] {
        Some(SignatureDigestAlgorithm::Sha256)
    } else if oid == [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02] {
        Some(SignatureDigestAlgorithm::Sha384)
    } else if oid == [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03] {
        Some(SignatureDigestAlgorithm::Sha512)
    } else {
        None
    }
}

#[allow(clippy::needless_lifetimes)]
fn der_tlv<'a>(data: &'a [u8], position: &mut usize) -> Option<(u8, &'a [u8])> {
    let tag = *data.get(*position)?;
    *position += 1;
    let first = *data.get(*position)?;
    *position += 1;
    let length = if first & 0x80 == 0 {
        usize::from(first)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let mut length = 0usize;
        for _ in 0..count {
            length = length
                .checked_mul(256)?
                .checked_add(usize::from(*data.get(*position)?))?;
            *position += 1;
        }
        length
    };
    let end = position.checked_add(length)?;
    let value = data.get(*position..end)?;
    *position = end;
    Some((tag, value))
}

#[allow(clippy::needless_lifetimes)]
fn der_children<'a>(data: &'a [u8]) -> Option<Vec<(u8, &'a [u8])>> {
    let mut position = 0usize;
    let mut children = Vec::new();
    while position < data.len() {
        children.push(der_tlv(data, &mut position)?);
    }
    Some(children)
}

fn cms_message_digest(contents: &[u8]) -> Option<(SignatureDigestAlgorithm, Vec<u8>)> {
    let mut position = 0usize;
    let (tag, content) = der_tlv(contents, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let content_info = der_children(content)?;
    let content_type = content_info.first()?;
    if content_type.0 != 0x06
        || content_type.1 != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]
    {
        return None;
    }
    let explicit = content_info.iter().find(|(tag, _)| *tag == 0xa0)?.1;
    let mut signed_position = 0usize;
    let (tag, signed_data) = der_tlv(explicit, &mut signed_position)?;
    if tag != 0x30 {
        return None;
    }
    let signed_fields = der_children(signed_data)?;
    let signer_infos = signed_fields.iter().rev().find(|(tag, _)| *tag == 0x31)?.1;
    let mut signer_position = 0usize;
    let (tag, signer_info) = der_tlv(signer_infos, &mut signer_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_fields = der_children(signer_info)?;
    let digest_algorithm = signer_fields.get(2).filter(|(tag, _)| *tag == 0x30)?.1;
    let algorithm_fields = der_children(digest_algorithm)?;
    let algorithm_oid = algorithm_fields.first().filter(|(tag, _)| *tag == 0x06)?.1;
    let algorithm = digest_algorithm_from_oid(algorithm_oid)?;
    let signed_attributes = signer_fields
        .iter()
        .skip(3)
        .find(|(tag, _)| *tag == 0xa0)?
        .1;
    let attributes = der_children(signed_attributes)?;
    for (tag, attribute) in attributes {
        if tag != 0x30 {
            continue;
        }
        let parts = der_children(attribute)?;
        let Some((part_tag, part_oid)) = parts.first() else {
            continue;
        };
        if *part_tag != 0x06 || *part_oid != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04]
        {
            continue;
        }
        let values = parts.iter().find(|(tag, _)| *tag == 0x31)?.1;
        let mut value_position = 0usize;
        let (value_tag, digest) = der_tlv(values, &mut value_position)?;
        if value_tag == 0x04 {
            return Some((algorithm, digest.to_vec()));
        }
    }
    None
}

fn der_common_name(name: &[u8]) -> Option<String> {
    const COMMON_NAME_OID: [u8; 3] = [0x55, 0x04, 0x03];
    for (set_tag, set) in der_children(name)? {
        if set_tag != 0x31 {
            continue;
        }
        for (attribute_tag, attribute) in der_children(set)? {
            if attribute_tag != 0x30 {
                continue;
            }
            let parts = der_children(attribute)?;
            let Some((type_tag, type_oid)) = parts.first() else {
                continue;
            };
            if *type_tag != 0x06 || *type_oid != COMMON_NAME_OID {
                continue;
            }
            let Some((value_tag, value)) = parts.get(1) else {
                continue;
            };
            let decoded = match value_tag {
                0x0c | 0x13 | 0x14 | 0x16 => String::from_utf8(value.to_vec()).ok(),
                0x1e if value.len().is_multiple_of(2) => {
                    let units: Vec<u16> = value
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|bytes| u16::from_be_bytes(*bytes))
                        .collect();
                    String::from_utf16(&units).ok()
                }
                _ => None,
            };
            if let Some(name) = decoded {
                return Some(name);
            }
        }
    }
    None
}

#[derive(Clone)]
struct CmsSignerCertificate {
    common_name: Option<String>,
    issuer_common_name: Option<String>,
    serial_number: Option<String>,
    not_before: Option<DateTime>,
    not_after: Option<DateTime>,
    signature_algorithm: Option<String>,
    public_key_algorithm: Option<String>,
    rsa_modulus: Option<Vec<u8>>,
    rsa_exponent: Option<Vec<u8>>,
    p256_public_key: Option<Vec<u8>>,
}

fn der_oid_string(oid: &[u8]) -> Option<String> {
    let first = *oid.first()?;
    let mut text = format!("{}.{}", first / 40, first % 40);
    let mut value = 0u64;
    let mut pending = false;
    for byte in &oid[1..] {
        pending = true;
        value = value
            .checked_mul(128)?
            .checked_add(u64::from(byte & 0x7f))?;
        if byte & 0x80 == 0 {
            text.push('.');
            text.push_str(&value.to_string());
            value = 0;
            pending = false;
        }
    }
    (!pending).then_some(text)
}

fn der_algorithm_oid(algorithm: &[u8]) -> Option<String> {
    let mut position = 0usize;
    let (tag, oid) = der_tlv(algorithm, &mut position)?;
    if tag != 0x06 {
        return None;
    }
    der_oid_string(oid)
}

fn certificate_time(tag: u8, value: &[u8]) -> Option<DateTime> {
    let text = std::str::from_utf8(value).ok()?;
    let text = text.strip_suffix('Z').unwrap_or(text);
    let (year, rest) = match tag {
        0x17 if text.len() >= 12 => {
            let year: i32 = text.get(0..2)?.parse().ok()?;
            let year = if year >= 50 { 1900 + year } else { 2000 + year };
            (year, text.get(2..)?)
        }
        0x18 if text.len() >= 14 => {
            let year: i32 = text.get(0..4)?.parse().ok()?;
            (year, text.get(4..)?)
        }
        _ => return None,
    };
    if rest.len() < 10 {
        return None;
    }
    let month: u8 = rest.get(0..2)?.parse().ok()?;
    let day: u8 = rest.get(2..4)?.parse().ok()?;
    let hour: u8 = rest.get(4..6)?.parse().ok()?;
    let minute: u8 = rest.get(6..8)?.parse().ok()?;
    let second: u8 = rest.get(8..10)?.parse().ok()?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    Some(DateTime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        utc_offset_minutes: 0,
    })
}

fn certificate_serial_number(serial: &[u8]) -> Option<String> {
    let start = serial
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(serial.len());
    if start == serial.len() {
        return Some("00".to_owned());
    }
    let mut text = String::with_capacity((serial.len() - start) * 2);
    for byte in &serial[start..] {
        use std::fmt::Write as _;
        write!(&mut text, "{byte:02X}").ok()?;
    }
    Some(text)
}

enum SignerIdentifier {
    IssuerSerial(Vec<u8>, Vec<u8>),
    SubjectKey(Vec<u8>),
}

fn trim_integer(bytes: &[u8]) -> &[u8] {
    let start = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len());
    if start == bytes.len() {
        bytes.get(bytes.len().saturating_sub(1)..).unwrap_or(&[])
    } else {
        &bytes[start..]
    }
}

fn cms_signer_identifier(contents: &[u8]) -> Option<SignerIdentifier> {
    let mut position = 0usize;
    let (tag, content) = der_tlv(contents, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let content_info = der_children(content)?;
    let content_type = content_info.first()?;
    if content_type.0 != 0x06
        || content_type.1 != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]
    {
        return None;
    }
    let explicit = content_info.iter().find(|(tag, _)| *tag == 0xa0)?.1;
    let mut signed_position = 0usize;
    let (tag, signed_data) = der_tlv(explicit, &mut signed_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_infos = der_children(signed_data)?
        .into_iter()
        .rev()
        .find(|(tag, _)| *tag == 0x31)?
        .1;
    let mut signer_position = 0usize;
    let (tag, signer_info) = der_tlv(signer_infos, &mut signer_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_fields = der_children(signer_info)?;
    let (sid_tag, sid) = signer_fields.get(1)?;
    if *sid_tag == 0x80 {
        return Some(SignerIdentifier::SubjectKey(sid.to_vec()));
    }
    if *sid_tag != 0x30 {
        return None;
    }
    let sid_fields = der_children(sid)?;
    let (issuer_tag, issuer) = sid_fields.first()?;
    let (serial_tag, serial) = sid_fields.get(1)?;
    if *issuer_tag != 0x30 || *serial_tag != 0x02 {
        return None;
    }
    Some(SignerIdentifier::IssuerSerial(
        issuer.to_vec(),
        trim_integer(serial).to_vec(),
    ))
}

fn spki_public_key_bits(key_info: &[u8]) -> Option<Vec<u8>> {
    let mut position = 0usize;
    let (algorithm_tag, _) = der_tlv(key_info, &mut position)?;
    if algorithm_tag != 0x30 {
        return None;
    }
    let (bit_string_tag, bit_string) = der_tlv(key_info, &mut position)?;
    if bit_string_tag != 0x03 || bit_string.is_empty() {
        return None;
    }
    Some(bit_string[1..].to_vec())
}

fn rsa_public_key_from_spki(key_info: &[u8]) -> Option<(Vec<u8>, Vec<u8>)> {
    let mut position = 0usize;
    let (algorithm_tag, _) = der_tlv(key_info, &mut position)?;
    if algorithm_tag != 0x30 {
        return None;
    }
    let (bit_string_tag, bit_string) = der_tlv(key_info, &mut position)?;
    if bit_string_tag != 0x03 || bit_string.is_empty() {
        return None;
    }
    let mut key_position = 0usize;
    let (sequence_tag, key) = der_tlv(&bit_string[1..], &mut key_position)?;
    if sequence_tag != 0x30 {
        return None;
    }
    let fields = der_children(key)?;
    let (modulus_tag, modulus) = fields.first()?;
    let (exponent_tag, exponent) = fields.get(1)?;
    if *modulus_tag != 0x02 || *exponent_tag != 0x02 {
        return None;
    }
    let modulus = trim_integer(modulus).to_vec();
    let exponent = trim_integer(exponent).to_vec();
    if modulus.is_empty() || exponent.is_empty() {
        return None;
    }
    Some((modulus, exponent))
}

fn ecdsa_p256_public_key_from_spki(key_info: &[u8]) -> Option<Vec<u8>> {
    const EC_PUBLIC_KEY_OID: [u8; 7] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01];
    const P256_CURVE_OID: [u8; 8] = [0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07];
    let mut position = 0usize;
    let (algorithm_tag, algorithm) = der_tlv(key_info, &mut position)?;
    if algorithm_tag != 0x30 {
        return None;
    }
    let algorithm_fields = der_children(algorithm)?;
    let (algorithm_oid_tag, algorithm_oid) = algorithm_fields.first()?;
    let (curve_oid_tag, curve_oid) = algorithm_fields.get(1)?;
    if *algorithm_oid_tag != 0x06
        || *curve_oid_tag != 0x06
        || *algorithm_oid != EC_PUBLIC_KEY_OID
        || *curve_oid != P256_CURVE_OID
    {
        return None;
    }
    let (bit_string_tag, bit_string) = der_tlv(key_info, &mut position)?;
    if bit_string_tag != 0x03 || bit_string.len() != 66 || bit_string[0] != 0 || bit_string[1] != 4
    {
        return None;
    }
    let coordinates = bit_string[2..].to_vec();
    p256_point_from_coordinates(&coordinates)?;
    Some(coordinates)
}

fn certificate_subject_key_identifier(tbs_fields: &[(u8, &[u8])]) -> Option<Vec<u8>> {
    const SUBJECT_KEY_IDENTIFIER_OID: [u8; 3] = [0x55, 0x1d, 0x0e];
    let (_, extensions) = tbs_fields.iter().find(|(tag, _)| *tag == 0xa3)?;
    let mut position = 0usize;
    let (tag, extensions) = der_tlv(extensions, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    for (extension_tag, extension) in der_children(extensions)? {
        if extension_tag != 0x30 {
            continue;
        }
        let parts = der_children(extension)?;
        let Some((type_tag, type_oid)) = parts.first() else {
            continue;
        };
        if *type_tag != 0x06 || *type_oid != SUBJECT_KEY_IDENTIFIER_OID {
            continue;
        }
        let Some((_, value)) = parts.iter().find(|(tag, _)| *tag == 0x04) else {
            continue;
        };
        let mut value_position = 0usize;
        let (value_tag, key) = der_tlv(value, &mut value_position)?;
        if value_tag == 0x04 {
            return Some(key.to_vec());
        }
    }
    None
}

#[allow(dead_code)]
fn cms_signer_certificate(contents: &[u8]) -> Option<CmsSignerCertificate> {
    let sid = cms_signer_identifier(contents);
    let mut position = 0usize;
    let (tag, content) = der_tlv(contents, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let content_info = der_children(content)?;
    let content_type = content_info.first()?;
    if content_type.0 != 0x06
        || content_type.1 != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]
    {
        return None;
    }
    let explicit = content_info.iter().find(|(tag, _)| *tag == 0xa0)?.1;
    let mut signed_position = 0usize;
    let (tag, signed_data) = der_tlv(explicit, &mut signed_position)?;
    if tag != 0x30 {
        return None;
    }
    let certificates = der_children(signed_data)?
        .into_iter()
        .find(|(tag, _)| *tag == 0xa0)?
        .1;
    let mut certificate_position = 0usize;
    let mut fallback = None;
    while certificate_position < certificates.len() {
        let (tag, certificate) = der_tlv(certificates, &mut certificate_position)?;
        if tag != 0x30 {
            continue;
        }
        let certificate_fields = der_children(certificate)?;
        let Some((tbs_tag, tbs_certificate)) = certificate_fields.first() else {
            continue;
        };
        if *tbs_tag != 0x30 {
            continue;
        }
        let tbs_fields = der_children(tbs_certificate)?;
        let base = if tbs_fields.first().is_some_and(|(tag, _)| *tag == 0xa0) {
            1
        } else {
            0
        };
        let Some((serial_tag, serial)) = tbs_fields.get(base) else {
            continue;
        };
        if *serial_tag != 0x02 {
            continue;
        }
        let Some((issuer_tag, issuer)) = tbs_fields.get(base + 2) else {
            continue;
        };
        let Some((subject_tag, subject)) = tbs_fields.get(base + 4) else {
            continue;
        };
        if *issuer_tag != 0x30 || *subject_tag != 0x30 {
            continue;
        }
        let mut not_before = None;
        let mut not_after = None;
        if let Some((validity_tag, validity)) = tbs_fields.get(base + 3)
            && *validity_tag == 0x30
            && let Some(validity_fields) = der_children(validity)
        {
            if let Some((tag, value)) = validity_fields.first() {
                not_before = certificate_time(*tag, value);
            }
            if let Some((tag, value)) = validity_fields.get(1) {
                not_after = certificate_time(*tag, value);
            }
        }
        let signature_algorithm = certificate_fields
            .get(1)
            .filter(|(tag, _)| *tag == 0x30)
            .and_then(|(_, algorithm)| der_algorithm_oid(algorithm));
        let key_info = tbs_fields
            .get(base + 5)
            .filter(|(tag, _)| *tag == 0x30)
            .map(|(_, key_info)| *key_info);
        let public_key_algorithm = key_info.and_then(|key_info| {
            let mut key_position = 0usize;
            let (tag, algorithm) = der_tlv(key_info, &mut key_position)?;
            if tag != 0x30 {
                return None;
            }
            der_algorithm_oid(algorithm)
        });
        let rsa_key = key_info.and_then(rsa_public_key_from_spki);
        let p256_public_key = key_info.and_then(ecdsa_p256_public_key_from_spki);
        let (rsa_modulus, rsa_exponent) = match rsa_key {
            Some((modulus, exponent)) => (Some(modulus), Some(exponent)),
            None => (None, None),
        };
        let details = CmsSignerCertificate {
            common_name: der_common_name(subject),
            issuer_common_name: der_common_name(issuer),
            serial_number: certificate_serial_number(serial),
            not_before,
            not_after,
            signature_algorithm,
            public_key_algorithm,
            rsa_modulus,
            rsa_exponent,
            p256_public_key,
        };
        let matches = match &sid {
            Some(SignerIdentifier::IssuerSerial(sid_issuer, sid_serial)) => {
                sid_issuer.as_slice() == *issuer && sid_serial.as_slice() == trim_integer(serial)
            }
            Some(SignerIdentifier::SubjectKey(key)) => {
                certificate_subject_key_identifier(&tbs_fields)
                    .is_some_and(|candidate| candidate == *key)
            }
            None => false,
        };
        if matches {
            return Some(details);
        }
        if fallback.is_none() {
            fallback = Some(details);
        }
    }
    fallback
}

fn cms_signer_info_details(contents: &[u8]) -> Option<(Option<DateTime>, Option<String>)> {
    const SIGNING_TIME_OID: [u8; 9] = [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x05];
    let mut position = 0usize;
    let (tag, content) = der_tlv(contents, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let content_info = der_children(content)?;
    let content_type = content_info.first()?;
    if content_type.0 != 0x06
        || content_type.1 != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]
    {
        return None;
    }
    let explicit = content_info.iter().find(|(tag, _)| *tag == 0xa0)?.1;
    let mut signed_position = 0usize;
    let (tag, signed_data) = der_tlv(explicit, &mut signed_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_infos = der_children(signed_data)?
        .into_iter()
        .rev()
        .find(|(tag, _)| *tag == 0x31)?
        .1;
    let mut signer_position = 0usize;
    let (tag, signer_info) = der_tlv(signer_infos, &mut signer_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_fields = der_children(signer_info)?;
    let signature_algorithm = signer_fields
        .iter()
        .skip(3)
        .find(|(tag, _)| *tag == 0x30)
        .and_then(|(_, algorithm)| der_algorithm_oid(algorithm));
    let mut signing_time = None;
    if let Some((_, signed_attributes)) = signer_fields.iter().skip(3).find(|(tag, _)| *tag == 0xa0)
        && let Some(attributes) = der_children(signed_attributes)
    {
        for (attribute_tag, attribute) in attributes {
            if attribute_tag != 0x30 {
                continue;
            }
            let Some(parts) = der_children(attribute) else {
                continue;
            };
            let Some((type_tag, type_oid)) = parts.first() else {
                continue;
            };
            if *type_tag != 0x06 || *type_oid != SIGNING_TIME_OID {
                continue;
            }
            let Some((_, values)) = parts.iter().find(|(tag, _)| *tag == 0x31) else {
                continue;
            };
            let mut value_position = 0usize;
            if let Some((value_tag, value)) = der_tlv(values, &mut value_position)
                && matches!(value_tag, 0x17 | 0x18)
            {
                signing_time = certificate_time(value_tag, value);
            }
        }
    }
    Some((signing_time, signature_algorithm))
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct BigUint {
    limbs: Vec<u32>,
}

impl BigUint {
    fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut limbs = Vec::new();
        for chunk in bytes.rchunks(4) {
            let mut value = 0_u32;
            for byte in chunk {
                value = (value << 8) | u32::from(*byte);
            }
            limbs.push(value);
        }
        let mut integer = Self { limbs };
        integer.normalize();
        integer
    }

    fn normalize(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    fn compare(&self, other: &Self) -> std::cmp::Ordering {
        match self.limbs.len().cmp(&other.limbs.len()) {
            std::cmp::Ordering::Equal => {
                for (left, right) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
                    match left.cmp(right) {
                        std::cmp::Ordering::Equal => continue,
                        ordering => return ordering,
                    }
                }
                std::cmp::Ordering::Equal
            }
            ordering => ordering,
        }
    }

    fn add(&self, other: &Self) -> Self {
        let length = self.limbs.len().max(other.limbs.len());
        let mut limbs = Vec::with_capacity(length + 1);
        let mut carry = 0_u64;
        for index in 0..length {
            let left = *self.limbs.get(index).unwrap_or(&0);
            let right = *other.limbs.get(index).unwrap_or(&0);
            let sum = u64::from(left) + u64::from(right) + carry;
            limbs.push(sum as u32);
            carry = sum >> 32;
        }
        if carry != 0 {
            limbs.push(carry as u32);
        }
        Self { limbs }
    }

    fn subtract(&self, other: &Self) -> Self {
        let mut limbs = Vec::with_capacity(self.limbs.len());
        let mut borrow = 0_i64;
        for (index, limb) in self.limbs.iter().enumerate() {
            let left = i64::from(*limb);
            let right = i64::from(*other.limbs.get(index).unwrap_or(&0));
            let mut value = left - right - borrow;
            if value < 0 {
                value += 1_i64 << 32;
                borrow = 1;
            } else {
                borrow = 0;
            }
            limbs.push(value as u32);
        }
        let mut result = Self { limbs };
        result.normalize();
        result
    }

    fn to_be_bytes_len(&self, length: usize) -> Vec<u8> {
        let mut bytes = vec![0_u8; length];
        for (index, limb) in self.limbs.iter().enumerate() {
            let source = limb.to_be_bytes();
            for (offset, byte) in source.iter().enumerate() {
                let position = index * 4 + (3 - offset);
                if position < length {
                    bytes[length - 1 - position] = *byte;
                }
            }
        }
        bytes
    }
}

fn add_mod(left: &BigUint, right: &BigUint, modulus: &BigUint) -> BigUint {
    let sum = left.add(right);
    if sum.compare(modulus) == std::cmp::Ordering::Less {
        sum
    } else {
        sum.subtract(modulus)
    }
}

fn multiply_mod(left: &BigUint, right: &BigUint, modulus: &BigUint) -> BigUint {
    let mut result = BigUint { limbs: Vec::new() };
    for index in (0..right.limbs.len()).rev() {
        let limb = right.limbs[index];
        for bit in (0..32).rev() {
            result = add_mod(&result, &result, modulus);
            if (limb >> bit) & 1 == 1 {
                result = add_mod(&result, left, modulus);
            }
        }
    }
    result
}

fn pow_mod(base: &BigUint, exponent: &BigUint, modulus: &BigUint) -> Option<BigUint> {
    if modulus.is_zero() {
        return None;
    }
    let mut result = BigUint { limbs: vec![1] };
    if base.compare(modulus) != std::cmp::Ordering::Less {
        return None;
    }
    for index in (0..exponent.limbs.len()).rev() {
        let limb = exponent.limbs[index];
        for bit in (0..32).rev() {
            result = multiply_mod(&result, &result, modulus);
            if (limb >> bit) & 1 == 1 {
                result = multiply_mod(&result, base, modulus);
            }
        }
    }
    Some(result)
}

fn der_encode(tag: u8, content: &[u8]) -> Vec<u8> {
    let mut output = vec![tag];
    let length = content.len();
    if length < 0x80 {
        output.push(length as u8);
    } else {
        let bytes = length.to_be_bytes();
        let start = bytes
            .iter()
            .position(|byte| *byte != 0)
            .unwrap_or(bytes.len() - 1);
        let significant = &bytes[start..];
        output.push(0x80 | significant.len() as u8);
        output.extend_from_slice(significant);
    }
    output.extend_from_slice(content);
    output
}

fn digest_algorithm_oid(algorithm: SignatureDigestAlgorithm) -> &'static [u8] {
    match algorithm {
        SignatureDigestAlgorithm::Sha1 => &[0x2b, 0x0e, 0x03, 0x02, 0x1a],
        SignatureDigestAlgorithm::Sha224 => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x04],
        SignatureDigestAlgorithm::Sha256 => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01],
        SignatureDigestAlgorithm::Sha384 => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x02],
        SignatureDigestAlgorithm::Sha512 => &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x03],
    }
}

fn hash_bytes<D: sha2::Digest>(data: &[u8]) -> Vec<u8> {
    let mut hasher = D::new();
    hasher.update(data);
    hasher.finalize().to_vec()
}

fn digest_bytes(algorithm: SignatureDigestAlgorithm, data: &[u8]) -> Vec<u8> {
    match algorithm {
        SignatureDigestAlgorithm::Sha1 => hash_bytes::<sha1::Sha1>(data),
        SignatureDigestAlgorithm::Sha224 => hash_bytes::<sha2::Sha224>(data),
        SignatureDigestAlgorithm::Sha256 => hash_bytes::<sha2::Sha256>(data),
        SignatureDigestAlgorithm::Sha384 => hash_bytes::<sha2::Sha384>(data),
        SignatureDigestAlgorithm::Sha512 => hash_bytes::<sha2::Sha512>(data),
    }
}

fn rsa_pkcs1_verify(
    signature: &[u8],
    modulus: &[u8],
    exponent: &[u8],
    digest_info: &[u8],
) -> Option<bool> {
    if modulus.is_empty() || exponent.is_empty() {
        return None;
    }
    let modulus_value = BigUint::from_be_bytes(modulus);
    let exponent_value = BigUint::from_be_bytes(exponent);
    if exponent_value.is_zero() || signature.len() > modulus.len() {
        return Some(false);
    }
    let mut signature_bytes = vec![0_u8; modulus.len() - signature.len()];
    signature_bytes.extend_from_slice(signature);
    let signature_value = BigUint::from_be_bytes(&signature_bytes);
    if signature_value.compare(&modulus_value) != std::cmp::Ordering::Less {
        return Some(false);
    }
    let message = pow_mod(&signature_value, &exponent_value, &modulus_value)?;
    let encoded = message.to_be_bytes_len(modulus.len());
    let padding_length = modulus.len().checked_sub(digest_info.len() + 3)?;
    if padding_length < 8 {
        return Some(false);
    }
    let mut expected = Vec::with_capacity(modulus.len());
    expected.push(0);
    expected.push(1);
    expected.extend(std::iter::repeat_n(0xff, padding_length));
    expected.push(0);
    expected.extend_from_slice(digest_info);
    Some(encoded == expected)
}

#[derive(Clone)]
enum SignatureKey {
    Rsa { modulus: Vec<u8>, exponent: Vec<u8> },
    P256 { coordinates: Vec<u8> },
}

#[derive(Clone, Copy)]
enum SignatureScheme {
    RsaPkcs1(SignatureDigestAlgorithm),
    Ecdsa(SignatureDigestAlgorithm),
}

impl SignatureScheme {
    fn digest_algorithm(self) -> SignatureDigestAlgorithm {
        match self {
            Self::RsaPkcs1(algorithm) | Self::Ecdsa(algorithm) => algorithm,
        }
    }
}

fn signature_public_key(
    rsa_modulus: Option<&[u8]>,
    rsa_exponent: Option<&[u8]>,
    p256_public_key: Option<&[u8]>,
) -> Option<SignatureKey> {
    if let (Some(modulus), Some(exponent)) = (rsa_modulus, rsa_exponent) {
        return Some(SignatureKey::Rsa {
            modulus: modulus.to_vec(),
            exponent: exponent.to_vec(),
        });
    }
    p256_public_key.map(|coordinates| SignatureKey::P256 {
        coordinates: coordinates.to_vec(),
    })
}

fn signature_scheme(oid: &str) -> Option<SignatureScheme> {
    match oid {
        "1.2.840.113549.1.1.5" => Some(SignatureScheme::RsaPkcs1(SignatureDigestAlgorithm::Sha1)),
        "1.2.840.113549.1.1.14" => {
            Some(SignatureScheme::RsaPkcs1(SignatureDigestAlgorithm::Sha224))
        }
        "1.2.840.113549.1.1.11" => {
            Some(SignatureScheme::RsaPkcs1(SignatureDigestAlgorithm::Sha256))
        }
        "1.2.840.113549.1.1.12" => {
            Some(SignatureScheme::RsaPkcs1(SignatureDigestAlgorithm::Sha384))
        }
        "1.2.840.113549.1.1.13" => {
            Some(SignatureScheme::RsaPkcs1(SignatureDigestAlgorithm::Sha512))
        }
        "1.2.840.10045.4.1" => Some(SignatureScheme::Ecdsa(SignatureDigestAlgorithm::Sha1)),
        "1.2.840.10045.4.3.1" => Some(SignatureScheme::Ecdsa(SignatureDigestAlgorithm::Sha224)),
        "1.2.840.10045.4.3.2" => Some(SignatureScheme::Ecdsa(SignatureDigestAlgorithm::Sha256)),
        "1.2.840.10045.4.3.3" => Some(SignatureScheme::Ecdsa(SignatureDigestAlgorithm::Sha384)),
        "1.2.840.10045.4.3.4" => Some(SignatureScheme::Ecdsa(SignatureDigestAlgorithm::Sha512)),
        _ => None,
    }
}

fn verify_signature_digest_with_key(
    signature: &[u8],
    digest: &[u8],
    scheme: SignatureScheme,
    key: &SignatureKey,
) -> Option<bool> {
    match (scheme, key) {
        (SignatureScheme::RsaPkcs1(algorithm), SignatureKey::Rsa { modulus, exponent }) => {
            let digest_info = digest_info(algorithm, digest);
            rsa_pkcs1_verify(signature, modulus, exponent, &digest_info)
        }
        (SignatureScheme::Ecdsa(_), SignatureKey::P256 { coordinates }) => {
            ecdsa_p256_verify(signature, digest, coordinates)
        }
        _ => None,
    }
}

fn verify_signature_with_key(
    signature: &[u8],
    message: &[u8],
    algorithm_oid: &str,
    key: &SignatureKey,
) -> Option<bool> {
    let scheme = signature_scheme(algorithm_oid)?;
    let digest = digest_bytes(scheme.digest_algorithm(), message);
    verify_signature_digest_with_key(signature, &digest, scheme, key)
}

fn digest_info(algorithm: SignatureDigestAlgorithm, digest: &[u8]) -> Vec<u8> {
    let algorithm_identifier = der_encode(
        0x30,
        &[
            der_encode(0x06, digest_algorithm_oid(algorithm)),
            der_encode(0x05, &[]),
        ]
        .concat(),
    );
    der_encode(
        0x30,
        &[algorithm_identifier, der_encode(0x04, digest)].concat(),
    )
}

fn p256_hex(hex: &str) -> Vec<u8> {
    (0..hex.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("P-256 constant"))
        .collect()
}

fn p256_one() -> BigUint {
    BigUint::from_be_bytes(&[1])
}

struct P256Curve {
    p: BigUint,
    n: BigUint,
    b: BigUint,
    g: P256Jacobian,
}

#[derive(Clone)]
struct P256Jacobian {
    x: BigUint,
    y: BigUint,
    z: BigUint,
}

fn p256_infinity() -> P256Jacobian {
    P256Jacobian {
        x: BigUint::from_be_bytes(&[]),
        y: p256_one(),
        z: BigUint::from_be_bytes(&[]),
    }
}

fn p256_curve() -> P256Curve {
    let p = BigUint::from_be_bytes(&p256_hex(
        "ffffffff00000001000000000000000000000000ffffffffffffffffffffffff",
    ));
    let n = BigUint::from_be_bytes(&p256_hex(
        "ffffffff00000000ffffffffffffffffbce6faada7179e84f3b9cac2fc632551",
    ));
    let b = BigUint::from_be_bytes(&p256_hex(
        "5ac635d8aa3a93e7b3ebbd55769886bc651d06b0cc53b0f63bce3c3e27d2604b",
    ));
    let g = P256Jacobian {
        x: BigUint::from_be_bytes(&p256_hex(
            "6b17d1f2e12c4247f8bce6e563a440f277037d812deb33a0f4a13945d898c296",
        )),
        y: BigUint::from_be_bytes(&p256_hex(
            "4fe342e2fe1a7f9b8ee7eb4a7c0f9e162bce33576b315ececbb6406837bf51f5",
        )),
        z: p256_one(),
    };
    P256Curve { p, n, b, g }
}

fn p256_sub_mod(left: &BigUint, right: &BigUint, modulus: &BigUint) -> BigUint {
    if left.compare(right) == std::cmp::Ordering::Less {
        left.add(modulus).subtract(right)
    } else {
        left.subtract(right)
    }
}

fn p256_mul2(value: &BigUint, modulus: &BigUint) -> BigUint {
    add_mod(value, value, modulus)
}

fn p256_mul3(value: &BigUint, modulus: &BigUint) -> BigUint {
    add_mod(&p256_mul2(value, modulus), value, modulus)
}

fn p256_mul4(value: &BigUint, modulus: &BigUint) -> BigUint {
    let doubled = p256_mul2(value, modulus);
    p256_mul2(&doubled, modulus)
}

fn p256_mul8(value: &BigUint, modulus: &BigUint) -> BigUint {
    let doubled = p256_mul2(value, modulus);
    let quadrupled = p256_mul2(&doubled, modulus);
    p256_mul2(&quadrupled, modulus)
}

fn p256_on_curve(x: &BigUint, y: &BigUint, curve: &P256Curve) -> bool {
    let x2 = multiply_mod(x, x, &curve.p);
    let x3 = multiply_mod(&x2, x, &curve.p);
    let three_x = p256_mul3(x, &curve.p);
    let rhs = add_mod(&p256_sub_mod(&x3, &three_x, &curve.p), &curve.b, &curve.p);
    let y2 = multiply_mod(y, y, &curve.p);
    y2.compare(&rhs) == std::cmp::Ordering::Equal
}

fn p256_point_from_coordinates(coordinates: &[u8]) -> Option<(BigUint, BigUint)> {
    if coordinates.len() != 64 {
        return None;
    }
    let x = BigUint::from_be_bytes(&coordinates[..32]);
    let y = BigUint::from_be_bytes(&coordinates[32..]);
    let curve = p256_curve();
    if x.compare(&curve.p) != std::cmp::Ordering::Less
        || y.compare(&curve.p) != std::cmp::Ordering::Less
        || !p256_on_curve(&x, &y, &curve)
    {
        return None;
    }
    Some((x, y))
}

fn p256_double(point: &P256Jacobian, curve: &P256Curve) -> P256Jacobian {
    if point.z.is_zero() {
        return point.clone();
    }
    let delta = multiply_mod(&point.z, &point.z, &curve.p);
    let gamma = multiply_mod(&point.y, &point.y, &curve.p);
    let beta = multiply_mod(&point.x, &gamma, &curve.p);
    let x_minus_delta = p256_sub_mod(&point.x, &delta, &curve.p);
    let x_plus_delta = add_mod(&point.x, &delta, &curve.p);
    let alpha = p256_mul3(
        &multiply_mod(&x_minus_delta, &x_plus_delta, &curve.p),
        &curve.p,
    );
    let alpha2 = multiply_mod(&alpha, &alpha, &curve.p);
    let beta4 = p256_mul4(&beta, &curve.p);
    let beta8 = p256_mul8(&beta, &curve.p);
    let x3 = p256_sub_mod(&alpha2, &beta8, &curve.p);
    let y_plus_z = add_mod(&point.y, &point.z, &curve.p);
    let y_plus_z2 = multiply_mod(&y_plus_z, &y_plus_z, &curve.p);
    let z3 = p256_sub_mod(
        &p256_sub_mod(&y_plus_z2, &gamma, &curve.p),
        &delta,
        &curve.p,
    );
    let gamma2 = multiply_mod(&gamma, &gamma, &curve.p);
    let gamma2_8 = p256_mul8(&gamma2, &curve.p);
    let four_beta_minus_x3 = p256_sub_mod(&beta4, &x3, &curve.p);
    let y3 = p256_sub_mod(
        &multiply_mod(&alpha, &four_beta_minus_x3, &curve.p),
        &gamma2_8,
        &curve.p,
    );
    P256Jacobian {
        x: x3,
        y: y3,
        z: z3,
    }
}

fn p256_add_points(left: &P256Jacobian, right: &P256Jacobian, curve: &P256Curve) -> P256Jacobian {
    if left.z.is_zero() {
        return right.clone();
    }
    if right.z.is_zero() {
        return left.clone();
    }
    let z1z1 = multiply_mod(&left.z, &left.z, &curve.p);
    let z2z2 = multiply_mod(&right.z, &right.z, &curve.p);
    let u1 = multiply_mod(&left.x, &z2z2, &curve.p);
    let u2 = multiply_mod(&right.x, &z1z1, &curve.p);
    let s1 = multiply_mod(&left.y, &multiply_mod(&right.z, &z2z2, &curve.p), &curve.p);
    let s2 = multiply_mod(&right.y, &multiply_mod(&left.z, &z1z1, &curve.p), &curve.p);
    if u1.compare(&u2) == std::cmp::Ordering::Equal {
        if s1.compare(&s2) == std::cmp::Ordering::Equal {
            return p256_double(left, curve);
        }
        return p256_infinity();
    }
    let h = p256_sub_mod(&u2, &u1, &curve.p);
    let h2 = p256_mul2(&h, &curve.p);
    let i = multiply_mod(&h2, &h2, &curve.p);
    let j = multiply_mod(&h, &i, &curve.p);
    let v = multiply_mod(&u1, &i, &curve.p);
    let s_diff = p256_sub_mod(&s2, &s1, &curve.p);
    let r = p256_mul2(&s_diff, &curve.p);
    let r2 = multiply_mod(&r, &r, &curve.p);
    let v2 = p256_mul2(&v, &curve.p);
    let x3 = p256_sub_mod(&p256_sub_mod(&r2, &j, &curve.p), &v2, &curve.p);
    let v_minus_x3 = p256_sub_mod(&v, &x3, &curve.p);
    let r_v = multiply_mod(&r, &v_minus_x3, &curve.p);
    let s1_j = multiply_mod(&s1, &j, &curve.p);
    let s1_j2 = p256_mul2(&s1_j, &curve.p);
    let y3 = p256_sub_mod(&r_v, &s1_j2, &curve.p);
    let z_sum = add_mod(&left.z, &right.z, &curve.p);
    let z_sum2 = multiply_mod(&z_sum, &z_sum, &curve.p);
    let z_diff = p256_sub_mod(&p256_sub_mod(&z_sum2, &z1z1, &curve.p), &z2z2, &curve.p);
    let z3 = multiply_mod(&z_diff, &h, &curve.p);
    P256Jacobian {
        x: x3,
        y: y3,
        z: z3,
    }
}

fn p256_double_scalar_mul(
    first_scalar: &BigUint,
    first_point: &P256Jacobian,
    second_scalar: &BigUint,
    second_point: &P256Jacobian,
    curve: &P256Curve,
) -> P256Jacobian {
    let first_bytes = first_scalar.to_be_bytes_len(32);
    let second_bytes = second_scalar.to_be_bytes_len(32);
    let combined = p256_add_points(first_point, second_point, curve);
    let mut result = p256_infinity();
    for index in 0..32 {
        for bit in (0..8).rev() {
            result = p256_double(&result, curve);
            let first = (first_bytes[index] >> bit) & 1;
            let second = (second_bytes[index] >> bit) & 1;
            match (first, second) {
                (1, 1) => result = p256_add_points(&result, &combined, curve),
                (1, 0) => result = p256_add_points(&result, first_point, curve),
                (0, 1) => result = p256_add_points(&result, second_point, curve),
                _ => {}
            }
        }
    }
    result
}

fn ecdsa_signature_components(signature: &[u8]) -> Option<(BigUint, BigUint)> {
    let mut position = 0usize;
    let (tag, content) = der_tlv(signature, &mut position)?;
    if tag != 0x30 || position != signature.len() {
        return None;
    }
    let fields = der_children(content)?;
    let (r_tag, r) = fields.first()?;
    let (s_tag, s) = fields.get(1)?;
    if *r_tag != 0x02
        || *s_tag != 0x02
        || fields.len() != 2
        || r.first().is_some_and(|byte| byte & 0x80 != 0)
        || s.first().is_some_and(|byte| byte & 0x80 != 0)
    {
        return None;
    }
    let r = trim_integer(r);
    let s = trim_integer(s);
    if r.is_empty() || s.is_empty() || r.len() > 32 || s.len() > 32 {
        return None;
    }
    let r = BigUint::from_be_bytes(r);
    let s = BigUint::from_be_bytes(s);
    if r.is_zero() || s.is_zero() {
        return None;
    }
    Some((r, s))
}

fn ecdsa_p256_verify(signature: &[u8], digest: &[u8], public_key: &[u8]) -> Option<bool> {
    let (public_x, public_y) = p256_point_from_coordinates(public_key)?;
    let (r, s) = ecdsa_signature_components(signature)?;
    let curve = p256_curve();
    if r.compare(&curve.n) != std::cmp::Ordering::Less
        || s.compare(&curve.n) != std::cmp::Ordering::Less
    {
        return Some(false);
    }
    let mut digest_bytes = [0u8; 32];
    if digest.len() >= 32 {
        digest_bytes.copy_from_slice(&digest[..32]);
    } else {
        digest_bytes[32 - digest.len()..].copy_from_slice(digest);
    }
    let z = BigUint::from_be_bytes(&digest_bytes);
    let z = if z.compare(&curve.n) == std::cmp::Ordering::Less {
        z
    } else {
        z.subtract(&curve.n)
    };
    let two = BigUint::from_be_bytes(&[2]);
    let w = pow_mod(&s, &curve.n.subtract(&two), &curve.n)?;
    let u1 = multiply_mod(&z, &w, &curve.n);
    let u2 = multiply_mod(&r, &w, &curve.n);
    let public_point = P256Jacobian {
        x: public_x,
        y: public_y,
        z: p256_one(),
    };
    let sum = p256_double_scalar_mul(&u1, &curve.g, &u2, &public_point, &curve);
    if sum.z.is_zero() {
        return Some(false);
    }
    let z_inv = pow_mod(&sum.z, &curve.p.subtract(&two), &curve.p)?;
    let z_inv2 = multiply_mod(&z_inv, &z_inv, &curve.p);
    let affine_x = multiply_mod(&sum.x, &z_inv2, &curve.p);
    let affine_x = if affine_x.compare(&curve.n) == std::cmp::Ordering::Less {
        affine_x
    } else {
        affine_x.subtract(&curve.n)
    };
    Some(affine_x.compare(&r) == std::cmp::Ordering::Equal)
}

fn signature_byte_ranges(
    raw: &[u8],
    byte_range: Option<[i64; 4]>,
) -> Option<((usize, usize), (usize, usize))> {
    let [first_offset, first_length, second_offset, second_length] = byte_range?;
    let first_offset = usize::try_from(first_offset).ok()?;
    let first_length = usize::try_from(first_length).ok()?;
    let second_offset = usize::try_from(second_offset).ok()?;
    let second_length = usize::try_from(second_length).ok()?;
    let first_end = first_offset.checked_add(first_length)?;
    let second_end = second_offset.checked_add(second_length)?;
    if first_end > raw.len() || second_end > raw.len() || first_end > second_offset {
        return None;
    }
    Some(((first_offset, first_length), (second_offset, second_length)))
}

fn digest_byte_ranges_with(
    algorithm: SignatureDigestAlgorithm,
    raw: &[u8],
    first: (usize, usize),
    second: (usize, usize),
) -> Vec<u8> {
    match algorithm {
        SignatureDigestAlgorithm::Sha1 => digest_byte_ranges::<sha1::Sha1>(raw, first, second),
        SignatureDigestAlgorithm::Sha224 => digest_byte_ranges::<sha2::Sha224>(raw, first, second),
        SignatureDigestAlgorithm::Sha256 => digest_byte_ranges::<sha2::Sha256>(raw, first, second),
        SignatureDigestAlgorithm::Sha384 => digest_byte_ranges::<sha2::Sha384>(raw, first, second),
        SignatureDigestAlgorithm::Sha512 => digest_byte_ranges::<sha2::Sha512>(raw, first, second),
    }
}

fn cms_signature_valid_with_key(
    contents: &[u8],
    raw: &[u8],
    byte_range: Option<[i64; 4]>,
    key: &SignatureKey,
) -> Option<bool> {
    let mut position = 0usize;
    let (tag, content) = der_tlv(contents, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let content_info = der_children(content)?;
    let content_type = content_info.first()?;
    if content_type.0 != 0x06
        || content_type.1 != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]
    {
        return None;
    }
    let explicit = content_info.iter().find(|(tag, _)| *tag == 0xa0)?.1;
    let mut signed_position = 0usize;
    let (tag, signed_data) = der_tlv(explicit, &mut signed_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_infos = der_children(signed_data)?
        .into_iter()
        .rev()
        .find(|(tag, _)| *tag == 0x31)?
        .1;
    let mut signer_position = 0usize;
    let (tag, signer_info) = der_tlv(signer_infos, &mut signer_position)?;
    if tag != 0x30 {
        return None;
    }
    let signer_fields = der_children(signer_info)?;
    let (digest_tag, digest_algorithm) = signer_fields.get(2)?;
    if *digest_tag != 0x30 {
        return None;
    }
    let digest_algorithm = der_children(digest_algorithm)?;
    let (oid_tag, digest_oid) = digest_algorithm.first()?;
    if *oid_tag != 0x06 {
        return None;
    }
    let algorithm = digest_algorithm_from_oid(digest_oid)?;
    let signed_attributes = signer_fields
        .iter()
        .skip(3)
        .find(|(tag, _)| *tag == 0xa0)
        .map(|(_, value)| value);
    let (signature_algorithm_index, (_, signature_algorithm)) = signer_fields
        .iter()
        .enumerate()
        .skip(3)
        .find(|(_, (tag, _))| *tag == 0x30)?;
    let signature_algorithm = der_algorithm_oid(signature_algorithm)?;
    let scheme = if signature_algorithm == "1.2.840.113549.1.1.1" {
        SignatureScheme::RsaPkcs1(algorithm)
    } else {
        let scheme = signature_scheme(&signature_algorithm)?;
        if scheme.digest_algorithm() != algorithm {
            return None;
        }
        scheme
    };
    let (signature_tag, signature) = signer_fields
        .iter()
        .skip(signature_algorithm_index + 1)
        .find(|(tag, _)| *tag == 0x04)?;
    if *signature_tag != 0x04 {
        return None;
    }
    let digest = if let Some(signed_attributes) = signed_attributes {
        if let Some(byte_range) = byte_range {
            let (attribute_algorithm, expected_content_digest) = match cms_message_digest(contents)
            {
                Some(value) => value,
                None => return Some(false),
            };
            if attribute_algorithm != algorithm {
                return Some(false);
            }
            let Some((first, second)) = signature_byte_ranges(raw, Some(byte_range)) else {
                return Some(false);
            };
            let actual_content_digest = digest_byte_ranges_with(algorithm, raw, first, second);
            if actual_content_digest != expected_content_digest {
                return Some(false);
            }
        }
        let signed_attributes = der_encode(0x31, signed_attributes);
        digest_bytes(algorithm, &signed_attributes)
    } else {
        let (first, second) = signature_byte_ranges(raw, byte_range)?;
        digest_byte_ranges_with(algorithm, raw, first, second)
    };
    verify_signature_digest_with_key(signature, &digest, scheme, key)
}

#[cfg(test)]
fn cms_signature_valid(
    contents: &[u8],
    raw: &[u8],
    byte_range: Option<[i64; 4]>,
    modulus: &[u8],
    exponent: &[u8],
) -> Option<bool> {
    cms_signature_valid_with_key(
        contents,
        raw,
        byte_range,
        &SignatureKey::Rsa {
            modulus: modulus.to_vec(),
            exponent: exponent.to_vec(),
        },
    )
}

struct ParsedCrl {
    issuer: Vec<u8>,
    this_update: Option<DateTime>,
    next_update: Option<DateTime>,
    revoked_serials: Vec<Vec<u8>>,
    tbs_der: Vec<u8>,
    signature_algorithm: Option<String>,
    signature: Option<Vec<u8>>,
}

fn parse_crl_content(content: &[u8]) -> Option<ParsedCrl> {
    let fields = der_children(content)?;
    let (tbs_tag, tbs_certificate_list) = fields.first()?;
    if *tbs_tag != 0x30 {
        return None;
    }
    let tbs_fields = der_children(tbs_certificate_list)?;
    let base = if tbs_fields.first().is_some_and(|(tag, _)| *tag == 0xa0) {
        1
    } else {
        0
    };
    let (issuer_tag, issuer) = tbs_fields.get(base + 1)?;
    if *issuer_tag != 0x30 {
        return None;
    }
    let mut index = base + 2;
    let mut this_update = None;
    let mut next_update = None;
    let mut revoked_serials = Vec::new();
    if let Some((tag, value)) = tbs_fields.get(index) {
        this_update = certificate_time(*tag, value);
        index += 1;
    }
    if let Some((tag, value)) = tbs_fields.get(index)
        && matches!(*tag, 0x17 | 0x18)
    {
        next_update = certificate_time(*tag, value);
        index += 1;
    }
    if let Some((tag, list)) = tbs_fields.get(index)
        && *tag == 0x30
        && let Some(entries) = der_children(list)
    {
        for (entry_tag, entry) in entries {
            if entry_tag != 0x30 {
                continue;
            }
            if let Some(entry_fields) = der_children(entry)
                && let Some((serial_tag, serial)) = entry_fields.first()
                && *serial_tag == 0x02
            {
                revoked_serials.push(trim_integer(serial).to_vec());
            }
        }
    }
    let signature_algorithm = fields
        .get(1)
        .filter(|(tag, _)| *tag == 0x30)
        .and_then(|(_, algorithm)| der_algorithm_oid(algorithm));
    let signature = fields
        .get(2)
        .filter(|(tag, _)| *tag == 0x03)
        .and_then(|(_, bit_string)| bit_string.get(1..).map(|value| value.to_vec()));
    Some(ParsedCrl {
        issuer: issuer.to_vec(),
        this_update,
        next_update,
        revoked_serials,
        tbs_der: der_encode(0x30, tbs_certificate_list),
        signature_algorithm,
        signature,
    })
}

fn parse_crl_streams(streams: &[Vec<u8>]) -> Vec<ParsedCrl> {
    let mut parsed = Vec::new();
    for stream in streams {
        let mut position = 0usize;
        while position < stream.len() {
            let Some((tag, crl)) = der_tlv(stream, &mut position) else {
                break;
            };
            if tag == 0x30
                && let Some(crl) = parse_crl_content(crl)
            {
                parsed.push(crl);
            }
        }
    }
    parsed
}

fn verify_crl_signature(crl: &ParsedCrl, issuer: &ParsedCertificate) -> Option<bool> {
    let key = signature_public_key(
        issuer.rsa_modulus.as_deref(),
        issuer.rsa_exponent.as_deref(),
        issuer.p256_public_key.as_deref(),
    )?;
    verify_signature_with_key(
        crl.signature.as_deref()?,
        &crl.tbs_der,
        crl.signature_algorithm.as_deref()?,
        &key,
    )
}

fn signature_crl_valid(
    contents: &[u8],
    extra_certificates: &[ParsedCertificate],
    crls: &[ParsedCrl],
    at: Option<DateTime>,
) -> Option<bool> {
    let mut certificates = cms_certificates(contents)?;
    certificates.extend(extra_certificates.iter().cloned());
    let sid = cms_signer_identifier(contents);
    let mut current = signer_certificate_index(&certificates, &sid)?;
    let at = at?;
    let stamp = datetime_to_utc_seconds(at);
    let mut valid_crl = false;
    for _ in 0..=certificates.len() {
        let certificate = certificates.get(current)?;
        if certificate.issuer == certificate.subject {
            break;
        }
        for crl in crls {
            if crl.issuer != certificate.issuer {
                continue;
            }
            let signature_valid = certificates
                .iter()
                .filter(|candidate| candidate.subject == crl.issuer)
                .any(|issuer| verify_crl_signature(crl, issuer) == Some(true));
            if !signature_valid {
                continue;
            }
            if crl
                .this_update
                .is_some_and(|start| stamp < datetime_to_utc_seconds(start))
                || crl
                    .next_update
                    .is_some_and(|end| stamp > datetime_to_utc_seconds(end))
            {
                continue;
            }
            valid_crl = true;
            if crl.revoked_serials.contains(&certificate.serial) {
                return Some(false);
            }
        }
        let issuer_index = certificates
            .iter()
            .position(|candidate| candidate.subject == certificate.issuer)?;
        if issuer_index == current {
            break;
        }
        current = issuer_index;
    }
    valid_crl.then_some(true)
}

struct ParsedOcsp {
    produced_at: Option<DateTime>,
    statuses: Vec<OcspStatus>,
    tbs_der: Vec<u8>,
    signature_algorithm: Option<String>,
    signature: Option<Vec<u8>>,
    certificates: Vec<Vec<u8>>,
}

struct OcspStatus {
    serial: Vec<u8>,
    status: u8,
    this_update: Option<DateTime>,
    next_update: Option<DateTime>,
    hash_algorithm: Option<SignatureDigestAlgorithm>,
    issuer_name_hash: Vec<u8>,
    issuer_key_hash: Vec<u8>,
}

fn parse_ocsp_content(content: &[u8]) -> Option<ParsedOcsp> {
    let fields = der_children(content)?;
    let (status_tag, status) = fields.first()?;
    if *status_tag != 0x0a || *status != &[0u8][..] {
        return None;
    }
    let response_bytes_field = fields
        .iter()
        .find(|(tag, _)| *tag == 0xa0)
        .map(|(_, value)| *value)?;
    let mut response_position = 0usize;
    let (response_tag, response_bytes) = der_tlv(response_bytes_field, &mut response_position)?;
    if response_tag != 0x30 {
        return None;
    }
    let response_fields = der_children(response_bytes)?;
    let (type_tag, response_type) = response_fields.first()?;
    let (octet_tag, basic_bytes) = response_fields.get(1)?;
    if *type_tag != 0x06
        || *octet_tag != 0x04
        || *response_type != [0x2b, 0x06, 0x01, 0x05, 0x05, 0x07, 0x30, 0x01, 0x01]
    {
        return None;
    }
    let mut basic_position = 0usize;
    let (basic_tag, basic) = der_tlv(basic_bytes, &mut basic_position)?;
    if basic_tag != 0x30 {
        return None;
    }
    let basic_fields = der_children(basic)?;
    let (tbs_tag, tbs) = basic_fields.first()?;
    if *tbs_tag != 0x30 {
        return None;
    }
    let signature_algorithm = basic_fields
        .get(1)
        .filter(|(tag, _)| *tag == 0x30)
        .and_then(|(_, algorithm)| der_algorithm_oid(algorithm));
    let signature = basic_fields
        .get(2)
        .filter(|(tag, _)| *tag == 0x03)
        .and_then(|(_, bit_string)| bit_string.get(1..).map(|value| value.to_vec()));
    let certificates = basic_fields
        .get(3)
        .filter(|(tag, _)| *tag == 0xa0)
        .and_then(|(_, explicit)| {
            let mut position = 0usize;
            let (tag, sequence) = der_tlv(explicit, &mut position)?;
            if tag != 0x30 {
                return None;
            }
            let mut certificates = Vec::new();
            for (tag, certificate) in der_children(sequence)? {
                if tag == 0x30 {
                    certificates.push(der_encode(0x30, certificate));
                }
            }
            Some(certificates)
        })
        .unwrap_or_default();
    let tbs_fields = der_children(tbs)?;
    let mut index = 0usize;
    if tbs_fields.first().is_some_and(|(tag, _)| *tag == 0xa0) {
        index += 1;
    }
    if !tbs_fields
        .get(index)
        .is_some_and(|(tag, _)| matches!(*tag, 0xa1 | 0xa2))
    {
        return None;
    }
    index += 1;
    let produced_at = tbs_fields
        .get(index)
        .and_then(|(tag, value)| certificate_time(*tag, value));
    index += 1;
    let (responses_tag, responses) = tbs_fields.get(index)?;
    if *responses_tag != 0x30 {
        return None;
    }
    let mut statuses = Vec::new();
    for (entry_tag, entry) in der_children(responses)? {
        if entry_tag != 0x30 {
            continue;
        }
        let entry_fields = der_children(entry)?;
        let Some((cert_id_tag, cert_id)) = entry_fields.first() else {
            continue;
        };
        if *cert_id_tag != 0x30 {
            continue;
        }
        let Some(cert_id_fields) = der_children(cert_id) else {
            continue;
        };
        let Some(serial) = cert_id_fields
            .get(3)
            .filter(|(tag, _)| *tag == 0x02)
            .map(|(_, serial)| trim_integer(serial).to_vec())
        else {
            continue;
        };
        let hash_algorithm = cert_id_fields
            .first()
            .filter(|(tag, _)| *tag == 0x30)
            .and_then(|(_, algorithm)| {
                let mut algorithm_position = 0usize;
                let (tag, oid) = der_tlv(algorithm, &mut algorithm_position)?;
                if tag != 0x06 {
                    return None;
                }
                digest_algorithm_from_oid(oid)
            });
        let issuer_name_hash = cert_id_fields
            .get(1)
            .filter(|(tag, _)| *tag == 0x04)
            .map(|(_, value)| value.to_vec())
            .unwrap_or_default();
        let issuer_key_hash = cert_id_fields
            .get(2)
            .filter(|(tag, _)| *tag == 0x04)
            .map(|(_, value)| value.to_vec())
            .unwrap_or_default();
        let Some((status_tag, _)) = entry_fields.get(1) else {
            continue;
        };
        let status = match *status_tag {
            0x80 => 0u8,
            0xa1 => 1u8,
            0x82 => 2u8,
            _ => continue,
        };
        let this_update = entry_fields
            .get(2)
            .and_then(|(tag, value)| certificate_time(*tag, value));
        let next_update = entry_fields
            .get(3)
            .filter(|(tag, _)| *tag == 0xa0)
            .and_then(|(_, explicit)| {
                let mut position = 0usize;
                let (tag, value) = der_tlv(explicit, &mut position)?;
                certificate_time(tag, value)
            });
        statuses.push(OcspStatus {
            serial,
            status,
            this_update,
            next_update,
            hash_algorithm,
            issuer_name_hash,
            issuer_key_hash,
        });
    }
    Some(ParsedOcsp {
        produced_at,
        statuses,
        tbs_der: der_encode(0x30, tbs),
        signature_algorithm,
        signature,
        certificates,
    })
}

fn parse_ocsp_streams(streams: &[Vec<u8>]) -> Vec<ParsedOcsp> {
    let mut parsed = Vec::new();
    for stream in streams {
        let mut position = 0usize;
        while position < stream.len() {
            let Some((tag, ocsp)) = der_tlv(stream, &mut position) else {
                break;
            };
            if tag == 0x30
                && let Some(ocsp) = parse_ocsp_content(ocsp)
            {
                parsed.push(ocsp);
            }
        }
    }
    parsed
}

fn verify_ocsp_signature(ocsp: &ParsedOcsp, certificate: &ParsedCertificate) -> Option<bool> {
    let key = signature_public_key(
        certificate.rsa_modulus.as_deref(),
        certificate.rsa_exponent.as_deref(),
        certificate.p256_public_key.as_deref(),
    )?;
    verify_signature_with_key(
        ocsp.signature.as_deref()?,
        &ocsp.tbs_der,
        ocsp.signature_algorithm.as_deref()?,
        &key,
    )
}

fn signature_ocsp_valid(
    contents: &[u8],
    extra_certificates: &[ParsedCertificate],
    ocsps: &[ParsedOcsp],
    at: Option<DateTime>,
) -> Option<bool> {
    let mut certificates = cms_certificates(contents)?;
    certificates.extend(extra_certificates.iter().cloned());
    let sid = cms_signer_identifier(contents);
    let signer = certificates.get(signer_certificate_index(&certificates, &sid)?)?;
    let at = at?;
    let stamp = datetime_to_utc_seconds(at);
    let issuer = certificates
        .iter()
        .find(|candidate| candidate.subject == signer.issuer)?;
    for ocsp in ocsps {
        let responders = parse_certificate_streams(&ocsp.certificates);
        let signature_valid = responders
            .iter()
            .chain(certificates.iter())
            .any(|candidate| {
                if candidate.der == signer.der {
                    return false;
                }
                let authorized = candidate.der == issuer.der
                    || verify_certificate_signature(candidate, issuer) == Some(true);
                authorized && verify_ocsp_signature(ocsp, candidate) == Some(true)
            });
        if !signature_valid {
            continue;
        }
        if ocsp.produced_at.is_some_and(|produced| {
            datetime_to_utc_seconds(produced) > datetime_to_utc_seconds(at) + 86_400
        }) {
            continue;
        }
        for status in &ocsp.statuses {
            if status.serial != signer.serial {
                continue;
            }
            let Some(algorithm) = status.hash_algorithm else {
                continue;
            };
            if digest_bytes(algorithm, &der_encode(0x30, &signer.issuer)) != status.issuer_name_hash
            {
                continue;
            }
            if digest_bytes(algorithm, &issuer.public_key_bits) != status.issuer_key_hash {
                continue;
            }
            if status
                .this_update
                .is_some_and(|start| stamp < datetime_to_utc_seconds(start))
                || status
                    .next_update
                    .is_some_and(|end| stamp > datetime_to_utc_seconds(end))
            {
                continue;
            }
            return match status.status {
                0 => Some(true),
                1 => Some(false),
                _ => None,
            };
        }
    }
    None
}

fn parse_certificate_summary(der: &[u8]) -> Option<DssCertificateInfo> {
    let mut position = 0usize;
    let (tag, content) = der_tlv(der, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let certificate_fields = der_children(content)?;
    let (tbs_tag, tbs_certificate) = certificate_fields.first()?;
    if *tbs_tag != 0x30 {
        return None;
    }
    let tbs_fields = der_children(tbs_certificate)?;
    let base = if tbs_fields.first().is_some_and(|(tag, _)| *tag == 0xa0) {
        1
    } else {
        0
    };
    let (serial_tag, serial) = tbs_fields.get(base)?;
    let (issuer_tag, issuer) = tbs_fields.get(base + 2)?;
    let (subject_tag, subject) = tbs_fields.get(base + 4)?;
    if *serial_tag != 0x02 || *issuer_tag != 0x30 || *subject_tag != 0x30 {
        return None;
    }
    let mut not_before = None;
    let mut not_after = None;
    if let Some((validity_tag, validity)) = tbs_fields.get(base + 3)
        && *validity_tag == 0x30
        && let Some(validity_fields) = der_children(validity)
    {
        if let Some((tag, value)) = validity_fields.first() {
            not_before = certificate_time(*tag, value);
        }
        if let Some((tag, value)) = validity_fields.get(1) {
            not_after = certificate_time(*tag, value);
        }
    }
    Some(DssCertificateInfo {
        subject_common_name: der_common_name(subject),
        issuer_common_name: der_common_name(issuer),
        serial_number: certificate_serial_number(serial),
        not_before,
        not_after,
    })
}

#[derive(Clone)]
struct ParsedCertificate {
    #[allow(dead_code)]
    der: Vec<u8>,
    issuer: Vec<u8>,
    issuer_common_name: Option<String>,
    subject: Vec<u8>,
    subject_common_name: Option<String>,
    public_key_algorithm: Option<String>,
    public_key_bits: Vec<u8>,
    serial: Vec<u8>,
    subject_key_identifier: Option<Vec<u8>>,
    rsa_modulus: Option<Vec<u8>>,
    rsa_exponent: Option<Vec<u8>>,
    p256_public_key: Option<Vec<u8>>,
    tbs_der: Vec<u8>,
    signature_algorithm: Option<String>,
    signature: Option<Vec<u8>>,
    not_before: Option<DateTime>,
    not_after: Option<DateTime>,
}

fn cms_certificates(contents: &[u8]) -> Option<Vec<ParsedCertificate>> {
    let mut position = 0usize;
    let (tag, content) = der_tlv(contents, &mut position)?;
    if tag != 0x30 {
        return None;
    }
    let content_info = der_children(content)?;
    let content_type = content_info.first()?;
    if content_type.0 != 0x06
        || content_type.1 != [0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02]
    {
        return None;
    }
    let explicit = content_info.iter().find(|(tag, _)| *tag == 0xa0)?.1;
    let mut signed_position = 0usize;
    let (tag, signed_data) = der_tlv(explicit, &mut signed_position)?;
    if tag != 0x30 {
        return None;
    }
    let certificates = der_children(signed_data)?
        .into_iter()
        .find(|(tag, _)| *tag == 0xa0)?
        .1;
    let mut parsed = Vec::new();
    let mut certificate_position = 0usize;
    while certificate_position < certificates.len() {
        let (tag, certificate) = der_tlv(certificates, &mut certificate_position)?;
        if tag != 0x30 {
            continue;
        }
        let certificate_fields = der_children(certificate)?;
        let Some((tbs_tag, tbs_certificate)) = certificate_fields.first() else {
            continue;
        };
        if *tbs_tag != 0x30 {
            continue;
        }
        let tbs_fields = der_children(tbs_certificate)?;
        let base = if tbs_fields.first().is_some_and(|(tag, _)| *tag == 0xa0) {
            1
        } else {
            0
        };
        let Some((serial_tag, serial)) = tbs_fields.get(base) else {
            continue;
        };
        let Some((issuer_tag, issuer)) = tbs_fields.get(base + 2) else {
            continue;
        };
        let Some((subject_tag, subject)) = tbs_fields.get(base + 4) else {
            continue;
        };
        if *serial_tag != 0x02 || *issuer_tag != 0x30 || *subject_tag != 0x30 {
            continue;
        }
        let key_info = tbs_fields
            .get(base + 5)
            .filter(|(tag, _)| *tag == 0x30)
            .map(|(_, key_info)| *key_info);
        let rsa_key = key_info.and_then(rsa_public_key_from_spki);
        let p256_public_key = key_info.and_then(ecdsa_p256_public_key_from_spki);
        let (rsa_modulus, rsa_exponent) = match rsa_key {
            Some((modulus, exponent)) => (Some(modulus), Some(exponent)),
            None => (None, None),
        };
        let public_key_algorithm = key_info.and_then(|key_info| {
            let mut key_position = 0usize;
            let (tag, algorithm) = der_tlv(key_info, &mut key_position)?;
            if tag != 0x30 {
                return None;
            }
            der_algorithm_oid(algorithm)
        });
        let public_key_bits = key_info.and_then(spki_public_key_bits).unwrap_or_default();
        let mut not_before = None;
        let mut not_after = None;
        if let Some((validity_tag, validity)) = tbs_fields.get(base + 3)
            && *validity_tag == 0x30
            && let Some(validity_fields) = der_children(validity)
        {
            if let Some((tag, value)) = validity_fields.first() {
                not_before = certificate_time(*tag, value);
            }
            if let Some((tag, value)) = validity_fields.get(1) {
                not_after = certificate_time(*tag, value);
            }
        }
        let signature_algorithm = certificate_fields
            .get(1)
            .filter(|(tag, _)| *tag == 0x30)
            .and_then(|(_, algorithm)| der_algorithm_oid(algorithm));
        let signature = certificate_fields
            .get(2)
            .filter(|(tag, _)| *tag == 0x03)
            .and_then(|(_, bit_string)| bit_string.get(1..).map(|value| value.to_vec()));
        parsed.push(ParsedCertificate {
            der: der_encode(0x30, certificate),
            issuer: issuer.to_vec(),
            issuer_common_name: der_common_name(issuer),
            subject: subject.to_vec(),
            subject_common_name: der_common_name(subject),
            public_key_algorithm,
            public_key_bits,
            serial: trim_integer(serial).to_vec(),
            subject_key_identifier: certificate_subject_key_identifier(&tbs_fields),
            rsa_modulus,
            rsa_exponent,
            p256_public_key,
            tbs_der: der_encode(0x30, tbs_certificate),
            signature_algorithm,
            signature,
            not_before,
            not_after,
        });
    }
    Some(parsed)
}

fn parse_certificate_content(certificate: &[u8]) -> Option<ParsedCertificate> {
    let certificate_fields = der_children(certificate)?;
    let (tbs_tag, tbs_certificate) = certificate_fields.first()?;
    if *tbs_tag != 0x30 {
        return None;
    }
    let tbs_fields = der_children(tbs_certificate)?;
    let base = if tbs_fields.first().is_some_and(|(tag, _)| *tag == 0xa0) {
        1
    } else {
        0
    };
    let (serial_tag, serial) = tbs_fields.get(base)?;
    let (issuer_tag, issuer) = tbs_fields.get(base + 2)?;
    let (subject_tag, subject) = tbs_fields.get(base + 4)?;
    if *serial_tag != 0x02 || *issuer_tag != 0x30 || *subject_tag != 0x30 {
        return None;
    }
    let key_info = tbs_fields
        .get(base + 5)
        .filter(|(tag, _)| *tag == 0x30)
        .map(|(_, key_info)| *key_info);
    let rsa_key = key_info.and_then(rsa_public_key_from_spki);
    let p256_public_key = key_info.and_then(ecdsa_p256_public_key_from_spki);
    let (rsa_modulus, rsa_exponent) = match rsa_key {
        Some((modulus, exponent)) => (Some(modulus), Some(exponent)),
        None => (None, None),
    };
    let public_key_algorithm = key_info.and_then(|key_info| {
        let mut key_position = 0usize;
        let (tag, algorithm) = der_tlv(key_info, &mut key_position)?;
        if tag != 0x30 {
            return None;
        }
        der_algorithm_oid(algorithm)
    });
    let public_key_bits = key_info.and_then(spki_public_key_bits).unwrap_or_default();
    let mut not_before = None;
    let mut not_after = None;
    if let Some((validity_tag, validity)) = tbs_fields.get(base + 3)
        && *validity_tag == 0x30
        && let Some(validity_fields) = der_children(validity)
    {
        if let Some((tag, value)) = validity_fields.first() {
            not_before = certificate_time(*tag, value);
        }
        if let Some((tag, value)) = validity_fields.get(1) {
            not_after = certificate_time(*tag, value);
        }
    }
    let signature_algorithm = certificate_fields
        .get(1)
        .filter(|(tag, _)| *tag == 0x30)
        .and_then(|(_, algorithm)| der_algorithm_oid(algorithm));
    let signature = certificate_fields
        .get(2)
        .filter(|(tag, _)| *tag == 0x03)
        .and_then(|(_, bit_string)| bit_string.get(1..).map(|value| value.to_vec()));
    Some(ParsedCertificate {
        der: der_encode(0x30, certificate),
        issuer: issuer.to_vec(),
        issuer_common_name: der_common_name(issuer),
        subject: subject.to_vec(),
        subject_common_name: der_common_name(subject),
        public_key_algorithm,
        public_key_bits,
        serial: trim_integer(serial).to_vec(),
        subject_key_identifier: certificate_subject_key_identifier(&tbs_fields),
        rsa_modulus,
        rsa_exponent,
        p256_public_key,
        tbs_der: der_encode(0x30, tbs_certificate),
        signature_algorithm,
        signature,
        not_before,
        not_after,
    })
}

fn parse_certificate_streams(streams: &[Vec<u8>]) -> Vec<ParsedCertificate> {
    let mut parsed = Vec::new();
    for stream in streams {
        let mut position = 0usize;
        while position < stream.len() {
            let Some((tag, certificate)) = der_tlv(stream, &mut position) else {
                break;
            };
            if tag == 0x30
                && let Some(certificate) = parse_certificate_content(certificate)
            {
                parsed.push(certificate);
            }
        }
    }
    parsed
}

fn verify_certificate_signature(
    certificate: &ParsedCertificate,
    issuer: &ParsedCertificate,
) -> Option<bool> {
    let key = signature_public_key(
        issuer.rsa_modulus.as_deref(),
        issuer.rsa_exponent.as_deref(),
        issuer.p256_public_key.as_deref(),
    )?;
    verify_signature_with_key(
        certificate.signature.as_deref()?,
        &certificate.tbs_der,
        certificate.signature_algorithm.as_deref()?,
        &key,
    )
}

fn datetime_to_utc_seconds(time: DateTime) -> i64 {
    let year = if time.month <= 2 {
        i64::from(time.year) - 1
    } else {
        i64::from(time.year)
    };
    let month = if time.month <= 2 {
        i64::from(time.month) + 12
    } else {
        i64::from(time.month)
    };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let day_of_year = (153 * (month - 3) + 2) / 5 + i64::from(time.day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    days * 86_400
        + i64::from(time.hour) * 3_600
        + i64::from(time.minute) * 60
        + i64::from(time.second)
        - i64::from(time.utc_offset_minutes) * 60
}

fn signer_certificate_index(
    certificates: &[ParsedCertificate],
    sid: &Option<SignerIdentifier>,
) -> Option<usize> {
    match sid {
        Some(SignerIdentifier::IssuerSerial(issuer, serial)) => certificates
            .iter()
            .position(|certificate| certificate.issuer == *issuer && certificate.serial == *serial)
            .or(Some(0)),
        Some(SignerIdentifier::SubjectKey(key)) => certificates
            .iter()
            .position(|certificate| {
                certificate.subject_key_identifier.as_deref() == Some(key.as_slice())
            })
            .or(Some(0)),
        None => Some(0),
    }
}

fn cms_certificate_chain_valid(
    contents: &[u8],
    at: Option<DateTime>,
    extra_certificates: &[ParsedCertificate],
) -> Option<bool> {
    let mut certificates = cms_certificates(contents)?;
    certificates.extend(extra_certificates.iter().cloned());
    let sid = cms_signer_identifier(contents);
    let signer_index = signer_certificate_index(&certificates, &sid)?;
    let mut current = signer_index;
    let mut visited = 0usize;
    loop {
        visited += 1;
        if visited > certificates.len() + 1 {
            return Some(false);
        }
        let certificate = &certificates[current];
        if let Some(time) = at {
            let stamp = datetime_to_utc_seconds(time);
            if certificate
                .not_before
                .is_some_and(|start| stamp < datetime_to_utc_seconds(start))
                || certificate
                    .not_after
                    .is_some_and(|end| stamp > datetime_to_utc_seconds(end))
            {
                return Some(false);
            }
        }
        let issuer_index = if certificate.issuer == certificate.subject {
            current
        } else {
            certificates
                .iter()
                .position(|candidate| candidate.subject == certificate.issuer)?
        };
        if !verify_certificate_signature(certificate, &certificates[issuer_index])? {
            return Some(false);
        }
        if issuer_index == current {
            return Some(true);
        }
        current = issuer_index;
    }
}

fn cms_certificate_chain_valid_with_anchors(
    contents: &[u8],
    at: Option<DateTime>,
    extra_certificates: &[ParsedCertificate],
    anchors: &[ParsedCertificate],
) -> Option<bool> {
    let mut certificates = cms_certificates(contents)?;
    certificates.extend(extra_certificates.iter().cloned());
    certificates.extend(anchors.iter().cloned());
    let sid = cms_signer_identifier(contents);
    let mut current = signer_certificate_index(&certificates, &sid)?;
    let mut visited = 0usize;
    loop {
        visited += 1;
        if visited > certificates.len() + 1 {
            return Some(false);
        }
        let certificate = &certificates[current];
        if let Some(time) = at {
            let stamp = datetime_to_utc_seconds(time);
            if certificate
                .not_before
                .is_some_and(|start| stamp < datetime_to_utc_seconds(start))
                || certificate
                    .not_after
                    .is_some_and(|end| stamp > datetime_to_utc_seconds(end))
            {
                return Some(false);
            }
        }
        if anchors.iter().any(|anchor| anchor.der == certificate.der) {
            return Some(true);
        }
        let issuer_index = if certificate.issuer == certificate.subject {
            current
        } else {
            certificates
                .iter()
                .position(|candidate| candidate.subject == certificate.issuer)?
        };
        if !verify_certificate_signature(certificate, &certificates[issuer_index])? {
            return Some(false);
        }
        if issuer_index == current {
            return Some(false);
        }
        current = issuer_index;
    }
}

fn cms_chain_subjects(contents: &[u8], extra_certificates: &[ParsedCertificate]) -> Vec<String> {
    let Some(mut certificates) = cms_certificates(contents) else {
        return Vec::new();
    };
    certificates.extend(extra_certificates.iter().cloned());
    let sid = cms_signer_identifier(contents);
    let Some(mut current) = signer_certificate_index(&certificates, &sid) else {
        return Vec::new();
    };
    let mut subjects = Vec::new();
    for _ in 0..=certificates.len() {
        let certificate = &certificates[current];
        if let Some(name) = &certificate.subject_common_name {
            subjects.push(name.clone());
        }
        if certificate.issuer == certificate.subject {
            break;
        }
        let Some(next) = certificates
            .iter()
            .position(|candidate| candidate.subject == certificate.issuer)
        else {
            break;
        };
        if next == current {
            break;
        }
        current = next;
    }
    subjects
}

fn signer_details_from_parsed(certificate: &ParsedCertificate) -> CmsSignerCertificate {
    CmsSignerCertificate {
        common_name: certificate.subject_common_name.clone(),
        issuer_common_name: certificate.issuer_common_name.clone(),
        serial_number: certificate_serial_number(&certificate.serial),
        not_before: certificate.not_before,
        not_after: certificate.not_after,
        signature_algorithm: certificate.signature_algorithm.clone(),
        public_key_algorithm: certificate.public_key_algorithm.clone(),
        rsa_modulus: certificate.rsa_modulus.clone(),
        rsa_exponent: certificate.rsa_exponent.clone(),
        p256_public_key: certificate.p256_public_key.clone(),
    }
}

fn cms_signer_certificate_with_extra(
    contents: &[u8],
    extra_certificates: &[ParsedCertificate],
) -> Option<CmsSignerCertificate> {
    let mut certificates = cms_certificates(contents)?;
    certificates.extend(extra_certificates.iter().cloned());
    let sid = cms_signer_identifier(contents);
    let index = signer_certificate_index(&certificates, &sid)?;
    certificates.get(index).map(signer_details_from_parsed)
}

fn digest_byte_ranges<D: sha2::Digest>(
    raw: &[u8],
    first: (usize, usize),
    second: (usize, usize),
) -> Vec<u8> {
    let mut hasher = D::new();
    hasher.update(&raw[first.0..first.0 + first.1]);
    hasher.update(&raw[second.0..second.0 + second.1]);
    hasher.finalize().to_vec()
}

fn verify_signature_digest(raw: &[u8], signature: &SignatureInfo) -> Option<bool> {
    let sub_filter = signature.sub_filter.as_deref()?;
    if !matches!(sub_filter, "adbe.pkcs7.detached" | "ETSI.CAdES.detached") {
        return None;
    }
    let [first_offset, first_length, second_offset, second_length] = signature.byte_range?;
    let (first_offset, first_length, second_offset, second_length) = (
        usize::try_from(first_offset).ok()?,
        usize::try_from(first_length).ok()?,
        usize::try_from(second_offset).ok()?,
        usize::try_from(second_length).ok()?,
    );
    let first_end = first_offset.checked_add(first_length)?;
    let second_end = second_offset.checked_add(second_length)?;
    if first_end > raw.len() || second_end > raw.len() || first_end > second_offset {
        return None;
    }
    let (algorithm, expected) = cms_message_digest(&signature.contents)?;
    let actual = match algorithm {
        SignatureDigestAlgorithm::Sha1 => digest_byte_ranges::<sha1::Sha1>(
            raw,
            (first_offset, first_length),
            (second_offset, second_length),
        ),
        SignatureDigestAlgorithm::Sha224 => digest_byte_ranges::<sha2::Sha224>(
            raw,
            (first_offset, first_length),
            (second_offset, second_length),
        ),
        SignatureDigestAlgorithm::Sha256 => digest_byte_ranges::<sha2::Sha256>(
            raw,
            (first_offset, first_length),
            (second_offset, second_length),
        ),
        SignatureDigestAlgorithm::Sha384 => digest_byte_ranges::<sha2::Sha384>(
            raw,
            (first_offset, first_length),
            (second_offset, second_length),
        ),
        SignatureDigestAlgorithm::Sha512 => digest_byte_ranges::<sha2::Sha512>(
            raw,
            (first_offset, first_length),
            (second_offset, second_length),
        ),
    };
    Some(actual == expected)
}

#[cfg(test)]
mod signature_digest_tests {
    use super::*;
    use ofdbox_folio_ir::SignatureInfo;
    use sha2::Digest as _;

    fn der_length(length: usize) -> Vec<u8> {
        if length < 0x80 {
            vec![length as u8]
        } else {
            let bytes = length.to_be_bytes();
            let start = bytes
                .iter()
                .position(|byte| *byte != 0)
                .unwrap_or(bytes.len() - 1);
            let significant = &bytes[start..];
            let mut out = vec![0x80 | significant.len() as u8];
            out.extend_from_slice(significant);
            out
        }
    }

    fn der_value(tag: u8, content: &[u8]) -> Vec<u8> {
        let mut out = vec![tag];
        out.extend(der_length(content.len()));
        out.extend_from_slice(content);
        out
    }

    fn test_cms(
        message_digest: &[u8],
        use_subject_key: bool,
        use_signed_attributes: bool,
        signed_content: &[u8],
        include_ca: bool,
        include_certificates: bool,
    ) -> Vec<u8> {
        let sha256_oid = [0x60_u8, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
        let message_digest_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x04];
        let digest_algorithm = der_value(0x30, &der_value(0x06, &sha256_oid));
        let rsa_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x01];
        let rsa_algorithm = der_value(0x30, &der_value(0x06, &rsa_oid));
        let attribute = der_value(
            0x30,
            &[
                der_value(0x06, &message_digest_oid),
                der_value(0x31, &der_value(0x04, message_digest)),
            ]
            .concat(),
        );
        let signing_time_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x09, 0x05];
        let signing_time_attribute = der_value(
            0x30,
            &[
                der_value(0x06, &signing_time_oid),
                der_value(0x31, &der_value(0x17, b"260602030405Z")),
            ]
            .concat(),
        );
        let modulus = hex_bytes(
            "f0c22a80208383d834ae1a5e1ae3a19e7c56abda4cff882344bc5b2a300a250e4d358ece7824164661ed6f8212f8d9849f4256b4a1858ddd6e7162708ae016c9",
        );
        let exponent = hex_bytes("010001");
        let private = hex_bytes(
            "254f319ee16b0007854265bba79716f8a47419f59e710afbcc2f14419968390d8d5acbee0093c668fdaf96ab139b07aad80d0fac6336abe72471f58a146da4b1",
        );
        let signed_attributes = [attribute.clone(), signing_time_attribute.clone()].concat();
        let signed_attributes_der = der_encode(0x31, &signed_attributes);
        let sign = |data: &[u8]| -> Vec<u8> {
            let digest = hash_bytes::<sha2::Sha256>(data);
            let info = digest_info(SignatureDigestAlgorithm::Sha256, &digest);
            let padding = modulus.len() - info.len() - 3;
            let mut encoded = vec![0, 1];
            encoded.extend(vec![0xff; padding]);
            encoded.push(0);
            encoded.extend_from_slice(&info);
            pow_mod(
                &BigUint::from_be_bytes(&encoded),
                &BigUint::from_be_bytes(&private),
                &BigUint::from_be_bytes(&modulus),
            )
            .expect("signature")
            .to_be_bytes_len(modulus.len())
        };
        let signature = if use_signed_attributes {
            sign(&signed_attributes_der)
        } else {
            sign(signed_content)
        };
        let sha256_rsa_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
        let sha256_rsa_algorithm = der_value(0x30, &der_value(0x06, &sha256_rsa_oid));
        let sid_issuer = der_value(
            0x30,
            &der_value(
                0x31,
                &der_value(
                    0x30,
                    &[
                        der_value(0x06, &[0x55_u8, 0x04, 0x03]),
                        der_value(0x0c, b"Test CA"),
                    ]
                    .concat(),
                ),
            ),
        );
        let signer_identifier = if use_subject_key {
            der_value(0x80, b"key-1")
        } else {
            der_value(
                0x30,
                &[sid_issuer.clone(), der_value(0x02, &[0x01, 0x02, 0xab])].concat(),
            )
        };
        let mut signer_fields = vec![der_value(0x02, &[1]), signer_identifier, digest_algorithm];
        if use_signed_attributes {
            signer_fields.push(der_value(0xa0, &signed_attributes));
        }
        signer_fields.push(rsa_algorithm.clone());
        signer_fields.push(der_value(0x04, &signature));
        let signer_info = der_value(0x30, &signer_fields.concat());
        let cn_oid = [0x55_u8, 0x04, 0x03];
        let name = |text: &[u8]| {
            der_value(
                0x30,
                &der_value(
                    0x31,
                    &der_value(
                        0x30,
                        &[der_value(0x06, &cn_oid), der_value(0x0c, text)].concat(),
                    ),
                ),
            )
        };
        let issuer = sid_issuer.clone();
        let subject = name(b"Test Signer");
        let ski_extension = der_value(
            0x30,
            &[
                der_value(0x06, &[0x55, 0x1d, 0x0e]),
                der_value(0x04, &der_value(0x04, b"key-1")),
            ]
            .concat(),
        );
        let extensions = der_value(0xa3, &der_value(0x30, &ski_extension));
        let public_key = der_value(
            0x30,
            &[der_value(0x02, &modulus), der_value(0x02, &exponent)].concat(),
        );
        let spki = der_value(
            0x30,
            &[
                rsa_algorithm.clone(),
                der_value(0x03, &[vec![0], public_key].concat()),
            ]
            .concat(),
        );
        let ca_spki = spki.clone();
        let tbs_certificate = der_value(
            0x30,
            &[
                der_value(0x02, &[0x01, 0x02, 0xab]),
                sha256_rsa_algorithm.clone(),
                issuer,
                der_value(
                    0x30,
                    &[
                        der_value(0x17, b"260101000000Z"),
                        der_value(0x17, b"270101000000Z"),
                    ]
                    .concat(),
                ),
                subject,
                spki,
                extensions,
            ]
            .concat(),
        );
        let certificate_signature = sign(&tbs_certificate);
        let certificate = der_value(
            0x30,
            &[
                tbs_certificate,
                sha256_rsa_algorithm.clone(),
                der_value(0x03, &[vec![0], certificate_signature].concat()),
            ]
            .concat(),
        );
        let ca_tbs = der_value(
            0x30,
            &[
                der_value(0x02, &[1]),
                sha256_rsa_algorithm.clone(),
                sid_issuer.clone(),
                der_value(
                    0x30,
                    &[
                        der_value(0x17, b"250101000000Z"),
                        der_value(0x17, b"280101000000Z"),
                    ]
                    .concat(),
                ),
                sid_issuer,
                ca_spki,
            ]
            .concat(),
        );
        let ca_signature = sign(&ca_tbs);
        let decoy = der_value(
            0x30,
            &[
                ca_tbs,
                sha256_rsa_algorithm,
                der_value(0x03, &[vec![0], ca_signature].concat()),
            ]
            .concat(),
        );
        let signed_data = der_value(
            0x30,
            &[
                der_value(0x02, &[1]),
                der_value(0x31, &[]),
                der_value(0x30, &[]),
                der_value(
                    0xa0,
                    &if include_certificates {
                        if include_ca {
                            [decoy, certificate].concat()
                        } else {
                            certificate
                        }
                    } else {
                        Vec::new()
                    },
                ),
                der_value(0x31, &signer_info),
            ]
            .concat(),
        );
        let signed_data_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x07, 0x02];
        der_value(
            0x30,
            &[
                der_value(0x06, &signed_data_oid),
                der_value(0xa0, &signed_data),
            ]
            .concat(),
        )
    }

    fn hex_bytes(hex: &str) -> Vec<u8> {
        (0..hex.len())
            .step_by(2)
            .map(|index| u8::from_str_radix(&hex[index..index + 2], 16).expect("hex"))
            .collect()
    }

    fn test_rsa_sign(data: &[u8]) -> Vec<u8> {
        let modulus = hex_bytes(
            "f0c22a80208383d834ae1a5e1ae3a19e7c56abda4cff882344bc5b2a300a250e4d358ece7824164661ed6f8212f8d9849f4256b4a1858ddd6e7162708ae016c9",
        );
        let private = hex_bytes(
            "254f319ee16b0007854265bba79716f8a47419f59e710afbcc2f14419968390d8d5acbee0093c668fdaf96ab139b07aad80d0fac6336abe72471f58a146da4b1",
        );
        let digest = hash_bytes::<sha2::Sha256>(data);
        let info = digest_info(SignatureDigestAlgorithm::Sha256, &digest);
        let padding = modulus.len() - info.len() - 3;
        let mut encoded = vec![0, 1];
        encoded.extend(vec![0xff; padding]);
        encoded.push(0);
        encoded.extend_from_slice(&info);
        pow_mod(
            &BigUint::from_be_bytes(&encoded),
            &BigUint::from_be_bytes(&private),
            &BigUint::from_be_bytes(&modulus),
        )
        .expect("signature")
        .to_be_bytes_len(modulus.len())
    }

    #[test]
    fn verifies_rsa_pkcs1_v1_5_signatures() {
        let modulus = hex_bytes(
            "f0c22a80208383d834ae1a5e1ae3a19e7c56abda4cff882344bc5b2a300a250e4d358ece7824164661ed6f8212f8d9849f4256b4a1858ddd6e7162708ae016c9",
        );
        let private = hex_bytes(
            "254f319ee16b0007854265bba79716f8a47419f59e710afbcc2f14419968390d8d5acbee0093c668fdaf96ab139b07aad80d0fac6336abe72471f58a146da4b1",
        );
        let exponent = hex_bytes("010001");
        let digest = hash_bytes::<sha2::Sha256>(b"payload");
        let info = digest_info(SignatureDigestAlgorithm::Sha256, &digest);
        let padding = modulus.len() - info.len() - 3;
        let mut encoded = vec![0, 1];
        encoded.extend(vec![0xff; padding]);
        encoded.push(0);
        encoded.extend_from_slice(&info);
        let modulus_value = BigUint::from_be_bytes(&modulus);
        let private_value = BigUint::from_be_bytes(&private);
        let signature = pow_mod(
            &BigUint::from_be_bytes(&encoded),
            &private_value,
            &modulus_value,
        )
        .expect("signature")
        .to_be_bytes_len(modulus.len());
        assert_eq!(
            rsa_pkcs1_verify(&signature, &modulus, &exponent, &info),
            Some(true)
        );
        let mut tampered = signature;
        tampered[0] ^= 1;
        assert_eq!(
            rsa_pkcs1_verify(&tampered, &modulus, &exponent, &info),
            Some(false)
        );
    }

    #[test]
    fn verifies_ecdsa_p256_signatures() {
        let spki = hex_bytes(
            "3059301306072a8648ce3d020106082a8648ce3d03010703420004f5bea72658a1c510575013bbd64ef5200862e93550cf2bb21bddb7d4e2cac4b9c539c404a82d3aeaedffee4efa4d29941fb430cc61a045670bbc244e71171047",
        );
        let mut position = 0usize;
        let (_, spki) = der_tlv(&spki, &mut position).expect("SPKI content");
        let coordinates = ecdsa_p256_public_key_from_spki(spki).expect("P-256 SPKI");
        assert_eq!(
            coordinates,
            hex_bytes(
                "f5bea72658a1c510575013bbd64ef5200862e93550cf2bb21bddb7d4e2cac4b9c539c404a82d3aeaedffee4efa4d29941fb430cc61a045670bbc244e71171047"
            )
        );
        let mut signature = hex_bytes(
            "3045022100f5aa452558819c8d8a5d7345d1cf4160c51aa7d4a8e69e7f219da5312cdeabd102201fbbfc9fcd972c56fdba620c61660315d09defde0ff38209605b0627f8e1b4f1",
        );
        let digest = hash_bytes::<sha2::Sha256>(b"payload");
        assert_eq!(
            ecdsa_p256_verify(&signature, &digest, &coordinates),
            Some(true)
        );
        assert_eq!(
            ecdsa_p256_verify(
                &signature,
                &hash_bytes::<sha2::Sha256>(b"tampered"),
                &coordinates
            ),
            Some(false)
        );
        let last = signature.len() - 1;
        signature[last] ^= 1;
        assert_eq!(
            ecdsa_p256_verify(&signature, &digest, &coordinates),
            Some(false)
        );
        let mut invalid_key = coordinates;
        invalid_key[0] ^= 1;
        assert_eq!(ecdsa_p256_verify(&signature, &digest, &invalid_key), None);
        assert_eq!(
            ecdsa_p256_verify(b"not a signature", &digest, &invalid_key),
            None
        );
    }

    #[test]
    fn verifies_ecdsa_p256_cms_chain_crl_and_ocsp() {
        let ca = hex_bytes(
            "3082017f30820125a00302010202142fd47bf569bbe1d4f41737f2f9eb217056351ea4300a06082a8648ce3d04030230153113301106035504030c0a45432054657374204341301e170d3236313231383038303432335a170d3336313231353038303432335a30153113301106035504030c0a454320546573742043413059301306072a8648ce3d020106082a8648ce3d03010703420004f573c18ba2776de7eb0acf21e0e804bdfb57cb1f1c3a9d4dafd77f38699927e338710e0cb46f2c41398977409690273f783af9bd5a66a78cf248d37aa025dd16a3533051301d0603551d0e04160414ac9281d39bc162b9bc79668ac553d567351a93f0301f0603551d23041830168014ac9281d39bc162b9bc79668ac553d567351a93f0300f0603551d130101ff040530030101ff300a06082a8648ce3d04030203480030450220043a7e46d160b3aff38c1115d99496e473e70f6e2620c5ccadfd0cbbe9da0ce80221008afee8e0608d8dc45fec41b79218dbfc1e1a2f3a7d69a7ac05908ed6d1d26376",
        );
        let signer = hex_bytes(
            "3082017330820118a00302010202143a7161c7dd39ba1bc988fcc5bbb305c680dcb356300a06082a8648ce3d04030230153113301106035504030c0a45432054657374204341301e170d3236313231383038303432335a170d3336313231353038303432335a30193117301506035504030c0e45432054657374205369676e65723059301306072a8648ce3d020106082a8648ce3d03010703420004fdb7484c6a49057a4330aa5d56333cc3cfc46692394ad988e204511d4b9d4478d2416753f286e51f86524b2558b4e433a1726844375addc8ead4ec8a851956f7a3423040301d0603551d0e04160414a486520086eb6e85410ea3464ac65009e5538733301f0603551d23041830168014ac9281d39bc162b9bc79668ac553d567351a93f0300a06082a8648ce3d0403020349003046022100d52e99b5965658a4790a7ee85ae0b00c7c1af4a5c9c32cb7a638ce4740685961022100ab5f0b152735c6dca61e0106f85f6e91ceeef20ab230cd4257bd7d26302ed356",
        );
        let cms = hex_bytes(
            "308204b306092a864886f70d010702a08204a4308204a0020101310d300b0609608648016503040201300b06092a864886f70d010701a08202fa3082017330820118a00302010202143a7161c7dd39ba1bc988fcc5bbb305c680dcb356300a06082a8648ce3d04030230153113301106035504030c0a45432054657374204341301e170d3236313231383038303432335a170d3336313231353038303432335a30193117301506035504030c0e45432054657374205369676e65723059301306072a8648ce3d020106082a8648ce3d03010703420004fdb7484c6a49057a4330aa5d56333cc3cfc46692394ad988e204511d4b9d4478d2416753f286e51f86524b2558b4e433a1726844375addc8ead4ec8a851956f7a3423040301d0603551d0e04160414a486520086eb6e85410ea3464ac65009e5538733301f0603551d23041830168014ac9281d39bc162b9bc79668ac553d567351a93f0300a06082a8648ce3d0403020349003046022100d52e99b5965658a4790a7ee85ae0b00c7c1af4a5c9c32cb7a638ce4740685961022100ab5f0b152735c6dca61e0106f85f6e91ceeef20ab230cd4257bd7d26302ed3563082017f30820125a00302010202142fd47bf569bbe1d4f41737f2f9eb217056351ea4300a06082a8648ce3d04030230153113301106035504030c0a45432054657374204341301e170d3236313231383038303432335a170d3336313231353038303432335a30153113301106035504030c0a454320546573742043413059301306072a8648ce3d020106082a8648ce3d03010703420004f573c18ba2776de7eb0acf21e0e804bdfb57cb1f1c3a9d4dafd77f38699927e338710e0cb46f2c41398977409690273f783af9bd5a66a78cf248d37aa025dd16a3533051301d0603551d0e04160414ac9281d39bc162b9bc79668ac553d567351a93f0301f0603551d23041830168014ac9281d39bc162b9bc79668ac553d567351a93f0300f0603551d130101ff040530030101ff300a06082a8648ce3d04030203480030450220043a7e46d160b3aff38c1115d99496e473e70f6e2620c5ccadfd0cbbe9da0ce80221008afee8e0608d8dc45fec41b79218dbfc1e1a2f3a7d69a7ac05908ed6d1d263763182017f3082017b020101302d30153113301106035504030c0a4543205465737420434102143a7161c7dd39ba1bc988fcc5bbb305c680dcb356300b0609608648016503040201a081e4301806092a864886f70d010903310b06092a864886f70d010701301c06092a864886f70d010905310f170d3236313231383038303432335a302f06092a864886f70d01090431220420acfb0e3212960df19ca4d80767ca6404249ef7715b589958afd6314079ce7ca5307906092a864886f70d01090f316c306a300b060960864801650304012a300b0609608648016503040116300b0609608648016503040102300a06082a864886f70d0307300e06082a864886f70d030202020080300d06082a864886f70d0302020140300706052b0e030207300d06082a864886f70d0302020128300a06082a8648ce3d040302044730450221008acae57500d2eebf4c28b204eb4cdd7df1604eb377bc807072438a15dcb38ac902206b0af601f866a2d9b378a4deb026882e42bf4ad8d7a654d3d3bae2ce0b424a29",
        );
        let certificates = parse_certificate_streams(&[ca, signer]);
        let ca_certificate = &certificates[0];
        let signer_certificate = &certificates[1];
        assert!(signer_certificate.p256_public_key.is_some());
        assert_eq!(
            verify_certificate_signature(signer_certificate, ca_certificate),
            Some(true)
        );
        assert_eq!(
            verify_certificate_signature(ca_certificate, signer_certificate),
            Some(false)
        );
        let details = cms_signer_certificate(&cms).expect("CMS signer");
        assert_eq!(details.common_name.as_deref(), Some("EC Test Signer"));
        let key = signature_public_key(
            details.rsa_modulus.as_deref(),
            details.rsa_exponent.as_deref(),
            details.p256_public_key.as_deref(),
        )
        .expect("CMS key");
        assert_eq!(
            cms_signature_valid_with_key(&cms, b"", None, &key),
            Some(true)
        );
        assert_eq!(cms_certificate_chain_valid(&cms, None, &[]), Some(true));
        let mut tampered = cms.clone();
        let last = tampered.len() - 1;
        tampered[last] ^= 1;
        assert_eq!(
            cms_signature_valid_with_key(&tampered, b"", None, &key),
            Some(false)
        );
        let payload_signature = hex_bytes(
            "304402202eff80dde37c4a9cc01f7ff05dc914da0b3e473ee382a0d6b55727912af7db8e0220732e9f28b1aa19419f129ec77841e89db17d5b555b86729d279ebb13d0b464d7",
        );
        let mut crl = ParsedCrl {
            issuer: ca_certificate.issuer.clone(),
            this_update: None,
            next_update: None,
            revoked_serials: Vec::new(),
            tbs_der: b"payload".to_vec(),
            signature_algorithm: Some("1.2.840.10045.4.3.2".to_owned()),
            signature: Some(payload_signature.clone()),
        };
        assert_eq!(verify_crl_signature(&crl, ca_certificate), Some(true));
        crl.tbs_der.push(0);
        assert_eq!(verify_crl_signature(&crl, ca_certificate), Some(false));
        let ocsp = ParsedOcsp {
            produced_at: None,
            statuses: Vec::new(),
            tbs_der: b"payload".to_vec(),
            signature_algorithm: Some("1.2.840.10045.4.3.2".to_owned()),
            signature: Some(payload_signature),
            certificates: Vec::new(),
        };
        assert_eq!(verify_ocsp_signature(&ocsp, ca_certificate), Some(true));
    }

    #[test]
    fn verifies_detached_cms_message_digests() {
        let raw = b"abcXXdefg";
        let mut hasher = sha2::Sha256::new();
        hasher.update(b"abc");
        hasher.update(b"defg");
        let digest = hasher.finalize().to_vec();
        let mut contents = test_cms(&digest, false, true, b"abcdefg", true, true);
        contents.extend_from_slice(&[0, 0, 0, 0]);
        let signature = SignatureInfo {
            sub_filter: Some("adbe.pkcs7.detached".to_owned()),
            byte_range: Some([0, 3, 5, 4]),
            contents,
            ..SignatureInfo::default()
        };
        assert_eq!(verify_signature_digest(raw, &signature), Some(true));
        assert_eq!(
            cms_certificate_chain_valid(
                &signature.contents,
                Some(DateTime {
                    year: 2026,
                    month: 6,
                    day: 2,
                    hour: 3,
                    minute: 4,
                    second: 5,
                    utc_offset_minutes: 0,
                }),
                &[],
            ),
            Some(true)
        );
        assert_eq!(
            cms_certificate_chain_valid(
                &signature.contents,
                Some(DateTime {
                    year: 2025,
                    month: 6,
                    day: 2,
                    hour: 3,
                    minute: 4,
                    second: 5,
                    utc_offset_minutes: 0,
                }),
                &[],
            ),
            Some(false)
        );
        assert_eq!(
            cms_chain_subjects(&signature.contents, &[]),
            vec!["Test Signer".to_owned(), "Test CA".to_owned()]
        );
        let embedded_certificates =
            cms_certificates(&signature.contents).expect("embedded certificates");
        let ca_der = embedded_certificates[0].der.clone();
        let extra_certificates = parse_certificate_streams(&[ca_der]);
        let without_ca = test_cms(&digest, false, true, b"abcdefg", false, true);
        let chain_time = Some(DateTime {
            year: 2026,
            month: 6,
            day: 2,
            hour: 3,
            minute: 4,
            second: 5,
            utc_offset_minutes: 0,
        });
        assert_eq!(
            cms_certificate_chain_valid(&without_ca, chain_time, &[]),
            None
        );
        assert_eq!(
            cms_certificate_chain_valid(&without_ca, chain_time, &extra_certificates),
            Some(true)
        );
        assert_eq!(
            cms_certificate_chain_valid_with_anchors(
                &without_ca,
                chain_time,
                &[],
                &extra_certificates
            ),
            Some(true)
        );
        assert_eq!(
            cms_certificate_chain_valid_with_anchors(&without_ca, chain_time, &[], &[]),
            None
        );
        let modulus = hex_bytes(
            "f0c22a80208383d834ae1a5e1ae3a19e7c56abda4cff882344bc5b2a300a250e4d358ece7824164661ed6f8212f8d9849f4256b4a1858ddd6e7162708ae016c9",
        );
        let exponent = hex_bytes("010001");
        assert_eq!(
            cms_signature_valid(
                &signature.contents,
                raw,
                signature.byte_range,
                &modulus,
                &exponent
            ),
            Some(true)
        );
        assert_eq!(
            cms_signature_valid(
                &signature.contents,
                b"abdXXdefg",
                signature.byte_range,
                &modulus,
                &exponent
            ),
            Some(false),
            "signedAttrs messageDigest must cover the PDF byte ranges"
        );
        let unsigned_contents = test_cms(&digest, false, false, b"abcdefg", true, true);
        assert_eq!(
            cms_signature_valid(
                &unsigned_contents,
                raw,
                Some([0, 3, 5, 4]),
                &modulus,
                &exponent
            ),
            Some(true)
        );
        let certificate = cms_signer_certificate(&signature.contents).expect("certificate");
        let all_embedded_certificates = parse_certificate_streams(
            &embedded_certificates
                .iter()
                .map(|certificate| certificate.der.clone())
                .collect::<Vec<_>>(),
        );
        let dss_only = test_cms(&digest, false, true, b"abcdefg", true, false);
        assert!(cms_signer_certificate(&dss_only).is_none());
        let dss_certificate =
            cms_signer_certificate_with_extra(&dss_only, &all_embedded_certificates)
                .expect("DSS signer certificate");
        assert_eq!(dss_certificate.common_name.as_deref(), Some("Test Signer"));
        assert_eq!(
            cms_signature_valid(&dss_only, raw, Some([0, 3, 5, 4]), &modulus, &exponent),
            Some(true)
        );
        assert_eq!(
            cms_certificate_chain_valid(&dss_only, chain_time, &all_embedded_certificates),
            Some(true)
        );
        assert_eq!(certificate.common_name.as_deref(), Some("Test Signer"));
        assert_eq!(certificate.issuer_common_name.as_deref(), Some("Test CA"));
        assert_eq!(certificate.serial_number.as_deref(), Some("0102AB"));
        assert_eq!(
            certificate.not_before,
            Some(DateTime {
                year: 2026,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                utc_offset_minutes: 0,
            })
        );
        assert_eq!(
            certificate.not_after,
            Some(DateTime {
                year: 2027,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0,
                utc_offset_minutes: 0,
            })
        );
        assert_eq!(
            certificate.signature_algorithm.as_deref(),
            Some("1.2.840.113549.1.1.11")
        );
        assert_eq!(
            certificate.public_key_algorithm.as_deref(),
            Some("1.2.840.113549.1.1.1")
        );
        let (signing_time, signature_algorithm) =
            cms_signer_info_details(&signature.contents).expect("signer info");
        assert_eq!(
            signing_time,
            Some(DateTime {
                year: 2026,
                month: 6,
                day: 2,
                hour: 3,
                minute: 4,
                second: 5,
                utc_offset_minutes: 0,
            })
        );
        assert_eq!(signature_algorithm.as_deref(), Some("1.2.840.113549.1.1.1"));
        let mut tampered = signature.clone();
        tampered.contents = test_cms(&[0; 32], false, true, b"abcdefg", true, true);
        assert_eq!(verify_signature_digest(raw, &tampered), Some(false));
        let ski_contents = test_cms(&digest, true, true, b"abcdefg", true, true);
        let ski_certificate = cms_signer_certificate(&ski_contents).expect("ski certificate");
        assert_eq!(ski_certificate.common_name.as_deref(), Some("Test Signer"));
        let mut unsupported = signature;
        unsupported.sub_filter = Some("adbe.x509.rsa_sha1".to_owned());
        assert_eq!(verify_signature_digest(raw, &unsupported), None);
    }

    #[test]
    fn checks_embedded_crl_revocation_for_signer() {
        let digest = hash_bytes::<sha2::Sha256>(b"payload");
        let contents = test_cms(&digest, false, true, b"abcdefg", true, true);
        let sha256_rsa_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
        let signature_algorithm = der_value(0x30, &der_value(0x06, &sha256_rsa_oid));
        let issuer = der_value(
            0x30,
            &der_value(
                0x31,
                &der_value(
                    0x30,
                    &[
                        der_value(0x06, &[0x55_u8, 0x04, 0x03]),
                        der_value(0x0c, b"Test CA"),
                    ]
                    .concat(),
                ),
            ),
        );
        let build_crl = |revoked: Option<&[u8]>| -> Vec<u8> {
            let mut fields = vec![
                signature_algorithm.clone(),
                issuer.clone(),
                der_value(0x17, b"260101000000Z"),
                der_value(0x17, b"270101000000Z"),
            ];
            if let Some(serial) = revoked {
                let entry = der_value(
                    0x30,
                    &[der_value(0x02, serial), der_value(0x17, b"260601000000Z")].concat(),
                );
                fields.push(der_value(0x30, &entry));
            }
            let tbs = der_value(0x30, &fields.concat());
            let signature = test_rsa_sign(&tbs);
            der_value(
                0x30,
                &[
                    tbs,
                    signature_algorithm.clone(),
                    der_value(0x03, &[vec![0], signature].concat()),
                ]
                .concat(),
            )
        };
        let at = Some(DateTime {
            year: 2026,
            month: 6,
            day: 2,
            hour: 3,
            minute: 4,
            second: 5,
            utc_offset_minutes: 0,
        });
        let revoked = parse_crl_streams(&[build_crl(Some(&[0x01, 0x02, 0xab]))]);
        assert_eq!(revoked.len(), 1);
        assert_eq!(
            signature_crl_valid(&contents, &[], &revoked, at),
            Some(false)
        );
        let clean = parse_crl_streams(&[build_crl(Some(&[0x09]))]);
        assert_eq!(signature_crl_valid(&contents, &[], &clean, at), Some(true));
        let after_expiry = Some(DateTime {
            year: 2028,
            month: 1,
            day: 1,
            hour: 0,
            minute: 0,
            second: 0,
            utc_offset_minutes: 0,
        });
        assert_eq!(
            signature_crl_valid(&contents, &[], &clean, after_expiry),
            None
        );
    }

    #[test]
    fn checks_embedded_ocsp_basic_responses_for_signer() {
        let digest = hash_bytes::<sha2::Sha256>(b"payload");
        let contents = test_cms(&digest, false, true, b"abcdefg", true, true);
        let sha256_oid = [0x60_u8, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x02, 0x01];
        let sha256_algorithm = der_value(0x30, &der_value(0x06, &sha256_oid));
        let sha256_rsa_oid = [0x2a_u8, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x01, 0x0b];
        let sha256_rsa_algorithm = der_value(0x30, &der_value(0x06, &sha256_rsa_oid));
        let basic_ocsp_oid = [0x2b_u8, 0x06, 0x01, 0x05, 0x05, 0x07, 0x30, 0x01, 0x01];
        let issuer_name = der_value(
            0x30,
            &der_value(
                0x31,
                &der_value(
                    0x30,
                    &[
                        der_value(0x06, &[0x55_u8, 0x04, 0x03]),
                        der_value(0x0c, b"Test CA"),
                    ]
                    .concat(),
                ),
            ),
        );
        let modulus = hex_bytes(
            "f0c22a80208383d834ae1a5e1ae3a19e7c56abda4cff882344bc5b2a300a250e4d358ece7824164661ed6f8212f8d9849f4256b4a1858ddd6e7162708ae016c9",
        );
        let exponent = hex_bytes("010001");
        let issuer_public_key = der_value(
            0x30,
            &[der_value(0x02, &modulus), der_value(0x02, &exponent)].concat(),
        );
        let issuer_name_hash = digest_bytes(SignatureDigestAlgorithm::Sha256, &issuer_name);
        let issuer_key_hash = digest_bytes(SignatureDigestAlgorithm::Sha256, &issuer_public_key);
        let build_ocsp = |status_tag: u8| -> Vec<u8> {
            let cert_id = der_value(
                0x30,
                &[
                    sha256_algorithm.clone(),
                    der_value(0x04, &issuer_name_hash),
                    der_value(0x04, &issuer_key_hash),
                    der_value(0x02, &[0x01, 0x02, 0xab]),
                ]
                .concat(),
            );
            let single_response = der_value(
                0x30,
                &[
                    cert_id,
                    der_value(status_tag, &[]),
                    der_value(0x18, b"20260601000000Z"),
                ]
                .concat(),
            );
            let tbs = der_value(
                0x30,
                &[
                    der_value(0xa2, &der_value(0x04, b"key-1")),
                    der_value(0x18, b"20260601000000Z"),
                    der_value(0x30, &single_response),
                ]
                .concat(),
            );
            let signature = test_rsa_sign(&tbs);
            let basic = der_value(
                0x30,
                &[
                    tbs,
                    sha256_rsa_algorithm.clone(),
                    der_value(0x03, &[vec![0], signature].concat()),
                ]
                .concat(),
            );
            let response_bytes = der_value(
                0x30,
                &[der_value(0x06, &basic_ocsp_oid), der_value(0x04, &basic)].concat(),
            );
            der_value(
                0x30,
                &[der_value(0x0a, &[0]), der_value(0xa0, &response_bytes)].concat(),
            )
        };
        let at = Some(DateTime {
            year: 2026,
            month: 6,
            day: 2,
            hour: 3,
            minute: 4,
            second: 5,
            utc_offset_minutes: 0,
        });
        let good = parse_ocsp_streams(&[build_ocsp(0x80)]);
        assert_eq!(good.len(), 1);
        assert_eq!(signature_ocsp_valid(&contents, &[], &good, at), Some(true));
        let revoked = parse_ocsp_streams(&[build_ocsp(0xa1)]);
        assert_eq!(
            signature_ocsp_valid(&contents, &[], &revoked, at),
            Some(false)
        );
        let unknown = parse_ocsp_streams(&[build_ocsp(0x82)]);
        assert_eq!(signature_ocsp_valid(&contents, &[], &unknown, at), None);
    }
}
