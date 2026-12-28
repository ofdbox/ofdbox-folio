//! End-to-end tests for writing Fixed IR as a PPTX package.

use std::sync::Arc;

use ofdbox_folio_ir::{
    BlendMode, Block, ComposedItem, Element, FixedDocument, FontAsset, GlyphRun, GradientExtend,
    GradientStop, Group, ImageAsset, ImageEffect, ImageElement, ImageFormat, Inline,
    LinearGradient, LinkArea, LinkTarget, Matrix, Page, PageInfo, Paint, Path, PathElement, Point,
    Rect, Scene, Size, StrokePaint, StrokeStyle, TextElement,
};
use ofdbox_folio_pptx::{
    PptxReadOptions, PptxUnsupportedGroupPolicy, PptxWriteOptions, read, write_fixed,
    write_fixed_with_report,
};

fn png_pixel(rgba: [u8; 4]) -> Vec<u8> {
    let mut bytes = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut bytes, 1, 1);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().expect("png header");
        writer.write_image_data(&rgba).expect("png data");
    }
    bytes
}

fn rectangle(fill: Paint) -> Element {
    let mut path = Path::new();
    path.move_to(Point::new(0.0, 0.0));
    path.line_to(Point::new(20.0, 0.0));
    path.line_to(Point::new(20.0, 10.0));
    path.line_to(Point::new(0.0, 10.0));
    path.close();
    Element::Path(PathElement {
        path: Arc::new(path),
        transform: Matrix::IDENTITY,
        fill: Some(fill),
        stroke: Some(StrokePaint {
            paint: Paint::Color(ofdbox_folio_ir::Rgba::from_rgb(1, 2, 3)),
            style: StrokeStyle::default(),
        }),
        rule: ofdbox_folio_ir::FillRule::NonZero,
    })
}

fn text() -> Element {
    Element::Text(TextElement {
        font: Arc::new(FontAsset::new(Arc::from(Vec::new()), 0)),
        font_size: 5.0,
        transform: Matrix::translate(25.0, 25.0),
        run: Arc::new(GlyphRun::new("Hello", Vec::new(), Vec::new())),
        fill: Some(Paint::Color(ofdbox_folio_ir::Rgba::from_rgb(20, 30, 40))),
        stroke: None,
    })
}

fn image() -> Element {
    Element::Image(ImageElement {
        image: Arc::new(ImageAsset::new(
            ImageFormat::Png,
            Arc::from(vec![
                0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
                0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x04, 0x00, 0x00,
                0x00, 0xB5, 0x1C, 0x0C, 0x02, 0x00, 0x00, 0x00, 0x0B, 0x49, 0x44, 0x41, 0x54, 0x78,
                0xDA, 0x63, 0x64, 0xF8, 0x0F, 0x00, 0x01, 0x05, 0x01, 0x01, 0x27, 0x18, 0xE3, 0x66,
                0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
            ]),
            1,
            1,
        )),
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        transform: Matrix::translate(60.0, 20.0),
        alpha: 0.75,
    })
}

fn document() -> FixedDocument {
    let size = Size::new(100.0, 60.0);
    let info = PageInfo {
        media_box: Rect::new(0.0, 0.0, size.width, size.height),
        crop_box: Rect::new(0.0, 0.0, size.width, size.height),
        ..PageInfo::default()
    };
    let root = Group {
        children: vec![
            rectangle(Paint::Color(ofdbox_folio_ir::Rgba::from_rgb(200, 10, 10))),
            text(),
            image(),
        ],
        ..Group::default()
    };
    let mut document = FixedDocument::default();
    document.pages.push(Page::new(
        info,
        Scene {
            size,
            root,
            diagnostics: Vec::new(),
        },
    ));
    document
}

#[test]
fn wrote_deck_roundtrips_through_the_reader() {
    let document = document();
    let bytes = write_fixed(&document, &PptxWriteOptions::default()).expect("write");
    let opened = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert_eq!(opened.pages.len(), 1);
    assert!((opened.pages[0].size.width - 100.0).abs() < 0.001);
    assert!((opened.pages[0].size.height - 60.0).abs() < 0.001);
    let items = &opened.pages[0].items;
    let image = items
        .iter()
        .find_map(|item| match item {
            ComposedItem::Image(image) => Some(image),
            _ => None,
        })
        .expect("the embedded image should read back");
    assert!((f64::from(image.alpha) - 0.75).abs() < 1.0e-3);
    let shape = items
        .iter()
        .find_map(|item| match item {
            ComposedItem::Shape(shape) if shape.text.is_some() => Some(shape),
            _ => None,
        })
        .expect("the text box should read back");
    let flow = shape.text.as_ref().expect("text");
    let mut text = String::new();
    for block in &flow.blocks {
        if let Block::Paragraph(paragraph) = block {
            for run in &paragraph.runs {
                if let Inline::Text(run) = run {
                    text.push_str(&run.text);
                }
            }
        }
    }
    assert_eq!(text, "Hello");
    assert!(
        items
            .iter()
            .any(|item| matches!(item, ComposedItem::Shape(shape) if shape.fill.is_some())),
        "the path should read back"
    );
}

