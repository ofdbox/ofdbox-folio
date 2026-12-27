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
    let owned: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, body)| (*name, body.as_bytes()))
        .collect();
    package_parts(&owned)
}

/// Zip parts that may hold binary bodies.
fn package_parts(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, body) in parts {
            writer.start_file(*name, options).expect("start part");
            writer.write_all(body).expect("write part");
        }
        writer.finish().expect("finish package");
    }
    buffer.into_inner()
}

/// A PNG header carrying nothing but signature and dimensions.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = vec![0_u8; 24];
    bytes[..8].copy_from_slice(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]);
    bytes[16..20].copy_from_slice(&width.to_be_bytes());
    bytes[20..24].copy_from_slice(&height.to_be_bytes());
    bytes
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
        .map(|(rel, target)| {
            format!(r#"<Relationship Id="{rel}" Type="{SLIDE}" Target="{target}"/>"#)
        })
        .collect();
    format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{entries}</Relationships>"#
    )
}

fn slide() -> String {
    format!(r#"<p:sld xmlns:p="{PRESENTATIONML}"><p:cSld><p:spTree/></p:cSld></p:sld>"#)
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
        &[("rId2", "slides/slide1.xml"), ("rId3", "slides/slide2.xml")],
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
        assert!(
            (page.size.width - 338.666_666).abs() < 0.001,
            "{}",
            page.size.width
        );
        assert!(
            (page.size.height - 190.5).abs() < 0.001,
            "{}",
            page.size.height
        );
        assert!(page.items.is_empty());
    }
    assert_eq!(document.pages[0].label.as_deref(), Some("1"));
    assert_eq!(document.pages[1].label.as_deref(), Some("2"));
    assert!(
        document.report.is_empty(),
        "{:?}",
        document.report.diagnostics
    );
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
    let slides = [("rId2", "slides/slide1.xml"), ("rId3", "slides/absent.xml")];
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
        (
            "ppt/presentation.xml".to_owned(),
            presentation(&pairs, size),
        ),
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
                Some(ofdbox_folio_ir::Paint::Color(
                    ofdbox_folio_ir::Rgba::from_rgb(0x1F, 0x4E, 0x79)
                ))
            );
            let origin = path
                .transform
                .transform_point(ofdbox_folio_ir::Point::new(0.0, 0.0));
            assert!((origin.x - 25.4).abs() < 1e-6, "x = {}", origin.x);
            assert!((origin.y - 12.7).abs() < 1e-6, "y = {}", origin.y);
        }
        other => panic!("expected a path, got {other:?}"),
    }
    match &document.pages[0].items[0] {
        ofdbox_folio_ir::ComposedItem::Shape(shape) => {
            let text = shape.text.as_ref().expect("the text body should be read");
            assert!(matches!(
                text.blocks.first(),
                Some(ofdbox_folio_ir::Block::Paragraph(_))
            ));
        }
        other => panic!("expected a shape, got {other:?}"),
    }
}

#[test]
fn a_negative_shape_offset_keeps_its_place() {
    let body = shape_slide(
        r#"<p:sp><p:spPr>
             <a:xfrm><a:off x="-914400" y="-457200"/><a:ext cx="1828800" cy="914400"/></a:xfrm>
             <a:prstGeom prst="rect"/>
             <a:solidFill><a:srgbClr val="1F4E79"/></a:solidFill>
           </p:spPr><p:txBody><a:p/></p:txBody></p:sp>"#,
    );
    let bytes = deck_with_slides(&[body], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    let elements = &fixed.pages[0].content.root.children;
    match &elements[0] {
        ofdbox_folio_ir::Element::Path(path) => {
            let origin = path
                .transform
                .transform_point(ofdbox_folio_ir::Point::new(0.0, 0.0));
            assert!((origin.x + 25.4).abs() < 1e-6, "x = {}", origin.x);
            assert!((origin.y + 12.7).abs() < 1e-6, "y = {}", origin.y);
        }
        other => panic!("expected a path, got {other:?}"),
    }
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
            let origin = path
                .transform
                .transform_point(ofdbox_folio_ir::Point::new(0.0, 0.0));
            assert!((origin.x - 50.8).abs() < 1e-6, "x = {}", origin.x);
        }
        other => panic!("expected a grouped path, got {other:?}"),
    }
}

#[test]
fn a_scaled_group_keeps_text_at_its_authored_size() {
    let body = shape_slide(
        r#"<p:grpSp><p:grpSpPr>
             <a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="914400"/>
               <a:chOff x="0" y="0"/><a:chExt cx="914400" cy="457200"/></a:xfrm>
           </p:grpSpPr>
           <p:sp><p:nvSpPr><p:cNvPr id="2" name="Label"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
             <p:spPr><a:xfrm><a:off x="228600" y="114300"/><a:ext cx="457200" cy="228600"/></a:xfrm>
               <a:prstGeom prst="rect"/></p:spPr>
             <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" sz="1800"/><a:t>Hi</a:t></a:r></a:p></p:txBody>
           </p:sp>
         </p:grpSp>"#,
    );
    let bytes = deck_with_slides(&[body], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let Some(mut fonts) = fonts() else {
        return;
    };
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut fonts).expect("typeset");
    let items = &fixed.pages[0].text.items;
    assert_eq!(items.len(), 1, "{items:?}");
    let text = &items[0];
    // 18 pt stays 18 pt: the group scales the geometry, not the runs, and the
    // text transform carries no residual scale either.
    assert!(
        (text.font_size - 6.35).abs() < 1e-6,
        "font = {}",
        text.font_size
    );
    assert!(
        (text.transform.a - 1.0).abs() < 1e-6 && (text.transform.d - 1.0).abs() < 1e-6,
        "transform = {:?}",
        text.transform
    );
    // The text starts at the scaled box offset (0.25 in * 2) plus the default
    // left inset (0.1 in * 2), in audience millimetres.
    assert!(
        (text.transform.e - 17.78).abs() < 1e-3,
        "x = {}",
        text.transform.e
    );
}

