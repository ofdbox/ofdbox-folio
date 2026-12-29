//! End-to-end tests for DOCX writing: build Flow IR → write the package → read it back.

use std::sync::Arc;

use ofdbox_folio_docx::{
    DocxReadOptions, DocxWriteOptions, read_flow, write_flow, write_flow_with_report,
};
use ofdbox_folio_ir::{
    Align, Block, Cell, Column, ColumnWidth, ColumnsBlock, Field, FieldKind, FloatingObject,
    FlowDocument, FontFamily, HeaderFooter, ImageAsset, ImageBlock, ImageFormat, Inline,
    LineNumberRestart, LineNumbering, LineSpacing, Link, LinkTarget, ListLevel, ListMarkerFormat,
    Margins, MathRun, Metadata, NamedStyle, Note, NoteKind, NoteRef, NumberingDefinition,
    NumberingLevelOverride, PageNumberFormat, PageSetup, ParaStyle, Paragraph, ParagraphNumbering,
    ParagraphStyle, Point, Row, RowBlock, RowCell, Section, SectionStart, SectionVerticalAlignment,
    TabAlign, TabLeader, TabStop, Table, TableBorders, TableLook, TableStyle,
    TableStyleConditional, TableStyleRegion, TableWidth, TextRun, TextStyle, TocBlock, Twips,
    WrapMode,
};

/// A 1×1 RGBA PNG.
const TINY_PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

fn style(size: f64, bold: bool) -> TextStyle {
    TextStyle {
        size: Twips::from_pt(size),
        bold,
        ..TextStyle::default()
    }
}

fn paragraph(text: &str) -> Paragraph {
    Paragraph::plain(text, style(11.0, false))
}

fn read_back(document: &FlowDocument) -> FlowDocument {
    let bytes = write_flow(document, &DocxWriteOptions::default()).expect("write");
    read_flow(&bytes, &DocxReadOptions::default()).expect("read back")
}

fn read_part(document: &FlowDocument, path: &str) -> String {
    let bytes = write_flow(document, &DocxWriteOptions::default()).expect("write");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut part = archive.by_name(path).expect("part");
    let mut text = String::new();
    std::io::Read::read_to_string(&mut part, &mut text).expect("read part");
    text
}

#[test]
fn round_trips_paragraphs_and_run_formatting() {
    let mut flow = FlowDocument::new(Metadata {
        title: Some("往返样本".to_owned()),
        author: Some("测试".to_owned()),
        ..Metadata::default()
    });
    let mut heading = Paragraph::plain("标题一", style(16.0, true));
    heading.heading_level = Some(1);
    flow.push(Block::Paragraph(heading));

    let mut body = Paragraph::new(ParaStyle {
        align: Align::Justify,
        line_spacing: LineSpacing::Multiple(1.5),
        space_before: Twips::from_pt(6.0),
        space_after: Twips::from_pt(12.0),
        first_line_indent: Twips::from_mm(7.4),
        left_indent: Twips::from_mm(3.0),
        ..ParaStyle::default()
    });
    body.runs.push(Inline::Text(TextRun::new(
        "普通文字",
        TextStyle {
            family: FontFamily::new("SimSun"),
            ..style(11.0, false)
        },
    )));
    body.runs
        .push(Inline::Text(TextRun::new("加粗", style(12.0, true))));
    body.runs.push(Inline::Text(TextRun::new(
        "斜体",
        TextStyle {
            italic: true,
            color: ofdbox_folio_ir::Rgba::from_rgb(0xC8, 0x1E, 0x1E),
            ..style(11.0, false)
        },
    )));
    flow.push(Block::Paragraph(body));

    let back = read_back(&flow);
    assert_eq!(back.metadata.title.as_deref(), Some("往返样本"));
    assert_eq!(back.metadata.author.as_deref(), Some("测试"));

    let paragraphs: Vec<_> = back.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .collect();
    assert_eq!(paragraphs.len(), 2);

    let heading = paragraphs[0];
    assert_eq!(heading.heading_level, Some(1));
    assert_eq!(heading.style.align, Align::Left);
    match &heading.runs[0] {
        Inline::Text(run) => {
            assert_eq!(run.text, "标题一");
            assert!(run.style.bold);
            assert_eq!(run.style.size.to_pt(), 16.0);
        }
        other => panic!("expected text run: {other:?}"),
    }

    let body = paragraphs[1];
    assert_eq!(body.style.align, Align::Justify);
    assert!((body.style.first_line_indent.to_mm() - 7.4).abs() < 0.01);
    assert!((body.style.left_indent.to_mm() - 3.0).abs() < 0.01);
    assert!((body.style.space_before.to_pt() - 6.0).abs() < 0.01);
    assert!((body.style.space_after.to_pt() - 12.0).abs() < 0.01);
    assert!(
        matches!(body.style.line_spacing, LineSpacing::Multiple(factor) if (factor - 1.5).abs() < 0.01)
    );
    assert_eq!(body.runs.len(), 3);
    match &body.runs[0] {
        Inline::Text(run) => {
            assert_eq!(run.text, "普通文字");
            assert_eq!(run.style.family.name, "SimSun");
        }
        other => panic!("expected text run: {other:?}"),
    }
    match &body.runs[1] {
        Inline::Text(run) => {
            assert!(run.style.bold);
            assert_eq!(run.style.size.to_pt(), 12.0);
        }
        other => panic!("expected text run: {other:?}"),
    }
    match &body.runs[2] {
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
fn round_trips_tables_and_tabs() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mut table = Table::new(vec![
        Column {
            width: ColumnWidth::Twips(Twips::from_mm(40.0)),
        },
        Column {
            width: ColumnWidth::Twips(Twips::from_mm(50.0)),
        },
    ]);
    table.rows = vec![
        Row {
            cells: vec![cell("表头甲"), cell("表头乙")],
            height: None,
            is_header: true,
            ..Row::new(Vec::new())
        },
        Row::new(vec![cell("单元一"), cell("单元二")]),
    ];
    table.borders = TableBorders {
        outer: Some(ofdbox_folio_ir::Border::default()),
        horizontal: Some(ofdbox_folio_ir::Border::default()),
        vertical: Some(ofdbox_folio_ir::Border::default()),
    };
    table.cell_padding = Margins {
        top: Twips::from_mm(1.0),
        right: Twips::from_mm(2.0),
        bottom: Twips::from_mm(1.0),
        left: Twips::from_mm(2.0),
    };
    flow.push(Block::Table(table));

    let mut tabbed = Paragraph::new(ParaStyle {
        tabs: vec![TabStop::new(
            Twips::from_mm(100.0),
            TabAlign::Right,
            TabLeader::Dot,
        )],
        ..ParaStyle::default()
    });
    tabbed
        .runs
        .push(Inline::Text(TextRun::new("条目", style(11.0, false))));
    tabbed
        .runs
        .push(Inline::Text(TextRun::new("\t", style(11.0, false))));
    tabbed
        .runs
        .push(Inline::Text(TextRun::new("12", style(11.0, false))));
    flow.push(Block::Paragraph(tabbed));

    let back = read_back(&flow);
    let table = back.sections[0]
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
    assert!(table.cell_padding.left.0 > 0);

    let tabbed = back.sections[0]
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
                .any(|inline| matches!(inline, Inline::Text(run) if run.text.contains('\t')))
        })
        .expect("tabbed paragraph");
    assert_eq!(tabbed.style.tabs.len(), 1);
    let stop = tabbed.style.tabs[0];
    assert_eq!(stop.align, TabAlign::Right);
    assert_eq!(stop.leader, TabLeader::Dot);
    assert!((stop.position.to_mm() - 100.0).abs() < 0.01);
}

