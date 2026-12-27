//! hayro-syntax backend tests for outlines, attachments and passwords.

#![cfg(feature = "hayro-syntax")]

use std::io::Write as _;

use lopdf::{Document, Object, ObjectId, Stream, StringFormat, dictionary};
use ofdbox_folio_ir::{
    BlendMode, ColorSource, ColorSourceSpace, DateTime, DiagnosticCode, DocumentSource, Element,
    FixedDocument, ImageColorSpace, ImageElement, LineCap, LineJoin, LinkTarget, Matrix, MeshFill,
    NativeFill, Paint, PathElement, Point, Rect, Rgba, TextElement, TilingElement,
};
use ofdbox_folio_pdf::hayro::HayroPdfDocument;
use ofdbox_folio_pdf::{PdfError, PdfOptions, write_fixed};
use ofdbox_folio_render::{CpuRenderer, RasterTarget};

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
        "Params" => dictionary! {
            "CreationDate" => Object::String(b"D:20260101120000+08'00'".to_vec(), StringFormat::Literal)
        }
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
        binary.created,
        Some(DateTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 12,
            minute: 0,
            second: 0,
            utc_offset_minutes: 480
        })
    );
    assert_eq!(
        &reader.load_attachment(binary.id).expect("binary")[..],
        b"abc"
    );

    let unicode = attachments
        .iter()
        .find(|attachment| attachment.name == "说明.txt")
        .expect("unicode attachment");
    assert_eq!(unicode.format.as_deref(), Some("text/plain"));
    assert_eq!(unicode.created, None);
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

fn single_page_with_content(content: &str, resources: Option<lopdf::Dictionary>) -> Vec<u8> {
    let (mut document, pages_id, pages) = blank_document(1);
    let content_id = document.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    if let Some(resources) = resources {
        page.set("Resources", resources);
    }
    finish(&mut document, pages_id, dictionary! {})
}

fn find_path(element: &Element) -> Option<&PathElement> {
    match element {
        Element::Path(path) => Some(path),
        Element::Group(group) => group.children.iter().find_map(find_path),
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().find_map(find_path)
        }
        _ => None,
    }
}

fn find_text(element: &Element) -> Option<&TextElement> {
    match element {
        Element::Text(text) => Some(text),
        Element::Group(group) => group.children.iter().find_map(find_text),
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().find_map(find_text)
        }
        _ => None,
    }
}

fn collect_texts<'a>(element: &'a Element, texts: &mut Vec<&'a TextElement>) {
    match element {
        Element::Text(text) => texts.push(text),
        Element::Group(group) => {
            for child in &group.children {
                collect_texts(child, texts);
            }
        }
        Element::OptionalContent(optional) if optional.visible => {
            for child in &optional.children {
                collect_texts(child, texts);
            }
        }
        _ => {}
    }
}

fn path_clip_depth(element: &Element, clips: usize) -> Option<usize> {
    match element {
        Element::Path(_) => Some(clips),
        Element::Group(group) => {
            let clips = clips + usize::from(group.clip.is_some());
            group
                .children
                .iter()
                .find_map(|child| path_clip_depth(child, clips))
        }
        Element::OptionalContent(optional) if optional.visible => optional
            .children
            .iter()
            .find_map(|child| path_clip_depth(child, clips)),
        _ => None,
    }
}

fn count_paths(element: &Element) -> usize {
    match element {
        Element::Path(_) => 1,
        Element::Group(group) => group.children.iter().map(count_paths).sum(),
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().map(count_paths).sum()
        }
        _ => 0,
    }
}

fn find_tiling(element: &Element) -> Option<&TilingElement> {
    match element {
        Element::Group(group) => group
            .tiling
            .as_deref()
            .or_else(|| group.children.iter().find_map(find_tiling)),
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().find_map(find_tiling)
        }
        _ => None,
    }
}

fn tiling_clip_depth(element: &Element, clips: usize) -> Option<usize> {
    match element {
        Element::Group(group) => {
            let clips = clips + usize::from(group.clip.is_some());
            if group.tiling.is_some() {
                return Some(clips);
            }
            group
                .children
                .iter()
                .find_map(|child| tiling_clip_depth(child, clips))
        }
        Element::OptionalContent(optional) if optional.visible => optional
            .children
            .iter()
            .find_map(|child| tiling_clip_depth(child, clips)),
        _ => None,
    }
}

fn find_image(element: &Element) -> Option<&ImageElement> {
    match element {
        Element::Image(image) => Some(image),
        Element::Group(group) => group.children.iter().find_map(find_image),
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().find_map(find_image)
        }
        _ => None,
    }
}

fn find_native_mesh(element: &Element) -> Option<&MeshFill> {
    match element {
        Element::Group(group) => {
            if let Some(NativeFill::Mesh(mesh)) = group.native_fill.as_deref() {
                return Some(mesh);
            }
            group.children.iter().find_map(find_native_mesh)
        }
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().find_map(find_native_mesh)
        }
        _ => None,
    }
}

fn first_clip_bounds(element: &Element) -> Option<Rect> {
    match element {
        Element::Group(group) => {
            if let Some(clip) = &group.clip {
                return clip.path.bounds();
            }
            group.children.iter().find_map(first_clip_bounds)
        }
        Element::OptionalContent(optional) if optional.visible => {
            optional.children.iter().find_map(first_clip_bounds)
        }
        _ => None,
    }
}

fn vertical_type0_fixture(content: &str) -> Vec<u8> {
    let mut document =
        Document::load_mem(include_bytes!("fixtures/hayro-simple-text.pdf")).expect("fixture");
    let type0_id = document
        .objects
        .iter()
        .find_map(|(id, object)| {
            let dict = object.as_dict().ok()?;
            match dict.get(b"Subtype") {
                Ok(Object::Name(name)) if name.as_slice() == b"Type0" => Some(*id),
                _ => None,
            }
        })
        .expect("Type0 font");
    let descendant_id = match document.objects.get_mut(&type0_id).expect("font") {
        lopdf::Object::Dictionary(dict) => {
            dict.set("Encoding", Object::Name(b"Identity-V".to_vec()));
            match dict.get(b"DescendantFonts").expect("descendants") {
                Object::Array(array) => match array.first().expect("descendant") {
                    Object::Reference(id) => *id,
                    _ => panic!("descendant must be a reference"),
                },
                _ => panic!("DescendantFonts must be an array"),
            }
        }
        _ => panic!("font dictionary"),
    };
    let descendant = document
        .objects
        .get_mut(&descendant_id)
        .expect("descendant")
        .as_dict_mut()
        .expect("descendant dict");
    descendant.set("DW2", Object::Array(vec![880.into(), (-1000).into()]));
    descendant.set(
        "W2",
        Object::Array(vec![
            43.into(),
            Object::Array(vec![(-500).into(), 400.into(), 880.into()]),
            44.into(),
            44.into(),
            (-700).into(),
            450.into(),
            850.into(),
        ]),
    );
    let page_id = *document.get_pages().values().next().expect("page");
    let content_id = document.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
    let page = document
        .objects
        .get_mut(&page_id)
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");
    bytes
}

fn fixture_page_with_content(content: &str) -> Vec<u8> {
    let mut document =
        Document::load_mem(include_bytes!("fixtures/hayro-simple-text.pdf")).expect("fixture");
    let page_id = *document.get_pages().values().next().expect("page");
    let content_id = document.add_object(Stream::new(dictionary! {}, content.as_bytes().to_vec()));
    let page = document
        .objects
        .get_mut(&page_id)
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");
    bytes
}

#[test]
fn reads_line_styles_and_ext_g_state_stroke_state() {
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "q 2 w 1 J 1 j 5 M [3 4] 1 d 0 0 m 100 100 l S Q",
        None,
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("path");
    let stroke = path.stroke.as_ref().expect("stroke");
    assert!((stroke.style.width - 2.0 * PT_TO_MM).abs() < 1e-9);
    assert_eq!(stroke.style.cap, LineCap::Round);
    assert_eq!(stroke.style.join, LineJoin::Round);
    assert!((stroke.style.miter_limit - 5.0).abs() < 1e-9);
    assert_eq!(stroke.style.dash, vec![3.0 * PT_TO_MM, 4.0 * PT_TO_MM]);
    assert!((stroke.style.dash_offset - PT_TO_MM).abs() < 1e-9);

    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "LW" => 3.0,
                "LC" => 2.0,
                "LJ" => 1.0,
                "ML" => 6.0,
                "D" => Object::Array(vec![
                    Object::Array(vec![2.into(), 5.into()]),
                    1.into()
                ])
            }
        }
    };
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "q /GS1 gs 0 0 m 50 50 l S Q",
        Some(resources),
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("path");
    let stroke = path.stroke.as_ref().expect("stroke");
    assert!((stroke.style.width - 3.0 * PT_TO_MM).abs() < 1e-9);
    assert_eq!(stroke.style.cap, LineCap::Square);
    assert_eq!(stroke.style.join, LineJoin::Round);
    assert!((stroke.style.miter_limit - 6.0).abs() < 1e-9);
    assert_eq!(stroke.style.dash, vec![2.0 * PT_TO_MM, 5.0 * PT_TO_MM]);
    assert!((stroke.style.dash_offset - PT_TO_MM).abs() < 1e-9);
}

#[test]
fn intersects_nested_clips_and_form_bbox_clips() {
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "0 0 100 100 re W n 50 0 100 100 re W n 0 0 50 50 re f",
        None,
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .find_map(|child| path_clip_depth(child, 0)),
        Some(2)
    );

    let (mut document, pages_id, pages) = blank_document(1);
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 20.into()]
        },
        b"0 0 100 100 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! { "XObject" => dictionary! { "Fm1" => form_id } },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .find_map(|child| path_clip_depth(child, 0)),
        Some(1)
    );
    assert!(
        page.content
            .root
            .children
            .iter()
            .find_map(find_path)
            .is_some()
    );
}

#[test]
fn reads_text_render_modes_and_rise() {
    let bytes = fixture_page_with_content(
        "q BT /Arial 24 Tf 1 0 0 1 40 120 Tm 2 Tr 0 1 0 rg 2 0 0 RG 3 Ts [<002b>] TJ ET Q",
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let text = page
        .content
        .root
        .children
        .iter()
        .find_map(find_text)
        .expect("text");
    assert_eq!(text.run.glyphs.len(), 1);
    assert!((text.run.glyphs[0].y - 3.0).abs() < 1e-9);
    let Some(Paint::Color(fill)) = text.fill.as_ref() else {
        panic!("fill missing: {:?}", text.fill);
    };
    assert_eq!((fill.r, fill.g, fill.b), (0, 255, 0));
    let stroke = text.stroke.as_ref().expect("stroke");
    let Paint::Color(color) = &stroke.paint else {
        panic!("stroke paint: {:?}", stroke.paint);
    };
    assert_eq!((color.r, color.g, color.b), (255, 0, 0));
    assert!((stroke.style.width - PT_TO_MM).abs() < 1e-9);

    let bytes =
        fixture_page_with_content("q BT /Arial 24 Tf 1 0 0 1 40 120 Tm 3 Tr [<002b>] TJ ET Q");
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let text = page
        .content
        .root
        .children
        .iter()
        .find_map(find_text)
        .expect("invisible text still in the text layer");
    assert!(text.fill.is_none());
    assert!(text.stroke.is_none());
}

#[test]
fn lays_out_vertical_type0_text_with_w2_and_dw2_metrics() {
    let bytes =
        vertical_type0_fixture("q BT /Arial 10 Tf 1 0 0 1 100 150 Tm [<002b002c002d>] TJ ET Q");
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let text = page
        .content
        .root
        .children
        .iter()
        .find_map(find_text)
        .expect("text");
    assert_eq!(text.run.glyphs.len(), 3);
    assert!(!page.text.plain_text().is_empty());
    let expected = [(-4.0, 8.8), (-4.5, 13.5), (-2.5, 20.8)];
    for (glyph, (x, y)) in text.run.glyphs.iter().zip(expected) {
        assert!((glyph.x - x).abs() < 1.0e-9, "glyph x: {glyph:?}");
        assert!((glyph.y - y).abs() < 1.0e-9, "glyph y: {glyph:?}");
    }

    let bytes =
        vertical_type0_fixture("q BT /Arial 10 Tf 1 0 0 1 100 150 Tm [<002b> 500 <002c>] TJ ET Q");
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut texts = Vec::new();
    let root = Element::Group(page.content.root.clone());
    collect_texts(&root, &mut texts);
    assert_eq!(texts.len(), 2);
    assert!((texts[0].transform.f - 150.0).abs() < 1.0e-9);
    assert!((texts[1].transform.f - 140.0).abs() < 1.0e-9);
    assert!((texts[1].run.glyphs[0].y - 8.5).abs() < 1.0e-9);
}

#[test]
fn renders_vertical_type0_text_downward() {
    let bytes = vertical_type0_fixture(
        "q BT /Arial 20 Tf 1 0 0 rg 1 0 0 1 100 150 Tm [<002b002c002d>] TJ ET Q",
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let data = target.data();
    let mut rows = Vec::new();
    let mut red = 0usize;
    for (index, pixel) in data.as_chunks::<4>().0.iter().enumerate() {
        if pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80 {
            red += 1;
            rows.push(index / width);
        }
    }
    assert!(red > 40, "vertical glyphs should paint red: {red}");
    let min_row = *rows.iter().min().unwrap();
    let max_row = *rows.iter().max().unwrap();
    assert!(
        min_row > 55 && min_row < 100,
        "first vertical glyph should sit below the top of the column: {min_row}..{max_row}"
    );
    assert!(
        max_row > 90 && max_row < 150,
        "vertical glyphs should paint down the column: {min_row}..{max_row}"
    );
    assert!(
        max_row - min_row > 25,
        "vertical pen should move downward: {}",
        max_row - min_row
    );
}

#[test]
fn resolves_vertical_type0_writing_from_a_cmap_stream() {
    let mut document =
        Document::load_mem(include_bytes!("fixtures/hayro-simple-text.pdf")).expect("fixture");
    let type0_id = document
        .objects
        .iter()
        .find_map(|(id, object)| {
            let dict = object.as_dict().ok()?;
            match dict.get(b"Subtype") {
                Ok(Object::Name(name)) if name.as_slice() == b"Type0" => Some(*id),
                _ => None,
            }
        })
        .expect("Type0 font");
    let cmap_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CIDInit /ProcSet findresource begin 12 dict begin begincmap /WMode 1 def endcmap end end".to_vec(),
    ));
    match document.objects.get_mut(&type0_id).expect("font") {
        lopdf::Object::Dictionary(dict) => {
            dict.set("Encoding", cmap_id);
        }
        _ => panic!("font dictionary"),
    }
    let page_id = *document.get_pages().values().next().expect("page");
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /Arial 10 Tf 1 0 0 1 100 150 Tm [<002c>] TJ ET".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&page_id)
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let text = page
        .content
        .root
        .children
        .iter()
        .find_map(find_text)
        .expect("text");
    assert_eq!(text.run.glyphs.len(), 1);
    assert!((text.run.glyphs[0].x + 1.385).abs() < 1.0e-9);
    assert!((text.run.glyphs[0].y - 8.8).abs() < 1.0e-9);
}

#[test]
fn renders_acroform_field_value_without_appearance_stream() {
    let mut document =
        Document::load_mem(include_bytes!("fixtures/hayro-simple-text.pdf")).expect("fixture");
    let font_id = document
        .objects
        .iter()
        .find_map(|(id, object)| {
            let dict = object.as_dict().ok()?;
            match dict.get(b"Subtype") {
                Ok(Object::Name(name)) if name.as_slice() == b"Type0" => Some(*id),
                _ => None,
            }
        })
        .expect("Type0 font");
    let page_id = *document.get_pages().values().next().expect("page");
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let field_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::String(b"name".to_vec(), StringFormat::Literal),
        "V" => Object::String(b"H".to_vec(), StringFormat::Literal),
        "DA" => Object::String(b"/Arial 12 Tf 1 0 0 rg".to_vec(), StringFormat::Literal),
        "Rect" => vec![40.into(), 60.into(), 240.into(), 100.into()],
        "F" => 4
    });
    let page = document
        .objects
        .get_mut(&page_id)
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
    let root_id = match document.trailer.get(b"Root").expect("root") {
        Object::Reference(id) => *id,
        _ => panic!("root reference"),
    };
    document.get_dictionary_mut(root_id).expect("catalog").set(
        "AcroForm",
        dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
            "DR" => dictionary! {
                "Font" => dictionary! { "Arial" => Object::Reference(font_id) }
            },
            "NeedAppearances" => false
        },
    );
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let text = page
        .content
        .root
        .children
        .iter()
        .find_map(find_text)
        .expect("fallback text");
    assert_eq!(text.run.text, "H");
    assert!(
        matches!(&text.fill, Some(Paint::Color(color)) if color.r > 200 && color.g < 50 && color.b < 50),
        "fallback fill: {:?}",
        text.fill
    );
    assert_eq!(text.run.glyphs.len(), 1);
    assert_ne!(text.run.glyphs[0].id, 0);
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let red = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80)
        .count();
    assert!(red > 10, "fallback field value should render red: {red}");
}

#[cfg(feature = "lopdf-pdf")]
#[test]
fn fills_acroform_with_embedded_type0_font_and_renders() {
    let mut document =
        Document::load_mem(include_bytes!("fixtures/hayro-simple-text.pdf")).expect("fixture");
    let font_id = document
        .objects
        .iter()
        .find_map(|(id, object)| {
            let dict = object.as_dict().ok()?;
            match dict.get(b"Subtype") {
                Ok(Object::Name(name)) if name.as_slice() == b"Type0" => Some(*id),
                _ => None,
            }
        })
        .expect("Type0 font");
    let page_id = *document.get_pages().values().next().expect("page");
    let content_id = document.add_object(Stream::new(dictionary! {}, Vec::new()));
    let field_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "FT" => "Tx",
        "T" => Object::String(b"name".to_vec(), StringFormat::Literal),
        "DA" => Object::String(b"/Arial 12 Tf 1 0 0 rg".to_vec(), StringFormat::Literal),
        "Rect" => vec![40.into(), 60.into(), 240.into(), 100.into()],
        "F" => 4
    });
    let page = document
        .objects
        .get_mut(&page_id)
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set("Annots", Object::Array(vec![Object::Reference(field_id)]));
    let root_id = match document.trailer.get(b"Root").expect("root") {
        Object::Reference(id) => *id,
        _ => panic!("root reference"),
    };
    document.get_dictionary_mut(root_id).expect("catalog").set(
        "AcroForm",
        dictionary! {
            "Fields" => vec![Object::Reference(field_id)],
            "DR" => dictionary! {
                "Font" => dictionary! { "Arial" => Object::Reference(font_id) }
            },
            "NeedAppearances" => true
        },
    );
    let mut bytes = Vec::new();
    document.save_to(&mut bytes).expect("save");
    let filled = ofdbox_folio_pdf::fill_acroform(&bytes, &[("name", "H")]).expect("fill");
    let mut reader = HayroPdfDocument::open_bytes(filled).expect("open filled");
    let page = reader.load_page(0).expect("page");
    let text = page
        .content
        .root
        .children
        .iter()
        .find_map(find_text)
        .expect("filled appearance text");
    assert_eq!(text.run.text, "H");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let red = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 180 && pixel[1] < 80 && pixel[2] < 80)
        .count();
    assert!(red > 10, "filled Type0 appearance should render red: {red}");
}

#[test]
fn converts_lab_and_indexed_fill_colors() {
    let resources = dictionary! {
        "ColorSpace" => dictionary! {
            "LabCS" => Object::Array(vec![
                Object::Name(b"Lab".to_vec()),
                Object::Array(vec![0.9642.into(), 1.into(), 0.8249.into()]),
                Object::Array(vec![(-100).into(), 100.into(), (-100).into(), 100.into()])
            ]),
            "IdxCS" => Object::Array(vec![
                Object::Name(b"Indexed".to_vec()),
                Object::Name(b"DeviceRGB".to_vec()),
                1.into(),
                lopdf::Object::String(vec![255, 0, 0, 0, 255, 0], StringFormat::Hexadecimal)
            ])
        }
    };
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "q /LabCS cs 50 0 0 sc 0 0 10 10 re f \
         /IdxCS cs 1 sc 20 0 10 10 re f Q",
        Some(resources),
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    let mut fills = Vec::new();
    fn collect_fills(element: &Element, fills: &mut Vec<(u8, u8, u8)>) {
        match element {
            Element::Path(path) => {
                if let Some(Paint::Color(color)) = &path.fill {
                    fills.push((color.r, color.g, color.b));
                }
            }
            Element::Group(group) => {
                for child in &group.children {
                    collect_fills(child, fills);
                }
            }
            _ => {}
        }
    }
    for child in &page.content.root.children {
        collect_fills(child, &mut fills);
    }
    assert_eq!(fills.len(), 2, "fills: {fills:?}");
    let (r, g, b) = fills[0];
    assert_eq!(r, g);
    assert_eq!(g, b);
    assert!((100..=140).contains(&r), "Lab gray was {r}");
    assert_eq!(fills[1], (0, 255, 0), "indexed lookup");
}