#[test]
fn a_slide_with_a_picture_is_reported() {
    let body = shape_slide(r#"<p:pic><p:nvPicPr/><p:blipFill/><p:spPr/></p:pic>"#);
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

fn picture_body(xfrm: &str, blip_fill: &str) -> String {
    format!(
        r#"<p:pic><p:nvPicPr><p:cNvPr id="4" name="Picture 3"/><p:cNvPicPr/><p:nvPr/></p:nvPicPr>
             <p:blipFill>{blip_fill}</p:blipFill>
             <p:spPr><a:xfrm>{xfrm}</a:xfrm><a:prstGeom prst="rect"><a:avLst/></a:prstGeom></p:spPr>
           </p:pic>"#
    )
}

const IMAGE_REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/image";

fn picture_deck(body: &str, with_media: bool) -> Vec<u8> {
    let slide_rels = format!(
        r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
             <Relationship Id="rId2" Type="{IMAGE_REL}" Target="../media/image1.png"/>
           </Relationships>"#
    );
    let mut parts: Vec<(String, Vec<u8>)> = vec![
        ("_rels/.rels".to_owned(), root_rels().into_bytes()),
        (
            "ppt/presentation.xml".to_owned(),
            presentation(
                &[("rId2", "slides/slide1.xml")],
                r#"<p:sldSz cx="12192000" cy="6858000"/>"#,
            )
            .into_bytes(),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(&[("rId2", "slides/slide1.xml")]).into_bytes(),
        ),
        (
            "ppt/slides/slide1.xml".to_owned(),
            shape_slide(body).into_bytes(),
        ),
        (
            "ppt/slides/_rels/slide1.xml.rels".to_owned(),
            slide_rels.into_bytes(),
        ),
    ];
    if with_media {
        parts.push(("ppt/media/image1.png".to_owned(), png(4, 4)));
    }
    let owned: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_slice()))
        .collect();
    package_parts(&owned)
}

#[test]
fn pictures_reach_the_fixed_page() {
    let body = picture_body(
        r#"<a:off x="914400" y="914400"/><a:ext cx="1828800" cy="914400"/>"#,
        r#"<a:blip r:embed="rId2"/><a:stretch><a:fillRect/></a:stretch>"#,
    );
    let bytes = picture_deck(&body, true);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert_eq!(
        document.pages[0].items.len(),
        1,
        "{:?}",
        document.pages[0].items
    );
    assert_eq!(document.resources.image_count(), 1);

    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    assert_eq!(fixed.resources.image_count(), 1);
    let elements = &fixed.pages[0].content.root.children;
    assert_eq!(elements.len(), 1);
    match &elements[0] {
        ofdbox_folio_ir::Element::Image(image) => {
            let origin = image
                .transform
                .transform_point(ofdbox_folio_ir::Point::new(0.0, 0.0));
            assert!((origin.x - 25.4).abs() < 1e-6, "x = {}", origin.x);
            assert!((origin.y - 25.4).abs() < 1e-6, "y = {}", origin.y);
            assert!((image.rect.width - 50.8).abs() < 1e-6);
            assert!((image.rect.height - 25.4).abs() < 1e-6);
        }
        other => panic!("expected an image, got {other:?}"),
    }
}

#[test]
fn a_cropped_picture_is_clipped_to_its_box() {
    let body = picture_body(
        r#"<a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/>"#,
        r#"<a:blip r:embed="rId2"/>
           <a:srcRect l="25000" r="25000"/>
           <a:stretch><a:fillRect/></a:stretch>"#,
    );
    let bytes = picture_deck(&body, true);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    let elements = &fixed.pages[0].content.root.children;
    assert_eq!(elements.len(), 1);
    match &elements[0] {
        ofdbox_folio_ir::Element::Group(group) => {
            assert!(group.clip.is_some(), "the crop needs a clip");
            assert_eq!(group.children.len(), 1);
            assert!(matches!(
                &group.children[0],
                ofdbox_folio_ir::Element::Image(_)
            ));
        }
        other => panic!("expected a clipped group, got {other:?}"),
    }
}