fn cell(text: &str) -> Cell {
    Cell::new(vec![Block::Paragraph(paragraph(text))])
}

#[test]
fn round_trips_merged_cells() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mut table = Table::new(vec![
        Column {
            width: ColumnWidth::Weight(1),
        },
        Column {
            width: ColumnWidth::Weight(1),
        },
    ]);
    table.rows = vec![
        Row::new(vec![cell("横跨两列").with_span(2)]),
        Row::new(vec![
            cell("纵向合并").with_v_merge(ofdbox_folio_ir::VMerge::Restart),
            cell("普通"),
        ]),
        Row::new(vec![
            Cell::new(Vec::new()).with_v_merge(ofdbox_folio_ir::VMerge::Continue),
            cell("普通"),
        ]),
    ];
    flow.push(Block::Table(table));

    let back = read_back(&flow);
    let table = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Table(table) => Some(table),
            _ => None,
        })
        .expect("table");
    assert_eq!(table.rows.len(), 3);
    assert_eq!(
        table.rows[0].cells.len(),
        1,
        "a spanning row has only one cell"
    );
    assert_eq!(table.rows[0].cells[0].span, 2);
    assert_eq!(
        table.rows[1].cells[0].v_merge,
        ofdbox_folio_ir::VMerge::Restart
    );
    assert_eq!(
        table.rows[2].cells[0].v_merge,
        ofdbox_folio_ir::VMerge::Continue
    );
}

#[test]
fn weight_columns_get_real_widths() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mut table = Table::new(vec![
        Column {
            width: ColumnWidth::Weight(1),
        },
        Column {
            width: ColumnWidth::Weight(2),
        },
    ]);
    table.rows = vec![Row::new(vec![cell("甲"), cell("乙")])];
    flow.push(Block::Table(table));

    let back = read_back(&flow);
    let table = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Table(table) => Some(table),
            _ => None,
        })
        .expect("table");
    let widths: Vec<i64> = table
        .columns
        .iter()
        .map(|column| match column.width {
            ColumnWidth::Twips(value) => value.0,
            _ => 0,
        })
        .collect();
    assert!(
        widths.iter().all(|width| *width > 0),
        "weighted columns should become real widths: {widths:?}"
    );
    assert!(widths[1] > widths[0], "2:1 weights: {widths:?}");
}

#[test]
fn round_trips_images_positions_and_floating_objects() {
    let mut flow = FlowDocument::new(Metadata::default());
    let id = flow.resources.add_image(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(TINY_PNG),
        32,
        16,
    ));
    let mut image = ImageBlock::new(id);
    image.size = Some((Twips::from_mm(40.0), Twips::from_mm(20.0)));
    image.align = Align::Center;
    flow.push(Block::Image(image));

    let floating_image = flow.resources.add_image(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(TINY_PNG),
        10,
        10,
    ));
    let mut floating = FloatingObject::new(
        Point::new(30.0, 20.0),
        Block::Image(ImageBlock::new(floating_image)),
    );
    floating.wrap = WrapMode::Square;
    flow.push(Block::Floating(Box::new(floating)));

    let back = read_back(&flow);
    // Identical images are deduplicated by the resource table, so only require at least
    // one to survive, and check that the floating object is still there.
    assert!(
        back.resources.image_count() >= 1,
        "the image should be written"
    );

    let floating = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Floating(object) => Some(object),
            _ => None,
        })
        .expect("floating object");
    assert_eq!(floating.wrap, WrapMode::Square);
    assert_eq!(
        floating.position_from,
        (
            ofdbox_folio_ir::PositionFrom::Margin,
            ofdbox_folio_ir::PositionFrom::Margin
        )
    );
    assert!((floating.position.x - 30.0).abs() < 0.1);
    assert!((floating.position.y - 20.0).abs() < 0.1);
}