#[test]
fn maps_separation_tints_through_lab_alternate_space() {
    let resources = dictionary! {
        "ColorSpace" => dictionary! {
            "SepCS" => Object::Array(vec![
                Object::Name(b"Separation".to_vec()),
                Object::Name(b"Spot".to_vec()),
                Object::Array(vec![
                    Object::Name(b"Lab".to_vec()),
                    Object::Array(vec![0.9642.into(), 1.into(), 0.8249.into()]),
                    Object::Array(vec![(-100).into(), 100.into(), (-100).into(), 100.into()])
                ]),
                Object::Dictionary(dictionary! {
                    "FunctionType" => 2,
                    "C0" => vec![0.into(), 0.into(), 0.into()],
                    "C1" => vec![100.into(), 0.into(), 0.into()]
                })
            ])
        }
    };
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "q /SepCS cs 1 sc 0 0 10 10 re f Q",
        Some(resources),
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("path");
    let Some(Paint::Color(color)) = &path.fill else {
        panic!("missing fill: {:?}", path.fill);
    };
    assert!(color.r > 240 && color.g > 240 && color.b > 240);
}

#[test]
fn reads_gradient_patterns_and_shading_matrix() {
    let (mut document, pages_id, pages) = blank_document(1);
    let shading = dictionary! {
        "ShadingType" => 2,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
        "Function" => dictionary! {
            "FunctionType" => 2,
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()]
        },
        "Matrix" => vec![2.into(), 0.into(), 0.into(), 2.into(), 5.into(), 5.into()],
        "BBox" => vec![0.into(), 0.into(), 5.into(), 5.into()]
    };
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 2,
            "Shading" => shading
        },
        Vec::new(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 50 50 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut gradients = Vec::new();
    fn collect_gradients(element: &Element, gradients: &mut Vec<(f64, f64, f64)>) {
        match element {
            Element::Path(path) => {
                if let Some(Paint::LinearGradient(_)) = &path.fill {
                    gradients.push((path.transform.a, path.transform.d, path.transform.e));
                }
            }
            Element::Group(group) => {
                for child in &group.children {
                    collect_gradients(child, gradients);
                }
            }
            _ => {}
        }
    }
    for child in &page.content.root.children {
        collect_gradients(child, &mut gradients);
    }
    assert_eq!(gradients.len(), 1, "gradients: {gradients:?}");
    assert!((gradients[0].0 - 2.0).abs() < 1e-9);
    assert!((gradients[0].1 - 2.0).abs() < 1e-9);
    assert!((gradients[0].2 - 5.0).abs() < 1e-9);
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .find_map(|child| path_clip_depth(child, 0)),
        Some(2),
        "pattern fill must be clipped to the fill path and shading BBox"
    );
    fn find_gradient_clip_bounds(element: &Element) -> Option<Rect> {
        match element {
            Element::Group(group) => {
                if let Some(clip) = &group.clip
                    && group.children.iter().any(|child| {
                        matches!(
                            child,
                            Element::Path(path)
                                if matches!(path.fill, Some(Paint::LinearGradient(_)))
                        )
                    })
                {
                    return clip.path.bounds();
                }
                group.children.iter().find_map(find_gradient_clip_bounds)
            }
            _ => None,
        }
    }
    let bbox_bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(find_gradient_clip_bounds)
        .expect("shading BBox clip");
    assert!((bbox_bounds.x - 5.0).abs() < 0.01, "{bbox_bounds:?}");
    assert!((bbox_bounds.y - 5.0).abs() < 0.01, "{bbox_bounds:?}");
    assert!((bbox_bounds.width - 10.0).abs() < 0.01, "{bbox_bounds:?}");
    assert!((bbox_bounds.height - 10.0).abs() < 0.01, "{bbox_bounds:?}");
}

#[test]
fn reads_annotation_device_color_sources() {
    let (mut document, pages_id, pages) = blank_document(1);
    let mut annotations = Vec::new();
    for (name, color, source) in [
        ("gray", vec![Object::Real(0.25)], ColorSource::Gray(0.25)),
        (
            "rgb",
            vec![Object::Real(0.2), Object::Real(0.4), Object::Real(0.6)],
            ColorSource::Rgb([0.2, 0.4, 0.6]),
        ),
        (
            "cmyk",
            vec![
                Object::Real(0.2),
                Object::Real(0.4),
                Object::Real(0.6),
                Object::Real(0.1),
            ],
            ColorSource::Cmyk([0.2, 0.4, 0.6, 0.1]),
        ),
    ] {
        let id = document.add_object(dictionary! {
            "Type" => "Annot",
            "Subtype" => "Square",
            "Rect" => vec![10.into(), 10.into(), 100.into(), 50.into()],
            "NM" => Object::String(name.as_bytes().to_vec(), StringFormat::Literal),
            "C" => color,
        });
        annotations.push((name, id, source));
    }
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set(
        "Annots",
        annotations
            .iter()
            .map(|(_, id, _)| Object::Reference(*id))
            .collect::<Vec<_>>(),
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let info = reader.info();
    for (name, _, source) in annotations {
        let annotation = info
            .annotations
            .iter()
            .find(|annotation| annotation.name.as_deref() == Some(name))
            .expect("annotation");
        let color = annotation.color.clone().expect("annotation color");
        assert_eq!(color.color_source(), Some(source));
    }
}

#[test]
fn evaluates_stitching_shading_functions() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "Sh1" => dictionary! {
                "ShadingType" => 2,
                "ColorSpace" => "DeviceRGB",
                "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
                "Function" => dictionary! {
                    "FunctionType" => 3,
                    "Functions" => vec![
                        Object::Dictionary(dictionary! {
                            "FunctionType" => 2,
                            "C0" => vec![1.into(), 0.into(), 0.into()],
                            "C1" => vec![0.into(), 0.into(), 1.into()]
                        }),
                        Object::Dictionary(dictionary! {
                            "FunctionType" => 2,
                            "C0" => vec![0.into(), 0.into(), 1.into()],
                            "C1" => vec![0.into(), 1.into(), 0.into()]
                        })
                    ],
                    "Bounds" => vec![0.5.into()],
                    "Encode" => vec![0.into(), 1.into(), 0.into(), 1.into()]
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("q /Sh1 sh Q", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let gradient = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| match &path.fill {
            Some(Paint::LinearGradient(gradient)) => Some(gradient),
            _ => None,
        })
        .expect("gradient");
    assert_eq!(gradient.stops.len(), 33);
    let first = gradient.stops.first().expect("first").color.clone();
    let last = gradient.stops.last().expect("last").color.clone();
    assert_eq!((first.r, first.g, first.b), (255, 0, 0));
    assert_eq!((last.r, last.g, last.b), (0, 255, 0));
}

#[test]
fn reads_shading_device_color_sources() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "Sh1" => dictionary! {
                "ShadingType" => 2,
                "ColorSpace" => "DeviceCMYK",
                "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
                "Function" => dictionary! {
                    "FunctionType" => 2,
                    "C0" => vec![0.2.into(), 0.4.into(), 0.6.into(), 0.1.into()],
                    "C1" => vec![0.into(), 0.into(), 0.into(), 1.into()],
                    "N" => 1
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("q /Sh1 sh Q", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let gradient = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| match &path.fill {
            Some(Paint::LinearGradient(gradient)) => Some(gradient),
            _ => None,
        })
        .expect("gradient");
    assert_eq!(
        gradient.stops.first().expect("first").color.color_source(),
        Some(ColorSource::Cmyk([0.2, 0.4, 0.6, 0.1]))
    );
    assert_eq!(
        gradient.stops.last().expect("last").color.color_source(),
        Some(ColorSource::Cmyk([0.0, 0.0, 0.0, 1.0]))
    );
}

#[test]
fn expands_tiling_patterns_with_step_and_matrix() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 3,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 20,
            "YStep" => 15,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 5.into(), 5.into()]
        },
        b"0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 100 100 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let tiling = page
        .content
        .root
        .children
        .iter()
        .find_map(find_tiling)
        .expect("tiling pattern");
    assert_eq!(tiling.cell_width, 20.0);
    assert_eq!(tiling.cell_height, 15.0);
    assert_eq!(tiling.transform, Matrix::new(1.0, 0.0, 0.0, 1.0, 5.0, 5.0));
    assert_eq!(tiling.bbox, Some(Rect::new(0.0, 0.0, 10.0, 10.0)));
    assert_eq!(tiling.tiling_type, 3);
    assert!(tiling.bbox_clip.is_some());
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .find_map(|child| tiling_clip_depth(child, 0)),
        Some(1),
        "tiled pattern fill must be clipped to the fill path and pattern BBox"
    );
}

#[test]
fn writes_tiling_patterns_natively() {
    let (mut document, pages_id, pages) = blank_document(1);
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceRGB"
        },
        vec![255, 0, 0],
    ));
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 3,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 20,
            "YStep" => 15,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 5.into(), 5.into()],
            "Group" => dictionary! { "S" => "Transparency", "I" => true }
        },
        b"q 10 0 0 10 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 100 100 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => image_id },
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let original = page
        .content
        .root
        .children
        .iter()
        .find_map(find_tiling)
        .expect("original tiling");
    assert_eq!(original.cell_width, 20.0);
    assert_eq!(original.cell_height, 15.0);
    assert_eq!(
        original.transform,
        Matrix::new(1.0, 0.0, 0.0, 1.0, 5.0, 5.0)
    );
    assert_eq!(original.tiling_type, 3);
    assert!(original.isolated);

    let mut fixed = FixedDocument::default();
    let original_red = red_pixels(&page);
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let text = String::from_utf8_lossy(&written);
    assert!(text.contains("/Type /Pattern"));
    assert!(text.contains("/PatternType 1"));
    assert!(text.contains("/Subtype /Image"));
    assert!(text.contains("/TilingType 3"));
    assert!(text.contains("/XStep 20"));
    assert!(text.contains("/YStep 15"));
    assert!(text.contains("/I true"));
    assert!(text.contains("/Pattern <<"));

    let mut reopened = HayroPdfDocument::open_bytes(written).expect("reopen");
    let page = reopened.load_page(0).expect("roundtrip page");
    let tiling = page
        .content
        .root
        .children
        .iter()
        .find_map(find_tiling)
        .expect("roundtrip tiling");
    assert_eq!(tiling.cell_width, 20.0);
    assert_eq!(tiling.cell_height, 15.0);
    assert_eq!(tiling.bbox, Some(Rect::new(0.0, 0.0, 10.0, 10.0)));
    assert_eq!(tiling.tiling_type, 3);
    assert!(tiling.isolated);
    assert!((tiling.transform.a - 1.0).abs() < 1.0e-3);
    assert!(tiling.transform.b.abs() < 1.0e-6);
    assert!(tiling.transform.c.abs() < 1.0e-6);
    assert!((tiling.transform.d - 1.0).abs() < 1.0e-3);
    assert!((tiling.transform.e - 5.0).abs() < 1.0e-3);
    assert!((tiling.transform.f - 5.0).abs() < 1.0e-3);

    let roundtrip_red = red_pixels(&page);
    assert!(original_red > 0, "original tiling pattern should paint");
    assert!(
        roundtrip_red.abs_diff(original_red) * 20 < original_red,
        "native pattern roundtrip should paint a similar amount: {original_red} -> {roundtrip_red}"
    );
}

fn red_pixels(page: &ofdbox_folio_ir::Page) -> usize {
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80 && pixel[3] > 0)
        .count()
}

#[test]
fn writes_tiling_pattern_fill_alpha() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q /GS1 gs /Pattern cs /P1 scn 0 0 10 10 re f Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ExtGState" => dictionary! { "GS1" => dictionary! { "ca" => 0.5 } },
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");

    let mut fixed = FixedDocument::default();
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let text = String::from_utf8_lossy(&written);
    assert!(text.contains("/Type /Pattern"));
    assert!(text.contains("/ExtGState <<"));
    assert!(text.contains("/ca 0.5"));

    let mut reopened = HayroPdfDocument::open_bytes(written).expect("reopen");
    let page = reopened.load_page(0).expect("roundtrip page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let pixels = target.data().as_chunks::<4>().0;
    let blended = pixels
        .iter()
        .filter(|pixel| pixel[0] > 200 && (80..=180).contains(&pixel[1]))
        .count();
    let opaque = pixels
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 20 && pixel[2] < 20)
        .count();
    assert!(blended > 0, "pattern fill should honor fill alpha");
    assert_eq!(opaque, 0, "pattern fill should not be fully opaque");
}

#[test]
fn converts_multi_component_device_n_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! { "FunctionType" => 4 },
        b"{ pop pop 1 0 0 }".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/DevN cs 0 0 sc 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "DevN" => Object::Array(vec![
                    Object::Name(b"DeviceN".to_vec()),
                    Object::Array(vec![
                        Object::Name(b"Cyan".to_vec()),
                        Object::Name(b"Magenta".to_vec())
                    ]),
                    Object::Name(b"DeviceRGB".to_vec()),
                    Object::Reference(function_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("path");
    let Some(Paint::Color(color)) = &path.fill else {
        panic!("missing fill: {:?}", path.fill);
    };
    assert_eq!((color.r, color.g, color.b), (255, 0, 0));
}

fn has_blend(element: &Element, mode: BlendMode) -> bool {
    match element {
        Element::Group(group) => {
            group.blend == mode || group.children.iter().any(|child| has_blend(child, mode))
        }
        _ => false,
    }
}

#[test]
fn reads_ext_g_state_blend_modes() {
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! { "BM" => Object::Name(b"Multiply".to_vec()) }
        }
    };
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "q /GS1 gs 0 0 10 10 re f Q",
        Some(resources),
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    assert!(
        page.content
            .root
            .children
            .iter()
            .any(|child| has_blend(child, BlendMode::Multiply))
    );
}

#[test]
fn reads_uri_link_annotations() {
    let (mut document, pages_id, pages) = blank_document(1);
    let action_id = document.add_object(dictionary! {
        "S" => "URI",
        "URI" => Object::String(b"https://example.com/".to_vec(), StringFormat::Literal)
    });
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Link",
        "Rect" => vec![10.into(), 10.into(), 100.into(), 50.into()],
        "QuadPoints" => vec![
            20.into(), 20.into(), 40.into(), 20.into(),
            20.into(), 40.into(), 40.into(), 40.into()
        ],
        "A" => Object::Reference(action_id)
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", vec![Object::Reference(annotation_id)]);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(page.links.len(), 1);
    assert_eq!(
        page.links[0].target,
        LinkTarget::Uri("https://example.com/".to_owned())
    );
    let rect = page.links[0].rect;
    assert!((rect.width - 20.0 * PT_TO_MM).abs() < 0.01);
    assert!((rect.height - 20.0 * PT_TO_MM).abs() < 0.01);
}

#[test]
fn loads_fixed_document_from_pdf_source() {
    let bytes = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/hidden-ocg.pdf"
    ))
    .to_vec();
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open fixture");
    let fixed = reader.load_fixed_document().expect("fixed document");
    assert_eq!(fixed.pages.len(), 1);
    assert_eq!(
        fixed.pages[0].info.media_box,
        reader.page_info(0).expect("page info").media_box
    );
    assert!(!fixed.optional_content_groups.is_empty());
}

#[test]
fn loads_fixed_document_with_annotation_metadata() {
    let (mut document, pages_id, page_ids) = blank_document(1);
    let annotation = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Square",
        "Rect" => vec![10.into(), 10.into(), 50.into(), 50.into()],
        "NM" => Object::String(b"note-1".to_vec(), StringFormat::Literal)
    });
    let page = document
        .objects
        .get_mut(&page_ids[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", vec![Object::Reference(annotation)]);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let fixed = reader.load_fixed_document().expect("fixed document");
    assert_eq!(fixed.annotations.len(), 1);
    assert_eq!(fixed.annotations[0].subtype, "Square");
    assert_eq!(fixed.annotations[0].page, Some(0));
    assert_eq!(fixed.annotations[0].name.as_deref(), Some("note-1"));
}

#[test]
fn loads_fixed_document_with_referenced_resources() {
    let bytes = include_bytes!("fixtures/hayro-simple-text.pdf").to_vec();
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open fixture");
    let fixed = reader.load_fixed_document().expect("fixed document");
    assert_eq!(fixed.pages.len(), 1);
    assert!(
        fixed.resources.font_count() > 0 || fixed.resources.image_count() > 0,
        "page assets should be collected into the resource store"
    );
}

#[test]
fn reads_committed_hidden_ocg_fixture() {
    let bytes = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/hidden-ocg.pdf"
    ))
    .to_vec();
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open fixture");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 1, "hidden OCG content must not be drawn");
    let hidden = page
        .content
        .root
        .children
        .iter()
        .find_map(|element| match element {
            Element::OptionalContent(optional) => Some(optional),
            _ => None,
        })
        .expect("hidden optional content should be retained");
    assert!(!hidden.visible);
    assert_eq!(hidden.groups, vec!["Layer".to_owned()]);
}

#[test]
fn hides_optional_content_groups_from_default_configuration() {
    let (mut document, pages_id, pages) = blank_document(1);
    let ocg_id = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::String(b"Layer".to_vec(), StringFormat::Literal)
    });
    let properties_id = document.add_object(dictionary! {
        "OCGs" => vec![Object::Reference(ocg_id)],
        "D" => dictionary! {
            "OFF" => vec![Object::Reference(ocg_id)]
        }
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q /OC /MC1 BDC 0 0 10 10 re f EMC 20 0 10 10 re f Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Properties" => dictionary! { "MC1" => Object::Reference(ocg_id) }
        },
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! { "OCProperties" => Object::Reference(properties_id) },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 1, "hidden OCG content must not be drawn");
    let hidden = page
        .content
        .root
        .children
        .iter()
        .find_map(|element| match element {
            Element::OptionalContent(optional) => Some(optional),
            _ => None,
        })
        .expect("hidden optional content should be retained");
    assert!(!hidden.visible);
    assert_eq!(hidden.groups, vec!["Layer".to_owned()]);
    assert_eq!(hidden.children.len(), 1);
    let info = reader.info();
    assert_eq!(info.optional_content_groups.len(), 1);
    assert_eq!(info.optional_content_groups[0].name, "Layer");
    assert!(!info.optional_content_groups[0].visible);
}