#[test]
fn a_negative_crop_insets_the_picture_inside_its_box() {
    let body = picture_body(
        r#"<a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/>"#,
        r#"<a:blip r:embed="rId2"/>
           <a:srcRect l="-25000" r="-25000"/>
           <a:stretch><a:fillRect/></a:stretch>"#,
    );
    let bytes = picture_deck(&body, true);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    let elements = &fixed.pages[0].content.root.children;
    assert_eq!(elements.len(), 1);
    match &elements[0] {
        ofdbox_folio_ir::Element::Group(group) => {
            assert!(group.clip.is_some(), "an outset crop needs a clip");
            match &group.children[0] {
                ofdbox_folio_ir::Element::Image(image) => {
                    // 25.4 mm / 1.5: the picture is inset inside its 25.4 mm box.
                    assert!(
                        (image.rect.width - 25.4 / 1.5).abs() < 1e-6,
                        "{:?}",
                        image.rect
                    );
                    assert!(image.transform.e > 0.0, "x = {}", image.transform.e);
                }
                other => panic!("expected an image, got {other:?}"),
            }
        }
        other => panic!("expected a clipped group, got {other:?}"),
    }
}

#[test]
fn an_embedded_object_draws_its_preview_picture() {
    let picture = picture_body(
        r#"<a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/>"#,
        r#"<a:blip r:embed="rId2"/><a:stretch><a:fillRect/></a:stretch>"#,
    );
    let body = format!(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="7" name="Object 7"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
             <p:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></p:xfrm>
             <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/presentationml/2006/ole">
               <mc:AlternateContent xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006">
                 <mc:Choice xmlns:v="urn:schemas-microsoft-com:vml" Requires="v"><p:oleObj spid="_x0000_s1" name="Document" r:id="rId2" imgW="100" imgH="100" progId="Word.Document.8"><p:embed/></p:oleObj></mc:Choice>
                 <mc:Fallback><p:oleObj name="Document" r:id="rId2" imgW="100" imgH="100" progId="Word.Document.8"><p:embed/>{picture}</p:oleObj></mc:Fallback>
               </mc:AlternateContent>
             </a:graphicData></a:graphic></p:graphicFrame>"#
    );
    let bytes = picture_deck(&body, true);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert_eq!(
        document.pages[0].items.len(),
        1,
        "{:?}",
        document.pages[0].items
    );
    assert!(
        matches!(
            document.pages[0].items[0],
            ofdbox_folio_ir::ComposedItem::Image(_)
        ),
        "{:?}",
        document.pages[0].items
    );
}

#[test]
fn a_missing_image_part_keeps_the_slide_and_reports_it() {
    let body = picture_body(
        r#"<a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/>"#,
        r#"<a:blip r:embed="rId2"/>"#,
    );
    let bytes = picture_deck(&body, false);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert!(document.pages[0].items.is_empty());
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("missing")),
        "{:?}",
        document.report.diagnostics
    );
}

/// Provider that always returns the same font bytes.
struct SystemFonts {
    bytes: std::sync::Arc<[u8]>,
}

impl ofdbox_folio_ir::FontProvider for SystemFonts {
    fn load(
        &mut self,
        _request: &ofdbox_folio_ir::FontRequest<'_>,
    ) -> Result<Option<std::sync::Arc<[u8]>>, ofdbox_folio_ir::FontError> {
        Ok(Some(std::sync::Arc::clone(&self.bytes)))
    }
}

fn fonts() -> Option<SystemFonts> {
    let path = if cfg!(windows) {
        "C:/Windows/Fonts/arial.ttf"
    } else {
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
    };
    let bytes = std::fs::read(path).ok()?;
    Some(SystemFonts {
        bytes: std::sync::Arc::from(bytes),
    })
}

#[test]
fn text_bodies_are_typeset_selectable_and_searchable() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let body = shape_slide(
        r#"<p:sp><p:spPr>
             <a:xfrm><a:off x="914400" y="914400"/><a:ext cx="7315200" cy="1828800"/></a:xfrm>
             <a:prstGeom prst="rect"/>
             <a:solidFill><a:srgbClr val="1F4E79"/></a:solidFill>
           </p:spPr>
           <p:txBody><a:bodyPr anchor="ctr"/><a:lstStyle/>
             <a:p><a:pPr algn="ctr"/>
               <a:r><a:rPr sz="2400" b="1"><a:solidFill><a:srgbClr val="FFFFFF"/></a:solidFill>
                 <a:latin typeface="Arial"/></a:rPr><a:t>Hello slide</a:t></a:r></a:p>
           </p:txBody></p:sp>"#,
    );
    let bytes = deck_with_slides(&[body], r#"<p:sldSz cx="12192000" cy="6858000"/>"#);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut fonts).expect("typeset");

    let text = &fixed.pages[0].text;
    assert_eq!(text.plain_text(), "Hello slide");
    // 24 pt became 8.47 mm.
    assert!(
        (text.items[0].font_size - 24.0 * 25.4 / 72.0).abs() < 0.01,
        "font size = {}",
        text.items[0].font_size
    );
    // Center anchoring moved the single line below the box top.
    assert!(text.items[0].bbox.y > 12.7, "y = {}", text.items[0].bbox.y);
    // Selection and search work on the composed page.
    let hits = ofdbox_folio_ir::search(
        text,
        &ofdbox_folio_ir::SearchQuery {
            text: "slide".to_owned(),
            case_sensitive: false,
            whole_word: false,
        },
    );
    assert_eq!(hits.len(), 1);
    let selected = ofdbox_folio_ir::selection_text(text, &hits[0].range);
    assert_eq!(selected, "slide");
}

