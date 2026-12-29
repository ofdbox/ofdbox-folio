//! End-to-end tests for single-column layout.
//!
//! Metrics come from the system's Arial; when the font is unavailable the tests
//! are skipped so they stay runnable across machines.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Align, Block, Element, Field, FieldKind, FlowDocument, FontError, FontProvider, FontRequest,
    HeaderFooter, ImageAsset, ImageBlock, ImageFormat, Inline, LineSpacing, MathRun, Metadata,
    NamedStyle, PageMark, PageSetup, ParaStyle, Paragraph, ParagraphStyle, RowBlock, RowCell, Size,
    TextRun, TextStyle, Twips,
};
use ofdbox_folio_layout::{LayoutOptions, layout, layout_with, layout_with_page_callback};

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
    } else if cfg!(target_os = "macos") {
        "/System/Library/Fonts/Supplemental/Arial.ttf"
    } else {
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf"
    };
    let bytes = std::fs::read(path).ok()?;
    Some(SystemFonts {
        bytes: Arc::from(bytes),
    })
}

fn body_style() -> TextStyle {
    TextStyle {
        size: Twips::from_pt(11.0),
        ..TextStyle::default()
    }
}

fn paragraph(text: &str) -> Paragraph {
    Paragraph::plain(text, body_style())
}

fn doc() -> FlowDocument {
    FlowDocument::new(Metadata::default())
}

fn count_paths(element: &Element) -> usize {
    match element {
        Element::Path(_) => 1,
        Element::Group(group) => group.children.iter().map(count_paths).sum(),
        Element::OptionalContent(optional) => {
            optional.children.iter().map(count_paths).sum::<usize>()
        }
        _ => 0,
    }
}

#[test]
fn lays_out_inline_math_as_vector_paths_on_the_baseline() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut paragraph = paragraph("Value ");
    paragraph.runs.push(Inline::Math(MathRun::new(
        "x_i + \\frac{1}{2}",
        body_style(),
    )));
    flow.push(Block::Paragraph(paragraph));
    let fixed = layout(&flow, &mut fonts).expect("layout");
    let paths: usize = fixed.pages[0]
        .content
        .root
        .children
        .iter()
        .map(count_paths)
        .sum();
    assert!(paths > 0, "math should produce vector path elements");
    assert!(
        fixed
            .report
            .diagnostics
            .iter()
            .all(|diagnostic| { !diagnostic.message.contains("math formula") }),
        "valid math should not produce a math diagnostic: {:?}",
        fixed.report.diagnostics
    );
}

#[test]
fn invalid_math_falls_back_to_source_text_with_a_diagnostic() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut paragraph = paragraph("");
    paragraph
        .runs
        .push(Inline::Math(MathRun::new("\\frac{", body_style())));
    flow.push(Block::Paragraph(paragraph));
    let fixed = layout(&flow, &mut fonts).expect("layout");
    assert!(
        fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("math formula")),
        "invalid math should be reported"
    );
}

#[test]
fn page_callback_reports_finalized_pages_in_order() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    for index in 0..2 {
        flow.push(Block::Paragraph(paragraph(
            "The quick brown fox jumps over the lazy dog. \
             Pack my box with five dozen liquor jugs.",
        )));
        if index == 0 {
            flow.push(Block::PageBreak);
        }
    }
    let mut seen = Vec::new();
    let fixed =
        layout_with_page_callback(&flow, &mut fonts, LayoutOptions::default(), &mut |page| {
            seen.push(page.text.page)
        })
        .expect("layout");
    assert!(fixed.pages.len() > 1);
    assert_eq!(seen.len(), fixed.pages.len());
    assert_eq!(seen, (0..fixed.pages.len()).collect::<Vec<_>>());
}