#[test]
fn writes_local_columns_as_continuous_sections() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.sections[0].setup.page_number_start = Some(5);
    flow.sections[0].setup.title_page = true;
    flow.push(Block::Paragraph(paragraph("Before")));
    flow.push(Block::Columns(ColumnsBlock {
        columns: 2,
        column_gap: Twips::from_mm(8.0),
        balanced: true,
        blocks: vec![
            Block::Paragraph(paragraph("Left or right one")),
            Block::Paragraph(paragraph("Left or right two")),
        ],
    }));
    flow.push(Block::Paragraph(paragraph("After")));

    let xml = read_part(&flow, "word/document.xml");
    let gap = Twips::from_mm(8.0).0;
    assert!(
        xml.contains(&format!("<w:cols w:num=\"2\" w:space=\"{gap}\"/>")),
        "{xml}"
    );
    assert_eq!(
        xml.matches("<w:type w:val=\"continuous\"/>").count(),
        2,
        "{xml}"
    );
    assert_eq!(
        xml.matches("<w:pgNumType").count(),
        1,
        "only the first effective section may start page numbering: {xml}"
    );
    assert_eq!(
        xml.matches("<w:titlePg/>").count(),
        1,
        "only the first effective section may use a different first page: {xml}"
    );
    for needle in ["Before", "Left or right one", "Left or right two", "After"] {
        assert!(xml.contains(needle), "missing {needle}: {xml}");
    }

    let back = read_back(&flow);
    assert!(
        back.sections
            .iter()
            .any(|section| section.setup.columns == 2)
    );
}

#[test]
fn round_trips_sections_headers_footers_and_fields() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mut setup = PageSetup::a4();
    setup.columns = 2;
    setup.column_gap = Twips::from_mm(8.0);
    setup.margins.left = Twips::from_mm(30.0);
    flow.sections[0].setup = setup;

    let mut footer_paragraph = Paragraph::plain("第 ", style(9.0, false));
    footer_paragraph
        .runs
        .push(Inline::Field(Field::new(FieldKind::PageNumber)));
    footer_paragraph
        .runs
        .push(Inline::Text(TextRun::new(" 页", style(9.0, false))));
    flow.sections[0].footers.default = Some(HeaderFooter {
        blocks: vec![Block::Paragraph(footer_paragraph)],
    });
    flow.sections[0].headers.default = Some(HeaderFooter {
        blocks: vec![Block::Paragraph(paragraph("页眉"))],
    });
    flow.push(Block::Paragraph(paragraph("正文")));

    let back = read_back(&flow);
    let section = &back.sections[0];
    assert_eq!(section.setup.columns, 2);
    assert!((section.setup.column_gap.to_mm() - 8.0).abs() < 0.01);
    assert!((section.setup.margins.left.to_mm() - 30.0).abs() < 0.01);

    let header = section.headers.default.as_ref().expect("header");
    let text: String = header.blocks.iter().map(block_text).collect();
    assert!(text.contains("页眉"), "header text: {text}");

    let footer = section.footers.default.as_ref().expect("footer");
    let kinds: Vec<FieldKind> = footer
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .flat_map(|paragraph| paragraph.runs.iter())
        .filter_map(|inline| match inline {
            Inline::Field(field) => Some(field.kind.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(kinds, vec![FieldKind::PageNumber]);
}

#[test]
fn round_trips_advanced_section_properties() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.sections[0].setup.page_number_format = PageNumberFormat::UpperRoman;
    flow.sections[0].setup.page_number_start = Some(4);
    flow.sections[0].setup.vertical_alignment = SectionVerticalAlignment::Center;
    flow.sections[0].setup.line_numbering = Some(LineNumbering {
        start: 3,
        increment: 2,
        distance: Some(Twips::from_pt(6.0)),
        restart: LineNumberRestart::NewPage,
    });
    flow.push(Block::Paragraph(paragraph("Body")));

    let document_xml = read_part(&flow, "word/document.xml");
    assert!(
        document_xml.contains(
            "<w:lnNumType w:start=\"3\" w:countBy=\"2\" w:distance=\"120\" w:restart=\"newPage\"/>"
        ),
        "{document_xml}"
    );
    assert!(
        document_xml.contains("<w:pgNumType w:fmt=\"upperRoman\" w:start=\"4\"/>"),
        "{document_xml}"
    );
    assert!(
        document_xml.contains("<w:vAlign w:val=\"center\"/>"),
        "{document_xml}"
    );

    let back = read_back(&flow);
    let setup = back.sections[0].setup;
    assert_eq!(setup.page_number_format, PageNumberFormat::UpperRoman);
    assert_eq!(setup.page_number_start, Some(4));
    assert_eq!(setup.vertical_alignment, SectionVerticalAlignment::Center);
    assert_eq!(
        setup.line_numbering,
        Some(LineNumbering {
            start: 3,
            increment: 2,
            distance: Some(Twips::from_pt(6.0)),
            restart: LineNumberRestart::NewPage,
        })
    );
}

#[test]
fn writes_math_source_as_a_text_fallback() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mut paragraph = paragraph("Value ");
    paragraph.runs.push(Inline::Math(MathRun::new(
        "x_i + \\frac{1}{2}",
        style(11.0, false),
    )));
    flow.push(Block::Paragraph(paragraph));
    let (bytes, report) =
        write_flow_with_report(&flow, &DocxWriteOptions::default()).expect("write");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut document = String::new();
    std::io::Read::read_to_string(
        &mut archive.by_name("word/document.xml").expect("document"),
        &mut document,
    )
    .expect("read document");
    assert!(document.contains("$x_i + \\frac{1}{2}$"), "{document}");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("formula")),
        "{:?}",
        report.diagnostics
    );
}