const THEME_PART: &str = r#"<a:theme xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" name="Office">
  <a:themeElements>
    <a:clrScheme name="Office">
      <a:dk1><a:sysClr val="windowText" lastClr="000000"/></a:dk1>
      <a:lt1><a:sysClr val="window" lastClr="FFFFFF"/></a:lt1>
      <a:dk2><a:srgbClr val="1F3864"/></a:dk2>
      <a:lt2><a:srgbClr val="E7E6E6"/></a:lt2>
      <a:accent1><a:srgbClr val="4472C4"/></a:accent1>
      <a:accent2><a:srgbClr val="ED7D31"/></a:accent2>
      <a:accent3><a:srgbClr val="A5A5A5"/></a:accent3>
      <a:accent4><a:srgbClr val="FFC000"/></a:accent4>
      <a:accent5><a:srgbClr val="5B9BD5"/></a:accent5>
      <a:accent6><a:srgbClr val="70AD47"/></a:accent6>
      <a:hlink><a:srgbClr val="0563C1"/></a:hlink>
      <a:folHlink><a:srgbClr val="954F72"/></a:folHlink>
    </a:clrScheme>
    <a:fontScheme name="Office">
      <a:majorFont><a:latin typeface="Calibri Light"/></a:majorFont>
      <a:minorFont><a:latin typeface="Calibri"/><a:font script="Hans" typeface="DengXian"/></a:minorFont>
    </a:fontScheme>
  </a:themeElements>
</a:theme>"#;

/// A deck whose master declares a colour map and whose theme supplies the
/// colours and fonts.
fn themed_deck(slide_body: &str, with_theme: bool) -> Vec<u8> {
    let macro_rel =
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster";
    let mut parts: Vec<(String, Vec<u8>)> = vec![
        ("_rels/.rels".to_owned(), root_rels().into_bytes()),
        (
            "ppt/presentation.xml".to_owned(),
            format!(
                r#"<p:presentation xmlns:p="{PRESENTATIONML}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
                     <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
                     <p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst>
                     <p:sldSz cx="12192000" cy="6858000"/>
                   </p:presentation>"#
            )
            .into_bytes(),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                     <Relationship Id="rId1" Type="{macro_rel}" Target="slideMasters/slideMaster1.xml"/>
                     <Relationship Id="rId2" Type="{SLIDE}" Target="slides/slide1.xml"/>
                   </Relationships>"#
            )
            .into_bytes(),
        ),
        (
            "ppt/slideMasters/slideMaster1.xml".to_owned(),
            format!(
                r#"<p:sldMaster xmlns:p="{PRESENTATIONML}"><p:cSld><p:spTree/></p:cSld>
                     <p:clrMap bg1="dk1" tx1="lt1" bg2="dk2" tx2="lt2" accent1="accent1" accent2="accent2"
                       accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6"
                       hlink="hlink" folHlink="folHlink"/></p:sldMaster>"#
            )
            .into_bytes(),
        ),
        (
            "ppt/slides/slide1.xml".to_owned(),
            shape_slide(slide_body).into_bytes(),
        ),
    ];
    if with_theme {
        parts.push((
            "ppt/slideMasters/_rels/slideMaster1.xml.rels".to_owned(),
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                 <Relationship Id="rId1"
                   Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme"
                   Target="../theme/theme1.xml"/>
               </Relationships>"#
                .as_bytes()
                .to_vec(),
        ));
        parts.push((
            "ppt/theme/theme1.xml".to_owned(),
            THEME_PART.as_bytes().to_vec(),
        ));
    }
    let owned: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_slice()))
        .collect();
    package_parts(&owned)
}

#[test]
fn scheme_colours_resolve_through_the_theme_and_the_master_map() {
    let body = r#"<p:sp><p:spPr>
         <a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm>
         <a:prstGeom prst="rect"/>
         <a:solidFill><a:schemeClr val="accent1"><a:alpha val="50000"/></a:schemeClr></a:solidFill>
       </p:spPr></p:sp>"#;
    let document = read(&themed_deck(body, true), &PptxReadOptions::default()).expect("read");
    match &document.pages[0].items[0] {
        ofdbox_folio_ir::ComposedItem::Shape(shape) => {
            assert_eq!(
                shape.fill,
                Some(ofdbox_folio_ir::Paint::Color(ofdbox_folio_ir::Rgba::new(
                    0x44, 0x72, 0xC4, 128
                ))),
                "accent1 from the theme, half transparent"
            );
        }
        other => panic!("expected a shape, got {other:?}"),
    }
    assert!(
        !document
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("theme")),
        "{:?}",
        document.report.diagnostics
    );
}

#[test]
fn theme_fonts_resolve_on_runs() {
    let body = r#"<p:sp><p:spPr>
         <a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="914400"/></a:xfrm>
         <a:prstGeom prst="rect"/>
       </p:spPr>
       <p:txBody><a:bodyPr/><a:lstStyle/>
         <a:p><a:r><a:rPr sz="1800"><a:latin typeface="+mn-lt"/></a:rPr><a:t>Themed</a:t></a:r></a:p>
       </p:txBody></p:sp>"#;
    let document = read(&themed_deck(body, true), &PptxReadOptions::default()).expect("read");
    let ofdbox_folio_ir::ComposedItem::Shape(shape) = &document.pages[0].items[0] else {
        panic!("expected a shape");
    };
    let text = shape.text.as_ref().expect("text");
    let ofdbox_folio_ir::Block::Paragraph(paragraph) = &text.blocks[0] else {
        panic!("expected a paragraph");
    };
    let ofdbox_folio_ir::Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a run");
    };
    assert_eq!(run.style.family.name, "Calibri");
}

