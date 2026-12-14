//! Opening a PPTX through the facade reader.
//!
//! The deck is built in memory so the test does not depend on a sample file.

use std::io::{Cursor, Write};
use std::sync::Arc;

use ofdbox_folio::ir::{FontError, FontProvider, FontRequest, SourceFormat};
use ofdbox_folio::{Document, OpenOptions};

const PRESENTATIONML: &str = "http://schemas.openxmlformats.org/presentationml/2006/main";
const SLIDE: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships/slide";

/// Provider that always returns the same font bytes.
struct SystemFonts {
    bytes: Arc<[u8]>,
}

impl FontProvider for SystemFonts {
    fn load(&mut self, _request: &FontRequest<'_>) -> Result<Option<Arc<[u8]>>, FontError> {
        Ok(Some(Arc::clone(&self.bytes)))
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
        bytes: Arc::from(bytes),
    })
}

fn package(parts: &[(&str, &str)]) -> Vec<u8> {
    let mut buffer = Cursor::new(Vec::new());
    {
        let mut writer = zip::ZipWriter::new(&mut buffer);
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, body) in parts {
            writer.start_file(*name, options).expect("start part");
            writer.write_all(body.as_bytes()).expect("write part");
        }
        writer.finish().expect("finish package");
    }
    buffer.into_inner()
}

/// A one-slide deck with a title-shaped text box.
fn deck() -> Vec<u8> {
    let presentation = format!(
        r#"<p:presentation xmlns:p="{PRESENTATIONML}" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships">
             <p:sldIdLst><p:sldId id="256" r:id="rId2"/></p:sldIdLst>
             <p:sldSz cx="12192000" cy="6858000"/>
           </p:presentation>"#
    );
    let slide = format!(
        r#"<p:sld xmlns:p="{PRESENTATIONML}" xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main">
             <p:cSld><p:spTree>
               <p:sp><p:nvSpPr><p:cNvPr id="2" name="Title 1"/><p:cNvSpPr txBox="1"/><p:nvPr/></p:nvSpPr>
                 <p:spPr><a:xfrm><a:off x="914400" y="914400"/><a:ext cx="7315200" cy="1828800"/></a:xfrm>
                   <a:prstGeom prst="rect"/><a:solidFill><a:srgbClr val="1F4E79"/></a:solidFill></p:spPr>
                 <p:txBody><a:bodyPr/><a:lstStyle/>
                   <a:p><a:r><a:rPr sz="2400"><a:latin typeface="Arial"/></a:rPr><a:t>Hello facade</a:t></a:r></a:p>
                 </p:txBody></p:sp>
             </p:spTree></p:cSld>
           </p:sld>"#
    );
    let parts = [
        (
            "_rels/.rels".to_owned(),
            r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                 <Relationship Id="rId1"
                   Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument"
                   Target="ppt/presentation.xml"/>
               </Relationships>"#
                .to_owned(),
        ),
        ("ppt/presentation.xml".to_owned(), presentation),
        (
            "ppt/_rels/presentation.xml.rels".to_owned(),
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
                     <Relationship Id="rId2" Type="{SLIDE}" Target="slides/slide1.xml"/>
                   </Relationships>"#
            ),
        ),
        ("ppt/slides/slide1.xml".to_owned(), slide),
    ];
    let owned: Vec<(&str, &str)> = parts
        .iter()
        .map(|(name, body)| (name.as_str(), body.as_str()))
        .collect();
    package(&owned)
}

#[test]
fn opens_a_pptx_through_the_facade() {
    let Some(fonts) = fonts() else {
        return;
    };
    let mut document = Document::open_bytes(
        deck(),
        OpenOptions {
            font_provider: Some(Box::new(fonts)),
            ..OpenOptions::default()
        },
    )
    .expect("open the deck");

    assert_eq!(document.format(), SourceFormat::Pptx);
    assert_eq!(document.page_count(), 1);
    assert!((document.info().page_count as f64 - 1.0).abs() < f64::EPSILON);

    let page = document.page(0).expect("page");
    assert_eq!(page.text.plain_text(), "Hello facade");
    assert!((page.display_size().width - 338.666_666).abs() < 0.01);
    assert!((page.display_size().height - 190.5).abs() < 0.01);
    // The shape's fill survived too: a background path is part of the scene.
    assert!(!page.content.root.children.is_empty());
}

#[test]
fn a_pptx_without_a_font_provider_still_opens() {
    let mut document = Document::open_bytes(deck(), OpenOptions::default()).expect("open the deck");
    assert_eq!(document.format(), SourceFormat::Pptx);
    assert_eq!(document.page_count(), 1);
    let page = document.page(0).expect("page");
    // No font means no glyphs, but the page and its geometry are there.
    assert!(!page.content.root.children.is_empty());
}

#[test]
fn a_pptx_can_be_forced_by_the_caller_hint() {
    let document = Document::open_bytes(
        deck(),
        OpenOptions {
            format: Some(SourceFormat::Pptx),
            ..OpenOptions::default()
        },
    )
    .expect("open the deck");
    assert_eq!(document.format(), SourceFormat::Pptx);
}
