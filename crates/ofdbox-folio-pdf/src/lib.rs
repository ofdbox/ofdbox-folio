//! PDF adapter layer for OFDBox Folio.
//!
//! Parses PDF pages into Fixed IR and writes Fixed IR back out as PDF.
//! `lopdf` types are not exposed publicly; patterns, transparency groups,
//! encryption and complex CMaps on the PDF reading side are hardened in
//! stages per the roadmap.
//!
//! # Features
//!
//! The default reader is built on `hayro-syntax` and requires Rust 1.92. The
//! optional `lopdf-pdf` feature adds (or, with default features disabled,
//! selects) the second reading backend built on `lopdf`.

#![allow(clippy::too_many_lines)]

mod backend;
#[cfg(feature = "lopdf-pdf")]
mod catalog;
mod error;
mod filters;
#[cfg(feature = "lopdf-pdf")]
mod forms;
#[cfg(feature = "lopdf-pdf")]
mod frontend;
mod glyph_names;
mod glyph_names_data;
#[cfg(feature = "hayro-syntax")]
pub mod hayro;
#[cfg(feature = "hayro-syntax")]
mod hayro_catalog;
mod text_layer;

#[cfg(feature = "lopdf-pdf")]
use std::collections::HashMap;
#[cfg(feature = "lopdf-pdf")]
use std::sync::Arc;

#[cfg(feature = "lopdf-pdf")]
use lopdf::{Document, Object, ObjectId};

#[cfg(feature = "lopdf-pdf")]
use ofdbox_folio_ir::{
    AttachmentId, DocumentInfo, DocumentSource, FixedDocument, FontProvider, Metadata, Page,
    PageError, PageInfo, SourceFormat,
};

pub use backend::{
    PdfBackend, PdfMetadata, PdfOptions, PdfOutline, PdfVersion, TextMode, Writer, write_fixed,
};
pub use error::PdfError;
#[cfg(feature = "lopdf-pdf")]
pub use forms::{fill_acroform, fill_acroform_with_password};
#[cfg(feature = "lopdf-pdf")]
pub use frontend::PdfReadOptions;

/// Probes whether the bytes are a PDF.
///
/// PDF allows a small amount of junk before the header, so `%PDF-` is
/// searched within the first 1024 bytes.
pub fn probe(bytes: &[u8]) -> bool {
    bytes
        .get(..bytes.len().min(1024))
        .is_some_and(|head| head.windows(5).any(|window| window == b"%PDF-"))
}

/// A PDF document source.
#[cfg(feature = "lopdf-pdf")]
pub struct PdfDocument {
    document: Document,
    pages: Vec<ObjectId>,
    info: DocumentInfo,
    store: ofdbox_folio_ir::ResourceStore,
    font_cache: HashMap<Vec<u8>, Option<Arc<frontend::FontState>>>,
    font_provider: Option<Box<dyn FontProvider>>,
    options: PdfReadOptions,
    attachment_objects: Vec<(AttachmentId, ObjectId)>,
}

#[cfg(feature = "lopdf-pdf")]
impl PdfDocument {
    /// Opens a PDF from in-memory bytes.
    pub fn open_bytes(bytes: Vec<u8>, options: PdfReadOptions) -> Result<Self, PdfError> {
        Self::open_bytes_with_fonts(bytes, options, None)
    }

    /// Opens a PDF from in-memory bytes and injects a source for missing fonts.
    pub fn open_bytes_with_fonts(
        bytes: Vec<u8>,
        options: PdfReadOptions,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, PdfError> {
        let document = load_document(&bytes, options.password.as_deref())?;
        let pages = frontend::page_ids(&document);
        let outline = catalog::outline(&document, &pages);
        let (attachments, attachment_objects) = catalog::attachments(&document);
        let info = DocumentInfo {
            format: SourceFormat::Pdf,
            metadata: metadata(&document),
            page_count: pages.len(),
            outline,
            attachments,
            form_fields: Vec::new(),
            signatures: Vec::new(),
            optional_content_groups: Vec::new(),
            optional_content_configurations: Vec::new(),
            optional_content_properties: ofdbox_folio_ir::OptionalContentProperties::default(),
            annotations: Vec::new(),
            acroform: ofdbox_folio_ir::AcroFormInfo::default(),
            output_intents: catalog::output_intents(&document),
        };
        Ok(Self {
            document,
            pages,
            info,
            store: ofdbox_folio_ir::ResourceStore::new(),
            font_cache: HashMap::new(),
            font_provider,
            options,
            attachment_objects,
        })
    }

    /// Opens a PDF from a file.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path(
        path: impl AsRef<std::path::Path>,
        options: PdfReadOptions,
    ) -> Result<Self, PdfError> {
        Self::open_path_with_fonts(path, options, None)
    }