#[test]
fn a_package_without_a_theme_reports_unresolved_scheme_colours() {
    let body = r#"<p:sp><p:spPr>
         <a:xfrm><a:off x="0" y="0"/><a:ext cx="914400" cy="914400"/></a:xfrm>
         <a:prstGeom prst="rect"/>
         <a:solidFill><a:schemeClr val="accent1"/></a:solidFill>
       </p:spPr></p:sp>"#;
    let document = read(&themed_deck(body, false), &PptxReadOptions::default()).expect("read");
    let ofdbox_folio_ir::ComposedItem::Shape(shape) = &document.pages[0].items[0] else {
        panic!("expected a shape");
    };
    assert!(shape.fill.is_none());
    assert!(
        document
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("could not be resolved"))
    );
}

/// A deck with a master, a layout and one slide whose title placeholder has no
/// placement of its own.
fn layout_deck() -> Vec<u8> {
    let slide_layout_rel =
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideLayout";
    let master_rel =
        "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slideMaster";
    let master = format!(
        r#"<p:sldMaster xmlns:p="{PRESENTATIONML}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
             <p:cSld><p:spTree>
               <p:sp><p:nvSpPr><p:cNvPr id="2" name="Master Background"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
                 <p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="12192000" cy="6858000"/></a:xfrm>
                   <a:prstGeom prst="rect"/><a:solidFill><a:srgbClr val="101010"/></a:solidFill></p:spPr></p:sp>
               <p:sp><p:nvSpPr><p:cNvPr id="3" name="Title Placeholder"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                 <p:spPr><a:xfrm><a:off x="914400" y="914400"/><a:ext cx="10000000" cy="1500000"/></a:xfrm></p:spPr>
                 <p:txBody><a:bodyPr/><a:lstStyle/>
                   <a:p><a:r><a:t>Click to edit Master title style</a:t></a:r></a:p></p:txBody></p:sp>
             </p:spTree></p:cSld>
             <p:clrMap bg1="lt1" tx1="dk1" bg2="lt2" tx2="dk2" accent1="accent1" accent2="accent2"
               accent3="accent3" accent4="accent4" accent5="accent5" accent6="accent6"
               hlink="hlink" folHlink="folHlink"/>
             <p:sldLayoutIdLst><p:sldLayoutId id="2147483649" r:id="rId1"/></p:sldLayoutIdLst>
             <p:txStyles>
               <p:titleStyle><a:lvl1pPr><a:defRPr sz="4000"><a:solidFill><a:schemeClr val="tx1"/></a:solidFill></a:defRPr></a:lvl1pPr></p:titleStyle>
               <p:bodyStyle><a:lvl1pPr><a:defRPr sz="2000"/></a:lvl1pPr></p:bodyStyle>
               <p:otherStyle><a:lvl1pPr><a:defRPr sz="1200"/></a:lvl1pPr></p:otherStyle>
             </p:txStyles>
           </p:sldMaster>"#
    );
    let layout = format!(
        r#"<p:sldLayout xmlns:p="{PRESENTATIONML}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" type="title">
             <p:cSld><p:spTree>
               <p:sp><p:nvSpPr><p:cNvPr id="2" name="Layout Bar"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
                 <p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="12192000" cy="457200"/></a:xfrm>
                   <a:prstGeom prst="rect"/><a:solidFill><a:srgbClr val="CC0000"/></a:solidFill></p:spPr></p:sp>
               <p:sp><p:nvSpPr><p:cNvPr id="3" name="Title Placeholder"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr>
                 <p:spPr><a:xfrm><a:off x="914400" y="457200"/><a:ext cx="10972800" cy="1143000"/></a:xfrm></p:spPr>
                 <p:txBody><a:bodyPr/><a:lstStyle/>
                   <a:p><a:r><a:t>Click to edit Master title style</a:t></a:r></a:p></p:txBody></p:sp>
             </p:spTree></p:cSld>
           </p:sldLayout>"#
    );
    let slide = format!(
        r#"<p:sld xmlns:p="{PRESENTATIONML}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
             <p:cSld><p:spTree>
               <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr/><p:nvPr><p:ph type="ctrTitle"/></p:nvPr></p:nvSpPr>
                 <p:spPr/>
                 <p:txBody><a:bodyPr/><a:lstStyle/>
                   <a:p><a:r><a:rPr lang="en-US"/><a:t>Hello Template</a:t></a:r></a:p></p:txBody></p:sp>
             </p:spTree></p:cSld>
           </p:sld>"#
    );
    let parts: Vec<(String, Vec<u8>)> = vec![
        ("_rels/.rels".to_owned(), root_rels().into_bytes()),
        (
            "ppt/presentation.xml".to_owned(),
            format!(
                r#"<p:presentation xmlns:p="{PRESENTATIONML}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
                     <p:sldMasterIdLst><p:sldMasterId id="2147483648" r:id="rId1"/></p:sldMasterIdLst>
                     <p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst>
                     <p:sldSz cx="12192000" cy="6858000"/>
                   </p:presentation>"#
            )
            .into_bytes(),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                     <Relationship Id="rId1" Type="{master_rel}" Target="slideMasters/slideMaster1.xml"/>
                     <Relationship Id="rId2" Type="{SLIDE}" Target="slides/slide1.xml"/>
                   </Relationships>"#
            )
            .into_bytes(),
        ),
        ("ppt/slideMasters/slideMaster1.xml".to_owned(), master.into_bytes()),
        (
            "ppt/slideMasters/_rels/slideMaster1.xml.rels".to_owned(),
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                     <Relationship Id="rId1" Type="{slide_layout_rel}" Target="../slideLayouts/slideLayout1.xml"/>
                     <Relationship Id="rId2"
                       Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/theme"
                       Target="../theme/theme1.xml"/>
                   </Relationships>"#
            )
            .into_bytes(),
        ),
        ("ppt/slideLayouts/slideLayout1.xml".to_owned(), layout.into_bytes()),
        ("ppt/slides/slide1.xml".to_owned(), slide.into_bytes()),
        (
            "ppt/slides/_rels/slide1.xml.rels".to_owned(),
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                     <Relationship Id="rId1" Type="{slide_layout_rel}" Target="../slideLayouts/slideLayout1.xml"/>
                   </Relationships>"#
            )
            .into_bytes(),
        ),
        ("ppt/theme/theme1.xml".to_owned(), THEME_PART.as_bytes().to_vec()),
    ];
    let owned: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_slice()))
        .collect();
    package_parts(&owned)
}