#[test]
fn honors_ocg_base_state_off_and_on_list() {
    let (mut document, pages_id, pages) = blank_document(1);
    let first = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::String(b"One".to_vec(), StringFormat::Literal),
        "Intent" => Object::Array(vec![
            Object::Name(b"Design".to_vec()),
            Object::Name(b"View".to_vec())
        ]),
        "Usage" => dictionary! {
            "CreatorInfo" => dictionary! {
                "Creator" => Object::String(b"Test".to_vec(), StringFormat::Literal),
                "Subtype" => "Artwork",
                "Application" => Object::String(b"Test App".to_vec(), StringFormat::Literal),
                "Version" => 2,
                "Draft" => false,
                "Mode" => "Design",
                "Tags" => Object::Array(vec![
                    Object::String(b"tag".to_vec(), StringFormat::Literal),
                    Object::Name(b"Design".to_vec()),
                    Object::Integer(2),
                    Object::Null
                ]),
                "Meta" => Object::Dictionary(dictionary! {
                    "Author" => Object::String(b"Test".to_vec(), StringFormat::Literal),
                    "Flags" => Object::Array(vec![Object::Boolean(true), Object::Name(b"View".to_vec())])
                })
            },
            "Zoom" => dictionary! { "min" => 0.5, "max" => 4.0 },
            "Language" => dictionary! {
                "Lang" => Object::String(b"en-US".to_vec(), StringFormat::Literal),
                "Preferred" => "ON"
            },
            "Export" => dictionary! { "ExportState" => "ON" },
            "Print" => dictionary! { "Subtype" => "Watermark", "PrintState" => "OFF" },
            "View" => dictionary! { "ViewState" => "ON" },
            "User" => dictionary! {
                "Type" => "Ind",
                "Name" => Object::Array(vec![
                    Object::String(b"Alice".to_vec(), StringFormat::Literal),
                    Object::String(b"Bob".to_vec(), StringFormat::Literal)
                ])
            },
            "PageElement" => dictionary! { "Subtype" => "HF" }
        }
    });
    let second = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::String(b"Two".to_vec(), StringFormat::Literal),
        "Intent" => "View",
        "Usage" => dictionary! {
            "Language" => dictionary! {
                "Lang" => Object::String(b"fr-FR".to_vec(), StringFormat::Literal)
            },
            "User" => dictionary! {
                "Type" => "Org",
                "Name" => Object::String(b"Example Org".to_vec(), StringFormat::Literal)
            }
        }
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q /OC /M1 BDC 0 0 10 10 re f EMC /OC /M2 BDC 20 0 10 10 re f EMC Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Properties" => dictionary! {
                "M1" => Object::Reference(first),
                "M2" => Object::Reference(second)
            }
        },
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "OCProperties" => dictionary! {
                "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                "D" => dictionary! {
                    "BaseState" => "OFF",
                    "ON" => vec![Object::Reference(second)],
                    "RBGroups" => Object::Array(vec![Object::Array(vec![
                        Object::Reference(first),
                        Object::Reference(second)
                    ])]),
                    "ListMode" => "AllPages"
                },
                "Configs" => Object::Array(vec![Object::Dictionary(dictionary! {
                    "Name" => Object::String(b"MyConfig".to_vec(), StringFormat::Literal),
                    "BaseState" => "ON",
                    "ON" => vec![Object::Reference(first)],
                    "OFF" => vec![Object::Reference(second)],
                    "RBGroups" => Object::Array(vec![Object::Array(vec![
                        Object::Reference(second),
                        Object::Reference(first)
                    ])]),
                    "ListMode" => "VisiblePages",
                    "Order" => Object::Array(vec![
                        Object::Reference(second),
                        Object::Array(vec![Object::Reference(first)])
                    ])
                })]),
                "Locked" => vec![Object::Reference(first)]
            }
        },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 1, "only the ON OCG should be drawn");
    let info = reader.info();
    assert_eq!(info.optional_content_groups.len(), 2);
    assert!(!info.optional_content_groups[0].visible);
    assert!(info.optional_content_groups[1].visible);
    assert!(info.optional_content_groups[0].locked);
    assert!(!info.optional_content_groups[1].locked);
    assert_eq!(
        info.optional_content_groups[0].intents,
        vec!["Design".to_owned(), "View".to_owned()]
    );
    assert_eq!(
        info.optional_content_groups[1].intents,
        vec!["View".to_owned()]
    );
    let usage = &info.optional_content_groups[0].usage;
    assert_eq!(usage.creator.as_deref(), Some("Test"));
    assert_eq!(usage.creator_subtype.as_deref(), Some("Artwork"));
    assert_eq!(
        usage.creator_extra,
        vec![
            (
                "Application".to_owned(),
                ofdbox_folio_ir::OptionalContentUsageValue::Text("Test App".to_owned()),
            ),
            (
                "Draft".to_owned(),
                ofdbox_folio_ir::OptionalContentUsageValue::Boolean(false),
            ),
            (
                "Meta".to_owned(),
                ofdbox_folio_ir::OptionalContentUsageValue::Dictionary(vec![
                    (
                        "Author".to_owned(),
                        ofdbox_folio_ir::OptionalContentUsageValue::Text("Test".to_owned()),
                    ),
                    (
                        "Flags".to_owned(),
                        ofdbox_folio_ir::OptionalContentUsageValue::Array(vec![
                            ofdbox_folio_ir::OptionalContentUsageValue::Boolean(true),
                            ofdbox_folio_ir::OptionalContentUsageValue::Name("View".to_owned()),
                        ]),
                    ),
                ]),
            ),
            (
                "Mode".to_owned(),
                ofdbox_folio_ir::OptionalContentUsageValue::Name("Design".to_owned()),
            ),
            (
                "Tags".to_owned(),
                ofdbox_folio_ir::OptionalContentUsageValue::Array(vec![
                    ofdbox_folio_ir::OptionalContentUsageValue::Text("tag".to_owned()),
                    ofdbox_folio_ir::OptionalContentUsageValue::Name("Design".to_owned()),
                    ofdbox_folio_ir::OptionalContentUsageValue::Number("2".to_owned()),
                    ofdbox_folio_ir::OptionalContentUsageValue::Null,
                ]),
            ),
            (
                "Version".to_owned(),
                ofdbox_folio_ir::OptionalContentUsageValue::Number("2".to_owned()),
            ),
        ]
    );
    assert_eq!(usage.zoom_min, Some(0.5));
    assert_eq!(usage.zoom_max, Some(4.0));
    assert_eq!(usage.language.as_deref(), Some("en-US"));
    assert_eq!(usage.language_preferred.as_deref(), Some("ON"));
    assert_eq!(usage.export_state.as_deref(), Some("ON"));
    assert_eq!(usage.print_subtype.as_deref(), Some("Watermark"));
    assert_eq!(usage.print_state.as_deref(), Some("OFF"));
    assert_eq!(usage.view_state.as_deref(), Some("ON"));
    assert_eq!(usage.user_type.as_deref(), Some("Ind"));
    assert_eq!(usage.user_names, vec!["Alice".to_owned(), "Bob".to_owned()]);
    assert_eq!(usage.page_element.as_deref(), Some("HF"));
    let usage = &info.optional_content_groups[1].usage;
    assert_eq!(usage.language.as_deref(), Some("fr-FR"));
    assert_eq!(usage.language_preferred, None);
    assert_eq!(usage.user_type.as_deref(), Some("Org"));
    assert_eq!(usage.user_names, vec!["Example Org".to_owned()]);
    assert_eq!(
        info.optional_content_properties.rbgroups,
        vec![vec!["One".to_owned(), "Two".to_owned()]]
    );
    assert_eq!(
        info.optional_content_properties.list_mode.as_deref(),
        Some("AllPages")
    );
    assert_eq!(info.optional_content_configurations.len(), 1);
    let configuration = &info.optional_content_configurations[0];
    assert_eq!(configuration.name.as_deref(), Some("MyConfig"));
    assert_eq!(configuration.base_state.as_deref(), Some("ON"));
    assert_eq!(configuration.on, vec!["One".to_owned()]);
    assert_eq!(configuration.off, vec!["Two".to_owned()]);
    assert_eq!(
        configuration.order,
        vec!["Two".to_owned(), "One".to_owned()]
    );
    assert_eq!(
        configuration.rbgroups,
        vec![vec!["Two".to_owned(), "One".to_owned()]]
    );
    assert_eq!(configuration.list_mode.as_deref(), Some("VisiblePages"));
    let default_bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| path.path.bounds())
        .expect("default visible rect");
    assert!(default_bounds.x > 15.0, "{default_bounds:?}");
    assert!(reader.select_optional_content_configuration(Some("MyConfig")));
    let page = reader
        .load_page(0)
        .expect("page with alternate configuration");
    let alternate_bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| path.path.bounds())
        .expect("alternate visible rect");
    assert!(alternate_bounds.x < 5.0, "{alternate_bounds:?}");
    assert!(reader.select_optional_content_configuration(None));
    let page = reader
        .load_page(0)
        .expect("page with default configuration");
    let reset_bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| path.path.bounds())
        .expect("reset visible rect");
    assert!(reset_bounds.x > 15.0, "{reset_bounds:?}");
    assert!(!reader.select_optional_content_configuration(Some("Missing")));
    assert!(reader.set_optional_content_group_visibility("One", true));
    let page = reader.load_page(0).expect("page with toggled group");
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .map(count_paths)
            .sum::<usize>(),
        2
    );
    assert!(reader.set_optional_content_group_visibility("Two", false));
    let page = reader.load_page(0).expect("page with hidden group");
    let toggled_bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| path.path.bounds())
        .expect("toggled visible rect");
    assert!(toggled_bounds.x < 5.0, "{toggled_bounds:?}");
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .map(count_paths)
            .sum::<usize>(),
        1
    );
    assert_eq!(
        reader
            .info()
            .optional_content_groups
            .iter()
            .map(|group| group.visible)
            .collect::<Vec<_>>(),
        vec![true, false]
    );
    assert!(!reader.set_optional_content_group_visibility("Missing", true));
    let mut fixed = FixedDocument::default();
    reader.import_optional_content_metadata(&mut fixed);
    assert_eq!(
        fixed.optional_content_groups,
        reader.info().optional_content_groups
    );
    assert_eq!(
        fixed.optional_content_configurations,
        reader.info().optional_content_configurations
    );
    assert_eq!(
        fixed.optional_content_properties,
        reader.info().optional_content_properties
    );
}

#[test]
fn resolves_internal_link_destinations() {
    let (mut document, pages_id, pages) = blank_document(2);
    let action_id = document.add_object(dictionary! {
        "S" => "GoTo",
        "D" => Object::Array(vec![
            Object::Reference(pages[1]),
            Object::Name(b"XYZ".to_vec()),
            0.into(),
            0.into(),
            Object::Null
        ])
    });
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Link",
        "Rect" => vec![10.into(), 10.into(), 100.into(), 50.into()],
        "A" => Object::Reference(action_id)
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", vec![Object::Reference(annotation_id)]);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(page.links.len(), 1);
    assert_eq!(page.links[0].target, LinkTarget::Page(1));
}

#[test]
fn wraps_isolated_transparency_form_groups() {
    let (mut document, pages_id, pages) = blank_document(1);
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Group" => dictionary! { "S" => "Transparency", "I" => true, "K" => true }
        },
        b"0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert!(
        page.content.root.children.iter().any(|element| {
            matches!(
                element,
                Element::Group(group) if group.isolated && group.knockout
            )
        }),
        "isolated knockout Form group should become an isolated knockout Group"
    );
    assert!(
        !page.content.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DiagnosticCode::Unsupported
                && diagnostic.message.contains("knockout")
        }),
        "knockout groups should not be reported as unsupported"
    );
}

#[test]
fn diagnoses_unsupported_soft_masks() {
    let resources = dictionary! {
        "ExtGState" => dictionary! {
            "GS1" => dictionary! {
                "SMask" => dictionary! { "S" => "Luminosity", "G" => dictionary! {} }
            }
        }
    };
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "/GS1 gs 0 0 10 10 re f",
        Some(resources),
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(
        page.content
            .root
            .children
            .iter()
            .map(count_paths)
            .sum::<usize>(),
        1
    );
    assert!(
        page.content.diagnostics.iter().any(|diagnostic| {
            diagnostic.code == DiagnosticCode::Unsupported && diagnostic.message.contains("SMask")
        }),
        "soft masks should be reported as unsupported"
    );
}

#[test]
fn samples_type1_shadings_into_images() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! { "FunctionType" => 4 },
        b"{ pop pop 1 0 0 }".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! {
                "S1" => dictionary! {
                    "ShadingType" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
                    "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
                    "BBox" => vec![0.25.into(), 0.25.into(), 0.75.into(), 0.75.into()],
                    "Function" => Object::Reference(function_id)
                }
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let image = page
        .content
        .root
        .children
        .iter()
        .find_map(find_image)
        .expect("type 1 shading image");
    assert_eq!(image.image.pixel_width, 64);
    assert_eq!(image.image.pixel_height, 64);
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("type 1 shading native mesh");
    assert_eq!(mesh.points.len(), 64 * 64);
    assert_eq!(mesh.triangles.as_ref().map(Vec::len), Some(2 * 63 * 63));
    let bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(first_clip_bounds)
        .expect("type 1 shading BBox clip");
    assert!((bounds.x - 0.25).abs() < 0.001, "{bounds:?}");
    assert!((bounds.y - 0.25).abs() < 0.001, "{bounds:?}");
    assert!((bounds.width - 0.5).abs() < 0.001, "{bounds:?}");
    assert!((bounds.height - 0.5).abs() < 0.001, "{bounds:?}");
    let mut fixed = FixedDocument::default();
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let text = String::from_utf8_lossy(&written);
    assert!(text.contains("/ShadingType 4"), "{text}");
    assert!(text.contains("/Shading <<"), "{text}");
}

