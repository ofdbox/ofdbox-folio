//! End-to-end tests for DOCX → Flow IR.
//!
//! The tests assemble a minimal DOCX in memory, covering the paragraph style chain,
//! direct formatting, list numbering, tables, inline images, headers/footers and page
//! number fields.

use std::io::{Cursor, Write};

use ofdbox_folio_docx::{DocxReadOptions, read_flow};
use ofdbox_folio_ir::{Block, FieldKind, Inline};

/// A 1×1 RGBA PNG.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

const W_NS: &str = "http://schemas.openxmlformats.org/wordprocessingml/2006/main";
const R_NS: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// Assemble a minimal DOCX.
fn build(parts: &[(&str, &[u8])]) -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, data) in parts {
        zip.start_file(*name, options).expect("start");
        zip.write_all(data).expect("write");
    }
    let cursor = zip.finish().expect("finish");
    cursor.into_inner()
}

/// Assemble a DOCX with a complete body.
fn sample() -> Vec<u8> {
    let document = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:document xmlns:w="{W_NS}" xmlns:r="{R_NS}"
  xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing"
  xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main"
  xmlns:pic="http://schemas.openxmlformats.org/drawingml/2006/picture">
  <w:body>
    <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>标题一</w:t></w:r></w:p>
    <w:p>
      <w:pPr>
        <w:spacing w:before="120" w:after="240" w:line="360" w:lineRule="auto"/>
        <w:ind w:firstLine="420"/>
        <w:jc w:val="both"/>
      </w:pPr>
      <w:r><w:rPr><w:b/><w:sz w:val="24"/></w:rPr><w:t>加粗</w:t></w:r>
      <w:r><w:rPr><w:i/><w:color w:val="C81E1E"/></w:rPr><w:t>斜体红字</w:t></w:r>
      <w:r><w:footnoteReference w:id="1"/></w:r>
    </w:p>
    <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>列表项</w:t></w:r></w:p>
    <w:tbl>
      <w:tblPr><w:tblStyle w:val="TableGrid"/><w:tblLook w:firstRow="1" w:lastRow="0" w:firstColumn="0" w:lastColumn="0" w:noHBand="0" w:noVBand="1"/></w:tblPr>
      <w:tblGrid><w:gridCol w:w="3000"/><w:gridCol w:w="3000"/></w:tblGrid>
      <w:tr><w:trPr><w:tblHeader/></w:trPr>
        <w:tc><w:p><w:r><w:t>表头一</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>表头二</w:t></w:r></w:p></w:tc>
      </w:tr>
      <w:tr>
        <w:tc><w:p><w:r><w:t>单元一</w:t></w:r></w:p></w:tc>
        <w:tc><w:p><w:r><w:t>单元二</w:t></w:r></w:p></w:tc>
      </w:tr>
    </w:tbl>
    <w:p><w:r><w:drawing><wp:inline>
      <wp:extent cx="360000" cy="360000"/>
      <wp:docPr id="1" name="图 1" descr="示例图"/>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture">
        <pic:pic><pic:blipFill><a:blip r:embed="rId9"/></pic:blipFill></pic:pic>
      </a:graphicData></a:graphic>
    </wp:inline></w:drawing></w:r></w:p>
    <w:p><w:r><w:drawing><wp:anchor>
      <wp:positionH relativeFrom="column"><wp:posOffset>720000</wp:posOffset></wp:positionH>
      <wp:positionV relativeFrom="paragraph"><wp:posOffset>360000</wp:posOffset></wp:positionV>
      <wp:extent cx="360000" cy="360000"/>
      <wp:wrapSquare wrapText="bothSides"/>
      <wp:docPr id="2" name="浮动图" descr="浮动示例"/>
      <a:graphic><a:graphicData uri="http://schemas.openxmlformats.org/drawingml/2006/picture">
        <pic:pic><pic:blipFill><a:blip r:embed="rId9"/></pic:blipFill></pic:pic>
      </a:graphicData></a:graphic>
    </wp:anchor></w:drawing></w:r></w:p>
    <w:p><w:r><w:br w:type="page"/></w:r></w:p>
    <w:p><w:pPr><w:jc w:val="center"/></w:pPr><w:r><w:t>第二页</w:t></w:r></w:p>
    <w:sectPr>
      <w:headerReference w:type="default" r:id="rId4"/>
      <w:footerReference w:type="default" r:id="rId5"/>
      <w:cols w:num="2" w:space="425"/>
      <w:pgSz w:w="11906" w:h="16838"/>
      <w:pgMar w:top="1440" w:bottom="1440" w:left="1440" w:right="1440" w:header="720" w:footer="720"/>
    </w:sectPr>
  </w:body>
</w:document>"#
    );
    let styles = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:styles xmlns:w="{W_NS}">
  <w:docDefaults>
    <w:rPrDefault><w:rPr><w:rFonts w:asciiTheme="minorHAnsi" w:eastAsiaTheme="minorEastAsia"/><w:sz w:val="22"/></w:rPr></w:rPrDefault>
    <w:pPrDefault><w:pPr><w:spacing w:after="200" w:line="276" w:lineRule="auto"/></w:pPr></w:pPrDefault>
  </w:docDefaults>
  <w:style w:type="paragraph" w:default="1" w:styleId="Normal">
    <w:name w:val="Normal"/>
    <w:rPr><w:rFonts w:ascii="SimSun" w:eastAsia="宋体"/><w:sz w:val="22"/></w:rPr>
  </w:style>
  <w:style w:type="paragraph" w:styleId="Heading1">
    <w:name w:val="heading 1"/><w:basedOn w:val="Normal"/>
    <w:pPr><w:outlineLvl w:val="0"/><w:spacing w:before="480" w:after="0"/></w:pPr>
    <w:rPr><w:b/><w:sz w:val="28"/></w:rPr>
  </w:style>
  <w:style w:type="table" w:styleId="TableGrid">
    <w:name w:val="Table Grid"/>
    <w:tblPr>
      <w:tblBorders>
        <w:top w:val="single" w:sz="4"/><w:left w:val="single" w:sz="4"/>
        <w:bottom w:val="single" w:sz="4"/><w:right w:val="single" w:sz="4"/>
        <w:insideH w:val="single" w:sz="4"/><w:insideV w:val="single" w:sz="4"/>
      </w:tblBorders>
      <w:tblCellMar><w:left w:w="108" w:type="dxa"/><w:right w:w="108" w:type="dxa"/></w:tblCellMar>
    </w:tblPr>
    <w:tblStylePr w:type="firstRow">
      <w:pPr><w:jc w:val="center"/></w:pPr>
      <w:tcPr><w:shd w:val="clear" w:color="auto" w:fill="DDEEFF"/></w:tcPr>
    </w:tblStylePr>
  </w:style>