#[test]
fn a_slide_inherits_its_placeholder_placement_from_the_layout() {
    let document = read(&layout_deck(), &PptxReadOptions::default()).expect("read");
    assert_eq!(
        document.pages[0].items.len(),
        3,
        "{:?}",
        document.pages[0].items
    );
    // The master's shape paints first, then the layout's, then the slide's.
    let ofdbox_folio_ir::ComposedItem::Shape(title) = &document.pages[0].items[2] else {
        panic!("expected the title shape");
    };
    // Placement comes from the layout: (1 in, 0.5 in), 12 in by 1.25 in.
    assert!(
        (title.transform.e - 25.4).abs() < 1e-6,
        "x = {}",
        title.transform.e
    );
    assert!(
        (title.transform.f - 12.7).abs() < 1e-6,
        "y = {}",
        title.transform.f
    );
    let text = title.text.as_ref().expect("the title carries text");
    assert!(
        (text.extent.width - 304.8).abs() < 1e-6,
        "{}",
        text.extent.width
    );
    assert!(
        (text.extent.height - 31.75).abs() < 1e-6,
        "{}",
        text.extent.height
    );
}

#[test]
fn a_slide_title_takes_its_run_size_from_the_master_styles() {
    let document = read(&layout_deck(), &PptxReadOptions::default()).expect("read");
    let ofdbox_folio_ir::ComposedItem::Shape(title) = &document.pages[0].items[2] else {
        panic!("expected the title shape");
    };
    let text = title.text.as_ref().expect("text");
    let ofdbox_folio_ir::Block::Paragraph(paragraph) = &text.blocks[0] else {
        panic!("expected a paragraph");
    };
    let ofdbox_folio_ir::Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a run");
    };
    assert_eq!(run.style.size, ofdbox_folio_ir::Twips::from_pt(40.0));
    // tx1 resolves through the master map onto the theme's dark colour.
    assert_eq!(run.style.color, ofdbox_folio_ir::Rgba::BLACK);
    assert!(
        !document
            .report
            .warnings()
            .any(|diagnostic| diagnostic.message.contains("inherit their placement")),
        "{:?}",
        document.report.diagnostics
    );
}

#[test]
fn a_shape_font_reference_sets_default_text_face_and_colour() {
    let body = r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="Box 1"/><p:cNvSpPr/><p:nvPr/></p:nvSpPr>
         <p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="914400"/></a:xfrm>
           <a:prstGeom prst="rect"/></p:spPr>
         <p:style><a:lnRef idx="0"/><a:fillRef idx="0"/><a:effectRef idx="0"/>
           <a:fontRef idx="minor"><a:schemeClr val="dk2"/></a:fontRef></p:style>
         <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:t>Styled</a:t></a:r></a:p></p:txBody></p:sp>"#;
    let document = read(&themed_deck(body, true), &PptxReadOptions::default()).expect("read");
    let ofdbox_folio_ir::ComposedItem::Shape(shape) = &document.pages[0].items[0] else {
        panic!("expected a shape");
    };
    let text = shape.text.as_ref().expect("text");
    let ofdbox_folio_ir::Block::Paragraph(paragraph) = &text.blocks[0] else {
        panic!("expected a paragraph");
    };
    let ofdbox_folio_ir::Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a run");
    };
    assert_eq!(run.style.family.name, "Calibri");
    // `dk2` is a direct theme slot name, not a colour-map name.
    assert_eq!(
        run.style.color,
        ofdbox_folio_ir::Rgba::from_rgb(0x1F, 0x38, 0x64)
    );
}