#[test]
fn resolves_running_page_marks_in_headers_and_footers() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut header = Paragraph::plain("", body_style());
    header
        .runs
        .push(Inline::Field(Field::new(FieldKind::RightMark)));
    flow.sections[0].headers.default = Some(HeaderFooter {
        blocks: vec![Block::Paragraph(header)],
    });
    let mut footer = Paragraph::plain("", body_style());
    footer
        .runs
        .push(Inline::Field(Field::new(FieldKind::LeftMark)));
    flow.sections[0].footers.default = Some(HeaderFooter {
        blocks: vec![Block::Paragraph(footer)],
    });

    let mut first = paragraph("First paragraph.");
    first.runs.push(Inline::Mark(PageMark {
        left: Some("FirstLeft".to_owned()),
        right: Some("FirstRight".to_owned()),
    }));
    flow.push(Block::Paragraph(first));
    let mut second = paragraph("Second paragraph.");
    second.runs.push(Inline::Mark(PageMark {
        left: Some("LastLeft".to_owned()),
        right: Some("LastRight".to_owned()),
    }));
    flow.push(Block::Paragraph(second));
    flow.push(Block::PageBreak);
    let mut third = paragraph("Third paragraph.");
    third.runs.push(Inline::Mark(PageMark {
        left: Some("SecondLeft".to_owned()),
        right: Some("SecondRight".to_owned()),
    }));
    flow.push(Block::Paragraph(third));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    assert_eq!(fixed.pages.len(), 2);
    let page_one = fixed.pages[0].text.plain_text();
    assert!(page_one.contains("FirstRight"), "{page_one}");
    assert!(page_one.contains("LastLeft"), "{page_one}");
    assert!(!page_one.contains("LastRight"), "{page_one}");
    assert!(!page_one.contains("FirstLeft"), "{page_one}");
    let page_two = fixed.pages[1].text.plain_text();
    assert!(page_two.contains("SecondRight"), "{page_two}");
    assert!(page_two.contains("SecondLeft"), "{page_two}");
}

#[test]
fn page_callback_streams_multipass_pages_without_duplicates() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    for index in 0..80 {
        flow.push(Block::Paragraph(paragraph(&format!(
            "Filler line {index}, lorem ipsum dolor sit amet consectetur."
        ))));
    }
    let mut footer = Paragraph::plain("Page ", body_style());
    footer
        .runs
        .push(Inline::Field(Field::new(FieldKind::PageNumber)));
    footer
        .runs
        .push(Inline::Text(TextRun::new(" of ", body_style())));
    footer
        .runs
        .push(Inline::Field(Field::new(FieldKind::TotalPages)));
    flow.push(Block::Paragraph(footer));

    let mut seen = Vec::new();
    let fixed =
        layout_with_page_callback(&flow, &mut fonts, LayoutOptions::default(), &mut |page| {
            seen.push(page.text.page)
        })
        .expect("layout");
    let total = fixed.pages.len();
    assert!(total > 1);
    assert_eq!(seen, (0..total).collect::<Vec<_>>());
    assert!(
        fixed
            .pages
            .last()
            .expect("last page")
            .text
            .plain_text()
            .contains(&format!("Page {total} of {total}"))
    );
}

#[test]
fn lays_out_headings_paragraphs_and_text_layer() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut title = Paragraph::plain(
        "Document Title",
        TextStyle {
            size: Twips::from_pt(22.0),
            ..TextStyle::default()
        },
    );
    title.heading_level = Some(1);
    flow.push(Block::Paragraph(title));
    flow.push(Block::Paragraph(paragraph(
        "The quick brown fox jumps over the lazy dog. \
         Pack my box with five dozen liquor jugs.",
    )));
    let mut section = Paragraph::plain(
        "Section One",
        TextStyle {
            size: Twips::from_pt(16.0),
            ..TextStyle::default()
        },
    );
    section.heading_level = Some(2);
    flow.push(Block::Paragraph(section));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    assert_eq!(
        fixed.pages.len(),
        1,
        "a short document should fit on one page"
    );
    let page = &fixed.pages[0];
    assert!((page.display_size().width - 210.0).abs() < 0.5);
    assert!((page.display_size().height - 297.0).abs() < 0.5);
    assert!(!page.text.items.is_empty(), "there should be text items");
    assert!(!page.text.lines.is_empty(), "there should be lines");
    assert!(
        page.text.plain_text().contains("quick brown"),
        "text layer content: {}",
        page.text.plain_text()
    );

    // Headings build the outline: a level-1 heading with one level-2 child.
    assert_eq!(fixed.outline.len(), 1, "outline: {:?}", fixed.outline);
    assert_eq!(fixed.outline[0].title, "Document Title");
    assert_eq!(fixed.outline[0].children.len(), 1);
    assert_eq!(fixed.outline[0].children[0].title, "Section One");

    // All text items are inside the page margins.
    for item in &page.text.items {
        assert!(
            item.bbox.x >= 20.0 && item.bbox.right() <= 190.0,
            "text out of bounds: {:?}",
            item.bbox
        );
    }
}

#[test]
fn paginates_long_text() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    for index in 0..120 {
        flow.push(Block::Paragraph(paragraph(&format!(
            "Paragraph {index}: the quick brown fox jumps over the lazy dog again and again."
        ))));
    }
    let fixed = layout(&flow, &mut fonts).expect("layout");
    assert!(fixed.pages.len() > 2, "pages: {}", fixed.pages.len());
    for page in &fixed.pages {
        assert!(!page.text.items.is_empty(), "every page should have text");
    }
    // Lines do not overlap.
    for page in &fixed.pages {
        for pair in page.text.lines.windows(2) {
            assert!(
                pair[1].baseline > pair[0].baseline,
                "baselines should increase"
            );
        }
    }
}