#[test]
fn samples_type1_shadings_with_type0_functions() {
    let (mut document, pages_id, pages) = blank_document(1);
    let samples = vec![255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
    let function_id = document.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 0,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Size" => vec![2.into(), 2.into()],
            "BitsPerSample" => 8,
            "Range" => vec![
                0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()
            ]
        },
        samples,
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! {
                "S1" => dictionary! {
                    "ShadingType" => 1,
                    "ColorSpace" => "DeviceRGB",
                    "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
                    "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
                    "Function" => Object::Reference(function_id)
                }
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let image = page
        .content
        .root
        .children
        .iter()
        .find_map(find_image)
        .expect("type 1 shading image");
    assert_eq!(image.image.pixel_width, 64);
    assert_eq!(image.image.pixel_height, 64);
}

#[test]
fn samples_type4_triangle_mesh_shadings() {
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(Stream::new(
        dictionary! {
            "ShadingType" => 4,
            "ColorSpace" => "DeviceRGB",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "Decode" => vec![
                0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 1.into(), 0.into(), 1.into(),
                0.into(), 1.into()
            ],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        vec![
            0, 0, 0, 255, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0, 255, 0, 0, 255,
        ],
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! {
                "S1" => Object::Reference(shading_id)
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let image = page
        .content
        .root
        .children
        .iter()
        .find_map(find_image)
        .expect("mesh shading image");
    assert_eq!(image.image.pixel_width, 128);
    assert_eq!(image.image.pixel_height, 128);
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("type 4 native mesh");
    assert_eq!(mesh.points.len(), 3);
    assert_eq!(mesh.triangles.as_deref(), Some(&[[0, 1, 2]][..]));
    assert_eq!(mesh.alpha, 1.0);
    let mesh_bounds = mesh.points.iter().fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |bounds, point| {
            [
                bounds[0].min(point.position.x),
                bounds[1].min(point.position.y),
                bounds[2].max(point.position.x),
                bounds[3].max(point.position.y),
            ]
        },
    );
    let image_bounds = [
        Point::new(image.rect.x, image.rect.y),
        Point::new(image.rect.right(), image.rect.y),
        Point::new(image.rect.right(), image.rect.bottom()),
        Point::new(image.rect.x, image.rect.bottom()),
    ]
    .into_iter()
    .map(|point| image.transform.transform_point(point))
    .fold(
        [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ],
        |bounds, point| {
            [
                bounds[0].min(point.x),
                bounds[1].min(point.y),
                bounds[2].max(point.x),
                bounds[3].max(point.y),
            ]
        },
    );
    for (actual, expected) in mesh_bounds.into_iter().zip(image_bounds) {
        assert!(
            (actual - expected).abs() < 1.0e-6,
            "mesh bounds should match the transformed image bounds: {actual} != {expected}"
        );
    }
}

#[test]
fn samples_type5_lattice_mesh_shadings() {
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(Stream::new(
        dictionary! {
            "ShadingType" => 5,
            "ColorSpace" => "DeviceRGB",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "VerticesPerRow" => 2,
            "Decode" => vec![
                0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 1.into(), 0.into(), 1.into(),
                0.into(), 1.into()
            ],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        vec![
            0, 0, 255, 0, 0, // (0, 0) red
            255, 0, 0, 255, 0, // (10, 0) green
            0, 255, 0, 0, 255, // (0, 10) blue
            255, 255, 255, 255, 0, // (10, 10) yellow
        ],
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let image = page
        .content
        .root
        .children
        .iter()
        .find_map(find_image)
        .expect("lattice mesh shading image");
    assert_eq!(image.image.pixel_width, 128);
    assert_eq!(image.image.pixel_height, 128);
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("type 5 native mesh");
    assert_eq!(mesh.points.len(), 6);
    assert_eq!(mesh.triangles.as_ref().map(Vec::len), Some(2));
}

#[test]
fn retains_large_lattice_mesh_shadings() {
    let rows = 183usize;
    let columns = 183usize;
    let mut data = Vec::with_capacity(rows * columns * 5);
    for row in 0..rows {
        for column in 0..columns {
            data.push((column * 255 / (columns - 1)) as u8);
            data.push((row * 255 / (rows - 1)) as u8);
            data.extend_from_slice(&[255, 0, 0]);
        }
    }
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(Stream::new(
        dictionary! {
            "ShadingType" => 5,
            "ColorSpace" => "DeviceRGB",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "VerticesPerRow" => columns as i32,
            "Decode" => vec![
                0.into(), 100.into(), 0.into(), 100.into(), 0.into(), 1.into(), 0.into(), 1.into(),
                0.into(), 1.into()
            ],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        data,
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("large lattice mesh should retain native triangles");
    let expected_triangles = 2 * (rows - 1) * (columns - 1);
    assert!(expected_triangles > 65_536, "{expected_triangles}");
    assert_eq!(mesh.points.len(), expected_triangles * 3);
    assert_eq!(
        mesh.triangles.as_ref().map(Vec::len),
        Some(expected_triangles)
    );
}

#[test]
fn samples_type6_coons_patch_mesh_shadings() {
    let (mut document, pages_id, pages) = blank_document(1);
    let points: [(f64, f64); 12] = [
        (0.0, 10.0),
        (3.333, 10.0),
        (6.667, 10.0),
        (10.0, 10.0),
        (10.0, 6.667),
        (10.0, 3.333),
        (10.0, 0.0),
        (6.667, 0.0),
        (3.333, 0.0),
        (0.0, 0.0),
        (0.0, 3.333),
        (0.0, 6.667),
    ];
    let mut samples = vec![0_u8];
    for (x, y) in points {
        samples.push((x / 10.0 * 255.0).round() as u8);
        samples.push((y / 10.0 * 255.0).round() as u8);
    }
    samples.extend_from_slice(&[255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255]);
    let shading_id = document.add_object(Stream::new(
        dictionary! {
            "ShadingType" => 6,
            "ColorSpace" => "DeviceRGB",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "Decode" => vec![
                0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 1.into(), 0.into(), 1.into(),
                0.into(), 1.into()
            ],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        samples,
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let image = page
        .content
        .root
        .children
        .iter()
        .find_map(find_image)
        .expect("patch mesh shading image");
    assert_eq!(image.image.pixel_width, 128);
    assert_eq!(image.image.pixel_height, 128);
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("type 6 native mesh");
    assert_eq!(mesh.points.len(), 72 * 3);
    assert_eq!(
        mesh.triangles.as_ref().map(Vec::len),
        Some(72),
        "tessellated patch triangles should be preserved"
    );
}

#[test]
fn renders_annotation_appearance_streams() {
    let (mut document, pages_id, pages) = blank_document(1);
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 40.into(), 30.into()],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
            "Resources" => dictionary! {}
        },
        b"0 0 1 rg 0 0 40 30 re f".to_vec(),
    ));
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Square",
        "Rect" => vec![10.into(), 10.into(), 50.into(), 40.into()],
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", vec![Object::Reference(annotation_id)]);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 1, "annotation appearance should be drawn");
}

#[test]
fn selects_annotation_appearance_states() {
    let (mut document, pages_id, pages) = blank_document(1);
    let appearance = |rgb: &[u8]| {
        let content = format!(
            "{} rg 0 0 10 10 re f",
            rgb.iter()
                .map(|v| v.to_string())
                .collect::<Vec<_>>()
                .join(" ")
        );
        Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Form",
                "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
                "Resources" => dictionary! {}
            },
            content.into_bytes(),
        )
    };
    let on_id = document.add_object(appearance(&[0, 1, 0]));
    let off_id = document.add_object(appearance(&[1, 0, 0]));
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "F" => 4,
        "Rect" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "AS" => "On",
        "AP" => dictionary! {
            "N" => dictionary! {
                "On" => Object::Reference(on_id),
                "Off" => Object::Reference(off_id)
            }
        }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", vec![Object::Reference(annotation_id)]);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("appearance path");
    assert!(matches!(&path.fill, Some(Paint::Color(color)) if color.g == 255 && color.r == 0));
}

#[test]
fn resolves_page_labels() {
    let (mut document, pages_id, _pages) = blank_document(3);
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "PageLabels" => dictionary! {
                "Nums" => Object::Array(vec![
                    Object::Integer(0),
                    Object::Dictionary(dictionary! { "S" => "r" }),
                    Object::Integer(1),
                    Object::Dictionary(dictionary! {
                        "S" => "D",
                        "St" => 5,
                        "P" => Object::String(b"A-".to_vec(), StringFormat::Literal)
                    })
                ])
            }
        },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    assert_eq!(
        reader.page_info(0).expect("page 0").label.as_deref(),
        Some("i")
    );
    assert_eq!(
        reader.page_info(1).expect("page 1").label.as_deref(),
        Some("A-5")
    );
    assert_eq!(
        reader.page_info(2).expect("page 2").label.as_deref(),
        Some("A-6")
    );
}

#[test]
fn resolves_page_label_number_tree_kids() {
    let (mut document, pages_id, _pages) = blank_document(3);
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "PageLabels" => dictionary! {
                "Kids" => Object::Array(vec![
                    Object::Dictionary(dictionary! {
                        "Limits" => vec![0.into(), 1.into()],
                        "Nums" => Object::Array(vec![
                            Object::Integer(0),
                            Object::Dictionary(dictionary! { "S" => "r" }),
                            Object::Integer(1),
                            Object::Dictionary(dictionary! { "S" => "D", "St" => 5 })
                        ])
                    }),
                    Object::Dictionary(dictionary! {
                        "Limits" => vec![2.into(), 2.into()],
                        "Nums" => Object::Array(vec![
                            Object::Integer(2),
                            Object::Dictionary(dictionary! { "S" => "A", "St" => 1 })
                        ])
                    })
                ])
            }
        },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    assert_eq!(
        reader.page_info(0).expect("page 0").label.as_deref(),
        Some("i")
    );
    assert_eq!(
        reader.page_info(1).expect("page 1").label.as_deref(),
        Some("5")
    );
    assert_eq!(
        reader.page_info(2).expect("page 2").label.as_deref(),
        Some("A")
    );
}

#[test]
fn honors_linear_shading_extend_bounds() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "S1" => dictionary! {
                "ShadingType" => 2,
                "ColorSpace" => "DeviceRGB",
                "Coords" => vec![0.into(), 0.into(), 10.into(), 0.into()],
                "Extend" => vec![Object::Boolean(false), Object::Boolean(false)],
                "Function" => dictionary! {
                    "FunctionType" => 2,
                    "Domain" => vec![0.into(), 1.into()],
                    "C0" => vec![1.into(), 0.into(), 0.into()],
                    "C1" => vec![0.into(), 1.into(), 0.into()]
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("/S1 sh", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("shading path");
    let bounds = path.path.bounds().expect("bounds");
    assert!((bounds.width - 10.0).abs() < 0.01, "{bounds:?}");
    assert!(bounds.height > 1000.0, "{bounds:?}");
}

#[test]
fn clips_concentric_radial_shading_to_extend_bounds() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "S1" => dictionary! {
                "ShadingType" => 3,
                "ColorSpace" => "DeviceRGB",
                "Coords" => vec![0.into(), 0.into(), 0.into(), 0.into(), 0.into(), 10.into()],
                "Extend" => vec![Object::Boolean(false), Object::Boolean(false)],
                "Function" => dictionary! {
                    "FunctionType" => 2,
                    "Domain" => vec![0.into(), 1.into()],
                    "C0" => vec![1.into(), 0.into(), 0.into()],
                    "C1" => vec![0.into(), 1.into(), 0.into()]
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("/S1 sh", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("shading path");
    let bounds = path.path.bounds().expect("bounds");
    assert!((bounds.width - 20.0).abs() < 0.05, "{bounds:?}");
    assert!((bounds.height - 20.0).abs() < 0.05, "{bounds:?}");
}

#[test]
fn reads_acroform_fields_and_signatures() {
    let (mut document, pages_id, pages) = blank_document(1);
    let text_field = document.add_object(dictionary! {
        "FT" => "Tx",
        "T" => Object::String(b"name".to_vec(), StringFormat::Literal),
        "V" => Object::String(b"Alice".to_vec(), StringFormat::Literal),
        "Ff" => 4096,
        "TU" => Object::String(b"Your name".to_vec(), StringFormat::Literal),
        "TM" => Object::String(b"name_export".to_vec(), StringFormat::Literal),
        "RV" => Object::String(b"Rich Alice".to_vec(), StringFormat::Literal),
        "DS" => Object::String(b"/Helv 12 Tf 0 g".to_vec(), StringFormat::Literal),
        "Opt" => Object::Array(vec![
            Object::String(b"Alice".to_vec(), StringFormat::Literal),
            Object::Array(vec![
                Object::String(b"bob_export".to_vec(), StringFormat::Literal),
                Object::String(b"Bob".to_vec(), StringFormat::Literal)
            ])
        ]),
        "DV" => Object::String(b"Bob".to_vec(), StringFormat::Literal),
        "I" => Object::Array(vec![1.into()]),
        "DA" => Object::String(b"/Helv 12 Tf 0 g".to_vec(), StringFormat::Literal),
        "Q" => 1,
        "MaxLen" => 20,
        "AA" => dictionary! {
            "K" => dictionary! {},
            "F" => dictionary! {}
        }
    });
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 100.into(), 50.into()]
        },
        Vec::new(),
    ));
    let widget_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "Rect" => vec![10.into(), 20.into(), 110.into(), 70.into()],
        "F" => 4,
        "C" => vec![1.into(), 0.into(), 0.into()],
        "CA" => 0.5,
        "AS" => "On",
        "MK" => dictionary! {
            "R" => 90,
            "BG" => vec![1.into(), 0.into(), 0.into()],
            "BC" => vec![0.into(), 1.into(), 0.into()],
            "CA" => Object::String(b"Name field".to_vec(), StringFormat::Literal),
            "I" => Object::Name(b"Check".to_vec())
        },
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) },
        "Parent" => Object::Reference(text_field)
    });
    document
        .objects
        .get_mut(&text_field)
        .expect("text field")
        .as_dict_mut()
        .expect("text field dict")
        .set("Kids", Object::Array(vec![Object::Reference(widget_id)]));
    let note_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "FreeText",
        "Rect" => vec![20.into(), 30.into(), 120.into(), 80.into()],
        "Contents" => Object::String(b"Note".to_vec(), StringFormat::Literal),
        "T" => Object::String(b"Bob".to_vec(), StringFormat::Literal),
        "NM" => Object::String(b"note-1".to_vec(), StringFormat::Literal),
        "M" => Object::String(b"D:20260203040506Z".to_vec(), StringFormat::Literal),
        "Border" => Object::Array(vec![
            2.into(),
            Object::Array(vec![4.into(), 2.into()])
        ]),
        "AA" => dictionary! {
            "E" => dictionary! {},
            "C" => dictionary! {}
        }
    });
    document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict")
        .set(
            "Annots",
            Object::Array(vec![
                Object::Reference(widget_id),
                Object::Reference(note_id),
            ]),
        );
    let signature_field = document.add_object(dictionary! {
        "FT" => "Sig",
        "T" => Object::String(b"sig".to_vec(), StringFormat::Literal),
        "V" => dictionary! {
            "Type" => "Sig",
            "Filter" => "Adobe.PPKLite",
            "SubFilter" => "adbe.pkcs7.detached",
            "Name" => Object::String(b"Alice".to_vec(), StringFormat::Literal),
            "M" => Object::String(b"D:20260101120000Z".to_vec(), StringFormat::Literal),
            "ByteRange" => vec![0.into(), 10.into(), 20.into(), 30.into()],
            "Contents" => Object::String(vec![1, 2, 3], StringFormat::Hexadecimal),
            "Reason" => Object::String(b"Approval".to_vec(), StringFormat::Literal),
            "Location" => Object::String(b"Office".to_vec(), StringFormat::Literal),
            "ContactInfo" => Object::String(b"alice@example.com".to_vec(), StringFormat::Literal),
            "Reference" => Object::Array(vec![
                Object::Dictionary(dictionary! {
                    "TransformMethod" => "DocMDP",
                    "TransformParams" => dictionary! { "P" => 2 }
                }),
                Object::Dictionary(dictionary! {
                    "TransformMethod" => "FieldMDP",
                    "TransformParams" => dictionary! {
                        "Action" => "Include",
                        "Fields" => vec![
                            Object::String(b"sig".to_vec(), StringFormat::Literal),
                            Object::String(b"name".to_vec(), StringFormat::Literal)
                        ]
                    }
                })
            ])
        }
    });
    let dss_cert = document.add_object(Stream::new(dictionary! {}, test_der_certificate()));
    let dss_crl = document.add_object(Stream::new(dictionary! {}, vec![4, 5, 6]));
    let dss_ocsp = document.add_object(Stream::new(dictionary! {}, vec![7, 8, 9]));
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "AcroForm" => dictionary! {
                "Fields" => vec![Object::Reference(text_field), Object::Reference(signature_field)],
                "NeedAppearances" => true,
                "SigFlags" => 3,
                "XFA" => Object::Dictionary(dictionary! {}),
                "CO" => vec![
                    Object::Reference(signature_field),
                    Object::Reference(text_field)
                ]
            },
            "DSS" => dictionary! {
                "Certs" => vec![Object::Reference(dss_cert)],
                "CRLs" => vec![Object::Reference(dss_crl)],
                "OCSPs" => vec![Object::Reference(dss_ocsp)],
                "VRI" => dictionary! {
                    "ABCDEF" => dictionary! {
                        "TU" => Object::String(
                            b"D:20260203040506Z".to_vec(),
                            StringFormat::Literal
                        ),
                        "Cert" => vec![10.into(), 20.into()],
                        "CRL" => vec![30.into(), 40.into()],
                        "OCSP" => vec![50.into(), 60.into()]
                    }
                }
            }
        },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let info = reader.info();
    assert!(info.acroform.need_appearances);
    assert_eq!(info.acroform.signature_flags, 3);
    assert!(info.acroform.has_xfa);
    assert_eq!(info.acroform.dss_certificates, 1);
    assert_eq!(info.acroform.dss_crls, 1);
    assert_eq!(info.acroform.dss_ocsps, 1);
    assert_eq!(info.acroform.vri_keys, vec!["ABCDEF".to_owned()]);
    assert_eq!(info.acroform.dss_vri_entries.len(), 1);
    let vri = &info.acroform.dss_vri_entries[0];
    assert_eq!(vri.key, "ABCDEF");
    assert_eq!(vri.timestamp.as_deref(), Some("D:20260203040506Z"));
    assert_eq!(vri.certificate_ranges, vec![(10, 20)]);
    assert_eq!(vri.crl_ranges, vec![(30, 40)]);
    assert_eq!(vri.ocsp_ranges, vec![(50, 60)]);
    assert_eq!(info.acroform.dss_certificate_details.len(), 1);
    let dss_certificate = &info.acroform.dss_certificate_details[0];
    assert_eq!(
        dss_certificate.subject_common_name.as_deref(),
        Some("DSS Cert")
    );
    assert_eq!(dss_certificate.issuer_common_name, None);
    assert_eq!(dss_certificate.serial_number.as_deref(), Some("01"));
    assert_eq!(
        dss_certificate.not_before,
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
        info.acroform.calculation_order,
        vec!["sig".to_owned(), "name".to_owned()]
    );
    assert_eq!(info.form_fields.len(), 2);
    assert_eq!(info.form_fields[0].name, "name");
    assert_eq!(info.form_fields[0].kind.as_deref(), Some("Tx"));
    assert_eq!(info.form_fields[0].value.as_deref(), Some("Alice"));
    assert_eq!(info.form_fields[0].flags, 4096);
    assert_eq!(info.form_fields[0].tooltip.as_deref(), Some("Your name"));
    assert_eq!(
        info.form_fields[0].mapping_name.as_deref(),
        Some("name_export")
    );
    assert_eq!(info.form_fields[0].rich_text.as_deref(), Some("Rich Alice"));
    assert_eq!(
        info.form_fields[0].default_style.as_deref(),
        Some("/Helv 12 Tf 0 g")
    );
    assert_eq!(
        info.form_fields[0].options,
        vec!["Alice".to_owned(), "Bob".to_owned()]
    );
    assert_eq!(
        info.form_fields[0].option_exports,
        vec!["Alice".to_owned(), "bob_export".to_owned()]
    );
    assert_eq!(info.form_fields[0].default_value.as_deref(), Some("Bob"));
    assert_eq!(info.form_fields[0].selected_indices, vec![1]);
    assert_eq!(
        info.form_fields[0].default_appearance.as_deref(),
        Some("/Helv 12 Tf 0 g")
    );
    assert_eq!(info.form_fields[0].quadding, Some(1));
    assert_eq!(info.form_fields[0].max_length, Some(20));
    assert_eq!(
        info.form_fields[0].additional_actions,
        vec!["F".to_owned(), "K".to_owned()]
    );
    assert_eq!(info.form_fields[0].widgets.len(), 1);
    let widget = &info.form_fields[0].widgets[0];
    assert_eq!(widget.page, Some(0));
    assert_eq!(widget.rect, Rect::new(10.0, 20.0, 100.0, 50.0));
    assert_eq!(widget.appearance_state.as_deref(), Some("On"));
    assert_eq!(widget.rotation, 90);
    assert_eq!(widget.background_color, Some(Rgba::new(255, 0, 0, 255)));
    assert_eq!(widget.border_color, Some(Rgba::new(0, 255, 0, 255)));
    assert_eq!(widget.caption.as_deref(), Some("Name field"));
    assert_eq!(widget.icon.as_deref(), Some("Check"));
    assert_eq!(widget.flags, Some(4));
    assert!(info.form_fields[1].widgets.is_empty());
    assert_eq!(info.annotations.len(), 2);
    let widget_annotation = &info.annotations[0];
    assert_eq!(widget_annotation.page, Some(0));
    assert_eq!(widget_annotation.subtype, "Widget");
    assert_eq!(widget_annotation.rect, Rect::new(10.0, 20.0, 100.0, 50.0));
    assert_eq!(widget_annotation.appearance_state.as_deref(), Some("On"));
    assert_eq!(widget_annotation.flags, 4);
    assert!(widget_annotation.has_appearance);
    assert_eq!(widget_annotation.color, Some(Rgba::new(255, 0, 0, 255)));
    assert_eq!(widget_annotation.opacity, Some(0.5));
    let note = &info.annotations[1];
    assert_eq!(note.page, Some(0));
    assert_eq!(note.subtype, "FreeText");
    assert_eq!(note.rect, Rect::new(20.0, 30.0, 100.0, 50.0));
    assert_eq!(note.contents.as_deref(), Some("Note"));
    assert_eq!(note.author.as_deref(), Some("Bob"));
    assert_eq!(note.name.as_deref(), Some("note-1"));
    assert_eq!(note.flags, 0);
    assert!(!note.has_appearance);
    assert_eq!(note.color, None);
    assert_eq!(note.opacity, None);
    assert_eq!(
        note.modified_at,
        Some(DateTime {
            year: 2026,
            month: 2,
            day: 3,
            hour: 4,
            minute: 5,
            second: 6,
            utc_offset_minutes: 0,
        })
    );
    assert_eq!(note.border_width, Some(2.0));
    assert_eq!(note.border_dash, vec![4.0, 2.0]);
    assert_eq!(
        note.additional_actions,
        vec!["C".to_owned(), "E".to_owned()]
    );
    assert_eq!(info.form_fields[1].name, "sig");
    assert_eq!(info.form_fields[1].kind.as_deref(), Some("Sig"));
    assert_eq!(info.signatures.len(), 1);
    assert_eq!(info.signatures[0].name.as_deref(), Some("Alice"));
    assert_eq!(
        info.signatures[0].sub_filter.as_deref(),
        Some("adbe.pkcs7.detached")
    );
    assert_eq!(
        info.signatures[0].signed_at.as_deref(),
        Some("D:20260101120000Z")
    );
    assert_eq!(
        info.signatures[0].signed_at_datetime,
        Some(DateTime {
            year: 2026,
            month: 1,
            day: 1,
            hour: 12,
            minute: 0,
            second: 0,
            utc_offset_minutes: 0
        })
    );
    assert_eq!(info.signatures[0].byte_range, Some([0, 10, 20, 30]));
    assert!(!info.signatures[0].covers_whole_file);
    assert_eq!(info.signatures[0].contents_bytes, 3);
    assert_eq!(info.signatures[0].contents, vec![1, 2, 3]);
    assert_eq!(info.signatures[0].digest_matches, None);
    assert_eq!(info.signatures[0].signer_common_name, None);
    assert_eq!(info.signatures[0].signer_issuer_common_name, None);
    assert_eq!(info.signatures[0].signer_serial_number, None);
    assert_eq!(info.signatures[0].signer_not_before, None);
    assert_eq!(info.signatures[0].signer_not_after, None);
    assert_eq!(info.signatures[0].signer_signature_algorithm, None);
    assert_eq!(info.signatures[0].signer_public_key_algorithm, None);
    assert_eq!(info.signatures[0].cms_signing_time, None);
    assert_eq!(info.signatures[0].cms_signature_algorithm, None);
    assert_eq!(info.signatures[0].cms_signature_valid, None);
    assert_eq!(info.signatures[0].signer_chain_valid, None);
    assert!(info.signatures[0].signer_chain_subjects.is_empty());
    assert_eq!(info.signatures[0].doc_mdp_permission, Some(2));
    let field_mdp = info.signatures[0]
        .field_mdp
        .as_ref()
        .expect("FieldMDP parameters");
    assert_eq!(field_mdp.action.as_deref(), Some("Include"));
    assert_eq!(field_mdp.fields, vec!["sig".to_owned(), "name".to_owned()]);
    assert_eq!(info.signatures[0].reason.as_deref(), Some("Approval"));
    assert_eq!(info.signatures[0].location.as_deref(), Some("Office"));
    assert_eq!(
        info.signatures[0].contact_info.as_deref(),
        Some("alice@example.com")
    );
}

#[test]
fn paints_strokes_with_tiling_patterns() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern CS /P1 SCN 2 w 0 0 m 50 0 l S".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => Object::Reference(pattern_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let bounds = first_clip_bounds(&Element::Group(page.content.root.clone()))
        .expect("stroke pattern clip bounds");
    assert!((bounds.width - 50.0).abs() < 0.05, "{bounds:?}");
    assert!((bounds.height - 2.0).abs() < 0.05, "{bounds:?}");
}

#[test]
fn clips_page_contents_from_glyph_outlines() {
    let bytes = fixture_page_with_content(
        "q BT /Arial 24 Tf 1 0 0 1 40 120 Tm 7 Tr [<002b>] TJ ET 0 0 1 rg 0 0 200 400 re f Q",
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert!(
        !page
            .content
            .diagnostics
            .iter()
            .any(
                |diagnostic| diagnostic.code == DiagnosticCode::Approximation
                    && diagnostic.message.contains("glyph clipping")
            ),
        "glyph clip should be built from outlines"
    );
    let bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(first_clip_bounds)
        .expect("glyph clip path");
    assert!(bounds.width > 0.0 && bounds.height > 0.0, "{bounds:?}");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let data = target.data();
    let blue = data
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[2] > 200 && pixel[0] < 50 && pixel[1] < 50 && pixel[3] > 0)
        .count();
    let total = data.len() / 4;
    assert!(blue > 0, "clipped fill should be visible inside the glyph");
    assert!(
        blue < total / 10,
        "clipped fill should be limited to glyph outlines: {blue}/{total}"
    );
}

#[test]
fn reads_document_info_metadata() {
    let (mut document, pages_id, _pages) = blank_document(1);
    let info_id = document.add_object(dictionary! {
        "Title" => pdf_string(utf16be("标题")),
        "Author" => pdf_string(utf16be("Alice")),
        "Subject" => Object::String(b"Subject".to_vec(), StringFormat::Literal),
        "Keywords" => Object::String(b"alpha, beta; gamma".to_vec(), StringFormat::Literal),
        "Creator" => Object::String(b"Creator".to_vec(), StringFormat::Literal),
        "Producer" => Object::String(b"Producer".to_vec(), StringFormat::Literal),
        "CreationDate" => Object::String(b"D:20260102103045+08'00'".to_vec(), StringFormat::Literal),
        "ModDate" => Object::String(b"D:20260103111213Z".to_vec(), StringFormat::Literal)
    });
    document.trailer.set("Info", Object::Reference(info_id));
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "Lang" => Object::String(b"zh-CN".to_vec(), StringFormat::Literal)
        },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let metadata = &reader.info().metadata;
    assert_eq!(metadata.title.as_deref(), Some("标题"));
    assert_eq!(metadata.language.as_deref(), Some("zh-CN"));
    assert_eq!(metadata.author.as_deref(), Some("Alice"));
    assert_eq!(metadata.subject.as_deref(), Some("Subject"));
    assert_eq!(metadata.keywords, vec!["alpha", "beta", "gamma"]);
    assert_eq!(metadata.creator.as_deref(), Some("Creator"));
    assert_eq!(
        metadata.created,
        Some(DateTime {
            year: 2026,
            month: 1,
            day: 2,
            hour: 10,
            minute: 30,
            second: 45,
            utc_offset_minutes: 480
        })
    );
    assert_eq!(
        metadata.modified,
        Some(DateTime {
            year: 2026,
            month: 1,
            day: 3,
            hour: 11,
            minute: 12,
            second: 13,
            utc_offset_minutes: 0
        })
    );
}

#[test]
fn evaluates_optional_content_membership_dictionaries() {
    let (mut document, pages_id, pages) = blank_document(1);
    let first = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::String(b"First".to_vec(), StringFormat::Literal)
    });
    let second = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::String(b"Second".to_vec(), StringFormat::Literal)
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/OC /AllOn BDC 0 0 10 10 re f EMC \
          /OC /AnyOn BDC 20 0 10 10 re f EMC \
          /OC /AllOff BDC 40 0 10 10 re f EMC \
          /OC /AnyOff BDC 60 0 10 10 re f EMC \
          /OC /VeOr BDC 80 0 10 10 re f EMC \
          /OC /VeNot BDC 100 0 10 10 re f EMC"
            .to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Properties" => dictionary! {
                "AllOn" => Object::Dictionary(dictionary! {
                    "Type" => "OCMD",
                    "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                    "P" => "AllOn"
                }),
                "AnyOn" => Object::Dictionary(dictionary! {
                    "Type" => "OCMD",
                    "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                    "P" => "AnyOn"
                }),
                "AllOff" => Object::Dictionary(dictionary! {
                    "Type" => "OCMD",
                    "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                    "P" => "AllOff"
                }),
                "AnyOff" => Object::Dictionary(dictionary! {
                    "Type" => "OCMD",
                    "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                    "P" => "AnyOff"
                }),
                "VeOr" => Object::Dictionary(dictionary! {
                    "Type" => "OCMD",
                    "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                    "VE" => Object::Array(vec![
                        Object::Name(b"Or".to_vec()),
                        Object::Reference(first),
                        Object::Reference(second)
                    ])
                }),
                "VeNot" => Object::Dictionary(dictionary! {
                    "Type" => "OCMD",
                    "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                    "VE" => Object::Array(vec![
                        Object::Name(b"Not".to_vec()),
                        Object::Reference(first)
                    ])
                })
            }
        },
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "OCProperties" => dictionary! {
                "OCGs" => vec![Object::Reference(first), Object::Reference(second)],
                "D" => dictionary! {
                    "BaseState" => "ON",
                    "OFF" => vec![Object::Reference(first)]
                }
            }
        },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut xs: Vec<f64> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .map(|path| path.path.bounds().expect("path bounds").x)
        .collect();
    xs.sort_by(f64::total_cmp);
    assert_eq!(xs.len(), 4, "membership policy/expression results: {xs:?}");
    for (actual, expected) in xs.iter().zip([20.0, 60.0, 80.0, 100.0]) {
        assert!((actual - expected).abs() < 0.01, "{xs:?}");
    }
}

#[test]
fn converts_sampled_devicen_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 0,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Size" => vec![2.into(), 2.into()],
            "BitsPerSample" => 8,
            "Range" => vec![
                0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()
            ],
            "Encode" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Decode" => vec![0.0.into(), 1.0.into(), 0.0.into(), 1.0.into(), 0.0.into(), 1.0.into()]
        },
        vec![0, 0, 0, 0, 255, 0, 255, 0, 0, 0, 0, 255],
    ));
    let resources = dictionary! {
        "ColorSpace" => dictionary! {
            "CS1" => Object::Array(vec![
                Object::Name(b"DeviceN".to_vec()),
                Object::Array(vec![
                    Object::Name(b"A".to_vec()),
                    Object::Name(b"B".to_vec())
                ]),
                Object::Name(b"DeviceRGB".to_vec()),
                Object::Reference(function_id)
            ])
        }
    };
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CS1 cs 0 1 scn 0 0 10 10 re f 1 0 scn 20 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set("Resources", resources);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let colors: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(colors, vec![(255, 0, 0), (0, 255, 0)]);
}

fn icc_xyz_tag(x: f64, y: f64, z: f64) -> Vec<u8> {
    let mut tag = b"XYZ \0\0\0\0".to_vec();
    for value in [x, y, z] {
        tag.extend_from_slice(&((value * 65536.0).round() as i32).to_be_bytes());
    }
    tag
}