#[test]
fn deterministic_writes_are_identical() {
    let document = document();
    let options = PptxWriteOptions::default();
    let first = write_fixed(&document, &options).expect("first write");
    let second = write_fixed(&document, &options).expect("second write");
    assert_eq!(first, second);
}

#[test]
fn gradients_and_arcs_are_written_as_drawingml_geometry() {
    let mut path = Path::new();
    path.move_to(Point::new(0.0, 10.0));
    path.arc_to(10.0, 10.0, 0.0, false, true, Point::new(10.0, 0.0));
    path.line_to(Point::new(20.0, 0.0));
    path.close();
    let gradient = LinearGradient {
        start: Point::new(0.0, 0.0),
        end: Point::new(20.0, 0.0),
        stops: vec![
            GradientStop {
                offset: 0.0,
                color: ofdbox_folio_ir::Rgba::from_rgb(255, 0, 0),
            },
            GradientStop {
                offset: 1.0,
                color: ofdbox_folio_ir::Rgba::from_rgb(0, 0, 255),
            },
        ],
        extend: GradientExtend::Pad,
        extend_start: false,
        extend_end: false,
    };
    let size = Size::new(40.0, 30.0);
    let mut document = FixedDocument::default();
    document.pages.push(Page::new(
        PageInfo {
            media_box: Rect::new(0.0, 0.0, size.width, size.height),
            crop_box: Rect::new(0.0, 0.0, size.width, size.height),
            ..PageInfo::default()
        },
        Scene {
            size,
            root: Group {
                children: vec![Element::Path(PathElement {
                    path: Arc::new(path),
                    transform: Matrix::IDENTITY,
                    fill: Some(Paint::LinearGradient(gradient)),
                    stroke: None,
                    rule: ofdbox_folio_ir::FillRule::NonZero,
                })],
                ..Group::default()
            },
            diagnostics: Vec::new(),
        },
    ));
    let bytes = write_fixed(&document, &PptxWriteOptions::default()).expect("write");
    let opened = read(&bytes, &PptxReadOptions::default()).expect("read");
    let shape = opened.pages[0]
        .items
        .iter()
        .find_map(|item| match item {
            ComposedItem::Shape(shape) => Some(shape),
            _ => None,
        })
        .expect("shape");
    assert!(
        matches!(shape.fill, Some(Paint::LinearGradient(_))),
        "expected a linear gradient fill"
    );
}

#[test]
fn two_pages_produce_two_slides() {
    let mut document = document();
    let size = Size::new(100.0, 60.0);
    let info = PageInfo {
        media_box: Rect::new(0.0, 0.0, size.width, size.height),
        crop_box: Rect::new(0.0, 0.0, size.width, size.height),
        ..PageInfo::default()
    };
    document.pages.push(Page::new(
        info,
        Scene {
            size,
            root: Group::default(),
            diagnostics: Vec::new(),
        },
    ));
    let bytes = write_fixed(&document, &PptxWriteOptions::default()).expect("write");
    let opened = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert_eq!(opened.pages.len(), 2);
    assert_eq!(opened.pages[1].label.as_deref(), Some("2"));
}

#[test]
fn writes_uri_and_slide_links() {
    let mut document = document();
    document.pages[0].links.push(LinkArea {
        rect: Rect::new(2.0, 3.0, 20.0, 10.0),
        target: LinkTarget::Uri("https://example.com/docs".to_owned()),
    });
    document.pages[0].links.push(LinkArea {
        rect: Rect::new(30.0, 3.0, 10.0, 10.0),
        target: LinkTarget::Page(1),
    });
    let size = Size::new(100.0, 60.0);
    document.pages.push(Page::new(
        PageInfo {
            media_box: Rect::new(0.0, 0.0, size.width, size.height),
            crop_box: Rect::new(0.0, 0.0, size.width, size.height),
            ..PageInfo::default()
        },
        Scene {
            size,
            root: Group::default(),
            diagnostics: Vec::new(),
        },
    ));

    let (bytes, report) =
        write_fixed_with_report(&document, &PptxWriteOptions::default()).expect("write");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("page link")),
        "links should be written: {:?}",
        report.diagnostics
    );
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut slide = String::new();
    std::io::Read::read_to_string(
        &mut archive.by_name("ppt/slides/slide1.xml").expect("slide"),
        &mut slide,
    )
    .expect("read slide");
    let mut rels = String::new();
    std::io::Read::read_to_string(
        &mut archive
            .by_name("ppt/slides/_rels/slide1.xml.rels")
            .expect("slide rels"),
        &mut rels,
    )
    .expect("read rels");
    assert!(slide.contains("<a:hlinkClick"), "slide: {slide}");
    assert!(
        slide.contains("action=\"ppaction://hlinksldjump\""),
        "slide: {slide}"
    );
    assert!(rels.contains("https://example.com/docs"), "rels: {rels}");
    assert!(rels.contains("TargetMode=\"External\""), "rels: {rels}");
    assert!(rels.contains("slide2.xml"), "rels: {rels}");
    read(&bytes, &PptxReadOptions::default()).expect("read back");
}