fn block_text(block: &Block) -> String {
    let Block::Paragraph(paragraph) = block else {
        return String::new();
    };
    fn collect(inlines: &[Inline], text: &mut String) {
        for inline in inlines {
            match inline {
                Inline::Text(run) => text.push_str(&run.text),
                Inline::Link(link) => collect(&link.runs, text),
                Inline::Field(field) => {
                    if let Some(cached) = &field.cached_text {
                        text.push_str(cached);
                    }
                }
                _ => {}
            }
        }
    }
    let mut text = String::new();
    collect(&paragraph.runs, &mut text);
    text
}

#[test]
fn round_trips_footnotes_links_and_toc() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.notes.push(Note::new(
        NoteKind::Footnote,
        1,
        vec![Block::Paragraph(paragraph("脚注正文"))],
    ));
    let mut body = paragraph("带脚注的段落");
    body.runs
        .push(Inline::Note(NoteRef::new(NoteKind::Footnote, 1)));
    flow.push(Block::Paragraph(body));

    let anchor = ofdbox_folio_ir::AnchorId::new(1);
    let mut target = paragraph("锚点段落");
    target.anchor = Some(anchor);
    flow.push(Block::Paragraph(target));

    flow.push(Block::Paragraph(Paragraph {
        style: ParaStyle::default(),
        runs: vec![Inline::Link(Link::new(
            LinkTarget::Uri("https://example.com".to_owned()),
            vec![Inline::Text(TextRun::new("外链", style(11.0, false)))],
        ))],
        heading_level: None,
        anchor: None,
        mark: None,
        numbering: None,
    }));

    flow.push(Block::Toc(TocBlock {
        max_level: 2,
        title: Some("目录".to_owned()),
        style: ofdbox_folio_ir::TocStyle::default(),
    }));

    let back = read_back(&flow);
    assert_eq!(back.notes.len(), 1, "notes: {:?}", back.notes);
    assert_eq!(back.notes[0].id, 1);
    assert_eq!(back.notes[0].kind, NoteKind::Footnote);

    let text: String = back.sections[0].blocks.iter().map(block_text).collect();
    assert!(text.contains("带脚注的段落"), "body: {text}");
    assert!(text.contains("外链"), "link: {text}");
    assert!(text.contains("目录"), "TOC title: {text}");

    let has_note_ref = back.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .flat_map(|paragraph| paragraph.runs.iter())
        .any(|inline| matches!(inline, Inline::Note(_)));
    assert!(has_note_ref, "the footnote reference should be preserved");

    let has_link = back.sections[0]
        .blocks
        .iter()
        .filter_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .flat_map(|paragraph| paragraph.runs.iter())
        .any(|inline| matches!(inline, Inline::Link(_)));
    assert!(has_link, "the hyperlink should be preserved");
}

/// Generate a solid-colour PNG.
fn solid_png(width: u32, height: u32, pixel: [u8; 4]) -> Vec<u8> {
    let mut pixels = Vec::new();
    for _ in 0..(width * height) {
        pixels.extend(pixel);
    }
    let mut png = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut png, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("header");
        writer.write_image_data(&pixels).expect("data");
    }
    png
}

#[test]
fn writes_masked_image_as_png_with_alpha() {
    let mut flow = FlowDocument::new(Metadata::default());
    let base_png = solid_png(2, 2, [200, 100, 50, 255]);
    let mask_png = solid_png(2, 2, [0, 0, 0, 255]);
    let mask = Arc::new(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(mask_png.as_slice()),
        2,
        2,
    ));
    let id = flow.resources.add_image(
        ImageAsset::new(ImageFormat::Png, Arc::from(base_png.as_slice()), 2, 2).with_mask(mask),
    );
    flow.push(Block::Image(ImageBlock::new(id)));

    let bytes = write_flow(&flow, &DocxWriteOptions::default()).expect("write");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut media = archive.by_name("word/media/image1.png").expect("media");
    let mut png_bytes = Vec::new();
    std::io::Read::read_to_end(&mut media, &mut png_bytes).expect("read");
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::ALPHA);
    let mut reader = decoder.read_info().expect("decode");
    let mut buffer = vec![0; reader.output_buffer_size().unwrap_or(0).max(1)];
    let info = reader.next_frame(&mut buffer).expect("frame");
    assert_eq!(info.color_type, png::ColorType::Rgba);
    // The black mask makes the whole image fully transparent.
    assert_eq!(buffer[3], 0, "the mask should be baked into alpha");
}

#[test]
fn reports_unsupported_mask_combination() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mask_png = solid_png(2, 2, [255, 255, 255, 255]);
    let mask = Arc::new(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(mask_png.as_slice()),
        2,
        2,
    ));
    // JPEG base plus PNG mask: it cannot be baked into alpha, so it should degrade and
    // record a diagnostic.
    let id = flow.resources.add_image(
        ImageAsset::new(ImageFormat::Jpeg, Arc::from(&b"jpeg-bytes"[..]), 2, 2).with_mask(mask),
    );
    assert!(
        flow.resources.image(id).expect("asset").mask.is_some(),
        "the mask should be attached to the asset"
    );
    flow.push(Block::Image(ImageBlock::new(id)));

    let (_, report) =
        ofdbox_folio_docx::write_flow_with_report(&flow, &DocxWriteOptions::default())
            .expect("write");
    assert!(
        report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("mask")),
        "report: {:?}",
        report.diagnostics
    );
}