fn icc_gamma_one_curve() -> Vec<u8> {
    let mut tag = b"curv\0\0\0\0".to_vec();
    tag.extend_from_slice(&1_u32.to_be_bytes());
    tag.extend_from_slice(&256_u16.to_be_bytes());
    tag
}

fn build_icc_matrix_profile() -> Vec<u8> {
    let tags: Vec<([u8; 4], Vec<u8>)> = vec![
        (*b"rXYZ", icc_xyz_tag(1.0, 0.0, 0.0)),
        (*b"gXYZ", icc_xyz_tag(0.0, 1.0, 0.0)),
        (*b"bXYZ", icc_xyz_tag(0.0, 0.0, 1.0)),
        (*b"rTRC", icc_gamma_one_curve()),
        (*b"gTRC", icc_gamma_one_curve()),
        (*b"bTRC", icc_gamma_one_curve()),
        (*b"wtpt", icc_xyz_tag(0.9642, 1.0, 0.8249)),
    ];
    let table_len = 132 + 12 * tags.len();
    let mut profile = vec![0_u8; table_len];
    profile[16..20].copy_from_slice(b"RGB ");
    profile[128..132].copy_from_slice(&(tags.len() as u32).to_be_bytes());
    for (index, (signature, payload)) in tags.iter().enumerate() {
        while !profile.len().is_multiple_of(4) {
            profile.push(0);
        }
        let offset = profile.len();
        profile.extend_from_slice(payload);
        let entry = 132 + index * 12;
        profile[entry..entry + 4].copy_from_slice(signature);
        profile[entry + 4..entry + 8].copy_from_slice(&(offset as u32).to_be_bytes());
        profile[entry + 8..entry + 12].copy_from_slice(&(payload.len() as u32).to_be_bytes());
    }
    profile
}

#[test]
fn converts_calibrated_gray_and_rgb_colors() {
    let resources = dictionary! {
        "ColorSpace" => dictionary! {
            "CalGrayCS" => Object::Array(vec![
                Object::Name(b"CalGray".to_vec()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.9505.into(), 1.into(), 1.089.into()],
                    "Gamma" => 2.0
                })
            ]),
            "CalRGBCS" => Object::Array(vec![
                Object::Name(b"CalRGB".to_vec()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.9642.into(), 1.into(), 0.8249.into()],
                    "Gamma" => vec![1.into(), 1.into(), 1.into()],
                    "Matrix" => vec![
                        1.into(), 0.into(), 0.into(),
                        0.into(), 1.into(), 0.into(),
                        0.into(), 0.into(), 1.into()
                    ]
                })
            ])
        }
    };
    let mut reader = HayroPdfDocument::open_bytes(single_page_with_content(
        "/CalGrayCS cs 0.5 scn 0 0 10 10 re f \
         /CalRGBCS cs 0.9642 1 0.8249 scn 20 0 10 10 re f",
        Some(resources),
    ))
    .expect("open");
    let page = reader.load_page(0).expect("page");
    let colors: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(colors.len(), 2);
    let gray = colors[0];
    assert_eq!(gray.0, gray.1);
    assert_eq!(gray.1, gray.2);
    assert!((120..=160).contains(&gray.0), "{gray:?}");
    let white = colors[1];
    assert!(
        white.0 >= 245 && white.1 >= 245 && white.2 >= 245,
        "{white:?}"
    );
}

#[test]
fn converts_icc_matrix_profile_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let profile_id = document.add_object(Stream::new(
        dictionary! { "N" => 3 },
        build_icc_matrix_profile(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Icc cs 0.9642 1 0.8249 scn 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "Icc" => Object::Array(vec![
                    Object::Name(b"ICCBased".to_vec()),
                    Object::Reference(profile_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let color = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .expect("ICC fill");
    assert!(
        color.0 >= 245 && color.1 >= 245 && color.2 >= 245,
        "{color:?}"
    );
}

#[test]
fn preserves_icc_separation_and_devicen_paint_sources() {
    let (mut document, pages_id, pages) = blank_document(1);
    let expected_profile = build_icc_matrix_profile();
    let profile_id = document.add_object(Stream::new(
        dictionary! { "N" => 3 },
        expected_profile.clone(),
    ));
    let device_n_function = document.add_object(Stream::new(
        dictionary! {
            "FunctionType" => 4,
            "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
            "Range" => vec![
                0.into(), 1.into(), 0.into(), 1.into(), 0.into(), 1.into()
            ]
        },
        b"{ pop pop 1 0 0 }".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Icc cs 0.9 0.8 0.7 scn 0 0 5 5 re f /Spot cs 0.5 scn 5 0 5 5 re f /Dev cs 0.2 0.8 scn 10 0 5 5 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "Icc" => Object::Array(vec![
                    Object::Name(b"ICCBased".to_vec()),
                    Object::Reference(profile_id)
                ]),
                "Spot" => Object::Array(vec![
                    Object::Name(b"Separation".to_vec()),
                    Object::Name(b"Spot".to_vec()),
                    Object::Name(b"DeviceCMYK".to_vec()),
                    Object::Dictionary(dictionary! {
                        "FunctionType" => 2,
                        "C0" => vec![0.into(), 0.into(), 0.into(), 0.into()],
                        "C1" => vec![0.into(), 0.into(), 0.into(), 1.into()],
                        "N" => 1
                    })
                ]),
                "Dev" => Object::Array(vec![
                    Object::Name(b"DeviceN".to_vec()),
                    Object::Array(vec![
                        Object::Name(b"RedInk".to_vec()),
                        Object::Name(b"BlueInk".to_vec())
                    ]),
                    Object::Name(b"DeviceRGB".to_vec()),
                    Object::Reference(device_n_function)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let sources = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => color.color_source(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sources.len(), 3, "paint sources: {sources:?}");
    match &sources[0] {
        ColorSource::ColorSpace {
            values,
            space:
                ColorSourceSpace::Icc {
                    profile,
                    components,
                },
        } => {
            assert_eq!(*components, 3);
            assert_eq!(profile, &expected_profile);
            assert_eq!(values.len(), 3);
            assert!((f64::from(values[0]) - 0.9).abs() < 1.0e-6);
            assert!((f64::from(values[1]) - 0.8).abs() < 1.0e-6);
            assert!((f64::from(values[2]) - 0.7).abs() < 1.0e-6);
        }
        other => panic!("unexpected ICC source: {other:?}"),
    }
    match &sources[1] {
        ColorSource::ColorSpace {
            values,
            space:
                ColorSourceSpace::Separation {
                    name,
                    alternate,
                    tint,
                },
        } => {
            assert_eq!(name, "Spot");
            assert_eq!(**alternate, ColorSourceSpace::Cmyk);
            assert_eq!(tint.grid, vec![33]);
            assert_eq!(tint.outputs, 4);
            assert_eq!(tint.samples.len(), 33 * 4);
            assert_eq!(tint.samples[0], 0);
            assert_eq!(tint.samples[33 * 4 - 1], 65535);
            assert_eq!(values.len(), 1);
            assert!((f64::from(values[0]) - 0.5).abs() < 1.0e-6);
        }
        other => panic!("unexpected Separation source: {other:?}"),
    }
    match &sources[2] {
        ColorSource::ColorSpace {
            values,
            space:
                ColorSourceSpace::DeviceN {
                    names,
                    alternate,
                    tint,
                },
        } => {
            assert_eq!(names, &["RedInk".to_owned(), "BlueInk".to_owned()]);
            assert_eq!(**alternate, ColorSourceSpace::Rgb);
            assert_eq!(tint.grid.len(), 2);
            assert_eq!(tint.outputs, 3);
            assert_eq!(tint.samples.len(), 256 * 3);
            assert_eq!(&tint.samples[..3], &[65535, 0, 0]);
            assert_eq!(values.len(), 2);
            assert!((f64::from(values[0]) - 0.2).abs() < 1.0e-6);
            assert!((f64::from(values[1]) - 0.8).abs() < 1.0e-6);
        }
        other => panic!("unexpected DeviceN source: {other:?}"),
    }
    let mut fixed = FixedDocument::default();
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let text = String::from_utf8_lossy(&written);
    assert!(text.contains("/ColorSpace <<"), "{text}");
    assert!(text.contains("/ICCBased"), "{text}");
    assert!(text.contains("/Separation /Spot"), "{text}");
    assert!(text.contains("/DeviceN [/RedInk /BlueInk]"), "{text}");
    assert!(text.contains("/FunctionType 0"), "{text}");
    let mut reopened = HayroPdfDocument::open_bytes(written).expect("reopen");
    let page = reopened.load_page(0).expect("reopened page");
    let sources = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => color.color_source(),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(sources.len(), 3, "round-tripped sources: {sources:?}");
    assert!(sources.iter().any(|source| matches!(
        source,
        ColorSource::ColorSpace {
            space: ColorSourceSpace::Icc { .. },
            ..
        }
    )));
    assert!(sources.iter().any(|source| matches!(
        source,
        ColorSource::ColorSpace {
            space: ColorSourceSpace::Separation { .. },
            ..
        }
    )));
    assert!(sources.iter().any(|source| matches!(
        source,
        ColorSource::ColorSpace {
            space: ColorSourceSpace::DeviceN { .. },
            ..
        }
    )));
}

#[test]
fn roundtrips_decoded_image_color_spaces_as_raw_images() {
    fn flate(data: &[u8]) -> Vec<u8> {
        let mut encoder =
            flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).expect("compress");
        encoder.finish().expect("finish")
    }

    fn source_pdf(color_space: Object, samples: &[u8], width: i64, height: i64) -> Vec<u8> {
        let (mut document, pages_id, pages) = blank_document(1);
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => width,
                "Height" => height,
                "BitsPerComponent" => 8,
                "ColorSpace" => color_space,
                "Filter" => "FlateDecode"
            },
            flate(samples),
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            format!("q {width} 0 0 {height} 0 0 cm /Im1 Do Q").into_bytes(),
        ));
        let page = document
            .objects
            .get_mut(&pages[0])
            .expect("page")
            .as_dict_mut()
            .expect("page dict");
        page.set("Contents", content_id);
        page.set(
            "Resources",
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
            },
        );
        finish(&mut document, pages_id, dictionary! {})
    }

    let cases = [
        (
            "[/Indexed",
            Object::Array(vec![
                Object::Name(b"Indexed".to_vec()),
                Object::Name(b"DeviceRGB".to_vec()),
                1.into(),
                Object::String(vec![255, 0, 0, 0, 255, 0], StringFormat::Hexadecimal),
            ]),
            vec![0_u8, 1],
            2,
            1,
        ),
        (
            "[/Lab",
            Object::Array(vec![
                Object::Name(b"Lab".to_vec()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.9505.into(), 1.into(), 1.089.into()],
                    "Range" => vec![
                        Object::Integer(-128),
                        Object::Integer(127),
                        Object::Integer(-128),
                        Object::Integer(127),
                    ],
                }),
            ]),
            vec![128, 128, 128],
            1,
            1,
        ),
        (
            "[/CalRGB",
            Object::Array(vec![
                Object::Name(b"CalRGB".to_vec()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
                    "Gamma" => vec![1.8.into(), 1.8.into(), 1.8.into()],
                }),
            ]),
            vec![128, 64, 32],
            1,
            1,
        ),
        (
            "[/CalGray",
            Object::Array(vec![
                Object::Name(b"CalGray".to_vec()),
                Object::Dictionary(dictionary! {
                    "WhitePoint" => vec![0.9505.into(), 1.0.into(), 1.089.into()],
                    "Gamma" => Object::Real(2.2),
                }),
            ]),
            vec![128],
            1,
            1,
        ),
    ];
    for (marker, color_space, samples, width, height) in cases {
        let bytes = source_pdf(color_space, &samples, width, height);
        let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open source");
        let page = reader.load_page(0).expect("source page");
        let element = Element::Group(page.content.root.clone());
        let image = find_image(&element).expect("source image");
        assert!(image.image.raw.is_some(), "raw samples for {marker}");
        assert!(
            image.image.color_space.is_some(),
            "source color space for {marker}"
        );
        drop(element);

        let mut fixed = FixedDocument::default();
        fixed.pages.push(page);
        let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
        let text = String::from_utf8_lossy(&written);
        assert!(text.contains(marker), "missing {marker}: {text}");

        let mut reopened = HayroPdfDocument::open_bytes(written).expect("reopen");
        let page = reopened.load_page(0).expect("roundtrip page");
        let element = Element::Group(page.content.root.clone());
        let image = find_image(&element).expect("roundtrip image");
        let space = image.image.color_space.as_ref().expect("roundtrip space");
        let expected = match marker {
            "[/Indexed" => matches!(space, ImageColorSpace::Indexed { .. }),
            "[/Lab" => matches!(space, ImageColorSpace::Lab { .. }),
            "[/CalRGB" => matches!(space, ImageColorSpace::CalRgb { .. }),
            "[/CalGray" => matches!(space, ImageColorSpace::CalGray { .. }),
            _ => false,
        };
        assert!(
            expected,
            "wrong roundtrip color space for {marker}: {space:?}"
        );
    }
}

#[test]
fn converts_icc_profile_images() {
    let (mut document, pages_id, pages) = blank_document(1);
    let profile_id = document.add_object(Stream::new(
        dictionary! { "N" => 3 },
        build_icc_matrix_profile(),
    ));
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 1,
            "Height" => 1,
            "BitsPerComponent" => 8,
            "ColorSpace" => Object::Array(vec![
                Object::Name(b"ICCBased".to_vec()),
                Object::Reference(profile_id)
            ])
        },
        vec![246, 255, 210],
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 10 0 0 10 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let pixels = target.data();
    let width = usize::from(target.width());
    let height = usize::from(target.height());
    let index = ((height / 2) * width + width / 2) * 4;
    assert!(
        pixels[index] >= 245 && pixels[index + 1] >= 245 && pixels[index + 2] >= 245,
        "ICC image pixel: {:?}",
        &pixels[index..index + 4]
    );
}

fn build_icc_lut_profile() -> Vec<u8> {
    let mut lut = b"mft2\0\0\0\0".to_vec();
    lut.extend_from_slice(&[4, 3, 2, 0]);
    for value in [1.0_f64, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] {
        lut.extend_from_slice(&((value * 65536.0).round() as i32).to_be_bytes());
    }
    lut.extend_from_slice(&2_u16.to_be_bytes());
    lut.extend_from_slice(&2_u16.to_be_bytes());
    for _ in 0..4 {
        lut.extend_from_slice(&0_u16.to_be_bytes());
        lut.extend_from_slice(&65535_u16.to_be_bytes());
    }
    for sample in 0..16 {
        if sample == 15 {
            lut.extend_from_slice(&0_u16.to_be_bytes());
            lut.extend_from_slice(&32768_u16.to_be_bytes());
            lut.extend_from_slice(&32768_u16.to_be_bytes());
        } else {
            lut.extend_from_slice(&65535_u16.to_be_bytes());
            lut.extend_from_slice(&32768_u16.to_be_bytes());
            lut.extend_from_slice(&32768_u16.to_be_bytes());
        }
    }
    for _ in 0..3 {
        lut.extend_from_slice(&0_u16.to_be_bytes());
        lut.extend_from_slice(&65535_u16.to_be_bytes());
    }
    let table_len = 132 + 12;
    let mut profile = vec![0_u8; table_len];
    profile[16..20].copy_from_slice(b"CMYK");
    profile[20..24].copy_from_slice(b"Lab ");
    profile[128..132].copy_from_slice(&1_u32.to_be_bytes());
    while !profile.len().is_multiple_of(4) {
        profile.push(0);
    }
    let offset = profile.len();
    profile.extend_from_slice(&lut);
    profile[132..136].copy_from_slice(b"A2B0");
    profile[136..140].copy_from_slice(&(offset as u32).to_be_bytes());
    profile[140..144].copy_from_slice(&(lut.len() as u32).to_be_bytes());
    profile
}