#[test]
fn writes_image_color_effects() {
    let mut document = document();
    let base = match &document.pages[0].content.root.children[2] {
        Element::Image(image) => Arc::clone(&image.image),
        other => panic!("expected image, got {other:?}"),
    };
    let mut asset = ImageAsset::new(ImageFormat::Png, Arc::clone(&base.encoded), 1, 1);
    asset.effects = vec![
        ImageEffect::Duotone {
            dark: ofdbox_folio_ir::Rgba::from_rgb(0x10, 0x20, 0x30),
            light: ofdbox_folio_ir::Rgba::from_rgb(0xE0, 0xD0, 0xC0),
        },
        ImageEffect::Luminance {
            brightness: 0.5,
            contrast: -0.25,
        },
        ImageEffect::Grayscale,
        ImageEffect::Threshold { threshold: 0.4 },
    ];
    document.pages[0].content.root.children[2] = Element::Image(ImageElement {
        image: Arc::new(asset),
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        transform: Matrix::translate(60.0, 20.0),
        alpha: 0.75,
    });

    let (bytes, report) =
        write_fixed_with_report(&document, &PptxWriteOptions::default()).expect("write");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("colour-effect")),
        "image effects should be written: {:?}",
        report.diagnostics
    );
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut slide = String::new();
    std::io::Read::read_to_string(
        &mut archive.by_name("ppt/slides/slide1.xml").expect("slide"),
        &mut slide,
    )
    .expect("read slide");
    assert!(slide.contains("<a:duotone>"), "slide: {slide}");
    assert!(
        slide.contains("<a:lum bright=\"50000\" contrast=\"-25000\"/>"),
        "slide: {slide}"
    );
    assert!(slide.contains("<a:grayscl/>"), "slide: {slide}");
    assert!(
        slide.contains("<a:biLevel thresh=\"40000\"/>"),
        "slide: {slide}"
    );
    read(&bytes, &PptxReadOptions::default()).expect("read back");
}

#[test]
fn rasterizes_unsupported_group_effects_when_requested() {
    let mut document = document();
    document.pages[0].content.root.blend = BlendMode::Multiply;
    let options = PptxWriteOptions {
        unsupported_group_policy: PptxUnsupportedGroupPolicy::Rasterize { dpi: 96.0 },
        ..PptxWriteOptions::default()
    };
    let (bytes, report) = write_fixed_with_report(&document, &options).expect("write");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("group blend")),
        "rasterized page should not report the blend approximation: {:?}",
        report.diagnostics
    );
    let opened = read(&bytes, &PptxReadOptions::default()).expect("read");
    assert_eq!(
        opened.pages[0].items.len(),
        1,
        "rasterized slide should contain only the page image"
    );
    assert!(matches!(opened.pages[0].items[0], ComposedItem::Image(_)));

    let invalid = PptxWriteOptions {
        unsupported_group_policy: PptxUnsupportedGroupPolicy::Rasterize { dpi: 0.0 },
        ..PptxWriteOptions::default()
    };
    assert!(write_fixed(&document, &invalid).is_err());
}

#[test]
fn bakes_image_masks_into_a_png() {
    let mut document = document();
    let base = ImageAsset::new(
        ImageFormat::Png,
        Arc::from(png_pixel([255, 0, 0, 255])),
        1,
        1,
    );
    let mask = ImageAsset::new(ImageFormat::Png, Arc::from(png_pixel([0, 0, 0, 255])), 1, 1);
    document.pages[0].content.root.children[2] = Element::Image(ImageElement {
        image: Arc::new(base.with_mask(Arc::new(mask))),
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
        transform: Matrix::translate(60.0, 20.0),
        alpha: 0.75,
    });
    let (bytes, report) =
        write_fixed_with_report(&document, &PptxWriteOptions::default()).expect("write");
    assert!(
        !report
            .diagnostics
            .iter()
            .any(|diagnostic| diagnostic.message.contains("image mask")),
        "baked masks should not be reported: {:?}",
        report.diagnostics
    );
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(&bytes)).expect("zip");
    let mut media = Vec::new();
    std::io::Read::read_to_end(
        &mut archive
            .by_name("ppt/media/image1.png")
            .expect("masked PNG media"),
        &mut media,
    )
    .expect("read media");
    let decoded =
        ofdbox_folio_render::decode_image(ImageFormat::Png, &media, 1_000_000).expect("decode");
    assert_eq!(decoded.rgba[3], 0, "the black mask should clear alpha");
}

#[test]
fn unsupported_group_state_is_reported() {
    let mut document = document();
    document.pages[0].content.root.clip = Some(Arc::new(ofdbox_folio_ir::Clip {
        path: Arc::new(Path::new()),
        rule: ofdbox_folio_ir::FillRule::NonZero,
    }));
    let (bytes, report) =
        write_fixed_with_report(&document, &PptxWriteOptions::default()).expect("write");
    assert!(!bytes.is_empty());
    assert!(report.diagnostics.iter().any(|diagnostic| {
        diagnostic.message.contains("group clip")
            && diagnostic.code == ofdbox_folio_ir::DiagnosticCode::Unsupported
    }));
}
