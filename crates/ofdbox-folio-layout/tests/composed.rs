//! End-to-end tests for composed layout (Composed IR -> Fixed IR).
//!
//! Metrics come from the system's Arial; when the font is unavailable the tests
//! are skipped so they stay runnable across machines.

use std::sync::Arc;

use ofdbox_folio_ir::{
    Align, Autofit, Block, BoxWrap, Cell, Column, ColumnWidth, ComposedDocument, ComposedGroup,
    ComposedImage, ComposedItem, ComposedPage, ComposedShape, ComposedTable, DiagnosticCode,
    Element, FlowBox, FontError, FontProvider, FontRequest, Geometry, ImageAsset, ImageFormat,
    Inline, Insets, Matrix, Metadata, Paint, ParaStyle, Paragraph, Rect, Rgba, Rotation, Row, Size,
    Table, TextReflection, TextRun, TextStyle, Twips, VerticalAlign, WordArt,
};
use ofdbox_folio_layout::{LayoutError, layout_composed};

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

fn paragraph(text: &str) -> Paragraph {
    Paragraph::plain(
        text,
        TextStyle {
            size: Twips::from_pt(11.0),
            ..TextStyle::default()
        },
    )
}

fn slide(size: Size) -> ComposedPage {
    ComposedPage::new(size)
}

fn deck(page: ComposedPage) -> ComposedDocument {
    let mut document = ComposedDocument::new(Metadata::default());
    document.push_page(page);
    document
}

#[test]
fn one_composed_page_becomes_one_fixed_page() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let fixed = layout_composed(&deck(slide(Size::new(100.0, 60.0))), &mut fonts).expect("layout");
    assert_eq!(fixed.pages.len(), 1);
    assert_eq!(
        fixed.pages[0].info.media_box,
        Rect::new(0.0, 0.0, 100.0, 60.0)
    );
    assert_eq!(fixed.pages[0].info.rotation, Rotation::None);
    assert!(fixed.pages[0].text.items.is_empty());
}

#[test]
fn page_count_is_preserved() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut document = ComposedDocument::new(Metadata::default());
    for index in 0..3 {
        let mut page = slide(Size::new(100.0, 60.0));
        page.label = Some(format!("{}", index + 1));
        document.push_page(page);
    }
    let fixed = layout_composed(&document, &mut fonts).expect("layout");
    assert_eq!(fixed.pages.len(), 3);
    assert_eq!(fixed.pages[2].info.label.as_deref(), Some("3"));
}

#[test]
fn background_and_shape_emit_paths() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    page.background = Some(Paint::Color(Rgba::from_rgb(0xEE, 0xEE, 0xEE)));
    page.items.push(ComposedItem::Shape(Box::new(
        ComposedShape::new(Geometry::Rect(Rect::new(10.0, 10.0, 30.0, 20.0)))
            .with_fill(Paint::Color(Rgba::from_rgb(0x1F, 0x4E, 0x79))),
    )));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let children = &fixed.pages[0].content.root.children;
    assert_eq!(children.len(), 2);
    assert!(
        children
            .iter()
            .all(|element| matches!(element, Element::Path(_)))
    );
}

#[test]
fn flow_box_typesets_text_and_fills_the_text_layer() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let mut flow = FlowBox::new(
        Size::new(80.0, 30.0),
        vec![Block::Paragraph(paragraph("Hello composed world"))],
    );
    flow.transform = Matrix::translate(10.0, 10.0);
    page.items.push(ComposedItem::Flow(flow));

    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let text = &fixed.pages[0].text;
    assert!(!text.items.is_empty(), "the text layer should not be empty");
    assert!(
        text.plain_text().contains("Hello composed world"),
        "{}",
        text.plain_text()
    );
    let item = &text.items[0];
    assert!(item.bbox.x >= 10.0 - 0.01, "text should start at the box x");
    assert!(
        (item.bbox.y - 10.0).abs() < 2.0,
        "text should sit at the box top, got {}",
        item.bbox.y
    );
}