#[test]
fn converts_icc_lut_profile_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let profile_id = document.add_object(Stream::new(
        dictionary! { "N" => 4 },
        build_icc_lut_profile(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CS cs 0 0 0 0 scn 0 0 10 10 re f 1 1 1 1 scn 20 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "CS" => Object::Array(vec![
                    Object::Name(b"ICCBased".to_vec()),
                    Object::Reference(profile_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let colors: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(colors.len(), 2);
    assert!(
        colors[0].0 >= 245 && colors[0].1 >= 245 && colors[0].2 >= 245,
        "LUT white: {:?}",
        colors[0]
    );
    assert!(
        colors[1].0 < 10 && colors[1].1 < 10 && colors[1].2 < 10,
        "LUT black: {:?}",
        colors[1]
    );
}

fn push_icc_gamma_one_curve(data: &mut Vec<u8>) {
    data.extend_from_slice(b"curv\0\0\0\0");
    data.extend_from_slice(&1_u32.to_be_bytes());
    data.extend_from_slice(&256_u16.to_be_bytes());
}

fn build_icc_lut_ab_profile() -> Vec<u8> {
    let mut tag = vec![0_u8; 32];
    tag[0..4].copy_from_slice(b"mAB ");
    tag[8] = 4;
    tag[9] = 3;
    let a_offset = tag.len() as u32;
    for _ in 0..4 {
        push_icc_gamma_one_curve(&mut tag);
    }
    let clut_offset = tag.len() as u32;
    tag.push(2);
    tag.push(2);
    for sample in 0..16 {
        if sample == 15 {
            tag.extend_from_slice(&0_u16.to_be_bytes());
            tag.extend_from_slice(&32768_u16.to_be_bytes());
            tag.extend_from_slice(&32768_u16.to_be_bytes());
        } else {
            tag.extend_from_slice(&65535_u16.to_be_bytes());
            tag.extend_from_slice(&32768_u16.to_be_bytes());
            tag.extend_from_slice(&32768_u16.to_be_bytes());
        }
    }
    let m_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    let b_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    tag[12..16].copy_from_slice(&b_offset.to_be_bytes());
    tag[16..20].copy_from_slice(&0_u32.to_be_bytes());
    tag[20..24].copy_from_slice(&m_offset.to_be_bytes());
    tag[24..28].copy_from_slice(&clut_offset.to_be_bytes());
    tag[28..32].copy_from_slice(&a_offset.to_be_bytes());
    let mut profile = vec![0_u8; 132 + 12];
    profile[16..20].copy_from_slice(b"CMYK");
    profile[20..24].copy_from_slice(b"Lab ");
    profile[128..132].copy_from_slice(&1_u32.to_be_bytes());
    while !profile.len().is_multiple_of(4) {
        profile.push(0);
    }
    let offset = profile.len();
    profile.extend_from_slice(&tag);
    profile[132..136].copy_from_slice(b"A2B0");
    profile[136..140].copy_from_slice(&(offset as u32).to_be_bytes());
    profile[140..144].copy_from_slice(&(tag.len() as u32).to_be_bytes());
    profile
}

#[test]
fn converts_icc_lut_atob_profile_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let profile_id = document.add_object(Stream::new(
        dictionary! { "N" => 4 },
        build_icc_lut_ab_profile(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CS cs 0 0 0 0 scn 0 0 10 10 re f 1 1 1 1 scn 20 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "CS" => Object::Array(vec![
                    Object::Name(b"ICCBased".to_vec()),
                    Object::Reference(profile_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let colors: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(colors.len(), 2);
    assert!(
        colors[0].0 >= 245 && colors[0].1 >= 245 && colors[0].2 >= 245,
        "mAB white: {:?}",
        colors[0]
    );
    assert!(
        colors[1].0 < 10 && colors[1].1 < 10 && colors[1].2 < 10,
        "mAB black: {:?}",
        colors[1]
    );
}

fn push_icc_para_type2(data: &mut Vec<u8>, constant: f64) {
    data.extend_from_slice(b"para\0\0\0\0");
    data.extend_from_slice(&2_u16.to_be_bytes());
    for value in [1.0_f64, 0.0, 0.0, constant] {
        data.extend_from_slice(&((value * 65536.0).round() as i32).to_be_bytes());
    }
}

fn build_icc_curve_only_profile() -> Vec<u8> {
    let mut tag = vec![0_u8; 32];
    tag[0..4].copy_from_slice(b"mAB ");
    tag[8] = 3;
    tag[9] = 3;
    let a_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    let b_offset = tag.len() as u32;
    push_icc_gamma_one_curve(&mut tag);
    push_icc_para_type2(&mut tag, 0.5);
    push_icc_para_type2(&mut tag, 0.5);
    tag[12..16].copy_from_slice(&b_offset.to_be_bytes());
    tag[16..20].copy_from_slice(&0_u32.to_be_bytes());
    tag[20..24].copy_from_slice(&0_u32.to_be_bytes());
    tag[24..28].copy_from_slice(&0_u32.to_be_bytes());
    tag[28..32].copy_from_slice(&a_offset.to_be_bytes());
    let mut profile = vec![0_u8; 132 + 12];
    profile[16..20].copy_from_slice(b"RGB ");
    profile[20..24].copy_from_slice(b"Lab ");
    profile[128..132].copy_from_slice(&1_u32.to_be_bytes());
    while !profile.len().is_multiple_of(4) {
        profile.push(0);
    }
    let offset = profile.len();
    profile.extend_from_slice(&tag);
    profile[132..136].copy_from_slice(b"A2B0");
    profile[136..140].copy_from_slice(&(offset as u32).to_be_bytes());
    profile[140..144].copy_from_slice(&(tag.len() as u32).to_be_bytes());
    profile
}

#[test]
fn converts_icc_curve_only_ab_profile_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let profile_id = document.add_object(Stream::new(
        dictionary! { "N" => 3 },
        build_icc_curve_only_profile(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CS cs 1 1 1 scn 0 0 10 10 re f 0 0 0 scn 20 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "CS" => Object::Array(vec![
                    Object::Name(b"ICCBased".to_vec()),
                    Object::Reference(profile_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let colors: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(colors.len(), 2);
    assert!(
        colors[0].0 >= 245 && colors[0].1 >= 245 && colors[0].2 >= 245,
        "curve-only white: {:?}",
        colors[0]
    );
    assert!(
        colors[1].0 < 10 && colors[1].1 < 10 && colors[1].2 < 10,
        "curve-only black: {:?}",
        colors[1]
    );
}

#[test]
fn applies_color_key_image_masks() {
    let (mut document, pages_id, pages) = blank_document(1);
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 2,
            "Height" => 2,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceRGB",
            "Mask" => Object::Array(vec![
                255.into(), 255.into(), 0.into(), 0.into(), 0.into(), 0.into()
            ])
        },
        vec![255, 0, 0, 0, 0, 255, 255, 0, 0, 0, 0, 255],
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 20 0 0 20 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let data = target.data();
    let pixels = data.as_chunks::<4>().0;
    let red = pixels
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
        .count();
    let blue = pixels
        .iter()
        .filter(|pixel| pixel[0] < 50 && pixel[1] < 50 && pixel[2] > 200)
        .count();
    assert_eq!(red, 0, "masked red pixels should be transparent");
    assert!(
        blue > 10,
        "unmasked blue pixels should remain visible: {blue}"
    );
}

#[test]
fn evaluates_extended_postscript_calculator_operators() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! { "FunctionType" => 4 },
        b"{ dup 60 mul 1 idiv 25 mod 5 add sin exch pop 0 0 }".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Sep cs 0.5 scn 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "Sep" => Object::Array(vec![
                    Object::Name(b"Separation".to_vec()),
                    Object::Name(b"Spot".to_vec()),
                    Object::Name(b"DeviceRGB".to_vec()),
                    Object::Reference(function_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let color = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .expect("separation fill");
    let expected = (10.0_f64.to_radians().sin() * 255.0).round() as i32;
    assert!(
        (color.0 as i32 - expected).abs() <= 2 && color.1 == 0 && color.2 == 0,
        "{color:?}"
    );
}

#[test]
fn evaluates_postscript_conditionals() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! { "FunctionType" => 4 },
        b"{ dup 0.8 lt { pop 0.25 } { pop 0.5 } ifelse 0 0 }".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Sep cs 0.5 scn 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "Sep" => Object::Array(vec![
                    Object::Name(b"Separation".to_vec()),
                    Object::Name(b"Spot".to_vec()),
                    Object::Name(b"DeviceRGB".to_vec()),
                    Object::Reference(function_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let color = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .and_then(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .expect("separation fill");
    assert!(
        (color.0 as i32 - 64).abs() <= 2 && color.1 == 0 && color.2 == 0,
        "{color:?}"
    );
}

#[test]
fn applies_page_user_unit() {
    let (mut document, pages_id, pages) = blank_document(1);
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set("UserUnit", 2);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let info = reader.page_info(0).expect("page info");
    let expected_width = 200.0 * 2.0 * PT_TO_MM;
    assert!(
        (info.media_box.width - expected_width).abs() < 1e-9,
        "{:?}",
        info.media_box
    );
    let page = reader.load_page(0).expect("page");
    assert!(
        (page.content.size.width - expected_width).abs() < 1e-9,
        "{:?}",
        page.content.size
    );
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let red = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
        .count();
    assert!(red > 400, "scaled fill pixel count: {red}");
}

#[test]
fn applies_color_key_mask_to_jpeg_images() {
    let (mut document, pages_id, pages) = blank_document(1);
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceRGB",
            "Filter" => "DCTDecode",
            "Mask" => Object::Array(vec![
                0.into(), 255.into(), 0.into(), 255.into(), 0.into(), 255.into()
            ])
        },
        include_bytes!("fixtures/stamp.jpg").to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 20 0 0 20 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let red = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 150 && pixel[1] < 100 && pixel[2] < 100)
        .count();
    assert_eq!(red, 0, "fully color-keyed JPEG should be transparent");
}

#[test]
fn applies_color_key_mask_to_cmyk_jpeg_images() {
    fn render_with_mask(draw_image: bool, mask: bool) -> Vec<u8> {
        let (mut document, pages_id, pages) = blank_document(1);
        let mut image_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceCMYK",
            "Filter" => "DCTDecode"
        };
        if mask {
            image_dict.set(
                "Mask",
                Object::Array(vec![
                    Object::Integer(120),
                    Object::Integer(136),
                    Object::Integer(120),
                    Object::Integer(136),
                    Object::Integer(120),
                    Object::Integer(136),
                    Object::Integer(120),
                    Object::Integer(136),
                ]),
            );
        }
        let image_id = document.add_object(Stream::new(
            image_dict,
            include_bytes!("fixtures/cmyk8.jpg").to_vec(),
        ));
        let content = if draw_image {
            b"1 0 0 rg 0 0 200 400 re f q 80 0 0 80 60 160 cm /Im1 Do Q".to_vec()
        } else {
            b"1 0 0 rg 0 0 200 400 re f".to_vec()
        };
        let content_id = document.add_object(Stream::new(dictionary! {}, content));
        let page = document
            .objects
            .get_mut(&pages[0])
            .expect("page")
            .as_dict_mut()
            .expect("page dict");
        page.set("Contents", content_id);
        page.set(
            "Resources",
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
            },
        );
        let bytes = finish(&mut document, pages_id, dictionary! {});
        let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        target.data().to_vec()
    }

    let baseline = render_with_mask(false, false);
    let unmasked = render_with_mask(true, false);
    let masked = render_with_mask(true, true);
    let changed = |left: &[u8], right: &[u8]| {
        left.as_chunks::<4>()
            .0
            .iter()
            .zip(right.as_chunks::<4>().0)
            .filter(|(left, right)| left != right)
            .count()
    };
    let image_pixels = changed(&baseline, &unmasked);
    assert!(
        image_pixels > 5000,
        "CMYK JPEG without a mask should paint gray pixels: {image_pixels}"
    );
    assert_eq!(
        changed(&baseline, &masked),
        0,
        "fully color-keyed CMYK JPEG should be transparent"
    );
}

#[test]
fn decodes_l16_jpeg_images_and_color_key_masks() {
    fn render_with_mask(draw_image: bool, mask: bool) -> Vec<u8> {
        let (mut document, pages_id, pages) = blank_document(1);
        let mut image_dict = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 12,
            "ColorSpace" => "DeviceGray",
            "Filter" => "DCTDecode"
        };
        if mask {
            image_dict.set(
                "Mask",
                Object::Array(vec![Object::Integer(2000), Object::Integer(2100)]),
            );
        }
        let image_id = document.add_object(Stream::new(
            image_dict,
            include_bytes!("fixtures/gray12.jpg").to_vec(),
        ));
        let content = if draw_image {
            b"1 0 0 rg 0 0 200 400 re f q 80 0 0 80 60 160 cm /Im1 Do Q".to_vec()
        } else {
            b"1 0 0 rg 0 0 200 400 re f".to_vec()
        };
        let content_id = document.add_object(Stream::new(dictionary! {}, content));
        let page = document
            .objects
            .get_mut(&pages[0])
            .expect("page")
            .as_dict_mut()
            .expect("page dict");
        page.set("Contents", content_id);
        page.set(
            "Resources",
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
            },
        );
        let bytes = finish(&mut document, pages_id, dictionary! {});
        let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        target.data().to_vec()
    }

    let baseline = render_with_mask(false, false);
    let unmasked = render_with_mask(true, false);
    let masked = render_with_mask(true, true);
    let changed = |left: &[u8], right: &[u8]| {
        left.as_chunks::<4>()
            .0
            .iter()
            .zip(right.as_chunks::<4>().0)
            .filter(|(left, right)| left != right)
            .count()
    };
    let image_pixels = changed(&baseline, &unmasked);
    assert!(
        image_pixels > 5000,
        "12-bit grayscale JPEG without a mask should paint pixels: {image_pixels}"
    );
    assert!(
        unmasked
            .as_chunks::<4>()
            .0
            .iter()
            .any(|pixel| pixel[0] == pixel[1]
                && pixel[1] == pixel[2]
                && (110..=145).contains(&pixel[0])),
        "12-bit lossless JPEG samples should normalize to mid gray"
    );
    assert_eq!(
        changed(&baseline, &masked),
        0,
        "fully color-keyed 12-bit grayscale JPEG should be transparent"
    );
}

#[test]
fn clips_shadings_to_bbox() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(dictionary! {
        "FunctionType" => 2,
        "C0" => vec![1.into(), 0.into(), 0.into()],
        "C1" => vec![0.into(), 0.into(), 1.into()],
        "N" => 1
    });
    let shading_id = document.add_object(dictionary! {
        "ShadingType" => 2,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![0.into(), 0.into(), 100.into(), 0.into()],
        "Function" => Object::Reference(function_id),
        "Extend" => vec![true.into(), true.into()],
        "BBox" => vec![10.into(), 10.into(), 30.into(), 50.into()]
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let bounds =
        first_clip_bounds(&Element::Group(page.content.root.clone())).expect("shading BBox clip");
    assert!((bounds.x - 10.0).abs() < 0.01, "{bounds:?}");
    assert!((bounds.y - 10.0).abs() < 0.01, "{bounds:?}");
    assert!((bounds.width - 20.0).abs() < 0.01, "{bounds:?}");
    assert!((bounds.height - 40.0).abs() < 0.01, "{bounds:?}");
}

#[test]
fn clips_sampled_shading_patterns_to_bbox() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! { "FunctionType" => 4 },
        b"{ pop pop 1 0 0 }".to_vec(),
    ));
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 2,
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 5.into(), 5.into()],
            "Shading" => dictionary! {
                "ShadingType" => 1,
                "ColorSpace" => "DeviceRGB",
                "Domain" => vec![0.into(), 1.into(), 0.into(), 1.into()],
                "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
                "BBox" => vec![0.25.into(), 0.25.into(), 0.75.into(), 0.75.into()],
                "Function" => Object::Reference(function_id)
            }
        },
        Vec::new(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 50 50 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    fn find_image_clip_bounds(element: &Element) -> Option<Rect> {
        match element {
            Element::Group(group) => {
                if let Some(clip) = &group.clip
                    && group
                        .children
                        .iter()
                        .any(|child| matches!(child, Element::Image(_)))
                {
                    return clip.path.bounds();
                }
                group.children.iter().find_map(find_image_clip_bounds)
            }
            _ => None,
        }
    }
    let bounds = page
        .content
        .root
        .children
        .iter()
        .find_map(find_image_clip_bounds)
        .expect("sampled pattern BBox clip");
    assert!((bounds.x - 5.25).abs() < 0.001, "{bounds:?}");
    assert!((bounds.y - 5.25).abs() < 0.001, "{bounds:?}");
    assert!((bounds.width - 0.5).abs() < 0.001, "{bounds:?}");
    assert!((bounds.height - 0.5).abs() < 0.001, "{bounds:?}");
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("sampled type 1 pattern native mesh");
    assert_eq!(mesh.points.len(), 64 * 64);
    let mut fixed = FixedDocument::default();
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let text = String::from_utf8_lossy(&written);
    assert!(text.contains("/ShadingType 4"), "{text}");
}

#[test]
fn retains_native_mesh_in_shading_patterns() {
    let (rows, columns) = (4usize, 4usize);
    let mut data = Vec::with_capacity(rows * columns * 5);
    for row in 0..rows {
        for column in 0..columns {
            data.push((column * 255 / (columns - 1)) as u8);
            data.push((row * 255 / (rows - 1)) as u8);
            data.extend_from_slice(&[255, 0, 0]);
        }
    }
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(Stream::new(
        dictionary! {
            "ShadingType" => 5,
            "ColorSpace" => "DeviceRGB",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "VerticesPerRow" => columns as i32,
            "BBox" => vec![0.into(), 0.into(), 100.into(), 100.into()],
            "Decode" => vec![
                0.into(), 100.into(), 0.into(), 100.into(), 0.into(), 1.into(), 0.into(), 1.into(),
                0.into(), 1.into()
            ],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        data,
    ));
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 2,
            "Shading" => Object::Reference(shading_id)
        },
        Vec::new(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 100 100 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mesh = page
        .content
        .root
        .children
        .iter()
        .find_map(find_native_mesh)
        .expect("mesh shading pattern native mesh");
    assert_eq!(
        mesh.triangles.as_ref().map(Vec::len),
        Some(2 * (rows - 1) * (columns - 1))
    );
    let mut fixed = FixedDocument::default();
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let text = String::from_utf8_lossy(&written);
    assert!(text.contains("/ShadingType 4"), "{text}");
}

#[test]
fn applies_color_key_mask_to_jpeg2000_images() {
    fn render(masked: bool) -> Vec<u8> {
        let (mut document, pages_id, pages) = blank_document(1);
        let mut image = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 3,
            "Height" => 5,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceGray",
            "Filter" => "JPXDecode"
        };
        if masked {
            image.set("Mask", Object::Array(vec![0.into(), 255.into()]));
        }
        let image_id = document.add_object(Stream::new(
            image,
            include_bytes!("fixtures/tiny.j2k").to_vec(),
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"q 30 0 0 50 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page = document
            .objects
            .get_mut(&pages[0])
            .expect("page")
            .as_dict_mut()
            .expect("page dict");
        page.set("Contents", content_id);
        page.set(
            "Resources",
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
            },
        );
        let bytes = finish(&mut document, pages_id, dictionary! {});
        let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        target.data().to_vec()
    }
    let unmasked = render(false);
    let masked = render(true);
    let dark = |data: &[u8]| {
        data.as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] < 200)
            .count()
    };
    assert!(dark(&unmasked) > 0, "unmasked JPX image should paint");
    assert_eq!(
        dark(&masked),
        0,
        "fully color-keyed JPX image should be transparent"
    );
}

#[test]
fn applies_annotation_constant_opacity() {
    let (mut document, pages_id, pages) = blank_document(1);
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()]
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "FreeText",
        "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()],
        "CA" => 0.5,
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set(
        "Annots",
        Object::Array(vec![Object::Reference(annotation_id)]),
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let pixels = target.data();
    let chunks = pixels.as_chunks::<4>().0;
    let blended = chunks
        .iter()
        .filter(|pixel| pixel[0] > 200 && (80..=180).contains(&pixel[1]))
        .count();
    let opaque = chunks
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 20 && pixel[2] < 20)
        .count();
    assert!(
        blended > 0,
        "half-opacity appearance should blend with white"
    );
    assert_eq!(opaque, 0, "appearance should not paint fully opaque");
}

#[test]
fn inherits_page_resources_in_tiling_patterns() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10
        },
        b"/C1 cs 0 scn 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "C1" => Object::Array(vec![
                    Object::Name(b"Indexed".to_vec()),
                    Object::Name(b"DeviceRGB".to_vec()),
                    1.into(),
                    Object::String(vec![255, 0, 0, 0, 0, 255], StringFormat::Literal)
                ]),
                "Pattern" => "Pattern"
            },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let red = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
        .count();
    assert!(
        red > 0,
        "pattern should inherit the page colour space resource"
    );
}

#[test]
fn applies_fill_alpha_to_tiling_patterns() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q /GS1 gs /Pattern cs /P1 scn 0 0 10 10 re f Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ExtGState" => dictionary! { "GS1" => dictionary! { "ca" => 0.5 } },
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let chunks = target.data();
    let pixels = chunks.as_chunks::<4>().0;
    let blended = pixels
        .iter()
        .filter(|pixel| pixel[0] > 200 && (80..=180).contains(&pixel[1]))
        .count();
    let opaque = pixels
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 20 && pixel[2] < 20)
        .count();
    assert!(blended > 0, "pattern fill should honor fill alpha");
    assert_eq!(opaque, 0, "pattern fill should not be fully opaque");
}

#[test]
fn clips_tiling_patterns_to_bbox() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 20,
            "YStep" => 20
        },
        b"1 0 0 rg 0 0 20 20 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 20 20 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let red = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
        .count();
    assert!(red > 50, "pattern cell should paint: {red}");
    assert!(red < 400, "pattern cell must be clipped to its BBox: {red}");
}

#[test]
fn clips_annotation_appearances_to_bbox() {
    let (mut document, pages_id, pages) = blank_document(1);
    let half = std::f64::consts::FRAC_1_SQRT_2;
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "Matrix" => vec![
                half.into(), half.into(), (-half).into(), half.into(), 0.into(), 0.into()
            ]
        },
        b"1 0 0 rg 0 0 30 30 re f".to_vec(),
    ));
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "FreeText",
        "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()],
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set(
        "Annots",
        Object::Array(vec![Object::Reference(annotation_id)]),
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixels = target.data();
    let px = ((11 * 96) / 72) as usize;
    let py = height - 1 - ((29 * 96) / 72) as usize;
    let offset = (py * width + px) * 4;
    let corner = &pixels[offset..offset + 4];
    assert!(
        corner[0] > 230 && corner[1] > 230 && corner[2] > 230,
        "appearance corner outside BBox must stay clipped: {corner:?}"
    );
    let red = pixels
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
        .count();
    assert!(
        red > 50,
        "rotated appearance BBox should still paint: {red}"
    );
}

#[test]
fn falls_back_to_field_value_for_widget_appearance_state() {
    let (mut document, pages_id, pages) = blank_document(1);
    let on_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()]
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let off_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()]
        },
        b"0 1 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let widget_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()],
        "F" => 4,
        "Parent" => dictionary! { "FT" => "Btn", "T" => "Check", "V" => "On" },
        "AP" => dictionary! {
            "N" => dictionary! {
                "On" => Object::Reference(on_id),
                "Off" => Object::Reference(off_id)
            }
        }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", Object::Array(vec![Object::Reference(widget_id)]));
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let pixels = target.data();
    let chunks = pixels.as_chunks::<4>().0;
    let red = chunks
        .iter()
        .filter(|pixel| pixel[0] > 200 && pixel[1] < 50 && pixel[2] < 50)
        .count();
    let green = chunks
        .iter()
        .filter(|pixel| pixel[0] < 50 && pixel[1] > 200 && pixel[2] < 50)
        .count();
    assert!(red > 0, "field /V On should select the On appearance");
    assert_eq!(green, 0, "Off appearance should not be selected");
}

#[test]
fn isolates_transparency_tiling_pattern_groups() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()],
            "XStep" => 10,
            "YStep" => 10,
            "Group" => dictionary! { "S" => "Transparency", "I" => true }
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    fn has_isolated_group(element: &Element) -> bool {
        match element {
            Element::Group(group) => {
                group.isolated
                    || group.tiling.as_ref().is_some_and(|tiling| tiling.isolated)
                    || group.children.iter().any(has_isolated_group)
            }
            _ => false,
        }
    }
    assert!(
        page.content.root.children.iter().any(has_isolated_group),
        "pattern with Group /I true should emit an isolated group"
    );
}

#[test]
fn uses_each_link_quad_point_as_separate_link_area() {
    let (mut document, pages_id, pages) = blank_document(1);
    let action_id = document.add_object(dictionary! {
        "S" => "URI",
        "URI" => Object::String(b"https://example.com/quads".to_vec(), StringFormat::Literal)
    });
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Link",
        "Rect" => vec![10.into(), 10.into(), 30.into(), 40.into()],
        "QuadPoints" => vec![
            10.into(), 20.into(), 30.into(), 20.into(),
            10.into(), 10.into(), 30.into(), 10.into(),
            10.into(), 40.into(), 30.into(), 40.into(),
            10.into(), 30.into(), 30.into(), 30.into()
        ],
        "A" => Object::Reference(action_id)
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set(
        "Annots",
        Object::Array(vec![Object::Reference(annotation_id)]),
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert_eq!(page.links.len(), 2, "links: {:?}", page.links);
    for link in &page.links {
        assert_eq!(
            link.target,
            LinkTarget::Uri("https://example.com/quads".to_owned())
        );
        assert!((link.rect.width - 20.0 * PT_TO_MM).abs() < 0.01);
        assert!((link.rect.height - 10.0 * PT_TO_MM).abs() < 0.01);
    }
}

#[test]
fn reads_choice_option_display_values() {
    let (mut document, pages_id, _pages) = blank_document(1);
    let choice_id = document.add_object(dictionary! {
        "FT" => "Ch",
        "T" => Object::String(b"choice".to_vec(), StringFormat::Literal),
        "Opt" => Object::Array(vec![
            Object::Array(vec![
                Object::String(b"a".to_vec(), StringFormat::Literal),
                Object::String(b"Alpha".to_vec(), StringFormat::Literal)
            ]),
            Object::Array(vec![
                Object::String(b"b".to_vec(), StringFormat::Literal),
                Object::String(b"Beta".to_vec(), StringFormat::Literal)
            ])
        ])
    });
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "AcroForm" => dictionary! {
                "Fields" => vec![Object::Reference(choice_id)]
            }
        },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let info = reader.info();
    assert_eq!(info.form_fields.len(), 1);
    assert_eq!(
        info.form_fields[0].options,
        vec!["Alpha".to_owned(), "Beta".to_owned()]
    );
}