</w:styles>"#
    );
    let numbering = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:numbering xmlns:w="{W_NS}">
  <w:abstractNum w:abstractNumId="0">
    <w:lvl w:ilvl="0">
      <w:start w:val="1"/><w:numFmt w:val="bullet"/><w:lvlText w:val="&#xF0B7;"/>
      <w:pPr><w:ind w:left="720" w:hanging="360"/></w:pPr>
    </w:lvl>
  </w:abstractNum>
  <w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
</w:numbering>"#
    );
    let footer = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:ftr xmlns:w="{W_NS}">
  <w:p><w:pPr><w:jc w:val="center"/></w:pPr>
    <w:r><w:t xml:space="preserve">第 </w:t></w:r>
    <w:fldSimple w:instr=" PAGE "><w:r><w:t>1</w:t></w:r></w:fldSimple>
    <w:r><w:t xml:space="preserve"> 页 / 共 </w:t></w:r>
    <w:fldSimple w:instr=" NUMPAGES "><w:r><w:t>2</w:t></w:r></w:fldSimple>
    <w:r><w:t xml:space="preserve"> 页</w:t></w:r>
  </w:p>
</w:ftr>"#
    );
    let header = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:hdr xmlns:w="{W_NS}"><w:p><w:r><w:t>页眉</w:t></w:r></w:p></w:hdr>"#
    );
    let footnotes = format!(
        r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<w:footnotes xmlns:w="{W_NS}">
  <w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:separator/></w:r></w:p></w:footnote>
  <w:footnote w:id="1"><w:p><w:r><w:t>脚注内容</w:t></w:r></w:p></w:footnote>
</w:footnotes>"#
    );
    let rels = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">
  <Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/styles" Target="styles.xml"/>
  <Relationship Id="rId2" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/numbering" Target="numbering.xml"/>
  <Relationship Id="rId4" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/header" Target="header1.xml"/>
  <Relationship Id="rId5" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footer" Target="footer1.xml"/>
  <Relationship Id="rId9" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/image" Target="media/image1.png"/>
  <Relationship Id="rId10" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/footnotes" Target="footnotes.xml"/>
</Relationships>"#;
    build(&[
        ("word/document.xml", document.as_bytes()),
        ("word/styles.xml", styles.as_bytes()),
        ("word/numbering.xml", numbering.as_bytes()),
        ("word/footer1.xml", footer.as_bytes()),
        ("word/header1.xml", header.as_bytes()),
        ("word/footnotes.xml", footnotes.as_bytes()),
        ("word/_rels/document.xml.rels", rels.as_bytes()),
        ("word/media/image1.png", TINY_PNG),
    ])
}

fn read() -> ofdbox_folio_ir::FlowDocument {
    read_flow(&sample(), &DocxReadOptions::default()).expect("read")
}