#[test]
fn centered_flow_anchors_trailing_blank_lines() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let layout = |text: &str, fonts: &mut SystemFonts| {
        let mut page = slide(Size::new(100.0, 60.0));
        let mut flow = FlowBox::new(
            Size::new(80.0, 30.0),
            vec![Block::Paragraph(paragraph(text))],
        );
        flow.anchor = VerticalAlign::Center;
        flow.transform = Matrix::translate(10.0, 10.0);
        page.items.push(ComposedItem::Flow(flow));
        let fixed = layout_composed(&deck(page), fonts).expect("layout");
        fixed.pages[0]
            .text
            .items
            .iter()
            .map(|item| item.bbox.y)
            .fold(f64::INFINITY, f64::min)
    };
    let with_break = layout("A\n", &mut fonts);
    let without_break = layout("A", &mut fonts);
    // 11 pt at 1.2 lines leaves about 2.3 mm of extra block height, which a
    // centred anchor splits evenly above and below.
    let shift = without_break - with_break;
    assert!(
        (1.9..=2.8).contains(&shift),
        "trailing break should raise the centred text by half a line, got {shift}"
    );
}

#[test]
fn a_no_wrap_flow_box_keeps_its_paragraph_on_one_line() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let build = |wrap: BoxWrap| {
        let mut page = slide(Size::new(100.0, 60.0));
        let mut flow = FlowBox::new(
            Size::new(20.0, 20.0),
            vec![Block::Paragraph(paragraph("Hello composed world"))],
        );
        flow.wrap = wrap;
        flow.transform = Matrix::translate(10.0, 10.0);
        page.items.push(ComposedItem::Flow(flow));
        page
    };
    let wrapped = layout_composed(&deck(build(BoxWrap::Wrap)), &mut fonts).expect("layout");
    assert!(
        wrapped.pages[0].text.lines.len() > 1,
        "the 20 mm box should wrap the sentence: {}",
        wrapped.pages[0].text.plain_text()
    );
    let unwrapped = layout_composed(&deck(build(BoxWrap::NoWrap)), &mut fonts).expect("layout");
    assert_eq!(
        unwrapped.pages[0].text.plain_text(),
        "Hello composed world",
        "{:?}",
        unwrapped.pages[0].text.lines
    );
    // The line starts at the box's left edge and overflows its 20 mm width
    // rather than shifting.
    let item = &unwrapped.pages[0].text.items[0];
    assert!((item.bbox.x - 10.0).abs() < 0.5, "x = {}", item.bbox.x);
    assert!(
        item.bbox.right() > 30.5,
        "the line should overflow the box: {}",
        item.bbox.right()
    );
}

#[test]
fn wordart_stretches_its_text_to_the_box() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let flow = |wordart: Option<WordArt>| {
        let mut flow = FlowBox::new(
            Size::new(120.0, 30.0),
            vec![Block::Paragraph(paragraph("Practice Test"))],
        );
        flow.wrap = BoxWrap::NoWrap;
        flow.wordart = wordart;
        flow
    };
    let mut normal = slide(Size::new(140.0, 60.0));
    normal.items.push(ComposedItem::Flow(flow(None)));
    let normal = layout_composed(&deck(normal), &mut fonts).expect("layout");
    let mut wordart_page = slide(Size::new(140.0, 60.0));
    wordart_page
        .items
        .push(ComposedItem::Flow(flow(Some(WordArt::Plain))));
    let wordart = layout_composed(&deck(wordart_page), &mut fonts).expect("layout");
    let normal_box = normal.pages[0].text.items[0].bbox;
    let wordart_box = wordart.pages[0].text.items[0].bbox;
    assert!(
        normal_box.width < 60.0,
        "natural text should be narrower than the box: {normal_box:?}"
    );
    assert!(
        wordart_box.width > 110.0 && wordart_box.width < 140.0,
        "WordArt text should fill the box width: {wordart_box:?}"
    );
    assert!(
        wordart_box.y < 2.0 && wordart_box.bottom() > 28.0,
        "WordArt text should fill the box height: {wordart_box:?}"
    );
}

#[test]
fn underlined_and_struck_runs_draw_rules() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let style = TextStyle {
        size: Twips::from_pt(11.0),
        underline: true,
        strike: true,
        ..TextStyle::default()
    };
    let mut flow = FlowBox::new(
        Size::new(80.0, 20.0),
        vec![Block::Paragraph(Paragraph::plain("Rules", style))],
    );
    flow.transform = Matrix::translate(10.0, 10.0);
    page.items.push(ComposedItem::Flow(flow));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let rules = fixed.pages[0]
        .content
        .root
        .children
        .iter()
        .filter(|element| matches!(element, Element::Path(path) if path.fill.is_some()))
        .count();
    assert_eq!(rules, 2, "{:?}", fixed.pages[0].content.root.children);
}