#[test]
fn renders_page_number_and_total_pages() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    for index in 0..80 {
        flow.push(Block::Paragraph(paragraph(&format!(
            "Filler line {index}, lorem ipsum dolor sit amet consectetur."
        ))));
    }
    let mut footer = Paragraph::plain("Page ", body_style());
    footer
        .runs
        .push(Inline::Field(Field::new(FieldKind::PageNumber)));
    footer
        .runs
        .push(Inline::Text(TextRun::new(" of ", body_style())));
    footer
        .runs
        .push(Inline::Field(Field::new(FieldKind::TotalPages)));
    flow.push(Block::Paragraph(footer));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let total = fixed.pages.len();
    assert!(total > 1);
    let last = fixed.pages.last().expect("last page");
    let text = last.text.plain_text();
    assert!(
        text.contains(&format!("Page {total} of {total}")),
        "last page text: {text}"
    );
}

#[test]
fn honours_justification() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let style = ParaStyle {
        align: Align::Justify,
        ..ParaStyle::default()
    };
    flow.push(Block::Paragraph(Paragraph {
        style,
        runs: vec![Inline::Text(TextRun::new(
            "Justified text should stretch its spaces so that every line but the last one \
             reaches the right margin exactly, and the last line stays left aligned.",
            body_style(),
        ))],
        heading_level: None,
        anchor: None,
        mark: None,
        numbering: None,
    }));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let page = &fixed.pages[0];
    assert!(
        page.text.lines.len() >= 2,
        "line count: {}",
        page.text.lines.len()
    );
    let content_right = 210.0 - 25.4;
    let first = &page.text.lines[0];
    assert!(
        (first.bbox.right() - content_right).abs() < 1.0,
        "first line right edge {:.2}, expected {:.2}",
        first.bbox.right(),
        content_right
    );
}

#[test]
fn lays_out_row_cells_side_by_side() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let image = |flow: &mut FlowDocument| {
        let id = flow.resources.add_image(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(&b"png"[..]),
            32,
            16,
        ));
        let mut image = ImageBlock::new(id);
        image.size = Some((Twips::from_mm(40.0), Twips::from_mm(20.0)));
        Block::Image(image)
    };
    let left = image(&mut flow);
    let right = image(&mut flow);
    let mut row = RowBlock::new(vec![
        RowCell::new(Twips::from_mm(50.0), vec![left]),
        RowCell::new(Twips::from_mm(50.0), vec![right]),
    ]);
    row.gap = Twips::from_mm(4.0);
    row.alignment = Align::Center;
    flow.push(Block::Row(row));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let images = fixed.pages[0]
        .content
        .root
        .children
        .iter()
        .filter_map(|element| match element {
            Element::Image(image) => Some(image),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(images.len(), 2);
    assert!(
        (images[0].transform.f - images[1].transform.f).abs() < 0.2,
        "row cells should share a top edge"
    );
    assert!(
        (images[1].transform.e - images[0].transform.e - 54.0).abs() < 0.2,
        "cells should be separated by their widths and the row gap"
    );
}

#[test]
fn lays_out_block_image_with_intrinsic_size() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    // 32×16 pixels at 96 DPI → 8.47×4.23 millimeters.
    let id = flow.resources.add_image(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(&b"png"[..]),
        32,
        16,
    ));
    flow.push(Block::Image(ImageBlock::new(id)));

    let fixed = layout_with(&flow, &mut fonts, LayoutOptions::default()).expect("layout");
    let page = &fixed.pages[0];
    let image = page
        .content
        .root
        .children
        .iter()
        .find_map(|element| match element {
            ofdbox_folio_ir::Element::Image(image) => Some(image),
            _ => None,
        })
        .expect("image element");
    let size = Size::new(
        image.transform.a * f64::from(image.image.pixel_width),
        image.transform.d * f64::from(image.image.pixel_height),
    );
    assert!((size.width - 8.47).abs() < 0.1, "width: {}", size.width);
    assert!((size.height - 4.23).abs() < 0.1, "height: {}", size.height);
}