#[test]
fn reads_sections_and_page_setup() {
    let flow = read();
    assert_eq!(flow.sections.len(), 1);
    let setup = flow.sections[0].setup;
    assert_eq!(setup.width.0, 11906);
    assert_eq!(setup.height.0, 16838);
    assert_eq!(setup.margins.left.0, 1440);
    assert_eq!(setup.header_distance.0, 720);
    assert_eq!(setup.columns, 2);
    assert_eq!(setup.column_gap.0, 425);
}

#[test]
fn maps_heading_paragraphs_and_run_formatting() {
    let flow = read();
    let paragraphs: Vec<_> = flow.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .collect();

    let heading = paragraphs.first().expect("heading paragraph");
    assert_eq!(heading.heading_level, Some(1));
    assert_eq!(heading.style.style_id.as_deref(), Some("Heading1"));
    // Heading1 inherits Normal's font, while the size comes from Heading1's own rPr.
    match &heading.runs[0] {
        Inline::Text(run) => {
            assert_eq!(run.text, "标题一");
            assert!(run.style.bold);
            assert_eq!(run.style.size.to_pt(), 14.0);
            assert_eq!(run.style.family.name, "SimSun");
        }
        other => panic!("expected text run: {other:?}"),
    }

    assert_eq!(
        flow.styles.default_paragraph_style.as_deref(),
        Some("Normal")
    );
    assert!(flow.styles.default_character_style.is_none());
    let normal = flow
        .styles
        .paragraph
        .iter()
        .find(|style| style.id == "Normal")
        .expect("Normal style");
    assert_eq!(normal.name, "Normal");
    assert_eq!(normal.based_on, None);
    assert_eq!(normal.props.run.family.name, "SimSun");
    let heading_style = flow
        .styles
        .paragraph
        .iter()
        .find(|style| style.id == "Heading1")
        .expect("Heading1 style");
    assert_eq!(heading_style.name, "heading 1");
    assert_eq!(heading_style.based_on.as_deref(), Some("Normal"));
    assert_eq!(heading_style.props.para.space_before.0, 480);
    assert!(heading_style.props.run.bold);
    assert_eq!(heading_style.props.run.size.to_pt(), 14.0);
    assert_eq!(heading_style.props.run.family.name, "SimSun");

    let body = paragraphs.get(1).expect("body paragraph");
    assert_eq!(body.style.align, ofdbox_folio_ir::Align::Justify);
    assert_eq!(body.style.first_line_indent.0, 420);
    assert_eq!(body.style.space_before.0, 120);
    assert_eq!(body.style.space_after.0, 240);
    // Two body text runs plus one footnote reference.
    assert_eq!(body.runs.len(), 3);
    match &body.runs[0] {
        Inline::Text(run) => {
            assert!(run.style.bold);
            assert_eq!(run.style.size.to_pt(), 12.0);
        }
        other => panic!("expected text run: {other:?}"),
    }
    match &body.runs[1] {
        Inline::Text(run) => {
            assert!(run.style.italic);
            assert_eq!(
                run.style.color,
                ofdbox_folio_ir::Rgba::from_rgb(0xC8, 0x1E, 0x1E)
            );
        }
        other => panic!("expected text run: {other:?}"),
    }
}

#[test]
fn turns_numbering_into_marker_and_hanging_indent() {
    let flow = read();
    let bullet = flow.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .find(|paragraph| {
            paragraph
                .runs
                .iter()
                .any(|inline| matches!(inline, Inline::Text(run) if run.text.contains('•')))
        })
        .expect("list paragraph");
    assert_eq!(bullet.style.left_indent.0, 720);
    assert_eq!(bullet.style.first_line_indent.0, -360);
    match &bullet.runs[0] {
        Inline::Text(run) => assert!(run.text.starts_with('•')),
        other => panic!("expected marker run: {other:?}"),
    }
}