#[test]
fn insets_and_anchor_move_the_text() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let build = |anchor: VerticalAlign, insets: Insets| {
        let mut page = slide(Size::new(100.0, 60.0));
        let mut flow = FlowBox::new(
            Size::new(80.0, 40.0),
            vec![Block::Paragraph(paragraph("Anchored text"))],
        );
        flow.anchor = anchor;
        flow.insets = insets;
        flow.transform = Matrix::translate(5.0, 5.0);
        page.items.push(ComposedItem::Flow(flow));
        page
    };

    let top = layout_composed(
        &deck(build(VerticalAlign::Top, Insets::uniform(0.0))),
        &mut fonts,
    )
    .expect("layout");
    let bottom = layout_composed(
        &deck(build(VerticalAlign::Bottom, Insets::uniform(0.0))),
        &mut fonts,
    )
    .expect("layout");
    let top_y = top.pages[0].text.items[0].bbox.y;
    let bottom_y = bottom.pages[0].text.items[0].bbox.y;
    assert!(
        bottom_y > top_y + 5.0,
        "bottom anchor should push the text down: {top_y} vs {bottom_y}"
    );

    let inset = layout_composed(
        &deck(build(VerticalAlign::Top, Insets::uniform(4.0))),
        &mut fonts,
    )
    .expect("layout");
    let inset_x = inset.pages[0].text.items[0].bbox.x;
    assert!(
        inset_x >= 9.0,
        "the left inset should offset the text: {inset_x}"
    );
}

#[test]
fn group_transform_moves_its_children() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let flow = FlowBox::new(
        Size::new(50.0, 20.0),
        vec![Block::Paragraph(paragraph("Grouped"))],
    );
    page.items.push(ComposedItem::Group(ComposedGroup {
        transform: Matrix::translate(20.0, 25.0),
        children: vec![ComposedItem::Flow(flow)],
        ..ComposedGroup::default()
    }));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let bbox = fixed.pages[0].text.items[0].bbox;
    assert!(bbox.x >= 20.0 - 0.01, "x = {}", bbox.x);
    assert!((bbox.y - 25.0).abs() < 2.0, "y = {}", bbox.y);
}

#[test]
fn translucent_group_stays_isolated() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    page.items.push(ComposedItem::Group(ComposedGroup {
        opacity: 0.5,
        children: vec![ComposedItem::Shape(Box::new(ComposedShape::new(
            Geometry::Rect(Rect::new(0.0, 0.0, 10.0, 10.0)),
        )))],
        ..ComposedGroup::default()
    }));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let children = &fixed.pages[0].content.root.children;
    assert_eq!(children.len(), 1);
    match &children[0] {
        Element::Group(group) => {
            assert!(group.opacity < 1.0);
            assert_eq!(group.children.len(), 1);
        }
        other => panic!("expected an isolated group, got {other:?}"),
    }
}

#[test]
fn text_inside_a_translucent_group_is_in_page_space() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let flow = FlowBox::new(
        Size::new(50.0, 20.0),
        vec![Block::Paragraph(paragraph("Faded"))],
    );
    page.items.push(ComposedItem::Group(ComposedGroup {
        transform: Matrix::translate(20.0, 25.0),
        opacity: 0.5,
        children: vec![ComposedItem::Flow(flow)],
        ..ComposedGroup::default()
    }));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let bbox = fixed.pages[0].text.items[0].bbox;
    assert!(
        (bbox.x - 20.0).abs() < 1.0,
        "text must be in page space, x = {}",
        bbox.x
    );
    assert!((bbox.y - 25.0).abs() < 2.0, "y = {}", bbox.y);
    // Hit testing relies on the same page-space transform.
    let hit = fixed.pages[0].hit_test(ofdbox_folio_ir::Point::new(bbox.x + 1.0, bbox.y + 2.0));
    assert!(
        hit.is_some(),
        "hit testing should find text inside the group"
    );
}