#[test]
fn a_smartart_diagram_is_drawn_from_its_stored_drawing() {
    let body = shape_slide(
        r#"<p:graphicFrame><p:nvGraphicFramePr><p:cNvPr id="2" name="Diagram 1"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
             <p:xfrm><a:off x="914400" y="457200"/><a:ext cx="4572000" cy="2743200"/></p:xfrm>
             <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/diagram">
               <dgm:relIds r:dm="rId2" r:lo="rId4" r:qs="rId5" r:cs="rId6"/>
             </a:graphicData></a:graphic></p:graphicFrame>"#,
    );
    let slide_rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
         <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/diagramData" Target="../diagrams/data1.xml"/>
         <Relationship Id="rId7" Type="http://schemas.microsoft.com/office/2007/relationships/diagramDrawing" Target="../diagrams/drawing1.xml"/>
       </Relationships>"#;
    let drawing = r#"<dsp:drawing xmlns:dsp="http://schemas.microsoft.com/office/drawing/2008/diagram" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"><dsp:spTree>
         <dsp:sp><dsp:nvSpPr><dsp:cNvPr id="1" name=""/><dsp:cNvSpPr/></dsp:nvSpPr>
           <dsp:spPr><a:xfrm><a:off x="0" y="914400"/><a:ext cx="1828800" cy="914400"/></a:xfrm>
             <a:prstGeom prst="roundRect"/><a:solidFill><a:srgbClr val="00FF00"/></a:solidFill></dsp:spPr>
           <dsp:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US" sz="1400">
             <a:solidFill><a:srgbClr val="000000"/></a:solidFill><a:latin typeface="Calibri"/></a:rPr>
             <a:t>Step one</a:t></a:r></a:p></dsp:txBody></dsp:sp>
       </dsp:spTree></dsp:drawing>"#;
    let pairs = [("rId2", "slides/slide1.xml")];
    let parts: Vec<(String, Vec<u8>)> = vec![
        ("_rels/.rels".to_owned(), root_rels().into_bytes()),
        (
            "ppt/presentation.xml".to_owned(),
            presentation(&pairs, r#"<p:sldSz cx="12192000" cy="6858000"/>"#).into_bytes(),
        ),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(&pairs).into_bytes(),
        ),
        ("ppt/slides/slide1.xml".to_owned(), body.into_bytes()),
        (
            "ppt/slides/_rels/slide1.xml.rels".to_owned(),
            slide_rels.as_bytes().to_vec(),
        ),
        (
            "ppt/diagrams/drawing1.xml".to_owned(),
            drawing.as_bytes().to_vec(),
        ),
    ];
    let owned: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, part)| (name.as_str(), part.as_slice()))
        .collect();
    let bytes = package_parts(&owned);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let ofdbox_folio_ir::ComposedItem::Group(group) = &document.pages[0].items[0] else {
        panic!(
            "expected the diagram group, got {:?}",
            document.pages[0].items
        );
    };
    assert!(
        (group.transform.e - 25.4).abs() < 1e-6,
        "{:?}",
        group.transform
    );
    assert!(
        (group.transform.f - 12.7).abs() < 1e-6,
        "{:?}",
        group.transform
    );
    let ofdbox_folio_ir::ComposedItem::Shape(shape) = &group.children[0] else {
        panic!("expected a diagram shape");
    };
    assert!(
        matches!(
            shape.fill,
            Some(ofdbox_folio_ir::Paint::Color(ref color))
                if *color == ofdbox_folio_ir::Rgba::from_rgb(0, 255, 0)
        ),
        "{:?}",
        shape.fill
    );
    let text = shape.text.as_ref().expect("diagram text");
    let ofdbox_folio_ir::Block::Paragraph(paragraph) = &text.blocks[0] else {
        panic!("expected a paragraph");
    };
    let ofdbox_folio_ir::Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a run");
    };
    assert_eq!(run.text, "Step one");
}

#[test]
fn a_shape_inherits_the_presentation_default_text_style() {
    let body = shape_slide(
        r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="TextBox 1"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr>
             <p:spPr><a:xfrm><a:off x="0" y="0"/><a:ext cx="1828800" cy="457200"/></a:xfrm><a:prstGeom prst="rect"/></p:spPr>
             <p:txBody><a:bodyPr/><a:lstStyle/><a:p><a:r><a:rPr lang="en-US"/><a:t>Plain</a:t></a:r></a:p></p:txBody>
           </p:sp>"#,
    );
    let pairs = [("rId2", "slides/slide1.xml")];
    let pres = presentation(&pairs, r#"<p:sldSz cx="12192000" cy="6858000"/>"#).replace(
        "</p:presentation>",
        r#"<p:defaultTextStyle><a:lvl1pPr algn="l"><a:defRPr sz="2000"><a:solidFill><a:srgbClr val="990033"/></a:solidFill></a:defRPr></a:lvl1pPr></p:defaultTextStyle></p:presentation>"#,
    );
    let parts: Vec<(String, Vec<u8>)> = vec![
        ("_rels/.rels".to_owned(), root_rels().into_bytes()),
        ("ppt/presentation.xml".to_owned(), pres.into_bytes()),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            presentation_rels(&pairs).into_bytes(),
        ),
        ("ppt/slides/slide1.xml".to_owned(), body.into_bytes()),
        (
            "ppt/slides/_rels/slide1.xml.rels".to_owned(),
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"/>"#
                .to_owned()
                .into_bytes(),
        ),
    ];
    let owned: Vec<(&str, &[u8])> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_slice()))
        .collect();
    let bytes = package_parts(&owned);
    let document = read(&bytes, &PptxReadOptions::default()).expect("read");
    let ofdbox_folio_ir::ComposedItem::Shape(shape) = &document.pages[0].items[0] else {
        panic!("expected a shape, got {:?}", document.pages[0].items);
    };
    let text = shape.text.as_ref().expect("text");
    let ofdbox_folio_ir::Block::Paragraph(paragraph) = &text.blocks[0] else {
        panic!("expected a paragraph");
    };
    let ofdbox_folio_ir::Inline::Text(run) = &paragraph.runs[0] else {
        panic!("expected a run");
    };
    assert_eq!(run.style.size, ofdbox_folio_ir::Twips::from_pt(20.0));
    assert_eq!(
        run.style.color,
        ofdbox_folio_ir::Rgba::from_rgb(0x99, 0x00, 0x33)
    );
}