#[test]
fn round_trips_attachments() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.attachments.push(ofdbox_folio_ir::Attachment {
        info: ofdbox_folio_ir::AttachmentInfo {
            id: ofdbox_folio_ir::AttachmentId::new(1),
            name: "说明.txt".to_owned(),
            format: Some("text/plain".to_owned()),
            size: 12,
            created: None,
        },
        bytes: Arc::from(&b"attachment!"[..]),
    });
    flow.push(Block::Paragraph(paragraph("带附件")));

    let back = read_back(&flow);
    assert_eq!(
        back.attachments.len(),
        1,
        "attachments: {:?}",
        back.attachments
    );
    assert_eq!(back.attachments[0].info.name, "说明.txt");
    assert_eq!(&back.attachments[0].bytes[..], b"attachment!");
}

#[test]
fn round_trips_table_style_ids() {
    let mut flow = FlowDocument::new(Metadata::default());
    let mut table = Table::new(vec![Column {
        width: ColumnWidth::Twips(Twips::from_mm(60.0)),
    }]);
    table.style_id = Some("TableGrid".to_owned());
    table.rows = vec![Row::new(vec![cell("单元格")])];
    flow.push(Block::Table(table));

    let styles = read_part(&flow, "word/styles.xml");
    assert!(
        styles.contains("w:type=\"table\" w:styleId=\"TableGrid\""),
        "styles: {styles}"
    );
    let document = read_part(&flow, "word/document.xml");
    assert!(document.contains("<w:tblStyle w:val=\"TableGrid\"/>"));

    let back = read_back(&flow);
    let table = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Table(table) => Some(table),
            _ => None,
        })
        .expect("table");
    assert_eq!(table.style_id.as_deref(), Some("TableGrid"));
}

#[test]
fn round_trips_section_start_and_header_modes() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.sections[0].setup.title_page = true;
    flow.sections[0].headers.first = Some(HeaderFooter {
        blocks: vec![Block::Paragraph(paragraph("first page header"))],
    });
    flow.sections[0].headers.even = Some(HeaderFooter {
        blocks: vec![Block::Paragraph(paragraph("even page header"))],
    });
    flow.sections[0]
        .blocks
        .push(Block::Paragraph(paragraph("first section")));
    let mut second = Section::new(PageSetup::default());
    second.start = SectionStart::Continuous;
    second
        .blocks
        .push(Block::Paragraph(paragraph("second section")));
    flow.sections.push(second);

    let settings = read_part(&flow, "word/settings.xml");
    assert!(
        settings.contains("<w:evenAndOddHeaders/>"),
        "settings: {settings}"
    );
    let document = read_part(&flow, "word/document.xml");
    assert!(document.contains("<w:titlePg/>"), "document: {document}");
    assert!(document.contains("<w:type w:val=\"continuous\"/>"));

    let back = read_back(&flow);
    assert_eq!(back.sections.len(), 2);
    assert!(back.sections[0].setup.title_page);
    assert!(back.sections[0].setup.even_and_odd_headers);
    assert!(back.sections[0].headers.first.is_some());
    assert!(back.sections[0].headers.even.is_some());
    assert_eq!(back.sections[1].start, SectionStart::Continuous);
}

#[test]
fn round_trips_named_styles_and_style_ids() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.styles.default_paragraph_style = Some("Normal".to_owned());
    flow.styles.default_character_style = Some("DefaultParagraphFont".to_owned());
    flow.styles.paragraph = vec![
        NamedStyle {
            id: "Normal".to_owned(),
            name: "Normal".to_owned(),
            based_on: None,
            props: ParagraphStyle {
                para: ParaStyle {
                    space_after: Twips::from_pt(6.0),
                    ..ParaStyle::default()
                },
                run: TextStyle {
                    family: FontFamily::new("SimSun"),
                    ..TextStyle::default()
                },
            },
        },
        NamedStyle {
            id: "Body".to_owned(),
            name: "Body Text".to_owned(),
            based_on: Some("Normal".to_owned()),
            props: ParagraphStyle {
                para: ParaStyle {
                    left_indent: Twips::from_mm(4.0),
                    ..ParaStyle::default()
                },
                run: TextStyle {
                    family: FontFamily::new("SimSun"),
                    ..TextStyle::default()
                },
            },
        },
    ];
    flow.styles.character = vec![
        NamedStyle {
            id: "DefaultParagraphFont".to_owned(),
            name: "Default Paragraph Font".to_owned(),
            based_on: None,
            props: TextStyle::default(),
        },
        NamedStyle {
            id: "Emphasis".to_owned(),
            name: "Emphasis".to_owned(),
            based_on: None,
            props: TextStyle {
                italic: true,
                ..TextStyle::default()
            },
        },
    ];

    let mut paragraph = Paragraph::new(ParaStyle {
        style_id: Some("Body".to_owned()),
        ..ParaStyle::default()
    });
    let mut run = TextRun::new("Styled text", style(11.0, false));
    run.style_id = Some("Emphasis".to_owned());
    paragraph.runs.push(Inline::Text(run));
    flow.push(Block::Paragraph(paragraph));

    let styles = read_part(&flow, "word/styles.xml");
    assert!(
        styles.contains("<w:style w:type=\"paragraph\" w:styleId=\"Normal\" w:default=\"1\">"),
        "styles: {styles}"
    );
    assert!(
        styles.contains(
            "<w:style w:type=\"character\" w:styleId=\"DefaultParagraphFont\" w:default=\"1\">"
        ),
        "styles: {styles}"
    );
    assert!(styles.contains("<w:basedOn w:val=\"Normal\"/>"));
    let document = read_part(&flow, "word/document.xml");
    assert!(document.contains("<w:pStyle w:val=\"Body\"/>"));
    assert!(document.contains("<w:rStyle w:val=\"Emphasis\"/>"));

    let back = read_back(&flow);
    assert_eq!(
        back.styles.default_paragraph_style.as_deref(),
        Some("Normal")
    );
    assert_eq!(
        back.styles.default_character_style.as_deref(),
        Some("DefaultParagraphFont")
    );
    let body = back
        .styles
        .paragraph
        .iter()
        .find(|style| style.id == "Body")
        .expect("Body style");
    assert_eq!(body.name, "Body Text");
    assert_eq!(body.based_on.as_deref(), Some("Normal"));
    assert_eq!(body.props.para.left_indent, Twips::from_mm(4.0));
    assert_eq!(body.props.run.family.name, "SimSun");
    let emphasis = back
        .styles
        .character
        .iter()
        .find(|style| style.id == "Emphasis")
        .expect("Emphasis style");
    assert_eq!(emphasis.name, "Emphasis");
    assert!(emphasis.props.italic);

    let paragraph = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .expect("paragraph");
    assert_eq!(paragraph.style.style_id.as_deref(), Some("Body"));
    match &paragraph.runs[0] {
        Inline::Text(run) => assert_eq!(run.style_id.as_deref(), Some("Emphasis")),
        other => panic!("expected text run: {other:?}"),
    }
}

