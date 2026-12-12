//! Opening a password-protected PDF.
//!
//! The hayro reader has no decryption support, so a document that carries an `/Encrypt`
//! dictionary must be handed to the lopdf reader, which can use the password. This test
//! encrypts a small document with lopdf and opens it back through the public reader API.

#![cfg(all(feature = "pdf", feature = "hayro-syntax", feature = "lopdf-pdf"))]

use lopdf::encryption::{EncryptionState, EncryptionVersion};
use lopdf::{dictionary, Document as PdfDocument, Object, Stream};
use ofdbox_folio::{Document, OpenOptions};

/// A one-page PDF with a single line of text.
fn sample_pdf() -> Vec<u8> {
    let mut doc = PdfDocument::with_version("1.7");
    let pages_id = doc.new_object_id();
    let font_id = doc.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type1",
        "BaseFont" => "Helvetica",
    });
    let resources_id = doc.add_object(dictionary! {
        "Font" => dictionary! { "F1" => font_id },
    });
    let content_id = doc.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 24 Tf 72 720 Td (Hello) Tj ET".to_vec(),
    ));
    let page_id = doc.new_object_id();
    doc.objects.insert(
        page_id,
        Object::Dictionary(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 595.into(), 842.into()],
            "Contents" => content_id,
            "Resources" => resources_id,
        }),
    );
    doc.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => vec![page_id.into()],
            "Count" => 1,
        }),
    );
    let catalog_id = doc.add_object(dictionary! {
        "Type" => "Catalog",
        "Pages" => pages_id,
    });
    doc.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("write pdf");
    bytes
}

fn encrypted_pdf(user_password: &str) -> Vec<u8> {
    let mut doc = PdfDocument::load_mem(&sample_pdf()).expect("load pdf");
    // The encryption key is derived from the trailer /ID as well as the password, so a
    // document without one cannot be decrypted by anyone, including the writer.
    doc.trailer.set(
        "ID",
        vec![
            Object::string_literal("0123456789abcdef"),
            Object::string_literal("0123456789abcdef"),
        ],
    );
    let version = EncryptionVersion::V2 {
        document: &doc,
        owner_password: "owner",
        user_password,
        key_length: 128,
        permissions: lopdf::encryption::Permissions::default(),
    };
    let state = EncryptionState::try_from(version).expect("encryption state");
    doc.encrypt(&state).expect("encrypt");
    let mut bytes = Vec::new();
    doc.save_to(&mut bytes).expect("write encrypted pdf");
    bytes
}

#[test]
fn encrypted_document_opens_with_its_password() {
    let bytes = encrypted_pdf("ofdbox");
    let document = Document::open_bytes(
        bytes,
        OpenOptions {
            password: Some("ofdbox".to_owned()),
            ..OpenOptions::default()
        },
    )
    .expect("open with password");
    assert_eq!(document.info().page_count, 1);
}