    /// Opens a PDF from a file and injects a source for missing fonts.
    #[cfg(not(target_arch = "wasm32"))]
    pub fn open_path_with_fonts(
        path: impl AsRef<std::path::Path>,
        options: PdfReadOptions,
        font_provider: Option<Box<dyn FontProvider>>,
    ) -> Result<Self, PdfError> {
        let bytes = std::fs::read(path)?;
        Self::open_bytes_with_fonts(bytes, options, font_provider)
    }

    /// Page count.
    pub fn page_count(&self) -> usize {
        self.pages.len()
    }

    /// Resource store.
    pub fn resources(&self) -> &ofdbox_folio_ir::ResourceStore {
        &self.store
    }

    /// Loads every page and all document-level metadata into a standalone [`FixedDocument`].
    ///
    /// The conversion keeps the source metadata, outline, attachments, signatures,
    /// optional-content state, output intents and the fonts and images referenced by
    /// the loaded pages. Backend-specific metadata that this reader does not collect
    /// (for example AcroForm widgets) remains empty.
    pub fn load_fixed_document(&mut self) -> Result<FixedDocument, PageError> {
        <Self as DocumentSource>::load_fixed_document(self)
    }

    /// Fills AcroForm fields in this document and regenerates their appearances.
    pub fn fill_form<K: AsRef<str>, V: AsRef<str>>(
        &mut self,
        values: &[(K, V)],
    ) -> Result<(), PdfError> {
        forms::fill_document(&mut self.document, values)
    }

    /// Convenience wrapper for updating one AcroForm field value.
    pub fn set_form_field_value(&mut self, name: &str, value: &str) -> Result<(), PdfError> {
        forms::fill_document(&mut self.document, &[(name, value)])
    }

    /// Serializes the current PDF object graph back to bytes.
    pub fn save_to_bytes(&mut self) -> Result<Vec<u8>, PdfError> {
        let mut bytes = Vec::new();
        self.document
            .save_to(&mut bytes)
            .map_err(error::parse_error)?;
        Ok(bytes)
    }
}

#[cfg(feature = "lopdf-pdf")]
impl DocumentSource for PdfDocument {
    fn info(&self) -> &DocumentInfo {
        &self.info
    }

    fn page_info(&self, index: usize) -> Result<PageInfo, PageError> {
        let page = self
            .pages
            .get(index)
            .copied()
            .ok_or(PageError::NotFound(index))?;
        frontend::page_info(&self.document, page).map_err(PageError::from)
    }

    fn load_page(&mut self, index: usize) -> Result<Page, PageError> {
        let page = self
            .pages
            .get(index)
            .copied()
            .ok_or(PageError::NotFound(index))?;
        frontend::build_page(
            &self.document,
            page,
            index,
            &self.options,
            &mut self.store,
            &mut self.font_cache,
            &mut self.font_provider,
        )
        .map_err(PageError::from)
    }

    fn load_attachment(&mut self, id: AttachmentId) -> Result<Arc<[u8]>, PageError> {
        let object = self
            .attachment_objects
            .iter()
            .find(|(attachment, _)| *attachment == id)
            .map(|(_, object)| *object)
            .ok_or_else(|| PageError::Decode(format!("attachment not found: {}", id.get())))?;
        let object = self
            .document
            .get_object(object)
            .map_err(|error| PageError::Decode(error.to_string()))?;
        let stream = object
            .as_stream()
            .map_err(|error| PageError::Decode(error.to_string()))?;
        let bytes = stream
            .decompressed_content()
            .unwrap_or_else(|_| stream.content.clone());
        Ok(Arc::from(bytes))
    }