#[test]
fn reads_tables_with_header_rows_and_borders() {
    let flow = read();
    let table = flow.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Table(table) => Some(table),
            _ => None,
        })
        .expect("table");
    assert_eq!(table.columns.len(), 2);
    assert_eq!(table.rows.len(), 2);
    assert_eq!(table.header_rows, 1);
    assert!(table.rows[0].is_header);
    assert!(table.borders.outer.is_some());
    assert!(table.borders.horizontal.is_some());
    assert!(table.cell_padding.left.0 > 0);
    assert_eq!(table.style_id.as_deref(), Some("TableGrid"));
    assert_eq!(table.look.first_row, Some(true));
    assert_eq!(table.look.last_row, Some(false));
    assert_eq!(table.look.first_column, Some(false));
    assert_eq!(table.look.last_column, Some(false));
    assert_eq!(table.look.band_rows, Some(true));
    assert_eq!(table.look.band_columns, Some(false));
    assert_eq!(table.rows[1].cells.len(), 2);

    let style = flow
        .styles
        .table
        .iter()
        .find(|style| style.id == "TableGrid")
        .expect("TableGrid style");
    assert_eq!(style.name, "Table Grid");
    assert!(style.props.borders.outer.is_some());
    assert!(style.props.cell_padding.left.0 > 0);
    let conditional = style
        .props
        .conditional
        .iter()
        .find(|conditional| conditional.region == ofdbox_folio_ir::TableStyleRegion::FirstRow)
        .expect("first-row conditional");
    assert_eq!(
        conditional.fill,
        Some(ofdbox_folio_ir::Rgba::from_rgb(0xDD, 0xEE, 0xFF))
    );
    assert_eq!(
        conditional
            .paragraph
            .as_ref()
            .map(|paragraph| paragraph.align),
        Some(ofdbox_folio_ir::Align::Center)
    );
}

#[test]
fn reads_inline_pictures_with_display_size() {
    let flow = read();
    let image = flow.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .flat_map(|paragraph| paragraph.runs.iter())
        .find_map(|inline| match inline {
            Inline::Image(image) => Some(image),
            _ => None,
        })
        .expect("inline image");
    // 360000 EMU = 10 mm.
    let (width, height) = image.size.expect("display size");
    assert_eq!(width.to_pt(), 28.35);
    assert_eq!(height.to_pt(), 28.35);
    assert_eq!(image.alt.as_deref(), Some("示例图"));
    assert_eq!(flow.resources.image_count(), 1);
    let asset = flow.resources.image(image.image).expect("image asset");
    assert_eq!((asset.pixel_width, asset.pixel_height), (1, 1));
}

#[test]
fn reads_page_break_and_footer_fields() {
    let flow = read();
    let breaks = flow.sections[0]
        .blocks
        .iter()
        .filter(|block| matches!(block, Block::PageBreak))
        .count();
    assert_eq!(breaks, 1);

    let footer = flow.sections[0].footers.default.as_ref().expect("footer");
    assert_eq!(footer.blocks.len(), 1);
    let Block::Paragraph(paragraph) = &footer.blocks[0] else {
        panic!("the footer should be a paragraph");
    };
    let kinds: Vec<_> = paragraph
        .runs
        .iter()
        .filter_map(|inline| match inline {
            Inline::Field(field) => Some(field.kind.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, vec![FieldKind::PageNumber, FieldKind::TotalPages]);

    let header = flow.sections[0].headers.default.as_ref().expect("header");
    assert_eq!(header.blocks.len(), 1);
}

#[test]
fn reads_footnote_bodies_and_references() {
    let flow = read();
    assert_eq!(flow.notes.len(), 1, "notes: {:?}", flow.notes);
    let note = &flow.notes[0];
    assert_eq!(note.kind, ofdbox_folio_ir::NoteKind::Footnote);
    assert_eq!(note.id, 1);
    assert_eq!(note.blocks.len(), 1);

    let referenced = flow.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .flat_map(|paragraph| paragraph.runs.iter())
        .any(|inline| matches!(inline, Inline::Note(note) if note.id == 1));
    assert!(referenced, "the body should contain a footnote reference");
}

#[test]
fn reads_anchored_drawings_as_floating_objects() {
    let flow = read();
    let floating = flow.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Floating(object) => Some(object),
            _ => None,
        })
        .expect("floating object");
    // 720000 EMU = 20mm, 360000 EMU = 10mm.
    assert!(
        (floating.position.x - 20.0).abs() < 0.1,
        "x={}",
        floating.position.x
    );
    assert!(
        (floating.position.y - 10.0).abs() < 0.1,
        "y={}",
        floating.position.y
    );
    assert_eq!(floating.wrap, ofdbox_folio_ir::WrapMode::Square);
    // positionH is column, positionV is paragraph.
    assert_eq!(
        floating.position_from,
        (
            ofdbox_folio_ir::PositionFrom::Column,
            ofdbox_folio_ir::PositionFrom::Paragraph
        )
    );
    assert!(matches!(*floating.block, Block::Image(_)));
}

#[test]
fn rejects_bytes_that_are_not_docx() {
    assert!(read_flow(b"not a zip", &DocxReadOptions::default()).is_err());
    let zipped = build(&[("other.xml", b"<x/>")]);
    assert!(read_flow(&zipped, &DocxReadOptions::default()).is_err());
    assert!(!ofdbox_folio_docx::probe(b"not a zip"));
    assert!(ofdbox_folio_docx::probe(&sample()));
}

#[test]
fn honours_part_size_limit() {
    let options = DocxReadOptions { max_part_bytes: 16 };
    assert!(read_flow(&sample(), &options).is_err());
}