#[test]
fn round_trips_table_style_definitions() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.styles.table = vec![
        NamedStyle {
            id: "TableGrid".to_owned(),
            name: "Table Grid".to_owned(),
            based_on: None,
            props: TableStyle {
                borders: TableBorders {
                    outer: Some(ofdbox_folio_ir::Border::default()),
                    horizontal: Some(ofdbox_folio_ir::Border::default()),
                    vertical: Some(ofdbox_folio_ir::Border::default()),
                },
                ..TableStyle::default()
            },
        },
        NamedStyle {
            id: "CustomTable".to_owned(),
            name: "Custom Table".to_owned(),
            based_on: Some("TableGrid".to_owned()),
            props: TableStyle {
                alignment: Align::Center,
                width: TableWidth::Percent(80.0),
                cell_padding: Margins {
                    left: Twips::from_mm(2.0),
                    ..Margins::default()
                },
                look: TableLook {
                    first_row: Some(true),
                    band_rows: Some(true),
                    band_columns: Some(false),
                    ..TableLook::default()
                },
                paragraph: ParaStyle {
                    space_before: Twips::from_pt(3.0),
                    ..ParaStyle::default()
                },
                conditional: vec![
                    TableStyleConditional {
                        region: TableStyleRegion::FirstRow,
                        fill: Some(ofdbox_folio_ir::Rgba::from_rgb(0xDD, 0xEE, 0xFF)),
                        paragraph: Some(ParaStyle {
                            align: Align::Center,
                            ..ParaStyle::default()
                        }),
                    },
                    TableStyleConditional {
                        region: TableStyleRegion::Band1Horizontal,
                        fill: Some(ofdbox_folio_ir::Rgba::from_rgb(0xF0, 0xF0, 0xF0)),
                        paragraph: None,
                    },
                ],
                ..TableStyle::default()
            },
        },
    ];

    let mut table = Table::new(vec![Column {
        width: ColumnWidth::Twips(Twips::from_mm(60.0)),
    }]);
    table.style_id = Some("CustomTable".to_owned());
    table.look = TableLook {
        first_row: Some(true),
        band_rows: Some(true),
        band_columns: Some(false),
        ..TableLook::default()
    };
    table.rows = vec![Row::new(vec![cell("Styled table")])];
    flow.push(Block::Table(table));

    let styles = read_part(&flow, "word/styles.xml");
    assert!(
        styles.contains("w:type=\"table\" w:styleId=\"TableGrid\""),
        "styles: {styles}"
    );
    assert!(styles.contains("w:type=\"table\" w:styleId=\"CustomTable\""));
    assert!(styles.contains("<w:basedOn w:val=\"TableGrid\"/>"));
    assert!(styles.contains("<w:tblStylePr w:type=\"firstRow\">"));
    assert!(styles.contains("w:fill=\"DDEEFF\""));
    assert!(styles.contains("<w:tblStylePr w:type=\"band1Horz\">"));
    let document = read_part(&flow, "word/document.xml");
    assert!(document.contains("<w:tblStyle w:val=\"CustomTable\"/>"));
    assert!(document.contains("w:firstRow=\"1\""));
    assert!(document.contains("w:noVBand=\"1\""));

    let back = read_back(&flow);
    let table = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Table(table) => Some(table),
            _ => None,
        })
        .expect("table");
    assert_eq!(table.style_id.as_deref(), Some("CustomTable"));
    assert_eq!(table.look.first_row, Some(true));
    assert_eq!(table.look.band_rows, Some(true));
    assert_eq!(table.look.band_columns, Some(false));

    let table_grid = back
        .styles
        .table
        .iter()
        .find(|style| style.id == "TableGrid")
        .expect("TableGrid style");
    assert_eq!(table_grid.name, "Table Grid");
    assert!(table_grid.props.borders.outer.is_some());
    let custom = back
        .styles
        .table
        .iter()
        .find(|style| style.id == "CustomTable")
        .expect("CustomTable style");
    assert_eq!(custom.name, "Custom Table");
    assert_eq!(custom.based_on.as_deref(), Some("TableGrid"));
    assert_eq!(custom.props.alignment, Align::Center);
    assert_eq!(custom.props.width, TableWidth::Percent(80.0));
    assert_eq!(custom.props.cell_padding.left, Twips::from_mm(2.0));
    assert_eq!(custom.props.paragraph.space_before, Twips::from_pt(3.0));
    assert_eq!(custom.props.look.band_columns, Some(false));
    let first_row = custom
        .props
        .conditional
        .iter()
        .find(|conditional| conditional.region == TableStyleRegion::FirstRow)
        .expect("first-row conditional");
    assert_eq!(
        first_row.fill,
        Some(ofdbox_folio_ir::Rgba::from_rgb(0xDD, 0xEE, 0xFF))
    );
    assert_eq!(
        first_row
            .paragraph
            .as_ref()
            .map(|paragraph| paragraph.align),
        Some(Align::Center)
    );
    assert!(
        custom
            .props
            .conditional
            .iter()
            .any(|conditional| conditional.region == TableStyleRegion::Band1Horizontal)
    );
}