#[test]
fn expands_tiling_patterns_with_user_unit() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 8.into(), 8.into()],
            "XStep" => 8,
            "YStep" => 8
        },
        b"1 0 0 rg 0 0 8 8 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 200 400 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set("UserUnit", 2);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let tiling = page
        .content
        .root
        .children
        .iter()
        .find_map(find_tiling)
        .expect("UserUnit tiling pattern");
    let bounds = tiling.paint_bounds.expect("painted bounds");
    assert!(
        bounds.width > 100.0 * PT_TO_MM && bounds.height > 200.0 * PT_TO_MM,
        "UserUnit page pattern bounds should cover the painted region: {bounds:?}"
    );
}

#[test]
fn rotates_widget_appearances_with_mk_rotation() {
    let (mut document, pages_id, pages) = blank_document(1);
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()]
        },
        b"1 0 0 rg 0 0 5 10 re f".to_vec(),
    ));
    let widget_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Widget",
        "Rect" => vec![10.into(), 10.into(), 30.into(), 30.into()],
        "F" => 4,
        "MK" => dictionary! { "R" => 180 },
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Annots", Object::Array(vec![Object::Reference(widget_id)]));
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let py = height - 1 - ((20 * 96) / 72) as usize;
    let pixel = |px: usize, data: &[u8]| {
        let offset = (py * width + px) * 4;
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let left = pixel(((14 * 96) / 72) as usize, target.data());
    let right = pixel(((26 * 96) / 72) as usize, target.data());
    assert!(
        left[0] > 230 && left[1] > 230 && left[2] > 230,
        "rotated left half should be white: {left:?}"
    );
    assert!(
        right[0] > 200 && right[1] < 50 && right[2] < 50,
        "rotated right half should be red: {right:?}"
    );
}

#[test]
fn applies_decode_to_jpeg_soft_masks() {
    let (mut document, pages_id, pages) = blank_document(1);
    let mask_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceGray",
            "Filter" => "DCTDecode",
            "Decode" => vec![1.into(), 0.into()]
        },
        include_bytes!("fixtures/stamp.jpg").to_vec(),
    ));
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceGray",
            "SMask" => Object::Reference(mask_id)
        },
        vec![0; 64],
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 40 0 0 40 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let dark = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] < 120 && pixel[1] < 120 && pixel[2] < 120)
        .count();
    assert!(
        dark > 100,
        "inverted JPEG soft mask should darken image: {dark}"
    );
}

#[test]
fn decodes_filtered_jpeg_soft_masks() {
    let (mut document, pages_id, pages) = blank_document(1);
    let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(include_bytes!("fixtures/stamp.jpg"))
        .expect("compress mask");
    let compressed = encoder.finish().expect("finish mask");
    let mask_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceGray",
            "Filter" => Object::Array(vec![
                Object::Name(b"FlateDecode".to_vec()),
                Object::Name(b"DCTDecode".to_vec())
            ])
        },
        compressed,
    ));
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 8,
            "Height" => 8,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceRGB",
            "SMask" => Object::Reference(mask_id)
        },
        [0_u8, 0, 255].repeat(64),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 40 0 0 40 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let blended = target
        .data()
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| pixel[0] > 50 && pixel[2] > 200 && pixel[2] > pixel[0])
        .count();
    assert!(
        blended > 50,
        "Filtered JPEG soft mask should blend blue with white: {blended}"
    );
}

#[test]
fn applies_decode_to_jpeg2000_soft_masks() {
    fn render(inverted: bool) -> usize {
        let (mut document, pages_id, pages) = blank_document(1);
        let mut mask = dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 3,
            "Height" => 5,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceGray",
            "Filter" => "JPXDecode"
        };
        if inverted {
            mask.set("Decode", vec![Object::Integer(1), Object::Integer(0)]);
        }
        let mask_id = document.add_object(Stream::new(
            mask,
            include_bytes!("fixtures/tiny.j2k").to_vec(),
        ));
        let image_id = document.add_object(Stream::new(
            dictionary! {
                "Type" => "XObject",
                "Subtype" => "Image",
                "Width" => 3,
                "Height" => 5,
                "BitsPerComponent" => 8,
                "ColorSpace" => "DeviceGray",
                "SMask" => Object::Reference(mask_id)
            },
            vec![0; 15],
        ));
        let content_id = document.add_object(Stream::new(
            dictionary! {},
            b"q 30 0 0 50 0 0 cm /Im1 Do Q".to_vec(),
        ));
        let page = document
            .objects
            .get_mut(&pages[0])
            .expect("page")
            .as_dict_mut()
            .expect("page dict");
        page.set("Contents", content_id);
        page.set(
            "Resources",
            dictionary! {
                "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
            },
        );
        let bytes = finish(&mut document, pages_id, dictionary! {});
        let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
        let page = reader.load_page(0).expect("page");
        let mut target = RasterTarget::from_size(page.content.size, 96.0).expect("target");
        let mut renderer = CpuRenderer::with_defaults();
        renderer
            .render_scene(&page.content, &mut target)
            .expect("render");
        target
            .data()
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] < 120 && pixel[1] < 120 && pixel[2] < 120)
            .count()
    }
    let normal = render(false);
    let inverted = render(true);
    assert!(
        inverted > normal,
        "inverted mask should darken more pixels: normal={normal} inverted={inverted}"
    );
}

fn build_icc_red_cmyk_profile() -> Vec<u8> {
    let mut tag = vec![0_u8; 32];
    tag[0..4].copy_from_slice(b"mAB ");
    tag[8] = 4;
    tag[9] = 3;
    let a_offset = tag.len() as u32;
    for _ in 0..4 {
        push_icc_gamma_one_curve(&mut tag);
    }
    let clut_offset = tag.len() as u32;
    tag.push(2);
    tag.push(2);
    let lightness = (53.24_f64 / 100.0 * 65535.0).round() as u16;
    let a = ((80.09_f64 + 128.0) / 255.0 * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    let b = ((67.2_f64 + 128.0) / 255.0 * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    for _ in 0..16 {
        tag.extend_from_slice(&lightness.to_be_bytes());
        tag.extend_from_slice(&a.to_be_bytes());
        tag.extend_from_slice(&b.to_be_bytes());
    }
    let m_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    let b_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    tag[12..16].copy_from_slice(&b_offset.to_be_bytes());
    tag[16..20].copy_from_slice(&0_u32.to_be_bytes());
    tag[20..24].copy_from_slice(&m_offset.to_be_bytes());
    tag[24..28].copy_from_slice(&clut_offset.to_be_bytes());
    tag[28..32].copy_from_slice(&a_offset.to_be_bytes());
    let mut profile = vec![0_u8; 132 + 12];
    profile[16..20].copy_from_slice(b"CMYK");
    profile[20..24].copy_from_slice(b"Lab ");
    profile[128..132].copy_from_slice(&1_u32.to_be_bytes());
    while !profile.len().is_multiple_of(4) {
        profile.push(0);
    }
    let offset = profile.len();
    profile.extend_from_slice(&tag);
    profile[132..136].copy_from_slice(b"A2B0");
    profile[136..140].copy_from_slice(&(offset as u32).to_be_bytes());
    profile[140..144].copy_from_slice(&(tag.len() as u32).to_be_bytes());
    profile
}

#[test]
fn uses_output_intent_profile_for_device_colors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let profile_id = document.add_object(Stream::new(dictionary! {}, build_icc_red_cmyk_profile()));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0 0 0 0 k 0 0 10 10 re f /DeviceCMYK cs 0 0 0 0 scn 20 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "OutputIntents" => Object::Array(vec![Object::Dictionary(dictionary! {
                "Type" => "OutputIntent",
                "S" => "GTS_PDFA1",
                "OutputConditionIdentifier" => Object::String(b"test".to_vec(), StringFormat::Literal),
                "DestOutputProfile" => Object::Reference(profile_id)
            })])
        },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let fills: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 2, "fills: {fills:?}");
    for color in fills {
        assert!(
            color.0 > 200 && color.1 < 80 && color.2 < 80,
            "output intent profile should colour DeviceCMYK red: {color:?}"
        );
    }
}

#[test]
fn converts_single_component_device_n_tint_functions() {
    let (mut document, pages_id, pages) = blank_document(1);
    let exponential_id = document.add_object(dictionary! {
        "FunctionType" => 2,
        "Domain" => vec![0.into(), 1.into()],
        "C0" => vec![1.into(), 0.into(), 0.into()],
        "C1" => vec![0.into(), 0.into(), 1.into()],
        "N" => 1
    });
    let stitching_id = document.add_object(dictionary! {
        "FunctionType" => 3,
        "Domain" => vec![0.into(), 1.into()],
        "Functions" => vec![Object::Reference(exponential_id), Object::Reference(exponential_id)],
        "Bounds" => vec![0.5.into()],
        "Encode" => vec![0.into(), 1.into(), 0.into(), 1.into()]
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/CS1 cs 0.25 scn 0 0 10 10 re f /CS2 cs 0.25 scn 20 0 10 10 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! {
                "CS1" => Object::Array(vec![
                    Object::Name(b"DeviceN".to_vec()),
                    Object::Array(vec![Object::Name(b"Spot".to_vec())]),
                    Object::Name(b"DeviceRGB".to_vec()),
                    Object::Reference(exponential_id)
                ]),
                "CS2" => Object::Array(vec![
                    Object::Name(b"DeviceN".to_vec()),
                    Object::Array(vec![Object::Name(b"Spot".to_vec())]),
                    Object::Name(b"DeviceRGB".to_vec()),
                    Object::Reference(stitching_id)
                ])
            }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let fills: Vec<(u8, u8, u8)> = page
        .content
        .root
        .children
        .iter()
        .filter_map(find_path)
        .filter_map(|path| match &path.fill {
            Some(Paint::Color(color)) => Some((color.r, color.g, color.b)),
            _ => None,
        })
        .collect();
    assert_eq!(fills.len(), 2, "fills: {fills:?}");
    for color in fills {
        assert!(
            color.0 > 100 && color.1 < 80 && color.2 > 50,
            "single-component DeviceN exponential/stitching tint should blend red to blue: {color:?}"
        );
    }
}

#[test]
fn clips_non_concentric_radial_shadings_to_circle_hull() {
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(dictionary! {
        "ShadingType" => 3,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![0.into(), 0.into(), 1.into(), 10.into(), 0.into(), 5.into()],
        "Extend" => vec![Object::Boolean(false), Object::Boolean(false)],
        "Function" => dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1
        }
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let corner = pixel(14, 4);
    assert!(
        corner[0] > 240 && corner[1] > 240 && corner[2] > 240,
        "corner outside circle hull should stay white: {corner:?}"
    );
    let inside = pixel(8, 1);
    assert!(
        inside[0] < 200 || inside[1] < 200,
        "circle hull interior should be painted: {inside:?}"
    );
}

#[test]
fn expands_tiling_patterns_only_for_painted_region() {
    let (mut document, pages_id, pages) = blank_document(1);
    let pattern_id = document.add_object(Stream::new(
        dictionary! {
            "PatternType" => 1,
            "PaintType" => 1,
            "TilingType" => 1,
            "BBox" => vec![0.into(), 0.into(), 1.into(), 1.into()],
            "XStep" => 1,
            "YStep" => 1
        },
        b"1 0 0 rg 0 0 1 1 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/Pattern cs /P1 scn 0 0 2 2 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ColorSpace" => dictionary! { "Pattern" => "Pattern" },
            "Pattern" => dictionary! { "P1" => pattern_id }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let tiling = page
        .content
        .root
        .children
        .iter()
        .find_map(find_tiling)
        .expect("tiling pattern");
    let bounds = tiling.paint_bounds.expect("painted bounds");
    assert!(
        (bounds.width - 2.0 * PT_TO_MM).abs() < 1.0e-4
            && (bounds.height - 2.0 * PT_TO_MM).abs() < 1.0e-4,
        "pattern expansion should follow the painted bounds: {bounds:?}"
    );
}

#[test]
fn preserves_device_cmyk_color_sources() {
    let (mut document, pages_id, pages) = blank_document(1);
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"0.2 0.4 0.6 0.1 k 0 0 20 20 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("path");
    assert_eq!(
        path.fill.as_ref().map(|paint| match paint {
            Paint::Color(color) => color.color_source(),
            _ => None,
        }),
        Some(Some(ColorSource::Cmyk([
            0.2_f32, 0.4_f32, 0.6_f32, 0.1_f32
        ])))
    );
    let mut fixed = FixedDocument::default();
    fixed.pages.push(page);
    let written = write_fixed(&fixed, &PdfOptions::default()).expect("write");
    let mut reopened = HayroPdfDocument::open_bytes(written).expect("reopen");
    let page = reopened.load_page(0).expect("page");
    let path = page
        .content
        .root
        .children
        .iter()
        .find_map(find_path)
        .expect("written path");
    assert_eq!(
        path.fill.as_ref().map(|paint| match paint {
            Paint::Color(color) => color.color_source(),
            _ => None,
        }),
        Some(Some(ColorSource::Cmyk([
            0.2_f32, 0.4_f32, 0.6_f32, 0.1_f32
        ])))
    );
}

#[test]
fn applies_output_intent_to_function_shadings() {
    let (mut document, pages_id, pages) = blank_document(1);
    let function_id = document.add_object(Stream::new(
        dictionary! { "FunctionType" => 4 },
        b"{ pop pop 1 0 0 0 }".to_vec(),
    ));
    let shading_id = document.add_object(dictionary! {
        "ShadingType" => 1,
        "ColorSpace" => "DeviceCMYK",
        "Domain" => vec![0.into(), 20.into(), 0.into(), 20.into()],
        "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()],
        "Function" => Object::Reference(function_id)
    });
    let profile_id = document.add_object(Stream::new(dictionary! {}, build_icc_red_cmyk_profile()));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "OutputIntents" => Object::Array(vec![Object::Dictionary(dictionary! {
                "Type" => "OutputIntent",
                "S" => "GTS_PDFA1",
                "OutputConditionIdentifier" => Object::String(b"test".to_vec(), StringFormat::Literal),
                "DestOutputProfile" => Object::Reference(profile_id)
            })])
        },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 5) * width + 5) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
        "output intent should colour DeviceCMYK function shading red: {pixel:?}"
    );
}

fn build_icc_red_gray_profile() -> Vec<u8> {
    let mut tag = vec![0_u8; 32];
    tag[0..4].copy_from_slice(b"mAB ");
    tag[8] = 1;
    tag[9] = 3;
    let a_offset = tag.len() as u32;
    push_icc_gamma_one_curve(&mut tag);
    let clut_offset = tag.len() as u32;
    tag.push(2);
    tag.push(2);
    let lightness = (53.24_f64 / 100.0 * 65535.0).round() as u16;
    let a = ((80.09_f64 + 128.0) / 255.0 * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    let b = ((67.2_f64 + 128.0) / 255.0 * 65535.0)
        .round()
        .clamp(0.0, 65535.0) as u16;
    for _ in 0..2 {
        tag.extend_from_slice(&lightness.to_be_bytes());
        tag.extend_from_slice(&a.to_be_bytes());
        tag.extend_from_slice(&b.to_be_bytes());
    }
    let m_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    let b_offset = tag.len() as u32;
    for _ in 0..3 {
        push_icc_gamma_one_curve(&mut tag);
    }
    tag[12..16].copy_from_slice(&b_offset.to_be_bytes());
    tag[16..20].copy_from_slice(&0_u32.to_be_bytes());
    tag[20..24].copy_from_slice(&m_offset.to_be_bytes());
    tag[24..28].copy_from_slice(&clut_offset.to_be_bytes());
    tag[28..32].copy_from_slice(&a_offset.to_be_bytes());
    let mut profile = vec![0_u8; 132 + 12];
    profile[16..20].copy_from_slice(b"GRAY");
    profile[20..24].copy_from_slice(b"Lab ");
    profile[128..132].copy_from_slice(&1_u32.to_be_bytes());
    while !profile.len().is_multiple_of(4) {
        profile.push(0);
    }
    let offset = profile.len();
    profile.extend_from_slice(&tag);
    profile[132..136].copy_from_slice(b"A2B0");
    profile[136..140].copy_from_slice(&(offset as u32).to_be_bytes());
    profile[140..144].copy_from_slice(&(tag.len() as u32).to_be_bytes());
    profile
}

#[test]
fn applies_output_intent_to_mesh_shadings() {
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(Stream::new(
        dictionary! {
            "ShadingType" => 4,
            "ColorSpace" => "DeviceCMYK",
            "BitsPerCoordinate" => 8,
            "BitsPerComponent" => 8,
            "BitsPerFlag" => 8,
            "Decode" => vec![
                0.into(), 10.into(), 0.into(), 10.into(), 0.into(), 1.into(), 0.into(), 1.into(),
                0.into(), 1.into(), 0.into(), 1.into()
            ],
            "Matrix" => vec![1.into(), 0.into(), 0.into(), 1.into(), 0.into(), 0.into()]
        },
        vec![
            0, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 0, 0, 0, 0, 255, 0, 0, 255, 0,
        ],
    ));
    let profile_id = document.add_object(Stream::new(dictionary! {}, build_icc_red_cmyk_profile()));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "OutputIntents" => Object::Array(vec![Object::Dictionary(dictionary! {
                "Type" => "OutputIntent",
                "S" => "GTS_PDFA1",
                "OutputConditionIdentifier" => Object::String(b"test".to_vec(), StringFormat::Literal),
                "DestOutputProfile" => Object::Reference(profile_id)
            })])
        },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 2) * width + 2) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
        "output intent should colour DeviceCMYK mesh shading red: {pixel:?}"
    );
}

#[test]
fn applies_output_intent_to_jpeg2000_device_images() {
    let (mut document, pages_id, pages) = blank_document(1);
    let image_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Image",
            "Width" => 3,
            "Height" => 5,
            "BitsPerComponent" => 8,
            "ColorSpace" => "DeviceGray",
            "Filter" => "JPXDecode"
        },
        include_bytes!("fixtures/tiny.j2k").to_vec(),
    ));
    let profile_id = document.add_object(Stream::new(dictionary! {}, build_icc_red_gray_profile()));
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"q 30 0 0 50 0 0 cm /Im1 Do Q".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Im1" => Object::Reference(image_id) }
        },
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "OutputIntents" => Object::Array(vec![Object::Dictionary(dictionary! {
                "Type" => "OutputIntent",
                "S" => "GTS_PDFA1",
                "OutputConditionIdentifier" => Object::String(b"test".to_vec(), StringFormat::Literal),
                "DestOutputProfile" => Object::Reference(profile_id)
            })])
        },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 25) * width + 15) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
        "output intent should colour grayscale JPEG 2000 image red: {pixel:?}"
    );
}

#[test]
fn extends_non_concentric_radial_shadings_across_the_page() {
    let (mut document, pages_id, pages) = blank_document(1);
    let shading_id = document.add_object(dictionary! {
        "ShadingType" => 3,
        "ColorSpace" => "DeviceRGB",
        "Coords" => vec![10.into(), 5.into(), 1.into(), 11.into(), 5.into(), 2.into()],
        "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
        "Function" => dictionary! {
            "FunctionType" => 2,
            "Domain" => vec![0.into(), 1.into()],
            "C0" => vec![1.into(), 0.into(), 0.into()],
            "C1" => vec![0.into(), 0.into(), 1.into()],
            "N" => 1
        }
    });
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/S1 sh".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Shading" => dictionary! { "S1" => Object::Reference(shading_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 300) * width + 150) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        pixel[1] < 80,
        "both-extend non-concentric radial shading should paint the page: {pixel:?}"
    );
}

#[test]
fn hides_annotations_from_hidden_optional_content_groups() {
    let (mut document, pages_id, pages) = blank_document(1);
    let ocg_id = document.add_object(dictionary! {
        "Type" => "OCG",
        "Name" => Object::String(b"Annotations".to_vec(), StringFormat::Literal)
    });
    let properties_id = document.add_object(dictionary! {
        "OCGs" => vec![Object::Reference(ocg_id)],
        "D" => dictionary! {
            "OFF" => vec![Object::Reference(ocg_id)]
        }
    });
    let appearance_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 10.into(), 10.into()]
        },
        b"1 0 0 rg 0 0 10 10 re f".to_vec(),
    ));
    let annotation_id = document.add_object(dictionary! {
        "Type" => "Annot",
        "Subtype" => "Stamp",
        "Rect" => vec![0.into(), 0.into(), 10.into(), 10.into()],
        "F" => 4,
        "OC" => Object::Reference(ocg_id),
        "AP" => dictionary! { "N" => Object::Reference(appearance_id) }
    });
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set(
        "Annots",
        Object::Array(vec![Object::Reference(annotation_id)]),
    );
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! { "OCProperties" => Object::Reference(properties_id) },
    );
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 0, "hidden OCG annotation must not be drawn");
    assert!(reader.set_optional_content_group_visibility("Annotations", true));
    let page = reader.load_page(0).expect("page with visible annotation");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 1, "visible OCG annotation must be drawn");
    assert!(reader.set_optional_content_group_visibility("Annotations", false));
    let page = reader.load_page(0).expect("page with hidden annotation");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 0, "toggled-off OCG annotation must be hidden");
}