    fn font_names(&mut self) -> Result<Vec<String>, PageError> {
        let mut names = std::collections::BTreeSet::new();
        for page in &self.pages {
            let Ok(page) = self.document.get_dictionary(*page) else {
                continue;
            };
            let Ok(resources) = page.get(b"Resources") else {
                continue;
            };
            let Ok((_, resources)) = self.document.dereference(resources) else {
                continue;
            };
            let Ok(resources) = resources.as_dict() else {
                continue;
            };
            let Ok(fonts) = resources.get(b"Font") else {
                continue;
            };
            let Ok((_, fonts)) = self.document.dereference(fonts) else {
                continue;
            };
            let Ok(fonts) = fonts.as_dict() else {
                continue;
            };
            for (_, font) in fonts.iter() {
                let Ok((_, font)) = self.document.dereference(font) else {
                    continue;
                };
                let Ok(font) = font.as_dict() else {
                    continue;
                };
                if let Ok(base) = font.get(b"BaseFont").and_then(Object::as_name) {
                    let name = String::from_utf8_lossy(base);
                    let name = strip_subset_prefix(&name);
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
    }
}

/// Glyph for a character, accepting an equivalent code point the font may map instead.
///
/// Both PDF frontends resolve characters through the face's cmap; a face that maps a mark
/// under a neighbouring code point (see ofdbox_folio_ir::equivalent_codepoints) would
/// otherwise draw .notdef.
#[cfg(any(feature = "hayro-syntax", feature = "lopdf-pdf"))]
pub(crate) fn glyph_lookup(
    face: &ttf_parser::Face<'_>,
    character: char,
) -> Option<ttf_parser::GlyphId> {
    face.glyph_index(character).or_else(|| {
        ofdbox_folio_ir::equivalent_codepoints(character)
            .iter()
            .find_map(|alternative| face.glyph_index(*alternative))
    })
}
/// Loads and decrypts a PDF; distinguishes a wrong password from a general parse failure.
#[cfg(feature = "lopdf-pdf")]
fn load_document(bytes: &[u8], password: Option<&str>) -> Result<Document, PdfError> {
    // Some generators write the /Encrypt dictionary inline in the trailer, while lopdf only recognizes indirect objects.
    let normalized = normalize_inline_encryption(bytes);
    let bytes = normalized.as_deref().unwrap_or(bytes);
    let load_options = lopdf::LoadOptions {
        // A PDF that only has an owner password unlocks with an empty user password.
        password: Some(password.unwrap_or_default().to_owned()),
        ..lopdf::LoadOptions::default()
    };
    match Document::load_mem_with_options(bytes, load_options) {
        Ok(document) if !document.is_encrypted() => Ok(document),
        Ok(_) => Err(password_error(password)),
        Err(error) => {
            if error.to_string().to_ascii_lowercase().contains("password") {
                return Err(password_error(password));
            }
            match Document::load_mem(bytes) {
                Ok(document) if document.is_encrypted() => Err(password_error(password)),
                _ => Err(crate::error::parse_error(error)),
            }
        }
    }
}

/// Rewrites a direct `/Encrypt <<...>>` in the trailer into an indirect object and forces an xref rebuild.
#[cfg(feature = "lopdf-pdf")]
fn normalize_inline_encryption(bytes: &[u8]) -> Option<Vec<u8>> {
    let marker = b"/Encrypt";
    let mut search_end = bytes.len();
    while let Some(position) = bytes[..search_end]
        .windows(marker.len())
        .rposition(|window| window == marker)
    {
        let mut start = position + marker.len();
        while start < bytes.len() && bytes[start].is_ascii_whitespace() {
            start += 1;
        }
        if bytes.get(start..start + 2) == Some(b"<<")
            && let Some(end) = dictionary_end(bytes, start)
        {
            let dictionary = &bytes[start..end];
            let object_id = 999u32;
            let mut output = Vec::with_capacity(bytes.len() + dictionary.len() + 64);
            output.extend_from_slice(&bytes[..position]);
            output.extend_from_slice(format!("/Encrypt {object_id} 0 R").as_bytes());
            output.extend_from_slice(&bytes[end..]);
            output.extend_from_slice(
                format!(
                    "
{object_id} 0 obj
"
                )
                .as_bytes(),
            );
            output.extend_from_slice(dictionary);
            output.extend_from_slice(
                b"
endobj
",
            );
            force_xref_recovery(&mut output);
            return Some(output);
        }
        search_end = position;
    }
    None
}

#[cfg(feature = "lopdf-pdf")]
fn dictionary_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut index = start;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut in_hex = false;
    while index < bytes.len() {
        let byte = bytes[index];
        if in_string {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b')' {
                in_string = false;
            }
            index += 1;
            continue;
        }
        if in_hex {
            if byte == b'>' {
                in_hex = false;
            }
            index += 1;
            continue;
        }
        match byte {
            b'(' => in_string = true,
            b'<' if bytes.get(index..index + 2) == Some(b"<<") => {
                depth += 1;
                index += 2;
                continue;
            }
            b'<' => in_hex = true,
            b'>' if bytes.get(index..index + 2) == Some(b">>") => {
                depth = depth.saturating_sub(1);
                index += 2;
                if depth == 0 {
                    return Some(index);
                }
                continue;
            }
            _ => {}
        }
        index += 1;
    }
    None
}

/// After appending objects the original xref is no longer complete, so make lopdf scan and rebuild it.
#[cfg(feature = "lopdf-pdf")]
fn force_xref_recovery(bytes: &mut [u8]) {
    let marker = b"startxref";
    let Some(position) = bytes
        .windows(marker.len())
        .rposition(|window| window == marker)
    else {
        return;
    };
    let mut index = position + marker.len();
    while index < bytes.len() && bytes[index].is_ascii_whitespace() {
        index += 1;
    }
    if index < bytes.len() && bytes[index].is_ascii_digit() {
        bytes[index] = b'0';
        for byte in &mut bytes[index + 1..] {
            if byte.is_ascii_digit() {
                *byte = b' ';
            } else {
                break;
            }
        }
    }
}

#[cfg(feature = "lopdf-pdf")]
fn password_error(password: Option<&str>) -> PdfError {
    if password.is_some() {
        PdfError::PasswordIncorrect
    } else {
        PdfError::PasswordRequired
    }
}

#[cfg(feature = "lopdf-pdf")]
fn metadata(document: &Document) -> Metadata {
    let Ok(info) = document.trailer.get(b"Info") else {
        return Metadata::default();
    };
    let Ok((_, info)) = document.dereference(info) else {
        return Metadata::default();
    };
    let Ok(info) = info.as_dict() else {
        return Metadata::default();
    };
    let text = |key: &[u8]| {
        info.get(key)
            .ok()
            .and_then(|object| document.dereference(object).ok())
            .and_then(|(_, object)| object.as_str().ok())
            .map(decode_pdf_string)
            .filter(|value| !value.is_empty())
    };
    Metadata {
        title: text(b"Title"),
        author: text(b"Author"),
        subject: text(b"Subject"),
        keywords: text(b"Keywords")
            .map(|value| {
                value
                    .split([';', ','])
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default(),
        creator: text(b"Creator"),
        created: None,
        modified: None,
        language: None,
    }
}

/// Decodes a PDF text string (ISO 32000-2, 7.9.2.2): UTF-16BE with a byte
/// order mark, UTF-8 with a byte order mark (PDF 2.0), or PDFDocEncoding
/// (Annex D.3). Undefined PDFDocEncoding bytes become U+FFFD.
pub(crate) fn decode_pdf_string(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes(*pair));
        return char::decode_utf16(units)
            .map(|value| value.unwrap_or('\u{FFFD}'))
            .collect();
    }
    if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(rest).into_owned();
    }
    bytes
        .iter()
        .map(|&byte| match byte {
            0x18 => '\u{02D8}',
            0x19 => '\u{02C7}',
            0x1A => '\u{02C6}',
            0x1B => '\u{02D9}',
            0x1C => '\u{02DD}',
            0x1D => '\u{02DB}',
            0x1E => '\u{02DA}',
            0x1F => '\u{02DC}',
            0x7F | 0x9F | 0xAD => '\u{FFFD}',
            0x80 => '\u{2022}',
            0x81 => '\u{2020}',
            0x82 => '\u{2021}',
            0x83 => '\u{2026}',
            0x84 => '\u{2014}',
            0x85 => '\u{2013}',
            0x86 => '\u{0192}',
            0x87 => '\u{2044}',
            0x88 => '\u{2039}',
            0x89 => '\u{203A}',
            0x8A => '\u{2212}',
            0x8B => '\u{2030}',
            0x8C => '\u{201E}',
            0x8D => '\u{201C}',
            0x8E => '\u{201D}',
            0x8F => '\u{2018}',
            0x90 => '\u{2019}',
            0x91 => '\u{201A}',
            0x92 => '\u{2122}',
            0x93 => '\u{FB01}',
            0x94 => '\u{FB02}',
            0x95 => '\u{0141}',
            0x96 => '\u{0152}',
            0x97 => '\u{0160}',
            0x98 => '\u{0178}',
            0x99 => '\u{017D}',
            0x9A => '\u{0131}',
            0x9B => '\u{0142}',
            0x9C => '\u{0153}',
            0x9D => '\u{0161}',
            0x9E => '\u{017E}',
            0xA0 => '\u{20AC}',
            _ => char::from(byte),
        })
        .collect()
}

/// Strips the PDF subset prefix, e.g. `ABCDEF+SimSun` → `SimSun`.
#[cfg(feature = "lopdf-pdf")]
fn strip_subset_prefix(name: &str) -> &str {
    match name.split_once('+') {
        Some((prefix, rest))
            if prefix.len() == 6 && prefix.bytes().all(|byte| byte.is_ascii_uppercase()) =>
        {
            rest
        }
        _ => name,
    }
}

#[cfg(all(test, feature = "lopdf-pdf"))]
mod tests {
    use super::{PdfDocument, PdfReadOptions, probe, strip_subset_prefix};