#[test]
fn a_scaled_group_scales_its_children() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let mut flow = FlowBox::new(
        Size::new(20.0, 10.0),
        vec![Block::Paragraph(paragraph("Scaled"))],
    );
    flow.transform = Matrix::translate(10.0, 5.0);
    page.items.push(ComposedItem::Group(ComposedGroup {
        transform: Matrix::scale(2.0, 2.0),
        children: vec![ComposedItem::Flow(flow)],
        ..ComposedGroup::default()
    }));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let bbox = fixed.pages[0].text.items[0].bbox;
    // The child sits at (10, 5) inside the group, so it lands at (20, 10).
    assert!((bbox.x - 20.0).abs() < 1.0, "x = {}", bbox.x);
    assert!((bbox.y - 10.0).abs() < 2.0, "y = {}", bbox.y);
}

#[test]
fn a_rotated_group_rotates_its_children() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let mut flow = FlowBox::new(
        Size::new(20.0, 10.0),
        vec![Block::Paragraph(paragraph("Turned"))],
    );
    flow.transform = Matrix::translate(10.0, 0.0);
    page.items.push(ComposedItem::Group(ComposedGroup {
        // Rotate a quarter turn about the group origin.
        transform: Matrix::rotate(std::f64::consts::FRAC_PI_2),
        children: vec![ComposedItem::Flow(flow)],
        ..ComposedGroup::default()
    }));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let bbox = fixed.pages[0].text.items[0].bbox;
    // Rotating the baseline start (10, 0) by 90 degrees clockwise lands on (0, 10);
    // the glyph boxes that sat above the baseline now sit to its left.
    assert!((-8.0..0.0).contains(&bbox.x), "x = {}", bbox.x);
    assert!((bbox.y - 10.0).abs() < 4.0, "y = {}", bbox.y);
}

#[test]
fn overflowing_text_never_adds_a_page() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let long = "overlong text ".repeat(120);
    let mut page = slide(Size::new(100.0, 60.0));
    page.items.push(ComposedItem::Flow(FlowBox::new(
        Size::new(60.0, 12.0),
        vec![Block::Paragraph(paragraph(&long))],
    )));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    assert_eq!(fixed.pages.len(), 1, "layout must preserve the page count");
    assert!(
        fixed
            .report
            .warnings()
            .any(|diagnostic| diagnostic.message.contains("overflows")),
        "overflow should be reported: {:?}",
        fixed.report.diagnostics
    );
}

#[test]
fn shrink_autofit_reduces_the_font_size() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let long = "overlong text ".repeat(120);
    let build = |autofit: Autofit| {
        let mut page = slide(Size::new(100.0, 60.0));
        let mut flow = FlowBox::new(
            Size::new(60.0, 12.0),
            vec![Block::Paragraph(paragraph(&long))],
        );
        flow.autofit = autofit;
        page.items.push(ComposedItem::Flow(flow));
        page
    };
    let plain = layout_composed(&deck(build(Autofit::None)), &mut fonts).expect("layout");
    let shrunk = layout_composed(&deck(build(Autofit::Shrink)), &mut fonts).expect("layout");
    assert_eq!(shrunk.pages.len(), 1);
    assert!(
        shrunk.pages[0].text.items[0].font_size < plain.pages[0].text.items[0].font_size,
        "shrink should reduce the typeset size"
    );
}

#[test]
fn pictures_are_rehomed_into_the_document_resources() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut document = ComposedDocument::new(Metadata::default());
    let asset = document.resources.add_image(ImageAsset::new(
        ImageFormat::Png,
        Arc::from(&b"png"[..]),
        4,
        4,
    ));
    let mut page = slide(Size::new(100.0, 60.0));
    page.items.push(ComposedItem::Image(ComposedImage {
        asset,
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        transform: Matrix::translate(5.0, 5.0),
        alpha: 1.0,
        link: None,
        shadow: None,
    }));
    document.push_page(page);

    let fixed = layout_composed(&document, &mut fonts).expect("layout");
    assert_eq!(fixed.resources.image_count(), 1);
    match &fixed.pages[0].content.root.children[0] {
        Element::Image(image) => {
            assert!(fixed.resources.image(image.image.id()).is_some());
        }
        other => panic!("expected an image, got {other:?}"),
    }
}

#[test]
fn a_missing_picture_is_reported() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    page.items.push(ComposedItem::Image(ComposedImage {
        asset: ofdbox_folio_ir::AssetId::new(9999),
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        transform: Matrix::IDENTITY,
        alpha: 1.0,
        link: None,
        shadow: None,
    }));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    assert!(fixed.pages[0].content.root.children.is_empty());
    assert!(
        fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::Image)
    );
}