#[test]
fn inherits_acroform_field_metadata_from_parents() {
    let (mut document, pages_id, _pages) = blank_document(1);
    let child = document.add_object(dictionary! {
        "FT" => "Tx",
        "T" => Object::String(b"child".to_vec(), StringFormat::Literal)
    });
    let parent = document.add_object(dictionary! {
        "T" => Object::String(b"group".to_vec(), StringFormat::Literal),
        "V" => Object::String(b"Alice".to_vec(), StringFormat::Literal),
        "DV" => Object::String(b"Bob".to_vec(), StringFormat::Literal),
        "TU" => Object::String(b"Group tip".to_vec(), StringFormat::Literal),
        "TM" => Object::String(b"group_map".to_vec(), StringFormat::Literal),
        "RV" => Object::String(b"Rich Alice".to_vec(), StringFormat::Literal),
        "DS" => Object::String(b"/Helv 12 Tf 0 g".to_vec(), StringFormat::Literal),
        "Kids" => vec![Object::Reference(child)]
    });
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! {
            "AcroForm" => dictionary! {
                "Fields" => vec![Object::Reference(parent)]
            }
        },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let info = reader.info();
    let field = info
        .form_fields
        .iter()
        .find(|field| field.name == "group.child")
        .expect("child field");
    assert_eq!(field.kind.as_deref(), Some("Tx"));
    assert_eq!(field.value.as_deref(), Some("Alice"));
    assert_eq!(field.default_value.as_deref(), Some("Bob"));
    assert_eq!(field.tooltip.as_deref(), Some("Group tip"));
    assert_eq!(field.mapping_name.as_deref(), Some("group_map"));
    assert_eq!(field.rich_text.as_deref(), Some("Rich Alice"));
    assert_eq!(field.default_style.as_deref(), Some("/Helv 12 Tf 0 g"));
}

#[test]
fn renders_type3_glyph_procedures_as_vectors() {
    let (mut document, pages_id, pages) = blank_document(1);
    let glyph_form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()]
        },
        b"0 0 1000 1000 re f".to_vec(),
    ));
    let glyph_id = document.add_object(Stream::new(dictionary! {}, b"/Glyph Do".to_vec()));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "Name" => "Type3Square",
        "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
        "FontMatrix" => vec![0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into()],
        "CharProcs" => dictionary! {
            "square" => Object::Reference(glyph_id)
        },
        "Encoding" => dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![65.into(), Object::Name(b"square".to_vec())]
        },
        "FirstChar" => 65,
        "LastChar" => 65,
        "Widths" => vec![1000.into()],
        "Resources" => dictionary! {
            "XObject" => dictionary! { "Glyph" => Object::Reference(glyph_form_id) }
        }
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 20 Tf 1 0 0 rg 10 50 Td (A) Tj ET".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 1, "Type3 glyph should emit its painted vector path");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 55) * width + 15) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
        "Type3 glyph should be painted red at the text position: {pixel:?}"
    );
}

fn test_der_tlv(tag: u8, content: &[u8]) -> Vec<u8> {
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

fn test_der_certificate() -> Vec<u8> {
    let name = test_der_tlv(
        0x30,
        &test_der_tlv(
            0x31,
            &test_der_tlv(
                0x30,
                &[
                    test_der_tlv(0x06, &[0x55, 0x04, 0x03]),
                    test_der_tlv(0x0c, b"DSS Cert"),
                ]
                .concat(),
            ),
        ),
    );
    let tbs = test_der_tlv(
        0x30,
        &[
            test_der_tlv(0x02, &[1]),
            test_der_tlv(0x30, &[]),
            test_der_tlv(0x30, &[]),
            test_der_tlv(
                0x30,
                &[
                    test_der_tlv(0x17, b"260101000000Z"),
                    test_der_tlv(0x17, b"270101000000Z"),
                ]
                .concat(),
            ),
            name,
            test_der_tlv(0x30, &[]),
        ]
        .concat(),
    );
    test_der_tlv(
        0x30,
        &[tbs, test_der_tlv(0x30, &[]), test_der_tlv(0x03, &[0])].concat(),
    )
}

#[test]
fn reads_xmp_metadata_when_info_fields_are_absent() {
    let (mut document, pages_id, _pages) = blank_document(1);
    let xmp = br#"<?xpacket begin=""?>
<x:xmpmeta xmlns:x="adobe:ns:meta/">
  <rdf:RDF xmlns:rdf="http://www.w3.org/1999/02/22-rdf-syntax-ns#">
    <rdf:Description rdf:about=""
      xmlns:dc="http://purl.org/dc/elements/1.1/"
      xmlns:xmp="http://ns.adobe.com/xap/1.0/">
      <dc:title><rdf:Alt><rdf:li xml:lang="x-default">XMP &amp; Title</rdf:li></rdf:Alt></dc:title>
      <dc:creator><rdf:Seq><rdf:li>Alice</rdf:li><rdf:li>Bob</rdf:li></rdf:Seq></dc:creator>
      <dc:description><rdf:Alt><rdf:li xml:lang="x-default">Summary</rdf:li></rdf:Alt></dc:description>
      <dc:subject><rdf:Bag><rdf:li>pdf</rdf:li><rdf:li>metadata</rdf:li></rdf:Bag></dc:subject>
      <dc:language>zh-CN</dc:language>
      <xmp:CreatorTool>Test Tool</xmp:CreatorTool>
      <xmp:CreateDate>2026-02-03T04:05:06+08:00</xmp:CreateDate>
      <xmp:ModifyDate>2026-02-04T00:00:00Z</xmp:ModifyDate>
    </rdf:Description>
  </rdf:RDF>
</x:xmpmeta>
<?xpacket end="w"?>"#;
    let metadata_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "Metadata",
            "Subtype" => "XML"
        },
        xmp.to_vec(),
    ));
    let bytes = finish(
        &mut document,
        pages_id,
        dictionary! { "Metadata" => Object::Reference(metadata_id) },
    );
    let reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let metadata = &reader.info().metadata;
    assert_eq!(metadata.title.as_deref(), Some("XMP & Title"));
    assert_eq!(metadata.author.as_deref(), Some("Alice, Bob"));
    assert_eq!(metadata.subject.as_deref(), Some("Summary"));
    assert_eq!(
        metadata.keywords,
        vec!["pdf".to_owned(), "metadata".to_owned()]
    );
    assert_eq!(metadata.creator.as_deref(), Some("Test Tool"));
    assert_eq!(metadata.language.as_deref(), Some("zh-CN"));
    assert_eq!(
        metadata.created,
        Some(DateTime {
            year: 2026,
            month: 2,
            day: 3,
            hour: 4,
            minute: 5,
            second: 6,
            utc_offset_minutes: 480,
        })
    );
    assert_eq!(
        metadata.modified,
        Some(DateTime {
            year: 2026,
            month: 2,
            day: 4,
            hour: 0,
            minute: 0,
            second: 0,
            utc_offset_minutes: 0,
        })
    );
}

#[test]
fn clips_content_to_type3_glyph_outlines() {
    let (mut document, pages_id, pages) = blank_document(1);
    let glyph_id = document.add_object(Stream::new(dictionary! {}, b"0 0 1000 1000 re f".to_vec()));
    let font_id = document.add_object(dictionary! {
    "Type" => "Font",
    "Subtype" => "Type3",
    "Name" => "Type3Clip",
    "FontBBox" => vec![0.into(), 0.0.into(), 1000.into(), 1000.into()],
    "FontMatrix" => vec![0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into()],
    "CharProcs" => dictionary! {
        "square" => Object::Reference(glyph_id)
    },
    "Encoding" => dictionary! {
        "Type" => "Encoding",
        "Differences" => vec![65.into(), Object::Name(b"square".to_vec())]
    },
    "FirstChar" => 65,
    "LastChar" => 65,
    "Widths" => vec![1000.into()],
    "Resources" => dictionary! {}
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 20 Tf 4 Tr 10 50 Td (A) Tj ET 1 0 0 rg 0 0 100 100 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel_at = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let inside = pixel_at(15, 55);
    assert!(
        inside[0] > 200 && inside[1] < 80 && inside[2] < 80,
        "content inside the Type3 glyph clip should be painted: {inside:?}"
    );
    let outside = pixel_at(80, 80);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "content outside the Type3 glyph clip should stay white: {outside:?}"
    );
}

#[test]
fn uses_type3_glyph_procedure_width_when_widths_are_absent() {
    let (mut document, pages_id, pages) = blank_document(1);
    let glyph_id = document.add_object(Stream::new(
        dictionary! {},
        b"1000 0 d0 0 0 1000 1000 re f".to_vec(),
    ));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "Name" => "Type3NoWidths",
        "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
        "FontMatrix" => vec![0.001.into(), 0.into(), 0.0.into(), 0.001.into(), 0.into(), 0.into()],
        "CharProcs" => dictionary! {
            "square" => Object::Reference(glyph_id)
        },
        "Encoding" => dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![65.into(), Object::Name(b"square".to_vec())]
        }
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 10 Tf 1 0 0 rg 10 20 Td (AA) Tj ET".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(paths, 2, "both glyphs should be drawn");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel_at = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    for x in [15, 25] {
        let pixel = pixel_at(x, 25);
        assert!(
            pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
            "Type3 glyph should paint at x={x}: {pixel:?}"
        );
    }
}

#[test]
fn renders_type3_glyph_through_base_encoding() {
    let (mut document, pages_id, pages) = blank_document(1);
    let glyph_id = document.add_object(Stream::new(
        dictionary! {},
        b"1000 0 d0 0 0 1000 1000 re f".to_vec(),
    ));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "Name" => "Type3WinAnsi",
        "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
        "FontMatrix" => vec![0.001.into(), 0.into(), 0.into(), 0.001.into(), 0.into(), 0.into()],
        "Encoding" => "WinAnsiEncoding",
        "CharProcs" => dictionary! {
            "A" => Object::Reference(glyph_id)
        },
        "FirstChar" => 65,
        "LastChar" => 65
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 20 Tf 1 0 0 rg 10 50 Td (A) Tj ET".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let paths: usize = page.content.root.children.iter().map(count_paths).sum();
    assert_eq!(
        paths, 1,
        "WinAnsi code 65 should resolve to the A glyph procedure"
    );
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 55) * width + 15) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        pixel[0] > 200 && pixel[1] < 80 && pixel[2] < 80,
        "WinAnsi Type3 glyph should be painted red: {pixel:?}"
    );
}

#[test]
fn clips_type3_glyph_painting_to_d1_bounding_box() {
    let (mut document, pages_id, pages) = blank_document(1);
    let glyph_id = document.add_object(Stream::new(
        dictionary! {},
        b"1000 0 0 0 500 500 d1 0 0 1000 1000 re f".to_vec(),
    ));
    let font_id = document.add_object(dictionary! {
        "Type" => "Font",
        "Subtype" => "Type3",
        "Name" => "Type3BBox",
        "FontBBox" => vec![0.into(), 0.into(), 1000.into(), 1000.into()],
        "FontMatrix" => vec![0.001.into(), 0.into(), 0.0.into(), 0.001.into(), 0.into(), 0.into()],
        "Encoding" => dictionary! {
            "Type" => "Encoding",
            "Differences" => vec![65.into(), Object::Name(b"square".to_vec())]
        },
        "CharProcs" => dictionary! {
            "square" => Object::Reference(glyph_id)
        },
        "FirstChar" => 65,
        "LastChar" => 65
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"BT /F1 20 Tf 1 0 0 rg 10 50 Td (A) Tj ET".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "Font" => dictionary! { "F1" => Object::Reference(font_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel_at = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let inside = pixel_at(15, 55);
    assert!(
        inside[0] > 200 && inside[1] < 80 && inside[2] < 80,
        "painting inside the d1 bounding box should be red: {inside:?}"
    );
    let outside = pixel_at(25, 55);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "painting outside the d1 bounding box should stay white: {outside:?}"
    );
}

#[test]
fn clips_one_sided_non_concentric_radial_shading_to_apex_hull() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "S1" => dictionary! {
                "ShadingType" => 3,
                "ColorSpace" => "DeviceRGB",
                "Coords" => vec![0.into(), 0.into(), 0.into(), 100.into(), 0.into(), 50.into()],
                "Extend" => vec![Object::Boolean(true), Object::Boolean(false)],
                "Function" => dictionary! {
                    "FunctionType" => 2,
                    "Domain" => vec![0.into(), 1.into()],
                    "C0" => vec![1.into(), 0.into(), 0.into()],
                    "C1" => vec![0.into(), 0.into(), 1.into()],
                    "N" => 1
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("/S1 sh", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let inside = pixel(50, 0);
    assert!(
        inside[0] < 240 || inside[1] < 240 || inside[2] < 240,
        "point inside the apex-to-circle hull should be painted: {inside:?}"
    );
    let outside = pixel(50, 40);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "point outside the cone hull should stay white: {outside:?}"
    );
}

#[test]
fn extends_unbounded_one_sided_radial_shading_without_padded_rectangle() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "S1" => dictionary! {
                "ShadingType" => 3,
                "ColorSpace" => "DeviceRGB",
                "Coords" => vec![150.into(), 50.into(), 50.into(), 200.into(), 50.into(), 10.into()],
                "Extend" => vec![Object::Boolean(true), Object::Boolean(false)],
                "Function" => dictionary! {
                    "FunctionType" => 2,
                    "Domain" => vec![0.into(), 1.into()],
                    "C0" => vec![1.into(), 0.into(), 0.into()],
                    "C1" => vec![0.into(), 0.into(), 1.into()],
                    "N" => 1
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("/S1 sh", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let extended = pixel(50, 50);
    assert!(
        extended[0] < 240 || extended[1] < 240 || extended[2] < 240,
        "the radially extended region left of the start circle should be painted: {extended:?}"
    );
}

#[test]
fn clips_both_extend_non_concentric_radial_shading_to_cone() {
    let resources = dictionary! {
        "Shading" => dictionary! {
            "S1" => dictionary! {
                "ShadingType" => 3,
                "ColorSpace" => "DeviceRGB",
                "Coords" => vec![0.into(), 0.into(), 0.into(), 100.into(), 0.into(), 50.into()],
                "Extend" => vec![Object::Boolean(true), Object::Boolean(true)],
                "Function" => dictionary! {
                    "FunctionType" => 2,
                    "Domain" => vec![0.into(), 1.into()],
                    "C0" => vec![1.into(), 0.into(), 0.into()],
                    "C1" => vec![0.into(), 0.into(), 1.into()],
                    "N" => 1
                }
            }
        }
    };
    let mut reader =
        HayroPdfDocument::open_bytes(single_page_with_content("/S1 sh", Some(resources)))
            .expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let pixel = |x: usize, y: usize| {
        let offset = ((height - 1 - y) * width + x) * 4;
        let data = target.data();
        [data[offset], data[offset + 1], data[offset + 2]]
    };
    let inside = pixel(50, 0);
    assert!(
        inside[0] < 240 || inside[1] < 240 || inside[2] < 240,
        "point inside the extended cone should be painted: {inside:?}"
    );
    let outside = pixel(50, 40);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "point outside the extended cone should stay white: {outside:?}"
    );
}

fn soft_mask_document(mode: &str, mask_content: &[u8]) -> Vec<u8> {
    soft_mask_document_with(mode, mask_content, dictionary! {})
}

fn soft_mask_document_with(mode: &str, mask_content: &[u8], extra: lopdf::Dictionary) -> Vec<u8> {
    let (mut document, pages_id, pages) = blank_document(1);
    let mask_form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 30.into(), 60.into()],
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true
            }
        },
        mask_content.to_vec(),
    ));
    let mut smask = dictionary! {
        "S" => mode,
        "G" => Object::Reference(mask_form_id)
    };
    for (key, value) in extra {
        smask.set(key, value);
    }
    let ext_id = document.add_object(dictionary! {
        "Type" => "ExtGState",
        "SMask" => smask
    });
    let content_id = document.add_object(Stream::new(
        dictionary! {},
        b"/GS1 gs 1 0 0 rg 10 10 60 60 re f".to_vec(),
    ));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "ExtGState" => dictionary! { "GS1" => Object::Reference(ext_id) }
        },
    );
    finish(&mut document, pages_id, dictionary! {})
}

fn render_soft_mask_pixel(mode: &str, mask_content: &[u8], x: usize, y: usize) -> [u8; 3] {
    render_soft_mask_pixel_from_bytes(soft_mask_document(mode, mask_content), x, y)
}

fn render_soft_mask_pixel_from_bytes(bytes: Vec<u8>, x: usize, y: usize) -> [u8; 3] {
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - y) * width + x) * 4;
    let data = target.data();
    [data[offset], data[offset + 1], data[offset + 2]]
}

#[test]
fn renders_committed_soft_mask_fixture() {
    let bytes = include_bytes!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/soft-mask.pdf"
    ))
    .to_vec();
    let inside = render_soft_mask_pixel_from_bytes(bytes.clone(), 15, 15);
    assert!(
        inside[0] > 200 && inside[1] < 80 && inside[2] < 80,
        "paint inside the alpha mask should remain red: {inside:?}"
    );
    let outside = render_soft_mask_pixel_from_bytes(bytes, 45, 15);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "paint outside the alpha mask should be masked out: {outside:?}"
    );
}

#[test]
fn reads_third_party_soft_mask_fixture() {
    fn count_masks(group: &ofdbox_folio_ir::Group) -> usize {
        let own = usize::from(group.mask.is_some());
        own + group
            .children
            .iter()
            .map(|element| match element {
                Element::Group(group) => count_masks(group),
                Element::OptionalContent(optional) => optional
                    .children
                    .iter()
                    .map(|element| match element {
                        Element::Group(group) => count_masks(group),
                        _ => 0,
                    })
                    .sum(),
                _ => 0,
            })
            .sum::<usize>()
    }
    let bytes = include_bytes!("fixtures/third-party-soft-mask.pdf").to_vec();
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open third-party soft mask");
    assert_eq!(reader.info().page_count, 2);
    let mut masks = 0;
    for index in 0..reader.info().page_count {
        masks += count_masks(&reader.load_page(index).expect("load page").content.root);
    }
    assert!(masks > 0, "third-party fixture should retain soft masks");
}

#[test]
fn applies_alpha_soft_masks_to_painted_content() {
    let inside = render_soft_mask_pixel("Alpha", b"0 0 30 60 re f", 15, 15);
    assert!(
        inside[0] > 200 && inside[1] < 80 && inside[2] < 80,
        "paint inside the alpha mask should remain red: {inside:?}"
    );
    let outside = render_soft_mask_pixel("Alpha", b"0 0 30 60 re f", 45, 15);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "paint outside the alpha mask should be masked out: {outside:?}"
    );
}

#[test]
fn applies_luminosity_soft_masks_to_painted_content() {
    let inside = render_soft_mask_pixel("Luminosity", b"0.5 g 0 0 30 60 re f", 15, 15);
    assert!(
        inside[0] > 200 && (90..=170).contains(&inside[1]) && (90..=170).contains(&inside[2]),
        "half-luminance mask should blend red with white: {inside:?}"
    );
    let outside = render_soft_mask_pixel("Luminosity", b"1 g 0 0 30 60 re f", 45, 15);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "paint outside the luminosity mask should be masked out: {outside:?}"
    );
}

#[test]
fn applies_soft_mask_backdrop_and_transfer_function() {
    let bytes = soft_mask_document_with(
        "Luminosity",
        b"0 g 0 0 30 60 re f",
        dictionary! {
            "BC" => vec![1.into(), 1.into(), 1.into()],
            "TR" => dictionary! {
                "FunctionType" => 2,
                "Domain" => vec![0.into(), 1.into()],
                "C0" => vec![1.into()],
                "C1" => vec![0.into()],
                "N" => 1
            }
        },
    );
    let inside = render_soft_mask_pixel_from_bytes(bytes.clone(), 15, 15);
    assert!(
        inside[0] > 200 && inside[1] < 80 && inside[2] < 80,
        "inverted black content inside the mask should paint red: {inside:?}"
    );
    let outside = render_soft_mask_pixel_from_bytes(bytes, 45, 15);
    assert!(
        outside[0] > 240 && outside[1] > 240 && outside[2] > 240,
        "inverted white backdrop outside the mask should hide the paint: {outside:?}"
    );
}

#[test]
fn renders_knockout_transparency_groups() {
    let (mut document, pages_id, pages) = blank_document(1);
    let form_id = document.add_object(Stream::new(
        dictionary! {
            "Type" => "XObject",
            "Subtype" => "Form",
            "BBox" => vec![0.into(), 0.into(), 60.into(), 60.into()],
            "Group" => dictionary! {
                "S" => "Transparency",
                "I" => true,
                "K" => true
            },
            "Resources" => dictionary! {
                "ExtGState" => dictionary! {
                    "GS50" => dictionary! { "ca" => 0.5 }
                }
            }
        },
        b"1 0 0 rg 10 10 40 40 re f /GS50 gs 0 0 1 rg 10 10 40 40 re f".to_vec(),
    ));
    let content_id = document.add_object(Stream::new(dictionary! {}, b"/Fm1 Do".to_vec()));
    let page = document
        .objects
        .get_mut(&pages[0])
        .expect("page")
        .as_dict_mut()
        .expect("page dict");
    page.set("Contents", content_id);
    page.set(
        "Resources",
        dictionary! {
            "XObject" => dictionary! { "Fm1" => Object::Reference(form_id) }
        },
    );
    let bytes = finish(&mut document, pages_id, dictionary! {});
    let mut reader = HayroPdfDocument::open_bytes(bytes).expect("open");
    let page = reader.load_page(0).expect("page");
    assert!(
        !page
            .content
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("knockout")),
        "knockout groups should not be reported as unsupported"
    );
    let mut target = RasterTarget::from_size(page.content.size, 72.0).expect("target");
    let mut renderer = CpuRenderer::with_defaults();
    renderer
        .render_scene(&page.content, &mut target)
        .expect("render");
    let width = target.width() as usize;
    let height = target.height() as usize;
    let offset = ((height - 1 - 30) * width + 30) * 4;
    let data = target.data();
    let pixel = [data[offset], data[offset + 1], data[offset + 2]];
    assert!(
        (90..=180).contains(&pixel[0]) && (90..=180).contains(&pixel[1]) && pixel[2] > 200,
        "top knockout element should replace red with half-blue over white: {pixel:?}"
    );
}
