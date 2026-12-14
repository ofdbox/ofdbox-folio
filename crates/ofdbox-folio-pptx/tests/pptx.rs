//! End-to-end tests for the PPTX package and presentation reader.
//!
//! Every fixture is built in memory, so the tests do not depend on a sample deck
//! being checked in.

use std::io::{Cursor, Write};

use ofdbox_folio_pptx::{PptxError, PptxReadOptions, probe, read};

const PRESENTATIONML: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const OFFICE_DOCUMENT: &str =
    "http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument";
const SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";

/// Zip the given parts into a package.
fn package(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, body) in parts {
            writer.start_file(*name, options).expect("start part");
            writer.write_all(body.as_bytes()).expect("write part");
        }
        writer.finish().expect("finish package");
    }
    buffer.into_inner()
}

fn root_rels() -> String {
    format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
             <Relationship Id="rId1" Type="{OFFICE_DOCUMENT}" Target="ppt/presentation.xml"/>
           </Relationships>"#
    )
}

/// Build the presentation part. `slides` holds (relationship id, target) pairs.
fn presentation(slides: &[(&str, &str)], size: &str) -> String {
    let ids: String = slides
        .iter()
        .enumerate()
        .map(|(index, (rel, _))| format!(r#"<p:sldId id="{}" r:id="{rel}"/>"#, 256 + index))
        .collect();
    format!(
        r#"<p:presentation xmlns:p="{PRESENTATIONML}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
             <p:sldIdLst>{ids}</p:sldIdLst>
             {size}
           </p:presentation>"#
    )
}

fn presentation_rels(slides: &[(&str, &str)]) -> String {
    let entries: String = slides
        .iter()
        .map(|(rel, target)| format!(r#"<Relationship Id="{rel}" Type="{SLIDE}" Target="{target}"/>"#))
        .collect();
    format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{entries}</Relationships>"#
    )
}

fn slide() -> String {
    format!(
        r#"<p:sld xmlns:p="{PRESENTATIONML}"><p:cSld><p:spTree/></p:cSld></p:sld>"#
    )
}

fn deck(slides: &[(&str, &str)], size: &str) -> Vec<u8> {
    let mut parts: Vec<(String, String)> = vec![
        ("_rels/.rels".to_owned(), root_rels()),
        (
            "ppt/presentation.xml".to_owned(),
            presentation(slides, size),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(slides),
        ),
    ];
    for (_, target) in slides {
        parts.push((format!("ppt/{target}"), slide()));
    }
    let owned: Vec<(&str, &str)> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    package(&owned)
}

fn two_slides() -> Vec<u8> {
    deck(
        &[
            ("rId2", "slides/slide1.xml"),
            ("rId3", "slides/slide2.xml"),
        ],
        r#"<p:sldSz cx="12192000" cy="6858000"/>"#,
    )
}

#[test]
fn probe_accepts_a_presentation() {
    assert!(probe(&two_slides()));
    assert!(!probe(b"not a package"));
    // A zip without the presentation part is not a deck.
    let other = package(&[("word/document.xml", "<w:document/>")]);
    assert!(!probe(&other));
}

#[test]
fn reads_the_slide_list_and_the_page_geometry() {
    let document = read(&two_slides(), &PptxReadOptions::default()).expect("read");
    assert_eq!(document.pages.len(), 2);
    assert!(document.validate().is_ok());
    for page in &document.pages {
        assert!((page.size.width - 338.666_666).abs() < 0.001, "{}", page.size.width);
        assert!((page.size.height - 190.5).abs() < 0.001, "{}", page.size.height);
        assert!(page.items.is_empty());
    }
    assert_eq!(document.pages[0].label.as_deref(), Some("1"));
    assert_eq!(document.pages[1].label.as_deref(), Some("2"));
    assert!(document.report.is_empty(), "{:?}", document.report.diagnostics);
}

#[test]
fn a_package_without_a_presentation_part_is_rejected() {
    let bytes = package(&[("[Content_Types].xml", "<Types/>")]);
    assert!(matches!(
        read(&bytes, &PptxReadOptions::default()),
        Err(PptxError::Structure(_))
    ));
}

#[test]
fn an_unreadable_package_is_rejected() {
    assert!(matches!(
        read(b"definitely not a zip", &PptxReadOptions::default()),
        Err(PptxError::Package(_))
    ));
}

#[test]
fn a_missing_slide_part_keeps_the_page_and_reports_it() {
    // The second slide is declared but its part is not in the package.
    let slides = [
        ("rId2", "slides/slide1.xml"),
        ("rId3", "slides/absent.xml"),
    ];
    let parts: Vec<(String, String)> = vec![
        ("_rels/.rels".to_owned(), root_rels()),
        (
            "ppt/presentation.xml".to_owned(),
            presentation(&slides, r#"<p:sldSz cx="9144000" cy="6858000"/>"#),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(&slides),
        ),
        ("ppt/slides/slide1.xml".to_owned(), slide()),
    ];
    let owned: Vec<(&str, &str)> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    let document = read(&package(&owned), &PptxReadOptions::default()).expect("read");
    assert_eq!(document.pages.len(), 2);
    assert!((document.pages[0].size.width - 254.0).abs() < 0.001);
    assert_eq!(document.report.warnings().count(), 1);
    assert!(
        document
            .report
            .warnings()
            .next()
            .expect("warning")
            .message
            .contains("absent.xml")
    );
}

#[test]
fn an_unknown_slide_relationship_is_reported() {
    let parts: Vec<(String, String)> = vec![
        ("_rels/.rels".to_owned(), root_rels()),
        (
            "ppt/presentation.xml".to_owned(),
            presentation(
                &[("rId9", "slides/slide9.xml")],
                r#"<p:sldSz cx="12192000" cy="6858000"/>"#,
            ),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(&[]),
        ),
    ];
    let owned: Vec<(&str, &str)> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    let document = read(&package(&owned), &PptxReadOptions::default()).expect("read");
    assert_eq!(document.pages.len(), 1);
    assert_eq!(document.report.warnings().count(), 1);
}

#[test]
fn the_slide_limit_is_enforced() {
    let options = PptxReadOptions {
        max_slides: 1,
        ..PptxReadOptions::default()
    };
    assert!(matches!(
        read(&two_slides(), &options),
        Err(PptxError::Limit(_))
    ));
}

#[test]
fn no_slides_produces_no_pages() {
    let bytes = deck(&[], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert!(document.pages.is_empty());
}

/// Provider that never resolves a font: these fixtures have no text.
struct NoFonts;

impl ofdbox_folio_ir::FontProvider for NoFonts {
    fn load(
        &mut self,
        _request: &ofdbox_folio_ir::FontRequest<'_>,
    ) -> Result<Option<std::sync::Arc<[u8]>>, ofdbox_folio_ir::FontError> {
        Ok(None)
    }
}

/// Build a deck whose slides are given verbatim.
fn deck_with_slides(bodies: &[String], size: &str) -> Vec<u8> {
    let relations: Vec<(String, String)> = bodies
        .iter()
        .enumerate()
        .map(|(index, _)| {
            (
                format!("rId{}", index + 2),
                format!("slides/slide{}.xml", index + 1),
            )
        })
        .collect();
    let pairs: Vec<(&str, &str)> = relations
        .iter()
        .map(|(rel, target)| (rel.as_str(), target.as_str()))
        .collect();
    let mut parts: Vec<(String, String)> = vec![
        ("_rels/.rels".to_owned(), root_rels()),
        ("ppt/presentation.xml".to_owned(), presentation(&pairs, size)),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(&pairs),
        ),
    ];
    for (index, body) in bodies.iter().enumerate() {
        parts.push((format!("ppt/slides/slide{}.xml", index + 1), body.clone()));
    }
    let owned: Vec<(&str, &str)> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    package(&owned)
}

fn shape_slide(inner: &str) -> String {
    format!(
        r#"<p:sld xmlns:p="{PRESENTATIONML}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
             <p:cSld><p:spTree>{inner}</p:spTree></p:cSld>
           </p:sld>"#
    )
}

#[test]
fn slide_shapes_reach_the_fixed_page() {
    let body = shape_slide(
        r#"<p:sp><p:spPr>
             <a:xfrm><a:off x="914400" y="457200"/><a:ext cx="1828800" cy="914400"/></a:xfrm>
             <a:prstGeom prst="rect"/>
             <a:solidFill><a:srgbClr val="1F4E79"/></a:solidFill>
           </p:spPr><p:txBody><a:p/></p:txBody></p:sp>"#,
    );
    let bytes = deck_with_slides(&[body], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert_eq!(document.pages.len(), 1);
    assert_eq!(document.pages[0].items.len(), 1);
    assert!(document.validate().is_ok());

    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    let elements = &fixed.pages[0].content.root.children;
    assert_eq!(elements.len(), 1);
    match &elements[0] {
        ofdbox_folio_ir::Element::Path(path) => {
            assert_eq!(
                path.fill,
                Some(ofdbox_folio_ir::Paint::Color(ofdbox_folio_ir::Rgba::from_rgb(
                    0x1F, 0x4E, 0x79
                )))
            );
            let origin = path.transform.transform_point(ofdbox_folio_ir::Point::new(0.0, 0.0));
            assert!((origin.x - 25.4).abs() < 1e-6, "x = {}", origin.x);
            assert!((origin.y - 12.7).abs() < 1e-6, "y = {}", origin.y);
        }
        other => panic!("expected a path, got {other:?}"),
    }
    // The skipped text body is reported, not silently dropped.
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("text body"))
    );
}

#[test]
fn a_slide_group_scales_its_children() {
    let body = shape_slide(
        r#"<p:grpSp><p:grpSpPr>
             <a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="914400"/>
               <a:chOff x="0" y="0"/><a:chExt cx="914400" cy="457200"/></a:xfrm>
           </p:grpSpPr>
           <p:sp><p:spPr>
             <a:xfrm><a:off x="914400" y="0"/><a:ext cx="457200" cy="457200"/></a:xfrm>
             <a:prstGeom prst="ellipse"/>
           </p:spPr></p:sp>
         </p:grpSp>"#,
    );
    let bytes = deck_with_slides(&[body], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    let elements = &fixed.pages[0].content.root.children;
    assert_eq!(elements.len(), 1, "{elements:?}");
    match &elements[0] {
        ofdbox_folio_ir::Element::Path(path) => {
            // The child sits at 1 in inside the child space, and the group doubles
            // it, so its local origin lands at 2 in.
            let origin = path.transform.transform_point(ofdbox_folio_ir::Point::new(0.0, 0.0));
            assert!((origin.x - 50.8).abs() < 1e-6, "x = {}", origin.x);
        }
        other => panic!("expected a grouped path, got {other:?}"),
    }
}

#[test]
fn a_slide_with_a_picture_is_reported() {
    let body = shape_slide(
        r#"<p:pic><p:nvPicPr/><p:blipFill/><p:spPr/></p:pic>"#,
    );
    let bytes = deck_with_slides(&[body], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert!(document.pages[0].items.is_empty());
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("picture"))
    );
}

#[test]
fn a_slideless_deck_typesets_into_fixed_pages() {
    let document = read(&two_slides(), &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    assert_eq!(fixed.pages.len(), 2);
    assert_eq!(fixed.pages[0].info.media_box.width, document.pages[0].size.width);
    assert_eq!(fixed.pages[1].info.label.as_deref(), Some("2"));
}
