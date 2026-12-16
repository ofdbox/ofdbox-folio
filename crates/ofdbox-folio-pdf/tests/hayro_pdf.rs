//! hayro-syntax backend tests for outlines, attachments and passwords.

#![cfg(feature = "hayro-syntax")]

use std::io::Write as _;

use lopdf::{Document, Object, ObjectId, Stream, StringFormat, dictionary};
use ofdbox_folio_ir::DocumentSource;
use ofdbox_folio_pdf::PdfError;
use ofdbox_folio_pdf::hayro::HayroPdfDocument;

const PT_TO_MM: f64 = 25.4 / 72.0;

fn utf16be(text: &str) -> Vec<u8> {
    let mut bytes = vec![0xFE, 0xFF];
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    bytes
}

fn pdf_string(bytes: Vec<u8>) -> Object {
    Object::String(bytes, StringFormat::Hexadecimal)
}

/// Builds a blank document with `page_count` pages of 200 × 400 points.
fn blank_document(page_count: usize) -> (Document, ObjectId, Vec<ObjectId>) {
    let mut document = Document::with_version("1.7");
    let pages_id = document.new_object_id();
    let mut page_ids = Vec::with_capacity(page_count);
    for _ in 0..page_count {
        let content_id = document.add_object(Stream::new(dictionary! {}, b"BT ET".to_vec()));
        let page_id = document.add_object(dictionary! {
            "Type" => "Page",
            "Parent" => pages_id,
            "MediaBox" => vec![0.into(), 0.into(), 200.into(), 400.into()],
            "Contents" => content_id,
        });
        page_ids.push(page_id);
    }
    document.objects.insert(
        pages_id,
        Object::Dictionary(dictionary! {
            "Type" => "Pages",
            "Kids" => page_ids.iter().map(|id| Object::Reference(*id)).collect::<Vec<_>>(),
            "Count" => page_count as i64,
        }),
    );
    (document, pages_id, page_ids)
}

fn finish(document: &mut Document, pages_id: ObjectId, extra: lopdf::Dictionary) -> Vec<u8> {
    let mut catalog = extra;
    catalog.set("Type", Object::Name(b"Catalog".to_vec()));
    catalog.set("Pages", Object::Reference(pages_id));
    let catalog_id = document.add_object(catalog);
    document.trailer.set("Root", catalog_id);
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");
    bytes
}

#[test]
fn reads_outline_destinations_and_nested_entries() {
    let (mut document, pages_id, pages) = blank_document(2);
    let outlines_id = document.new_object_id();
    let item_a = document.new_object_id();
    let item_b = document.new_object_id();
    let item_c = document.new_object_id();
    let item_d = document.new_object_id();

    document.objects.insert(
        outlines_id,
        Object::Dictionary(dictionary! {
            "First" => Object::Reference(item_a),
            "Last" => Object::Reference(item_a),
            "Count" => 1,
        }),
    );
    document.objects.insert(
        item_a,
        Object::Dictionary(dictionary! {
            "Title" => pdf_string(utf16be("第一章")),
            "Parent" => Object::Reference(outlines_id),
            "Dest" => Object::Array(vec![
                Object::Reference(pages[0]),
                Object::Name(b"XYZ".to_vec()),
                20.into(),
                300.into(),
                Object::Null,
            ]),
            "First" => Object::Reference(item_b),
            "Last" => Object::Reference(item_d),
            "Count" => 3,
        }),
    );
    document.objects.insert(
        item_b,
        Object::Dictionary(dictionary! {
            "Title" => Object::String(b"Kids".to_vec(), StringFormat::Literal),
            "Parent" => Object::Reference(item_a),
            "Next" => Object::Reference(item_c),
            "Dest" => Object::String(b"intro".to_vec(), StringFormat::Literal),
        }),
    );
    document.objects.insert(
        item_c,
        Object::Dictionary(dictionary! {
            "Title" => Object::String(b"Legacy".to_vec(), StringFormat::Literal),
            "Parent" => Object::Reference(item_a),
            "Prev" => Object::Reference(item_b),
            "Next" => Object::Reference(item_d),
            "A" => dictionary! {
                "S" => Object::Name(b"GoTo".to_vec()),
                "D" => Object::Name(b"legacy".to_vec()),
            },
        }),
    );
    document.objects.insert(
        item_d,
        Object::Dictionary(dictionary! {
            "Title" => Object::String(b"Rectangle".to_vec(), StringFormat::Literal),
            "Parent" => Object::Reference(item_a),
            "Prev" => Object::Reference(item_c),
            "Dest" => Object::Array(vec![
                Object::Reference(pages[0]),
                Object::Name(b"FitR".to_vec()),
                10.into(),
                20.into(),
                110.into(),
                220.into(),
            ]),
        }),
    );

    let dest_tree_leaf = document.add_object(dictionary! {
        "Names" => Object::Array(vec![
            Object::String(b"intro".to_vec(), StringFormat::Literal),
            Object::Array(vec![Object::Reference(pages[1]), Object::Name(b"Fit".to_vec())]),
        ]),
    });
    let dest_tree = document.add_object(dictionary! {
        "Kids" => Object::Array(vec![Object::Reference(dest_tree_leaf)]),
    });
    let names = document.add_object(dictionary! {
        "Dests" => Object::Reference(dest_tree),
    });
    let extra = dictionary! {
        "Outlines" => Object::Reference(outlines_id),
        "Names" => Object::Reference(names),
        "Dests" => dictionary! {
            "legacy" => Object::Array(vec![
                Object::Reference(pages[0]),
                Object::Name(b"FitH".to_vec()),
                150.into(),
            ]),
        },
    };
    let bytes = finish(&mut document, pages_id, extra);

    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let outline = &reader.info().outline;
    assert_eq!(outline.len(), 1, "outline: {outline:?}");
    let root = &outline[0];
    assert_eq!(root.title, "第一章");
    assert_eq!(root.destination.page, 0);
    assert!((root.destination.point.x - 20.0 * PT_TO_MM).abs() < 0.01);
    assert!((root.destination.point.y - 100.0 * PT_TO_MM).abs() < 0.01);

    let children = &root.children;
    assert_eq!(children.len(), 3, "children: {children:?}");
    assert_eq!(children[0].title, "Kids");
    assert_eq!(children[0].destination.page, 1);
    assert!(children[0].destination.point.x.abs() < 1e-6);
    assert!(children[0].destination.point.y.abs() < 1e-6);

    assert_eq!(children[1].title, "Legacy");
    assert_eq!(children[1].destination.page, 0);
    assert!(children[1].destination.point.x.abs() < 1e-6);
    assert!((children[1].destination.point.y - 250.0 * PT_TO_MM).abs() < 0.01);

    assert_eq!(children[2].title, "Rectangle");
    assert_eq!(children[2].destination.page, 0);
    assert!((children[2].destination.point.x - 10.0 * PT_TO_MM).abs() < 0.01);
    assert!((children[2].destination.point.y - 180.0 * PT_TO_MM).abs() < 0.01);
}