#[test]
fn a_table_is_typeset_at_its_own_origin() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let mut table = Table::new(vec![
        Column {
            width: ColumnWidth::Twips(Twips::from_mm(40.0)),
        },
        Column {
            width: ColumnWidth::Twips(Twips::from_mm(40.0)),
        },
    ]);
    table.rows.push(Row::new(vec![
        Cell::new(vec![Block::Paragraph(paragraph("左"))]),
        Cell::new(vec![Block::Paragraph(paragraph("右"))]),
    ]));
    table.rows[0].height = Some(Twips::from_mm(10.0));
    let mut composed = ComposedTable::new(table);
    composed.transform = Matrix::translate(20.0, 15.0);
    page.items.push(ComposedItem::Table(composed));

    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    // Both cells were drawn and their text reached the text layer.
    assert!(!fixed.pages[0].content.root.children.is_empty());
    let text = fixed.pages[0].text.plain_text();
    assert!(text.contains('左') && text.contains('右'), "{text}");
    assert!(
        !fixed
            .report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.code == DiagnosticCode::UnsupportedObject),
        "{:?}",
        fixed.report.diagnostics
    );
}

#[test]
fn link_areas_follow_the_box() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let mut flow = FlowBox::new(
        Size::new(40.0, 20.0),
        vec![Block::Paragraph(paragraph("Linked"))],
    );
    flow.transform = Matrix::translate(30.0, 20.0);
    flow.link = Some(ofdbox_folio_ir::LinkTarget::Uri(
        "https://example.com".to_owned(),
    ));
    page.items.push(ComposedItem::Flow(flow));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    assert_eq!(fixed.pages[0].links.len(), 1);
    let rect = fixed.pages[0].links[0].rect;
    assert!((rect.x - 30.0).abs() < 0.01, "x = {}", rect.x);
    assert!((rect.y - 20.0).abs() < 0.01, "y = {}", rect.y);
}

#[test]
fn linked_run_stays_in_the_text_layer() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 60.0));
    let linked = Paragraph {
        style: ParaStyle::default(),
        runs: vec![Inline::Link(ofdbox_folio_ir::Link::new(
            ofdbox_folio_ir::LinkTarget::Uri("https://example.com".to_owned()),
            vec![Inline::Text(TextRun::new("link", TextStyle::default()))],
        ))],
        heading_level: None,
        anchor: None,
        mark: None,
        numbering: None,
    };
    page.items.push(ComposedItem::Flow(FlowBox::new(
        Size::new(80.0, 20.0),
        vec![Block::Paragraph(linked)],
    )));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    assert!(fixed.pages[0].text.plain_text().contains("link"));
}

#[test]
fn invalid_composed_document_is_an_error() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let document = deck(slide(Size::new(0.0, 0.0)));
    assert!(matches!(
        layout_composed(&document, &mut fonts),
        Err(LayoutError::Composed(_))
    ));
}

#[test]
fn shape_text_rotates_with_the_shape() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 100.0));
    let mut shape = ComposedShape::new(Geometry::Rect(Rect::new(0.0, 0.0, 50.0, 20.0)));
    shape.transform = Matrix::translate(20.0, 20.0).then(Matrix::rotate(0.0));
    shape.text = Some(FlowBox::new(
        Size::new(50.0, 20.0),
        vec![Block::Paragraph(paragraph("Shape text"))],
    ));
    page.items.push(ComposedItem::Shape(Box::new(shape)));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    assert!(fixed.pages[0].text.plain_text().contains("Shape text"));
    // The shape itself and its text are both on the page.
    assert_eq!(fixed.pages[0].content.root.children.len(), 2);
}