    #[test]
    fn probes_pdf_signature_with_leading_bytes() {
        assert!(probe(b"%PDF-1.7\n"));
        assert!(probe(b"junk%PDF-1.4"));
        assert!(!probe(b"PK\x03\x04"));
    }

    #[test]
    fn strips_six_letter_subset_prefix() {
        assert_eq!(strip_subset_prefix("ABCDEF+SimSun"), "SimSun");
        assert_eq!(strip_subset_prefix("SimSun"), "SimSun");
        assert_eq!(strip_subset_prefix("abc+SimSun"), "abc+SimSun");
    }

    #[test]
    fn rejects_invalid_pdf() {
        let error = PdfDocument::open_bytes(b"not a pdf".to_vec(), PdfReadOptions::default())
            .err()
            .expect("invalid pdf should fail");
        assert!(matches!(error, super::PdfError::Parse(_)));
    }
}

#[cfg(test)]
mod text_string_tests {
    use super::decode_pdf_string;

    #[test]
    fn decodes_utf16be_with_bom() {
        let bytes = [0xFE, 0xFF, 0x4E, 0x2D, 0x65, 0x87];
        assert_eq!(decode_pdf_string(&bytes), "中文");
    }

    #[test]
    fn decodes_utf8_with_bom() {
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice("café".as_bytes());
        assert_eq!(decode_pdf_string(&bytes), "café");
    }

    #[test]
    fn decodes_pdfdocencoding() {
        assert_eq!(decode_pdf_string(b"plain ASCII"), "plain ASCII");
        assert_eq!(decode_pdf_string(&[0x18, 0x1F]), "\u{02D8}\u{02DC}");
        assert_eq!(
            decode_pdf_string(&[0x80, 0x9E, 0xA0]),
            "\u{2022}\u{017E}\u{20AC}"
        );
        assert_eq!(
            decode_pdf_string(&[0x7F, 0x9F, 0xAD]),
            "\u{FFFD}\u{FFFD}\u{FFFD}"
        );
        assert_eq!(decode_pdf_string(&[0xE9]), "é");
    }
}