#[test]
fn round_trips_numbering_level_overrides() {
    let mut flow = FlowDocument::new(Metadata::default());
    let base0 = ListLevel {
        format: ListMarkerFormat::Decimal,
        text: "%1.".to_owned(),
        start: 1,
        left: None,
        hanging: None,
        style: None,
        picture: None,
        restart: ofdbox_folio_ir::ListRestart::Default,
    };
    let base1 = ListLevel {
        format: ListMarkerFormat::LowerLetter,
        text: "%2)".to_owned(),
        start: 1,
        left: None,
        hanging: None,
        style: None,
        picture: None,
        restart: ofdbox_folio_ir::ListRestart::Default,
    };
    let resolved0 = ListLevel {
        start: 5,
        ..base0.clone()
    };
    let replacement1 = ListLevel {
        format: ListMarkerFormat::UpperRoman,
        text: "(%2)".to_owned(),
        start: 2,
        ..base1.clone()
    };
    flow.styles.numbering.push(NumberingDefinition {
        id: 7,
        levels: vec![resolved0, replacement1.clone()],
        base_levels: vec![base0, base1],
        overrides: vec![
            NumberingLevelOverride {
                level: 0,
                start: Some(5),
                replacement: None,
            },
            NumberingLevelOverride {
                level: 1,
                start: None,
                replacement: Some(replacement1),
            },
        ],
    });

    let numbering = read_part(&flow, "word/numbering.xml");
    assert!(
        numbering.contains(
            "<w:num w:numId=\"7\"><w:abstractNumId w:val=\"7\"/><w:lvlOverride w:ilvl=\"0\"><w:startOverride w:val=\"5\"/></w:lvlOverride>"
        ),
        "{numbering}"
    );
    assert!(
        numbering.contains(
            "<w:lvlOverride w:ilvl=\"1\"><w:lvl w:ilvl=\"1\"><w:start w:val=\"2\"/><w:numFmt w:val=\"upperRoman\"/>"
        ),
        "{numbering}"
    );

    let back = read_back(&flow);
    let definition = &back.styles.numbering[0];
    assert_eq!(definition.id, 7);
    assert_eq!(definition.levels[0].start, 5);
    assert_eq!(definition.levels[1].format, ListMarkerFormat::UpperRoman);
    assert_eq!(definition.base_levels[0].start, 1);
    assert_eq!(
        definition.base_levels[1].format,
        ListMarkerFormat::LowerLetter
    );
    assert_eq!(definition.overrides.len(), 2);
    assert_eq!(definition.overrides[0].start, Some(5));
    assert_eq!(
        definition.overrides[1]
            .replacement
            .as_ref()
            .map(|level| level.text.as_str()),
        Some("(%2)")
    );
}

#[test]
fn round_trips_picture_bullets() {
    let mut flow = FlowDocument::new(Metadata::default());
    let image =
        flow.resources
            .add_image(ImageAsset::new(ImageFormat::Png, Arc::from(TINY_PNG), 1, 1));
    flow.styles.numbering.push(NumberingDefinition {
        id: 3,
        levels: vec![ListLevel {
            format: ListMarkerFormat::Bullet,
            text: String::new(),
            start: 1,
            left: None,
            hanging: None,
            style: None,
            picture: Some(image),
            restart: ofdbox_folio_ir::ListRestart::Default,
        }],
        base_levels: Vec::new(),
        overrides: Vec::new(),
    });

    let numbering = read_part(&flow, "word/numbering.xml");
    assert!(
        numbering.contains(
            "<w:numPicBullet w:numPicBulletId=\"0\"><w:pict><v:shape id=\"_x0000_i1024\""
        ),
        "{numbering}"
    );
    assert!(
        numbering.contains("<w:lvlPicBulletId w:val=\"0\"/>"),
        "{numbering}"
    );

    let bytes = write_flow(&flow, &DocxWriteOptions::default()).expect("write");
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut rels = String::new();
    std::io::Read::read_to_string(
        &mut archive
            .by_name("word/_rels/numbering.xml.rels")
            .expect("numbering rels"),
        &mut rels,
    )
    .expect("read numbering rels");
    assert!(rels.contains("Target=\"media/image1.png\""), "{rels}");

    let back = read_back(&flow);
    let picture = back.styles.numbering[0].levels[0]
        .picture
        .expect("picture bullet asset");
    let asset = back.resources.image(picture).expect("image asset");
    assert_eq!(&asset.encoded[..], TINY_PNG);
}