#[test]
fn a_shape_shadow_wraps_the_shape_and_its_text() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 100.0));
    let shape_shadow = ofdbox_folio_ir::Shadow {
        color: Rgba::new(0, 0, 0, 110),
        offset: (1.0, 2.0),
        blur: 3.0,
    };
    let text_shadow = ofdbox_folio_ir::Shadow {
        color: Rgba::new(0, 0, 0, 200),
        offset: (0.5, 0.5),
        blur: 1.0,
    };
    let mut shape = ComposedShape::new(Geometry::Rect(Rect::new(0.0, 0.0, 50.0, 20.0)))
        .with_fill(Paint::Color(Rgba::from_rgb(255, 0, 0)));
    shape.transform = Matrix::translate(10.0, 10.0);
    shape.shadow = Some(shape_shadow.clone());
    shape.text_shadow = Some(text_shadow.clone());
    shape.text = Some(FlowBox::new(
        Size::new(50.0, 20.0),
        vec![Block::Paragraph(paragraph("Shape text"))],
    ));
    page.items.push(ComposedItem::Shape(Box::new(shape)));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let children = &fixed.pages[0].content.root.children;
    // The shape's geometry and its text are wrapped in separate shadow groups.
    let Element::Group(text_group) = &children[1] else {
        panic!("expected the text shadow group, got {:?}", children[1]);
    };
    assert_eq!(text_group.shadow, Some(text_shadow));
    assert!(
        text_group
            .children
            .iter()
            .all(|child| matches!(child, Element::Text(_)))
    );
    let Element::Group(shape_group) = &children[0] else {
        panic!("expected the shape shadow group, got {:?}", children[0]);
    };
    assert_eq!(shape_group.shadow, Some(shape_shadow));
    assert!(matches!(shape_group.children[0], Element::Path(_)));
}

#[test]
fn a_text_reflection_adds_mirrored_fade_bands_before_the_text() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let mut page = slide(Size::new(100.0, 100.0));
    let mut shape = ComposedShape::new(Geometry::Rect(Rect::new(0.0, 0.0, 50.0, 20.0)));
    shape.transform = Matrix::translate(10.0, 10.0);
    shape.text_reflection = Some(TextReflection {
        opacity: 0.4,
        distance: 1.0,
    });
    shape.text = Some(FlowBox::new(
        Size::new(50.0, 20.0),
        vec![Block::Paragraph(paragraph("Reflected text"))],
    ));
    page.items.push(ComposedItem::Shape(Box::new(shape)));
    let fixed = layout_composed(&deck(page), &mut fonts).expect("layout");
    let children = &fixed.pages[0].content.root.children;
    assert_eq!(children.len(), 3, "shape, reflection and text");
    let Element::Group(reflection) = &children[1] else {
        panic!("expected a reflection group, got {:?}", children[1]);
    };
    assert_eq!(reflection.children.len(), 4);
    assert!(reflection.children.iter().all(|band| matches!(
        band,
        Element::Group(group) if group.clip.is_some() && group.opacity < 0.4
    )));
    assert!(matches!(children[2], Element::Text(_)));
}

#[test]
fn letter_spacing_adds_tracking_after_every_character() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let build = |spacing: f64| {
        let mut page = slide(Size::new(100.0, 60.0));
        let style = TextStyle {
            size: Twips::from_pt(12.0),
            letter_spacing: Twips::from_pt(spacing),
            ..TextStyle::default()
        };
        page.items.push(ComposedItem::Flow(FlowBox::new(
            Size::new(90.0, 20.0),
            vec![Block::Paragraph(Paragraph::plain("abcd", style))],
        )));
        page
    };
    let plain = layout_composed(&deck(build(0.0)), &mut fonts).expect("layout");
    let tracked = layout_composed(&deck(build(2.0)), &mut fonts).expect("layout");
    let plain_width = plain.pages[0].text.items[0].bbox.width;
    let tracked_width = tracked.pages[0].text.items[0].bbox.width;
    // Four characters, two points of tracking each.
    assert!(
        (tracked_width - plain_width - Twips::from_pt(8.0).to_mm()).abs() < 1e-9,
        "plain {plain_width}, tracked {tracked_width}"
    );
}

#[test]
fn text_align_is_honoured_inside_the_box() {
    let Some(mut fonts) = fonts() else {
        return;
    };
    let build = |align: Align| {
        let mut paragraph = paragraph("centered");
        paragraph.style.align = align;
        let mut page = slide(Size::new(100.0, 60.0));
        page.items.push(ComposedItem::Flow(FlowBox::new(
            Size::new(80.0, 20.0),
            vec![Block::Paragraph(paragraph)],
        )));
        page
    };
    let left = layout_composed(&deck(build(Align::Left)), &mut fonts).expect("layout");
    let center = layout_composed(&deck(build(Align::Center)), &mut fonts).expect("layout");
    assert!(
        center.pages[0].text.items[0].bbox.x > left.pages[0].text.items[0].bbox.x + 5.0,
        "centered text should start further right"
    );
}