#[test]
fn page_setup_margins_are_respected() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut setup = PageSetup::a4();
    setup.margins.left = Twips::from_mm(30.0);
    setup.margins.top = Twips::from_mm(40.0);
    flow.sections[0].setup = setup;
    flow.push(Block::Paragraph(paragraph("Hello margins.")));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let page = &fixed.pages[0];
    let item = page.text.items.first().expect("text item");
    assert!(
        (item.bbox.x - 30.0).abs() < 0.5,
        "left margin: {}",
        item.bbox.x
    );
    assert!(item.bbox.y >= 39.0, "top margin: {}", item.bbox.y);
}

#[test]
fn inherits_named_paragraph_style_through_based_on() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    flow.styles.paragraph = vec![
        NamedStyle {
            id: "Body".to_owned(),
            name: "Body".to_owned(),
            based_on: None,
            props: ParagraphStyle {
                para: ParaStyle {
                    first_line_indent: Twips::from_pt(24.0),
                    line_spacing: LineSpacing::Multiple(1.5),
                    ..ParaStyle::default()
                },
                run: TextStyle::default(),
            },
        },
        NamedStyle {
            id: "BodyIndent".to_owned(),
            name: "BodyIndent".to_owned(),
            based_on: Some("Body".to_owned()),
            props: ParagraphStyle {
                para: ParaStyle {
                    left_indent: Twips::from_mm(10.0),
                    ..ParaStyle::default()
                },
                run: TextStyle::default(),
            },
        },
    ];
    flow.push(Block::Paragraph(Paragraph {
        style: ParaStyle {
            style_id: Some("BodyIndent".to_owned()),
            ..ParaStyle::default()
        },
        runs: vec![Inline::Text(TextRun::new(
            "Indented body text.",
            body_style(),
        ))],
        heading_level: None,
        anchor: None,
        mark: None,
        numbering: None,
    }));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let item = fixed.pages[0].text.items.first().expect("text item");
    // Left margin 25.4 + left indent 10 + inherited first-line indent of 24pt.
    let expected = 25.4 + 10.0 + 24.0 * 25.4 / 72.0;
    assert!(
        (item.bbox.x - expected).abs() < 0.5,
        "first line starts at {:.2}, expected {:.2}",
        item.bbox.x,
        expected
    );
}

#[test]
fn same_style_text_forms_one_run() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    flow.push(Block::Paragraph(paragraph("Hello")));
    let fixed = layout(&flow, &mut fonts).expect("layout");
    let items = &fixed.pages[0].text.items;
    assert_eq!(items.len(), 1, "same-style text should be one run");
    assert_eq!(items[0].run.text, "Hello");
    assert_eq!(items[0].run.glyphs.len(), 5);
}

#[test]
fn synthetic_bold_and_italic_are_applied() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut paragraph = Paragraph::new(ParaStyle::default());
    paragraph.runs.push(Inline::Text(TextRun::new(
        "Bold",
        TextStyle {
            bold: true,
            ..body_style()
        },
    )));
    paragraph
        .runs
        .push(Inline::Text(TextRun::new(" ", body_style())));
    paragraph.runs.push(Inline::Text(TextRun::new(
        "Italic",
        TextStyle {
            italic: true,
            ..body_style()
        },
    )));
    flow.push(Block::Paragraph(paragraph));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let mut bold_stroke = false;
    let mut italic_shear = false;
    for element in &fixed.pages[0].content.root.children {
        let Element::Text(text) = element else {
            continue;
        };
        if text.run.text == "Bold" {
            bold_stroke = text.stroke.is_some();
        }
        if text.run.text == "Italic" {
            italic_shear = text.transform.c.abs() > 0.1;
        }
    }
    assert!(bold_stroke, "bold text should get a synthetic stroke");
    assert!(italic_shear, "italic text should get a synthetic shear");
}

#[test]
fn superscript_is_raised_from_the_baseline() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut flow = doc();
    let mut paragraph = Paragraph::new(ParaStyle::default());
    paragraph
        .runs
        .push(Inline::Text(TextRun::new("E", body_style())));
    paragraph.runs.push(Inline::Text(TextRun::new(
        "2",
        TextStyle {
            size: Twips::from_pt(8.0),
            superscript: true,
            ..body_style()
        },
    )));
    flow.push(Block::Paragraph(paragraph));

    let fixed = layout(&flow, &mut fonts).expect("layout");
    let items = &fixed.pages[0].text.items;
    let normal = items
        .iter()
        .find(|item| item.run.text == "E")
        .expect("normal text");
    let superscript = items
        .iter()
        .find(|item| item.run.text == "2")
        .expect("superscript text");
    assert!(
        superscript.transform.f < normal.transform.f - 0.8,
        "superscript baseline {:.2} should be raised above normal baseline {:.2}",
        superscript.transform.f,
        normal.transform.f
    );
}