#[test]
fn round_trips_native_list_numbering() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.styles.numbering.push(NumberingDefinition {
        id: 2,
        levels: vec![ListLevel {
            format: ListMarkerFormat::Decimal,
            text: "%1.".to_owned(),
            start: 1,
            left: Some(Twips::from_mm(6.0)),
            hanging: Some(Twips::from_mm(6.0)),
            style: Some(TextStyle {
                family: FontFamily::new("Arial"),
                size: Twips::from_pt(12.0),
                bold: true,
                color: ofdbox_folio_ir::Rgba::from_rgb(0x11, 0x22, 0x33),
                ..TextStyle::default()
            }),
            picture: None,
            restart: ofdbox_folio_ir::ListRestart::At(0),
        }],
        base_levels: Vec::new(),
        overrides: Vec::new(),
    });
    let mut item = Paragraph::new(ParaStyle {
        left_indent: Twips::from_mm(6.0),
        first_line_indent: Twips::from_mm(-6.0),
        ..ParaStyle::default()
    });
    item.runs
        .push(Inline::Text(TextRun::new("1. ", style(11.0, false))));
    item.runs
        .push(Inline::Text(TextRun::new("first item", style(11.0, false))));
    item.numbering = Some(ParagraphNumbering {
        num_id: 2,
        level: 0,
        marker: Some("1. ".to_owned()),
    });
    flow.push(Block::Paragraph(item));

    let numbering = read_part(&flow, "word/numbering.xml");
    assert!(numbering.contains("<w:abstractNum w:abstractNumId=\"2\">"));
    assert!(numbering.contains("<w:numFmt w:val=\"decimal\"/>"));
    assert!(numbering.contains("<w:lvlText w:val=\"%1.\"/>"));
    assert!(numbering.contains("<w:rPr>"));
    assert!(numbering.contains("<w:b/>"));

    let back = read_back(&flow);
    assert_eq!(back.styles.numbering.len(), 1);
    assert_eq!(back.styles.numbering[0].id, 2);
    assert_eq!(
        back.styles.numbering[0].levels[0].format,
        ListMarkerFormat::Decimal
    );
    assert_eq!(
        back.styles.numbering[0].levels[0].restart,
        ofdbox_folio_ir::ListRestart::At(0)
    );
    let marker_style = back.styles.numbering[0].levels[0]
        .style
        .as_ref()
        .expect("marker style");
    assert!(marker_style.bold);
    assert_eq!(marker_style.size, Twips::from_pt(12.0));
    assert_eq!(
        marker_style.color,
        ofdbox_folio_ir::Rgba::from_rgb(0x11, 0x22, 0x33)
    );
    let paragraph = back.sections[0]
        .blocks
        .iter()
        .find_map(|block| match block {
            Block::Paragraph(paragraph) => Some(paragraph),
            _ => None,
        })
        .expect("paragraph");
    let numbering = paragraph.numbering.as_ref().expect("numbering");
    assert_eq!(numbering.num_id, 2);
    assert_eq!(numbering.level, 0);
    assert_eq!(numbering.marker.as_deref(), Some("1. "));
    let mut text = String::new();
    for inline in &paragraph.runs {
        if let Inline::Text(run) = inline {
            text.push_str(&run.text);
        }
    }
    assert_eq!(text, "1. first item");
    match &paragraph.runs[0] {
        Inline::Text(run) => {
            assert!(run.style.bold);
            assert_eq!(run.style.size, Twips::from_pt(12.0));
        }
        other => panic!("expected marker run: {other:?}"),
    }
}

#[test]
fn writes_row_blocks_as_borderless_tables() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.push(Block::Row(RowBlock {
        cells: vec![
            RowCell::new(
                Twips::from_mm(40.0),
                vec![Block::Paragraph(paragraph("Left"))],
            ),
            RowCell::new(
                Twips::from_mm(40.0),
                vec![Block::Paragraph(paragraph("Right"))],
            ),
        ],
        gap: Twips::from_mm(2.0),
        alignment: Align::Center,
    }));
    let xml = read_part(&flow, "word/document.xml");
    assert!(xml.contains("<w:tbl>"), "{xml}");
    assert!(xml.contains("Left"), "{xml}");
    assert!(xml.contains("Right"), "{xml}");
}

#[test]
fn output_is_deterministic_and_valid_zip() {
    let mut flow = FlowDocument::new(Metadata::default());
    flow.push(Block::Paragraph(paragraph("确定性")));
    let first = write_flow(&flow, &DocxWriteOptions::default()).expect("write");
    let second = write_flow(&flow, &DocxWriteOptions::default()).expect("write again");
    assert_eq!(
        first, second,
        "identical input should produce identical bytes"
    );

    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&first)).expect("zip");
    let names: Vec<String> = (0..archive.len())
        .map(|index| {
            archive
                .by_index(index)
                .expect("entry")
                .name()
                .map(|name| name.to_string())
                .unwrap_or_default()
        })
        .collect();
    for expected in [
        "[Content_Types].xml",
        "_rels/.rels",
        "word/document.xml",
        "word/_rels/document.xml.rels",
        "word/styles.xml",
        "docProps/core.xml",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected}: {names:?}"
        );
    }
}