#[test]
fn reads_embedded_files_with_unicode_names_and_filters() {
    let (mut document, pages_id, _) = blank_document(1);

    let payload = b"hello world";
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(payload).expect("compress");
    let compressed = encoder.finish().expect("finish");

    let unicode_stream = document.add_object(Stream::new(
        dictionary! {
            "Type" => "EmbeddedFile",
            "Subtype" => Object::Name(b"text/plain".to_vec()),
            "Filter" => Object::Name(b"FlateDecode".to_vec()),
        },
        compressed,
    ));
    let ignored_stream = document.add_object(Stream::new(
        dictionary! {
            "Type" => "EmbeddedFile",
            "Subtype" => Object::Name(b"application/octet-stream".to_vec()),
        },
        b"wrong".to_vec(),
    ));
    let binary_stream = document.add_object(Stream::new(
        dictionary! { "Type" => "EmbeddedFile" },
        b"abc".to_vec(),
    ));

    let unicode_spec = document.add_object(dictionary! {
        "Type" => "Filespec",
        "F" => Object::String(b"legacy.txt".to_vec(), StringFormat::Literal),
        "UF" => pdf_string(utf16be("说明.txt")),
        "EF" => dictionary! {
            "F" => Object::Reference(ignored_stream),
            "UF" => Object::Reference(unicode_stream),
        },
    });
    let binary_spec = document.add_object(dictionary! {
        "Type" => "Filespec",
        "F" => Object::String(b"notes.bin".to_vec(), StringFormat::Literal),
        "EF" => dictionary! { "F" => Object::Reference(binary_stream) },
    });
    let leaf = document.add_object(dictionary! {
        "Names" => Object::Array(vec![
            Object::String(b"b".to_vec(), StringFormat::Literal),
            Object::Reference(binary_spec),
            Object::String(b"a".to_vec(), StringFormat::Literal),
            Object::Reference(unicode_spec),
        ]),
    });
    let files_tree = document.add_object(dictionary! {
        "Kids" => Object::Array(vec![Object::Reference(leaf)]),
    });
    let names = document.add_object(dictionary! {
        "EmbeddedFiles" => Object::Reference(files_tree),
    });
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! { "Names" => Object::Reference(names) },
    );

    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let attachments = reader.info().attachments.clone();
    assert_eq!(attachments.len(), 2, "attachments: {attachments:?}");
    let binary = attachments
        .iter()
        .find(|attachment| attachment.name == "notes.bin")
        .expect("binary attachment");
    assert_eq!(binary.format.as_deref(), Some("bin"));
    assert_eq!(binary.size, 3);
    assert_eq!(
        &reader.load_attachment(binary.id).expect("binary")[..],
        b"abc"
    );

    let unicode = attachments
        .iter()
        .find(|attachment| attachment.name == "说明.txt")
        .expect("unicode attachment");
    assert_eq!(unicode.format.as_deref(), Some("text/plain"));
    assert_eq!(unicode.size, payload.len() as u64);
    assert_eq!(
        &reader.load_attachment(unicode.id).expect("unicode")[..],
        payload
    );
}

#[test]
fn classifies_encrypted_pdf_passwords() {
    let user = include_bytes!("fixtures/encrypted_user.pdf");
    let error = HayroPdfDocument::open_bytes(user.to_vec())
        .err()
        .expect("password required");
    assert!(matches!(error, PdfError::PasswordRequired));
    let error =
        HayroPdfDocument::open_bytes_with_fonts_and_password(user.to_vec(), None, Some("wrong"))
            .err()
            .expect("wrong password");
    assert!(matches!(error, PdfError::PasswordIncorrect));
    let mut reader =
        HayroPdfDocument::open_bytes_with_fonts_and_password(user.to_vec(), None, Some("user"))
            .expect("open");
    assert_eq!(reader.info().page_count, 1);
    let page = reader.load_page(0).expect("page");
    assert!(!page.content.root.children.is_empty());

    let owner = include_bytes!("fixtures/encrypted_owner.pdf");
    let reader = HayroPdfDocument::open_bytes(owner.to_vec()).expect("permission-only");
    assert_eq!(reader.info().page_count, 1);
}