#[test]
fn master_and_layout_prompt_text_is_never_drawn() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let document = read(&layout_deck(), &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut fonts).expect("typeset");
    let text = fixed.pages[0].text.plain_text();
    assert!(text.contains("Hello Template"), "{text}");
    assert!(!text.contains("Click to edit"), "{text}");
    // The master background and the layout bar are on the page too.
    assert!(fixed.pages[0].content.root.children.len() >= 3);
}

#[test]
fn a_slideless_deck_typesets_into_fixed_pages() {
    let document = read(&two_slides(), &PptxReadOptions::default()).expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut NoFonts).expect("typeset");
    assert_eq!(fixed.pages.len(), 2);
    assert_eq!(
        fixed.pages[0].info.media_box.width,
        document.pages[0].size.width
    );
    assert_eq!(fixed.pages[1].info.label.as_deref(), Some("2"));
}

/// A table with a header row and a horizontally merged cell.
fn table_slide() -> String {
    shape_slide(
        r#"<p:graphicFrame>
             <p:nvGraphicFramePr><p:cNvPr id="3" name="Table 1"/><p:cNvGraphicFramePr/><p:nvPr/></p:nvGraphicFramePr>
             <p:xfrm><a:off x="914400" y="914400"/><a:ext cx="5486400" cy="1200000"/></p:xfrm>
             <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/table">
               <a:tbl>
                 <a:tblPr firstRow="1"><a:tableStyleId>{5C22544A-7EE6-4342-B048-85BDC9FD1C3A}</a:tableStyleId></a:tblPr>
                 <a:tblGrid><a:gridCol w="2743200"/><a:gridCol w="2743200"/></a:tblGrid>
                 <a:tr h="600000">
                   <a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                       <a:p><a:r><a:rPr lang="en-US"/><a:t>Quarter</a:t></a:r></a:p></a:txBody>
                     <a:tcPr anchor="ctr"><a:solidFill><a:srgbClr val="4472C4"/></a:solidFill></a:tcPr></a:tc>
                   <a:tc><a:txBody><a:bodyPr/><a:lstStyle/>
                       <a:p><a:r><a:rPr lang="en-US"/><a:t>Revenue</a:t></a:r></a:p></a:txBody>
                     <a:tcPr anchor="ctr"/></a:tc>
                 </a:tr>
                 <a:tr h="400000">
                   <a:tc gridSpan="2"><a:txBody><a:bodyPr/><a:lstStyle/>
                       <a:p><a:r><a:rPr lang="en-US"/><a:t>Merged</a:t></a:r></a:p></a:txBody>
                     <a:tcPr anchor="ctr"/></a:tc>
                   <a:tc hMerge="1"><a:txBody><a:bodyPr/><a:lstStyle/><a:p/></a:txBody><a:tcPr/></a:tc>
                 </a:tr>
               </a:tbl>
             </a:graphicData></a:graphic>
           </p:graphicFrame>"#,
    )
}

#[test]
fn a_table_reaches_the_composed_page() {
    let document = read(
        &deck_with_slides(&[table_slide()], r#"cx="9144000" cy="6858000""#),
        &PptxReadOptions::default(),
    )
    .expect("read");
    let page = &document.pages[0];
    let table = page
        .items
        .iter()
        .find_map(|item| match item {
            ofdbox_folio_ir::ComposedItem::Table(table) => Some(table),
            _ => None,
        })
        .expect("a table");
    assert_eq!(table.table.columns.len(), 2);
    assert_eq!(table.table.rows.len(), 2);
    assert_eq!(table.table.header_rows, 1);
    // The covered cell of the merge is gone; the spanning cell remains.
    assert_eq!(table.table.rows[1].cells.len(), 1);
    assert_eq!(table.table.rows[1].cells[0].span, 2);
    // The style sheet is replaced by a plain grid, and that is reported.
    assert!(table.table.borders.outer.is_some());
    assert!(
        document
            .report
            .warnings()
            .any(|diagnostic| diagnostic.message.contains("table style")),
        "{:?}",
        document.report.diagnostics
    );
}

#[test]
fn a_table_typesets_its_cell_text() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let document = read(
        &deck_with_slides(&[table_slide()], r#"cx="9144000" cy="6858000""#),
        &PptxReadOptions::default(),
    )
    .expect("read");
    let fixed = ofdbox_folio_layout::layout_composed(&document, &mut fonts).expect("typeset");
    let text = fixed.pages[0].text.plain_text();
    for expected in ["Quarter", "Revenue", "Merged"] {
        assert!(
            text.contains(expected),
            "{expected} is missing from {text:?}"
        );
    }
}
